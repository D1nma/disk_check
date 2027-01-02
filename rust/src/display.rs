use std::collections::HashMap;
use std::io::{self, BufWriter, Write};

use crate::scanner::{Node, NodeId, ScanError, Tree, FLAG_HARDLINK, FLAG_PARTIAL, FLAG_UNREADABLE};
use crate::snapshot::Growth;
use crate::textsafe;
use crate::timeutil::{fmt_datetime, fmt_datetime_hm, fmt_rfc3339, now_unix};

#[derive(Clone, Copy, Default, Debug)]
pub struct DiskInfo {
    pub total: i64,
    pub used: i64,
    pub avail: i64,
}

pub fn format_size(size: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut f = size as f64;
    let mut i = 0usize;
    while f >= 1024.0 && i < UNITS.len() - 1 {
        f /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", f, UNITS[i])
}

pub struct SummaryData<'a> {
    pub tree: &'a Tree,
    pub top_files: &'a [NodeId],
    pub disk: DiskInfo,
    pub top_n: usize,
    pub error_count: usize,
    pub errors: &'a [ScanError],
    pub recent: i64,
    pub pinned: &'a HashMap<NodeId, i64>,
    pub growth: &'a [Growth],
    pub since: i64, // 0 if none
    pub now: i64,   // 0 means now_unix()
    pub annotate: bool,
}

const MAX_LISTED_ERRORS: usize = 10;

fn incomplete_mark(n: &Node) -> &'static str {
    if (n.flags & FLAG_UNREADABLE) != 0 {
        "  ⚠ illisible"
    } else if (n.flags & FLAG_PARTIAL) != 0 {
        "  ⚠ incomplet"
    } else {
        ""
    }
}

pub fn summary<W: Write>(w: &mut W, d: &SummaryData<'_>) -> io::Result<()> {
    let now = if d.now == 0 { now_unix() } else { d.now };
    writeln!(w, "RAPPORT DISQUE - {}", fmt_datetime(now))?;
    if d.tree.root.is_none() {
        writeln!(w, "  (aucune donnée)")?;
        return Ok(());
    }
    let root_id = d.tree.root;
    let root = d.tree.node(root_id);
    let root_path = d.tree.path_bytes(root_id);
    writeln!(w, "Dossier : {}", textsafe::clean_bytes(&root_path))?;
    writeln!(
        w,
        "Taille  : {}  ({} fichiers, {} dossiers)",
        format_size(root.size),
        root.file_count,
        root.dir_count
    )?;
    if d.disk.total > 0 {
        let pct = d.disk.used * 100 / d.disk.total;
        writeln!(
            w,
            "Disque  : {} utilisé / {} total ({}%)",
            format_size(d.disk.used),
            format_size(d.disk.total),
            pct
        )?;
        writeln!(w, "Libre   : {}", format_size(d.disk.avail))?;
        writeln!(
            w,
            "Part de ce dossier dans le disque : {}%",
            root.size * 100 / d.disk.total
        )?;
    }
    if d.recent > 0 {
        writeln!(w, "Modifié depuis 24 h : {}", format_size(d.recent))?;
    }
    if d.error_count > 0 {
        writeln!(
            w,
            "\n⚠ SCAN INCOMPLET : {} dossier(s) illisible(s) — les tailles sont sous-estimées (relancer avec sudo ?)",
            d.error_count
        )?;
        for (i, e) in d.errors.iter().enumerate() {
            if i >= MAX_LISTED_ERRORS {
                writeln!(w, "  … et {} autre(s)", d.error_count - MAX_LISTED_ERRORS)?;
                break;
            }
            writeln!(w, "  {} : {}", textsafe::clean_bytes(&e.path), e.err)?;
        }
    }
    writeln!(w)?;

    if d.since > 0 {
        writeln!(w, "CROISSANCE DEPUIS LE {} :", fmt_datetime_hm(d.since))?;
        if d.growth.is_empty() {
            writeln!(w, "  (rien n'a grossi de plus de 1 MiB)")?;
        }
        for g in d.growth {
            let approx = if !g.exact { "  (nouveau)" } else { "" };
            let delta_str = format!("+{}", format_size(g.delta));
            writeln!(
                w,
                "  {:>10}  {}{}",
                delta_str,
                textsafe::clean_bytes(&g.path),
                approx
            )?;
        }
        writeln!(w)?;
    }

    let mut entries: Vec<NodeId> = d
        .tree
        .children(root_id)
        .filter(|&c| d.tree.node(c).is_dir())
        .collect();
    entries.sort_by_key(|&a| std::cmp::Reverse(d.tree.node(a).size));

    let mut ann = if d.annotate {
        Some(crate::annotate::Annotator::new("/"))
    } else {
        None
    };
    let mut note_for = |id: NodeId, is_dir: bool| -> String {
        if let Some(ref mut a) = ann {
            let p = d.tree.path_bytes(id);
            if let Ok(ps) = std::str::from_utf8(&p) {
                if let Some(info) = a.lookup(ps, is_dir) {
                    let mut s = info.label;
                    if !info.cleanup.is_empty() {
                        s.push_str(" → ");
                        s.push_str(&info.cleanup);
                    }
                    return format!("  · {}", textsafe::clean_str(&s));
                }
            }
        }
        String::new()
    };

    writeln!(w, "TOP SOUS-DOSSIERS :")?;
    for &e in entries.iter().take(d.top_n) {
        let n = d.tree.node(e);
        let name = d.tree.name_bytes(e);
        writeln!(
            w,
            "  {:>10}  {}/{}{}",
            format_size(n.size),
            textsafe::clean_bytes(name),
            incomplete_mark(n),
            note_for(e, true)
        )?;
    }
    if entries.is_empty() {
        writeln!(w, "  (aucun)")?;
    }
    writeln!(w)?;

    writeln!(w, "TOP FICHIERS :")?;
    for &f in d.top_files.iter().take(d.top_n) {
        let n = d.tree.node(f);
        let shared = if (n.flags & FLAG_HARDLINK) != 0 {
            "  (lien dur)"
        } else {
            ""
        };
        let rel = d.tree.rel_path_bytes(root_id, f);
        writeln!(
            w,
            "  {:>10}  {}{}{}",
            format_size(n.size),
            textsafe::clean_bytes(&rel),
            shared,
            note_for(f, false)
        )?;
    }
    if d.top_files.is_empty() {
        writeln!(w, "  (aucun)")?;
    }
    Ok(())
}

/// Appends s as a JSON string literal matching Go's encoding/json & ncdu_write.go.
pub fn append_json_string(dst: &mut Vec<u8>, s: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    dst.push(b'"');
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if (0x20..0x7f).contains(&c) && c != b'"' && c != b'\\' {
            dst.push(c);
            i += 1;
            continue;
        }
        if c >= 0x80 {
            match std::str::from_utf8(&s[i..]) {
                Ok(valid) => {
                    // Check if any char needs escaping? None >= 0x80 except maybe U+2028/U+2029 in Go encoding/json
                    // Actually keep raw UTF-8 bytes (ncdu_write keeps them; encoding/json escapes U+2028/U+2029).
                    dst.extend_from_slice(valid.as_bytes());
                    break;
                }
                Err(e) => {
                    let vlen = e.valid_up_to();
                    if vlen > 0 {
                        dst.extend_from_slice(&s[i..i + vlen]);
                        i += vlen;
                    }
                    // Replace each invalid byte with U+FFFD
                    dst.extend_from_slice("\u{FFFD}".as_bytes());
                    i += 1;
                    continue;
                }
            }
        }
        match c {
            b'"' => dst.extend_from_slice(b"\\\""),
            b'\\' => dst.extend_from_slice(b"\\\\"),
            b'\n' => dst.extend_from_slice(b"\\n"),
            b'\r' => dst.extend_from_slice(b"\\r"),
            b'\t' => dst.extend_from_slice(b"\\t"),
            _ => {
                dst.extend_from_slice(b"\\u00");
                dst.push(HEX[(c >> 4) as usize]);
                dst.push(HEX[(c & 0xf) as usize]);
            }
        }
        i += 1;
    }
    dst.push(b'"');
}

/// Appends JSON string with Go's encoding/json HTML escaping (<, >, &, U+2028, U+2029)
/// used by display.SummaryJSON (json.NewEncoder).
fn append_go_json_string(dst: &mut Vec<u8>, s: &[u8]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    dst.push(b'"');
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        if (0x20..0x7f).contains(&c)
            && c != b'"'
            && c != b'\\'
            && c != b'<'
            && c != b'>'
            && c != b'&'
        {
            dst.push(c);
            i += 1;
            continue;
        }
        if c >= 0x80 {
            match std::str::from_utf8(&s[i..]) {
                Ok(valid) => {
                    for ch in valid.chars() {
                        if ch == '\u{2028}' {
                            dst.extend_from_slice(b"\\u2028");
                        } else if ch == '\u{2029}' {
                            dst.extend_from_slice(b"\\u2029");
                        } else {
                            let mut buf = [0u8; 4];
                            dst.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                    }
                    break;
                }
                Err(e) => {
                    let vlen = e.valid_up_to();
                    if vlen > 0 {
                        let valid = unsafe { std::str::from_utf8_unchecked(&s[i..i + vlen]) };
                        for ch in valid.chars() {
                            if ch == '\u{2028}' {
                                dst.extend_from_slice(b"\\u2028");
                            } else if ch == '\u{2029}' {
                                dst.extend_from_slice(b"\\u2029");
                            } else {
                                let mut buf = [0u8; 4];
                                dst.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                            }
                        }
                        i += vlen;
                    }
                    dst.extend_from_slice("\u{FFFD}".as_bytes());
                    i += 1;
                    continue;
                }
            }
        }
        match c {
            b'"' => dst.extend_from_slice(b"\\\""),
            b'\\' => dst.extend_from_slice(b"\\\\"),
            b'\n' => dst.extend_from_slice(b"\\n"),
            b'\r' => dst.extend_from_slice(b"\\r"),
            b'\t' => dst.extend_from_slice(b"\\t"),
            b'<' => dst.extend_from_slice(b"\\u003c"),
            b'>' => dst.extend_from_slice(b"\\u003e"),
            b'&' => dst.extend_from_slice(b"\\u0026"),
            _ => {
                dst.extend_from_slice(b"\\u00");
                dst.push(HEX[(c >> 4) as usize]);
                dst.push(HEX[(c & 0xf) as usize]);
            }
        }
        i += 1;
    }
    dst.push(b'"');
}

pub fn summary_json<W: Write>(w: &mut W, d: &SummaryData<'_>) -> io::Result<()> {
    let now = if d.now == 0 { now_unix() } else { d.now };
    if d.tree.root.is_none() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "aucune donnée"));
    }
    let root_id = d.tree.root;
    let root = d.tree.node(root_id);
    let mut out = Vec::with_capacity(4096);

    out.extend_from_slice(b"{\n  \"time\": ");
    append_go_json_string(&mut out, fmt_rfc3339(now).as_bytes());
    out.extend_from_slice(b",\n  \"path\": ");
    append_go_json_string(&mut out, &d.tree.path_bytes(root_id));
    out.extend_from_slice(format!(",\n  \"bytes\": {}", root.size).as_bytes());
    out.extend_from_slice(format!(",\n  \"files\": {}", root.file_count).as_bytes());
    out.extend_from_slice(format!(",\n  \"dirs\": {}", root.dir_count).as_bytes());
    out.extend_from_slice(format!(",\n  \"recent_bytes_24h\": {}", d.recent).as_bytes());

    if d.disk.total > 0 {
        out.extend_from_slice(
            format!(
                ",\n  \"disk\": {{\n    \"total_bytes\": {},\n    \"used_bytes\": {},\n    \"avail_bytes\": {}\n  }}",
                d.disk.total, d.disk.used, d.disk.avail
            )
            .as_bytes(),
        );
    }

    out.extend_from_slice(format!(",\n  \"incomplete\": {}", root.incomplete()).as_bytes());
    out.extend_from_slice(format!(",\n  \"unreadable_count\": {}", d.error_count).as_bytes());

    if d.errors.is_empty() {
        out.extend_from_slice(b",\n  \"unreadable\": []");
    } else {
        out.extend_from_slice(b",\n  \"unreadable\": [\n");
        for (i, e) in d.errors.iter().enumerate() {
            if i > 0 {
                out.extend_from_slice(b",\n");
            }
            out.extend_from_slice(b"    {\n      \"path\": ");
            append_go_json_string(&mut out, &e.path);
            out.extend_from_slice(b",\n      \"error\": ");
            append_go_json_string(&mut out, e.err.as_bytes());
            out.extend_from_slice(b"\n    }");
        }
        out.extend_from_slice(b"\n  ]");
    }

    if d.since > 0 {
        out.extend_from_slice(b",\n  \"growth_since\": ");
        append_go_json_string(&mut out, fmt_rfc3339(d.since).as_bytes());
        if !d.growth.is_empty() {
            out.extend_from_slice(b",\n  \"growth\": [\n");
            for (i, g) in d.growth.iter().enumerate() {
                if i > 0 {
                    out.extend_from_slice(b",\n");
                }
                out.extend_from_slice(b"    {\n      \"path\": ");
                append_go_json_string(&mut out, &g.path);
                out.extend_from_slice(
                    format!(
                        ",\n      \"delta_bytes\": {},\n      \"bytes\": {}",
                        g.delta, g.size
                    )
                    .as_bytes(),
                );
                if !g.exact {
                    out.extend_from_slice(b",\n      \"new\": true");
                }
                out.extend_from_slice(b"\n    }");
            }
            out.extend_from_slice(b"\n  ]");
        }
    }

    let mut dirs: Vec<NodeId> = d
        .tree
        .children(root_id)
        .filter(|&c| d.tree.node(c).is_dir())
        .collect();
    dirs.sort_by_key(|&a| std::cmp::Reverse(d.tree.node(a).size));
    let top_dirs: Vec<NodeId> = dirs.into_iter().take(d.top_n).collect();

    if top_dirs.is_empty() {
        out.extend_from_slice(b",\n  \"top_dirs\": []");
    } else {
        out.extend_from_slice(b",\n  \"top_dirs\": [\n");
        for (i, &c) in top_dirs.iter().enumerate() {
            let n = d.tree.node(c);
            if i > 0 {
                out.extend_from_slice(b",\n");
            }
            out.extend_from_slice(b"    {\n      \"path\": ");
            append_go_json_string(&mut out, &d.tree.path_bytes(c));
            out.extend_from_slice(
                format!(
                    ",\n      \"bytes\": {},\n      \"freeable_bytes\": {}",
                    n.size,
                    d.tree.freeable(c, d.pinned)
                )
                .as_bytes(),
            );
            if n.file_count != 0 {
                out.extend_from_slice(format!(",\n      \"files\": {}", n.file_count).as_bytes());
            }
            if n.dir_count != 0 {
                out.extend_from_slice(format!(",\n      \"dirs\": {}", n.dir_count).as_bytes());
            }
            if n.incomplete() {
                out.extend_from_slice(b",\n      \"incomplete\": true");
            }
            out.extend_from_slice(b"\n    }");
        }
        out.extend_from_slice(b"\n  ]");
    }

    let top_f: Vec<NodeId> = d.top_files.iter().copied().take(d.top_n).collect();
    if top_f.is_empty() {
        out.extend_from_slice(b",\n  \"top_files\": []");
    } else {
        out.extend_from_slice(b",\n  \"top_files\": [\n");
        for (i, &f) in top_f.iter().enumerate() {
            let n = d.tree.node(f);
            if i > 0 {
                out.extend_from_slice(b",\n");
            }
            out.extend_from_slice(b"    {\n      \"path\": ");
            append_go_json_string(&mut out, &d.tree.path_bytes(f));
            out.extend_from_slice(
                format!(
                    ",\n      \"bytes\": {},\n      \"freeable_bytes\": {}",
                    n.size,
                    d.tree.freeable(f, d.pinned)
                )
                .as_bytes(),
            );
            out.extend_from_slice(b"\n    }");
        }
        out.extend_from_slice(b"\n  ]");
    }

    out.extend_from_slice(b"\n}\n");
    w.write_all(&out)
}

#[inline]
fn display_size(n: &Node) -> i64 {
    if !n.is_dir() {
        n.size
    } else {
        n.size - n.own_size
    }
}

pub fn tree_view<W: Write>(w: &mut W, tree: &Tree, max_depth: usize) -> io::Result<()> {
    let mut bw = BufWriter::new(w);
    let root_id = tree.root;
    let root_path = tree.path_bytes(root_id);
    writeln!(
        bw,
        "TREE SIZE VIEW (depth={}) - {}\n",
        max_depth,
        textsafe::clean_bytes(&root_path)
    )?;
    let root_size = display_size(tree.node(root_id));
    print_node(
        &mut bw, tree, root_id, root_size, "", 0, true, false, max_depth,
    )?;
    bw.flush()
}

#[allow(clippy::too_many_arguments)]
fn print_node<W: Write>(
    bw: &mut BufWriter<W>,
    tree: &Tree,
    id: NodeId,
    root_size: i64,
    prefix: &str,
    depth: usize,
    is_root: bool,
    is_last: bool,
    max_depth: usize,
) -> io::Result<()> {
    let n = tree.node(id);
    let size = display_size(n);
    let pct = if root_size > 0 {
        (size as f64) * 100.0 / (root_size as f64)
    } else {
        0.0
    };
    let name_clean = if is_root {
        ".".to_string()
    } else {
        textsafe::clean_bytes(tree.name_bytes(id)).into_owned()
    };
    let slash = if n.is_dir() { "/" } else { "" };
    let branch = if depth > 0 {
        if is_last {
            "└── "
        } else {
            "├── "
        }
    } else {
        ""
    };
    let pref = if depth > 0 { prefix } else { "" };
    writeln!(
        bw,
        "{:>10}  {:>5.1}%  {}{}{}{}{}",
        format_size(size),
        pct,
        pref,
        branch,
        name_clean,
        slash,
        incomplete_mark(n)
    )?;

    if depth >= max_depth {
        return Ok(());
    }
    let mut kids: Vec<NodeId> = tree.children(id).collect();
    if kids.is_empty() {
        return Ok(());
    }
    kids.sort_by_key(|&a| std::cmp::Reverse(display_size(tree.node(a))));
    let child_prefix = if depth > 0 {
        if is_last {
            format!("{}    ", prefix)
        } else {
            format!("{}│   ", prefix)
        }
    } else {
        String::new()
    };
    let last_idx = kids.len() - 1;
    for (i, cid) in kids.into_iter().enumerate() {
        print_node(
            bw,
            tree,
            cid,
            root_size,
            &child_prefix,
            depth + 1,
            false,
            i == last_idx,
            max_depth,
        )?;
    }
    Ok(())
}
