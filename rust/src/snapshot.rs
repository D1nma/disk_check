use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use sha2::{Digest, Sha256};

use crate::scanner::{NodeId, Tree};
use crate::timeutil::{now_unix, now_unix_nanos};

pub const MIN_BYTES: i64 = 1 << 20;
pub const KEEP: usize = 20;
const MAGIC: &str = "DXSNAP1";

#[derive(Clone, Debug)]
pub struct Growth {
    pub path: Vec<u8>,
    pub delta: i64,
    pub size: i64,
    pub exact: bool,
}

pub struct Snapshot {
    pub id: String,
    pub mode: String,
    pub time_sec: i64,
    pub entries: i64,
    pub size: i64,
    pub sizes: HashMap<Vec<u8>, i64>,
}

impl Snapshot {
    pub fn from_tree(tree: &Tree, id: &str, mode: &str, entries: i64, at_sec: i64) -> Self {
        let mut sizes = HashMap::new();
        let root_size = if tree.root.is_none() {
            0
        } else {
            let sz = tree.node(tree.root).size;
            sizes.insert(Vec::new(), sz);
            fn walk(tree: &Tree, id: NodeId, rel: &[u8], sizes: &mut HashMap<Vec<u8>, i64>) {
                for c in tree.children(id) {
                    let cn = tree.node(c);
                    if cn.size < MIN_BYTES {
                        continue;
                    }
                    let cname = tree.name_bytes(c);
                    let mut p = Vec::with_capacity(rel.len() + 1 + cname.len());
                    if !rel.is_empty() {
                        p.extend_from_slice(rel);
                        p.push(b'/');
                    }
                    p.extend_from_slice(cname);
                    sizes.insert(p.clone(), cn.size);
                    if cn.is_dir() {
                        walk(tree, c, &p, sizes);
                    }
                }
            }
            walk(tree, tree.root, b"", &mut sizes);
            sz
        };
        Snapshot {
            id: id.to_string(),
            mode: mode.to_string(),
            time_sec: at_sec,
            entries,
            size: root_size,
            sizes,
        }
    }

    pub fn delta(&self, tree: &Tree, id: NodeId) -> (i64, bool) {
        let rel = tree.rel_path_bytes(tree.root, id);
        let sz = tree.node(id).size;
        if let Some(&prev) = self.sizes.get(&rel) {
            (sz - prev, true)
        } else if sz < MIN_BYTES {
            (0, true)
        } else {
            (sz, false)
        }
    }

    pub fn top_growth(&self, tree: &Tree, limit: usize) -> Vec<Growth> {
        if tree.root.is_none() || limit == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        fn walk(snap: &Snapshot, tree: &Tree, id: NodeId, out: &mut Vec<Growth>) {
            for c in tree.children(id) {
                let (d, exact) = snap.delta(tree, c);
                if d <= 0 {
                    continue;
                }
                let cn = tree.node(c);
                out.push(Growth {
                    path: tree.rel_path_bytes(tree.root, c),
                    delta: d,
                    size: cn.size,
                    exact,
                });
                if cn.is_dir() {
                    walk(snap, tree, c, out);
                }
            }
        }
        walk(self, tree, tree.root, &mut out);
        out.sort_by(|a, b| b.delta.cmp(&a.delta).then_with(|| a.path.cmp(&b.path)));
        let mut res: Vec<Growth> = Vec::new();
        for g in out {
            let mut redundant = false;
            for r in &mut res {
                if g.path.len() > r.path.len()
                    && g.path.starts_with(&r.path)
                    && g.path[r.path.len()] == b'/'
                    && g.delta * 10 >= r.delta * 9
                {
                    *r = g.clone();
                    redundant = true;
                    break;
                }
            }
            if !redundant {
                res.push(g);
            }
            if res.len() >= limit.saturating_mul(2) {
                break;
            }
        }
        res.sort_by_key(|g| std::cmp::Reverse(g.delta));
        res.truncate(limit);
        res
    }
}

pub fn enabled() -> bool {
    std::env::var_os("DISK_EXPLORER_NO_SNAPSHOT")
        .map(|v| v.is_empty())
        .unwrap_or(true)
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn default_store() -> io::Result<Self> {
        if let Ok(d) = std::env::var("DISK_EXPLORER_STATE_DIR") {
            if !d.is_empty() {
                return Ok(Store {
                    dir: PathBuf::from(d).join("snapshots"),
                });
            }
        }
        if let Ok(d) = std::env::var("XDG_STATE_HOME") {
            if !d.is_empty() && Path::new(&d).is_absolute() {
                return Ok(Store {
                    dir: PathBuf::from(d).join("disk-explorer").join("snapshots"),
                });
            }
        }
        let home = std::env::var("HOME")
            .map_err(|_| io::Error::new(io::ErrorKind::NotFound, "HOME non défini"))?;
        Ok(Store {
            dir: PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("disk-explorer")
                .join("snapshots"),
        })
    }

    fn key_dir(&self, id: &str, mode: &str) -> PathBuf {
        let mut h = Sha256::new();
        h.update(id.as_bytes());
        h.update([0u8]);
        h.update(mode.as_bytes());
        let dig = h.finalize();
        let hex: String = dig[..8].iter().map(|b| format!("{:02x}", b)).collect();
        self.dir.join(hex)
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<PathBuf>> {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut fs_list: Vec<(i128, PathBuf)> = Vec::new();
        for ent in rd.flatten() {
            let name = ent.file_name();
            if let Some(s) = name.to_str() {
                if let Some(stem) = s.strip_suffix(".snap.gz") {
                    if let Ok(ts) = stem.parse::<i128>() {
                        fs_list.push((ts, ent.path()));
                    }
                }
            }
        }
        fs_list.sort_by_key(|(ts, _)| *ts);
        Ok(fs_list.into_iter().map(|(_, p)| p).collect())
    }

    pub fn latest(&self, id: &str, mode: &str) -> Option<Snapshot> {
        let files = self.list(&self.key_dir(id, mode)).ok()?;
        for p in files.into_iter().rev() {
            if let Ok(s) = read_snapshot_file(&p) {
                return Some(s);
            }
        }
        None
    }

    pub fn save(&self, s: &Snapshot) -> io::Result<()> {
        let dir = self.key_dir(&s.id, &s.mode);
        // Private, like Go: a snapshot lists the names found by the scan.
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let ts = now_unix_nanos();
        let dest = dir.join(format!("{}.snap.gz", ts));
        let tmp = dir.join(format!(".tmp-{}-{}", std::process::id(), ts));
        let res = (|| -> io::Result<()> {
            let f = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            let enc = GzEncoder::new(f, Compression::default());
            let mut bw = BufWriter::new(enc);
            writeln!(
                bw,
                "{}\t{}\t{}\t{}\t{}\t{}",
                MAGIC,
                s.time_sec,
                s.mode,
                s.entries,
                s.size,
                go_quote(s.id.as_bytes())
            )?;
            for (p, &sz) in &s.sizes {
                writeln!(bw, "{}\t{}", sz, go_quote(p))?;
            }
            let enc = bw.into_inner().map_err(|e| e.into_error())?;
            enc.finish()?;
            fs::rename(&tmp, &dest)?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        } else if let Ok(files) = self.list(&dir) {
            if files.len() > KEEP {
                for old in &files[..files.len() - KEEP] {
                    let _ = fs::remove_file(old);
                }
            }
        }
        res
    }
}

fn read_snapshot_file(path: &Path) -> io::Result<Snapshot> {
    let f = File::open(path)?;
    let dec = GzDecoder::new(f);
    let mut br = BufReader::new(dec);
    let mut header = String::new();
    br.read_line(&mut header)?;
    let parts: Vec<&str> = header
        .trim_end_matches(&['\r', '\n'][..])
        .split('\t')
        .collect();
    if parts.len() < 6 || parts[0] != MAGIC {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "en-tête invalide",
        ));
    }
    let time_sec: i64 = parts[1]
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "time"))?;
    let mode = parts[2].to_string();
    let entries: i64 = parts[3]
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "entries"))?;
    let size: i64 = parts[4]
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "size"))?;
    let id = go_unquote(parts[5]).ok_or_else(|| invalid("id"))?;
    let id = String::from_utf8_lossy(&id).into_owned();
    let mut sizes = HashMap::new();
    let mut line = String::new();
    while br.read_line(&mut line)? > 0 {
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if let Some((sz_s, p_s)) = trimmed.split_once('\t') {
            if let Ok(sz) = sz_s.parse::<i64>() {
                sizes.insert(go_unquote(p_s).ok_or_else(|| invalid("chemin"))?, sz);
            }
        }
        line.clear();
    }
    Ok(Snapshot {
        id,
        mode,
        time_sec,
        entries,
        size,
        sizes,
    })
}

fn invalid(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what.to_string())
}

/// Quote a name so that Go's strconv.Unquote reads it back: Go refuses a whole
/// snapshot for one bad escape, and Rust's {:?} writes `\u{301}`.
pub fn go_quote(name: &[u8]) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for chunk in name.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '"' | '\\' => out.extend(['\\', c]),
                '\0'..='\x1f' | '\x7f' => out += &format!("\\x{:02x}", c as u32),
                _ => out.push(c),
            }
        }
        for b in chunk.invalid() {
            out += &format!("\\x{:02x}", b);
        }
    }
    out.push('"');
    out
}

/// Inverse of Go's strconv.Quote, which escapes non-printable characters
/// (`\u00a0`) and invalid UTF-8 (`\xe9`). None when malformed.
pub fn go_unquote(s: &str) -> Option<Vec<u8>> {
    let mut rest = s.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = Vec::with_capacity(rest.len());
    while let Some(pos) = rest.find('\\') {
        out.extend_from_slice(&rest.as_bytes()[..pos]);
        let kind = *rest.as_bytes().get(pos + 1)?;
        rest = rest.get(pos + 2..)?;
        let digits = match kind {
            b'x' => 2,
            b'u' => 4,
            b'U' => 8,
            _ => 0,
        };
        if digits > 0 {
            let code = u32::from_str_radix(rest.get(..digits)?, 16).ok()?;
            rest = &rest[digits..];
            if kind == b'x' {
                out.push(code as u8);
            } else {
                out.extend_from_slice(char::from_u32(code)?.encode_utf8(&mut [0; 4]).as_bytes());
            }
            continue;
        }
        out.push(match kind {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            b'"' | b'\\' => kind,
            _ => return None,
        });
    }
    out.extend_from_slice(rest.as_bytes());
    Some(out)
}

pub fn now_sec() -> i64 {
    now_unix()
}
