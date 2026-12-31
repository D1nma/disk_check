use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufWriter, Write};

use crate::scanner::{NodeId, Tree};
use crate::timeutil::now_unix;

pub const DEFAULT_PROM_MAX_DEPTH: usize = 2;
pub const DEFAULT_PROM_MIN_BYTES: i64 = 100 << 20;

const METRIC_DIR_BYTES: &str = "disk_explorer_directory_bytes";
const METRIC_DIR_FILES: &str = "disk_explorer_directory_files";
const METRIC_DIR_INCOMPLETE: &str = "disk_explorer_directory_incomplete";
const METRIC_SCAN_TS: &str = "disk_explorer_scan_timestamp_seconds";

pub struct PromOptions {
    pub max_depth: usize,
    pub min_bytes: i64,
    pub labels: BTreeMap<String, String>,
    pub timestamp: i64,
}

fn valid_label_name(name: &str) -> bool {
    if name.is_empty() || name == "path" || name.starts_with("__") {
        return false;
    }
    for (i, b) in name.bytes().enumerate() {
        let ok = b == b'_' || b.is_ascii_alphabetic() || (i > 0 && b.is_ascii_digit());
        if !ok {
            return false;
        }
    }
    true
}

fn append_label_value(dst: &mut Vec<u8>, s: &[u8]) {
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        match c {
            b'\\' => dst.extend_from_slice(b"\\\\"),
            b'"' => dst.extend_from_slice(b"\\\""),
            b'\n' => dst.extend_from_slice(b"\\n"),
            0..=0x7f => dst.push(c),
            _ => match std::str::from_utf8(&s[i..]) {
                Ok(valid) => {
                    for b in valid.bytes() {
                        match b {
                            b'\\' => dst.extend_from_slice(b"\\\\"),
                            b'"' => dst.extend_from_slice(b"\\\""),
                            b'\n' => dst.extend_from_slice(b"\\n"),
                            _ => dst.push(b),
                        }
                    }
                    return;
                }
                Err(e) => {
                    let vlen = e.valid_up_to();
                    if vlen > 0 {
                        for &b in &s[i..i + vlen] {
                            match b {
                                b'\\' => dst.extend_from_slice(b"\\\\"),
                                b'"' => dst.extend_from_slice(b"\\\""),
                                b'\n' => dst.extend_from_slice(b"\\n"),
                                _ => dst.push(b),
                            }
                        }
                        i += vlen;
                    }
                    dst.extend_from_slice("\u{FFFD}".as_bytes());
                    i += 1;
                    continue;
                }
            },
        }
        i += 1;
    }
}

pub fn write_prom<W: Write>(w: W, tree: &Tree, opts: &PromOptions) -> io::Result<()> {
    if tree.root.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "export Prometheus : arbre vide",
        ));
    }
    let max_depth = if opts.max_depth == 0 {
        DEFAULT_PROM_MAX_DEPTH
    } else {
        opts.max_depth
    };
    let min_bytes = if opts.min_bytes < 0 {
        0
    } else if opts.min_bytes == 0 {
        DEFAULT_PROM_MIN_BYTES
    } else {
        opts.min_bytes
    };
    let ts = if opts.timestamp == 0 {
        now_unix()
    } else {
        opts.timestamp
    };

    let mut const_labels = Vec::new();
    for (i, (k, v)) in opts.labels.iter().enumerate() {
        if !valid_label_name(k) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("export Prometheus : nom de label invalide {:?}", k),
            ));
        }
        if i > 0 {
            const_labels.push(b',');
        }
        const_labels.extend_from_slice(k.as_bytes());
        const_labels.extend_from_slice(b"=\"");
        append_label_value(&mut const_labels, v.as_bytes());
        const_labels.push(b'"');
    }

    // DFS with siblings sorted by name bytes
    struct PromDir {
        id: NodeId,
        labels: Vec<u8>,
    }
    let mut dirs: Vec<PromDir> = Vec::new();
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut stack: Vec<(NodeId, Vec<u8>, usize)> =
        vec![(tree.root, tree.path_bytes(tree.root), 0)];

    while let Some((id, path, depth)) = stack.pop() {
        let mut labels = Vec::with_capacity(const_labels.len() + path.len() + 12);
        labels.push(b'{');
        labels.extend_from_slice(&const_labels);
        if !const_labels.is_empty() {
            labels.push(b',');
        }
        labels.extend_from_slice(b"path=\"");
        append_label_value(&mut labels, &path);
        labels.extend_from_slice(b"\"}");
        if seen.insert(labels.clone()) {
            dirs.push(PromDir { id, labels });
        }
        if depth >= max_depth {
            continue;
        }
        let mut kids: Vec<NodeId> = tree
            .children(id)
            .filter(|&c| {
                let cn = tree.node(c);
                cn.is_dir() && cn.size >= min_bytes
            })
            .collect();
        kids.sort_by(|&a, &b| tree.name_bytes(a).cmp(tree.name_bytes(b)));
        for c in kids.into_iter().rev() {
            let mut cp = Vec::with_capacity(path.len() + 1 + tree.name_bytes(c).len());
            cp.extend_from_slice(&path);
            if path != b"/" {
                cp.push(b'/');
            }
            cp.extend_from_slice(tree.name_bytes(c));
            stack.push((c, cp, depth + 1));
        }
    }

    let mut bw = BufWriter::new(w);
    let write_family = |bw: &mut BufWriter<W>,
                        name: &str,
                        help: &str,
                        val: &dyn Fn(NodeId) -> i64|
     -> io::Result<()> {
        writeln!(bw, "# HELP {} {}", name, help)?;
        writeln!(bw, "# TYPE {} gauge", name)?;
        for d in &dirs {
            bw.write_all(name.as_bytes())?;
            bw.write_all(&d.labels)?;
            writeln!(bw, " {}", val(d.id))?;
        }
        Ok(())
    };

    write_family(
        &mut bw,
        METRIC_DIR_BYTES,
        "Disk usage of a directory, du-style (bytes).",
        &|id| tree.node(id).size,
    )?;
    write_family(
        &mut bw,
        METRIC_DIR_FILES,
        "Number of files below a directory.",
        &|id| tree.node(id).file_count as i64,
    )?;
    write_family(
        &mut bw,
        METRIC_DIR_INCOMPLETE,
        "1 if part of the directory could not be read.",
        &|id| if tree.node(id).incomplete() { 1 } else { 0 },
    )?;

    writeln!(
        bw,
        "# HELP {} Unix time when the scan finished.",
        METRIC_SCAN_TS
    )?;
    writeln!(bw, "# TYPE {} gauge", METRIC_SCAN_TS)?;
    bw.write_all(METRIC_SCAN_TS.as_bytes())?;
    if !const_labels.is_empty() {
        bw.write_all(b"{")?;
        bw.write_all(&const_labels)?;
        bw.write_all(b"}")?;
    }
    writeln!(bw, " {}", ts)?;
    bw.flush()
}
