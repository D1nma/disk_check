#![allow(dead_code)]
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::display::format_size;
use crate::textsafe;

#[derive(Clone, Default, Debug)]
pub struct FsInfo {
    pub mount_point: String,
    pub source: String,
    pub fs_type: String,
    pub dev: u64,
    pub total: i64,
    pub used: i64,
    pub avail: i64,
    pub reserved: i64,
}

#[derive(Clone, Debug)]
pub struct DeletedFile {
    pub pid: i32,
    pub comm: String,
    pub fd: i32,
    pub holders: usize,
    pub path: String,
    pub size: i64,
    pub dev: u64,
    pub ino: u64,
}

pub struct Report {
    pub fs: FsInfo,
    pub scanned: i64,
    pub covers: bool,
    pub unreadable: usize,
    pub deleted: Vec<DeletedFile>,
    pub deleted_total: i64,
    pub hidden: usize,
    pub gap: i64,
    pub unexplained: i64,
}

fn unescape_mount_path(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            if let Ok(oct) = std::str::from_utf8(&bytes[i + 1..i + 4]) {
                if let Ok(v) = u8::from_str_radix(oct, 8) {
                    out.push(v);
                    i += 4;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn stat_fs(path: &Path) -> io::Result<FsInfo> {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let abs_str = abs.to_string_lossy().into_owned();

    let mut mount_point = "/".to_string();
    let mut source = String::new();
    let mut fs_type = String::new();

    #[cfg(target_os = "linux")]
    if let Ok(data) = fs::read_to_string("/proc/self/mountinfo") {
        let mut best_len = 0usize;
        for line in data.lines() {
            let fields: Vec<&str> = line.split(' ').collect();
            if fields.len() < 7 {
                continue;
            }
            let mp = unescape_mount_path(fields[4]);
            let matches = if mp == "/" {
                abs_str.starts_with('/')
            } else {
                abs_str == mp || abs_str.starts_with(&format!("{}/", mp))
            };
            if matches && mp.len() >= best_len {
                best_len = mp.len();
                mount_point = mp;
                if let Some(sep) = fields.iter().position(|&f| f == "-") {
                    if sep + 2 < fields.len() {
                        fs_type = fields[sep + 1].to_string();
                        source = fields[sep + 2].to_string();
                    }
                }
            }
        }
    }

    let cpath = std::ffi::CString::new(mount_point.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "chemin invalide"))?;

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(cpath.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut stfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut stfs) } != 0 {
        return Err(io::Error::last_os_error());
    }

    #[cfg(target_os = "linux")]
    let bs = if stfs.f_frsize > 0 {
        stfs.f_frsize as i64
    } else {
        stfs.f_bsize as i64
    };
    #[cfg(not(target_os = "linux"))]
    let bs = stfs.f_bsize as i64;

    let total = (stfs.f_blocks as i64).saturating_mul(bs);
    let bfree = (stfs.f_bfree as i64).saturating_mul(bs);
    let avail = (stfs.f_bavail as i64).saturating_mul(bs);
    let used = total - bfree;
    let reserved = bfree - avail;

    Ok(FsInfo {
        mount_point,
        source,
        fs_type,
        dev: st.st_dev as u64,
        total,
        used,
        avail,
        reserved,
    })
}

#[cfg(target_os = "linux")]
pub fn deleted_open(target_dev: u64) -> (Vec<DeletedFile>, usize) {
    let mut by_ino: HashMap<(u64, u64), DeletedFile> = HashMap::new();
    let mut hidden = 0usize;

    let proc_rd = match fs::read_dir("/proc") {
        Ok(rd) => rd,
        Err(_) => return (Vec::new(), 0),
    };
    for ent in proc_rd.flatten() {
        let name = ent.file_name();
        let pid: i32 = match name.to_str().and_then(|s| s.parse().ok()) {
            Some(p) => p,
            None => continue,
        };
        let fd_dir = format!("/proc/{}/fd", pid);
        let fds = match fs::read_dir(&fd_dir) {
            Ok(rd) => rd,
            Err(_) => {
                hidden += 1;
                continue;
            }
        };
        let comm = fs::read_to_string(format!("/proc/{}/comm", pid))
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        for fd_ent in fds.flatten() {
            let fd_num: i32 = match fd_ent.file_name().to_str().and_then(|s| s.parse().ok()) {
                Some(n) => n,
                None => continue,
            };
            let fd_path = fd_ent.path();
            let target = match fs::read_link(&fd_path) {
                Ok(t) => t,
                Err(_) => continue,
            };
            let target_s = String::from_utf8_lossy(target.as_os_str().as_bytes());
            let clean_path = match target_s.strip_suffix(" (deleted)") {
                Some(p) => p.to_string(),
                None => continue,
            };
            let cfd = match std::ffi::CString::new(fd_path.as_os_str().as_bytes()) {
                Ok(c) => c,
                Err(_) => continue,
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::stat(cfd.as_ptr(), &mut st) } != 0 {
                continue;
            }
            if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
                continue;
            }
            let dev = st.st_dev as u64;
            if target_dev != 0 && dev != target_dev {
                continue;
            }
            let ino = st.st_ino as u64;
            let size = (st.st_blocks as i64) * 512;
            by_ino
                .entry((dev, ino))
                .and_modify(|df| {
                    df.holders += 1;
                    if pid < df.pid {
                        df.pid = pid;
                        df.comm = comm.clone();
                        df.fd = fd_num;
                    }
                })
                .or_insert(DeletedFile {
                    pid,
                    comm: comm.clone(),
                    fd: fd_num,
                    holders: 1,
                    path: clean_path,
                    size,
                    dev,
                    ino,
                });
        }
    }

    let mut out: Vec<DeletedFile> = by_ino.into_values().collect();
    out.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.pid.cmp(&b.pid)));
    (out, hidden)
}

#[cfg(not(target_os = "linux"))]
pub fn deleted_open(_target_dev: u64) -> (Vec<DeletedFile>, usize) {
    (Vec::new(), 0)
}

pub fn build(
    fs: FsInfo,
    scanned: i64,
    covers: bool,
    unreadable: usize,
    deleted: Vec<DeletedFile>,
    hidden: usize,
) -> Report {
    let deleted_total: i64 = deleted.iter().map(|d| d.size).sum();
    let gap = fs.used - scanned;
    let unexplained = gap - deleted_total;
    Report {
        fs,
        scanned,
        covers,
        unreadable,
        deleted,
        deleted_total,
        hidden,
        gap,
        unexplained,
    }
}

pub fn render<W: Write>(w: &mut W, r: &Report, max_deleted: usize) -> io::Result<()> {
    writeln!(
        w,
        "SYSTÈME DE FICHIERS : {} ({}{})",
        textsafe::clean_str(&r.fs.mount_point),
        r.fs.fs_type,
        if r.fs.source.is_empty() {
            String::new()
        } else {
            format!(", {}", textsafe::clean_str(&r.fs.source))
        }
    )?;
    if r.fs.total > 0 {
        let pct = r.fs.used * 100 / r.fs.total;
        writeln!(
            w,
            "  df utilisé  : {} / {} ({}%), libre : {}",
            format_size(r.fs.used),
            format_size(r.fs.total),
            pct,
            format_size(r.fs.avail)
        )?;
    }
    writeln!(w, "  Scanné (du) : {}", format_size(r.scanned))?;
    writeln!(w, "  Écart df-du : {}", format_size(r.gap.abs()))?;
    if r.deleted_total > 0 {
        writeln!(
            w,
            "\nFICHIERS SUPPRIMÉS MAIS OUVERTS ({} au total) :",
            format_size(r.deleted_total)
        )?;
        for d in r.deleted.iter().take(max_deleted) {
            writeln!(
                w,
                "  {:>10}  PID {} ({})  {}",
                format_size(d.size),
                d.pid,
                textsafe::clean_str(&d.comm),
                textsafe::clean_str(&d.path)
            )?;
        }
    }
    if r.unreadable > 0 {
        writeln!(
            w,
            "\n⚠ {} dossier(s) illisible(s) lors du scan.",
            r.unreadable
        )?;
    }
    if r.hidden > 0 {
        writeln!(
            w,
            "Note : {} processus non inspectable(s) (droits insuffisants).",
            r.hidden
        )?;
    }
    Ok(())
}
