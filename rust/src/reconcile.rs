#![allow(dead_code)]
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use crate::display::format_size;
use crate::textsafe;

const DEFAULT_TOP: usize = 10;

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
    pub inodes: u64,
    pub inodes_free: u64,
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
        inodes: stfs.f_files as u64,
        inodes_free: stfs.f_ffree as u64,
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
            Err(e) => {
                if matches!(e.kind(), io::ErrorKind::PermissionDenied) {
                    hidden += 1;
                }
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
                    if pid < df.pid || (pid == df.pid && fd_num < df.fd) {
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
    sort_deleted(&mut out);
    (out, hidden)
}

#[cfg(not(target_os = "linux"))]
pub fn deleted_open(_target_dev: u64) -> (Vec<DeletedFile>, usize) {
    (Vec::new(), 0)
}

fn sort_deleted(files: &mut [DeletedFile]) {
    files.sort_by(|a, b| {
        b.size
            .cmp(&a.size)
            .then_with(|| a.pid.cmp(&b.pid))
            .then_with(|| a.fd.cmp(&b.fd))
    });
}

pub fn build(
    fs: FsInfo,
    scanned: i64,
    covers: bool,
    unreadable: usize,
    mut deleted: Vec<DeletedFile>,
    hidden: usize,
) -> Report {
    sort_deleted(&mut deleted);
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

pub fn render<W: Write>(w: &mut W, r: &Report, top: usize) -> io::Result<()> {
    for l in lines(r, top) {
        writeln!(w, "{}", l)?;
    }
    Ok(())
}

/// Exact port of Go's internal/reconcile.Lines.
pub fn lines(r: &Report, mut top: usize) -> Vec<String> {
    if top == 0 {
        top = DEFAULT_TOP;
    }
    let fs = &r.fs;
    let mp = safe(&fs.mount_point);
    let mut out = Vec::new();

    out.push(header(fs));
    if fs.fs_type == "overlay" || fs.fs_type == "fuse.fuse-overlayfs" {
        out.push(
            "  overlay : les chiffres de df sont ceux du système de fichiers de la couche supérieure (upperdir)"
                .to_string(),
        );
    }

    let mut labels = vec!["Utilisé (df)", "Trouvé par le scan"];
    let mut values = vec![fs.used, r.scanned];
    if r.covers && r.gap >= 0 {
        labels.push("Écart");
        values.push(r.gap);
    }
    out.extend(table("  ", &labels, &values));

    if !r.covers {
        out.push(format!(
            "  Écart non calculable : le scan n'a pas démarré au point de montage ({}) → relancer depuis {} pour comparer avec df",
            mp, mp
        ));
        out.extend(deleted_section(&r.deleted, r.deleted_total, top));
    } else if r.gap < 0 {
        out.push(format!(
            "  Le scan trouve {} de plus que df : compression, déduplication, ou fichiers créés pendant le scan",
            fmt_signed_size(-r.gap)
        ));
        out.extend(deleted_section(&r.deleted, r.deleted_total, top));
    } else {
        out.extend(breakdown(r, top));
    }

    if r.unreadable == 1 {
        out.push(
            "  1 dossier illisible : sa taille manque au scan → relancer avec sudo".to_string(),
        );
    } else if r.unreadable > 1 {
        out.push(format!(
            "  {} dossiers illisibles : leur taille manque au scan → relancer avec sudo",
            r.unreadable
        ));
    }
    if r.hidden == 1 {
        out.push(format!("  1 processus non inspecté ({})", hidden_hint()));
    } else if r.hidden > 1 {
        out.push(format!(
            "  {} processus non inspectés ({})",
            r.hidden,
            hidden_hint()
        ));
    }
    if let Some(l) = inode_line(fs) {
        out.push(l);
    }
    if let Some(l) = reserved_line(fs) {
        out.push(l);
    }
    out
}

fn header(fs: &FsInfo) -> String {
    let mut h = format!("Système de fichiers : {}", safe(&fs.mount_point));
    let mut details = Vec::new();
    if !fs.fs_type.is_empty() {
        details.push(textsafe::clean_str(&fs.fs_type).into_owned());
    }
    if !fs.source.is_empty() && fs.source != fs.fs_type {
        details.push(textsafe::clean_str(&fs.source).into_owned());
    }
    if !details.is_empty() {
        h.push_str(&format!(" ({})", details.join(", ")));
    }
    h
}

fn breakdown(r: &Report, top: usize) -> Vec<String> {
    const INDENT: &str = "    ";
    let del_size = fmt_signed_size(r.deleted_total);
    let mut w = del_size.len();
    let unex_size = if r.unexplained > 0 {
        let s = fmt_signed_size(r.unexplained);
        w = w.max(s.len());
        s
    } else {
        String::new()
    };
    let sub = " ".repeat(INDENT.len() + w + 2);

    let mut out = Vec::new();
    if r.deleted.is_empty() {
        out.push(format!(
            "{}{}  fichiers supprimés mais encore ouverts (aucun)",
            INDENT,
            pad_left(&del_size, w)
        ));
    } else {
        out.push(format!(
            "{}{}  fichiers supprimés mais encore ouverts ({})",
            INDENT,
            pad_left(&del_size, w),
            r.deleted.len()
        ));
        out.extend(deleted_list(&sub, &r.deleted, top));
        if r.unexplained <= 0 {
            out.push(format!("{}(ces fichiers expliquent tout l'écart)", sub));
        }
    }

    if r.unexplained > 0 {
        if r.unexplained * 100 < r.fs.used {
            out.push(format!(
                "{}{}  inexpliqué : négligeable (métadonnées du FS)",
                INDENT,
                pad_left(&unex_size, w)
            ));
            return out;
        }
        let snap = snapshot_hint(&r.fs);
        let causes = if snap.is_empty() {
            "métadonnées/journal du FS, fichiers masqués sous un point de montage"
        } else {
            "snapshots, métadonnées/journal du FS, fichiers masqués sous un point de montage"
        };
        out.push(format!(
            "{}{}  inexpliqué : {}",
            INDENT,
            pad_left(&unex_size, w),
            causes
        ));
        if !snap.is_empty() {
            out.push(format!("{}→ snapshots : {}", sub, snap));
        }
        let mp = safe(&r.fs.mount_point);
        out.push(format!(
            "{}→ fichiers masqués : mount --bind {} /mnt puis scanner /mnt",
            sub, mp
        ));
    }
    out
}

fn deleted_section(files: &[DeletedFile], total: i64, top: usize) -> Vec<String> {
    if files.is_empty() {
        return vec!["  Fichiers supprimés mais encore ouverts : aucun".to_string()];
    }
    let mut out = vec![format!(
        "  Fichiers supprimés mais encore ouverts : {} ({})",
        fmt_signed_size(total),
        files.len()
    )];
    out.extend(deleted_list("      ", files, top));
    out
}

fn deleted_list(indent: &str, files: &[DeletedFile], top: usize) -> Vec<String> {
    let n = top.min(files.len());
    let sizes: Vec<String> = files[..n].iter().map(|f| fmt_signed_size(f.size)).collect();
    let w = sizes.iter().map(|s| s.len()).max().unwrap_or(0);
    let mut out = Vec::with_capacity(n + 2);
    for i in 0..n {
        let f = &files[i];
        out.push(format!(
            "{}{}  {}  {}",
            indent,
            pad_left(&sizes[i], w),
            holder(f),
            safe(&f.path)
        ));
    }
    if files.len() > n {
        let rest = &files[n..];
        let rest_size: i64 = rest.iter().map(|f| f.size).sum();
        let noun = if rest.len() == 1 { "autre" } else { "autres" };
        out.push(format!(
            "{}… et {} {} ({})",
            indent,
            rest.len(),
            noun,
            fmt_signed_size(rest_size)
        ));
    }
    out.push(format!(
        "{}→ redémarrer le processus, ou vider sans redémarrer (contenu perdu) : truncate -s 0 /proc/{}/fd/{}",
        indent, files[0].pid, files[0].fd
    ));
    out
}

fn holder(f: &DeletedFile) -> String {
    let comm = safe(&f.comm);
    let extra = match f.holders.saturating_sub(1) {
        0 => String::new(),
        1 => ", +1 autre".to_string(),
        n => format!(", +{} autres", n),
    };
    format!("{} (pid {}, fd {}{})", comm, f.pid, f.fd, extra)
}

fn snapshot_hint(fs: &FsInfo) -> String {
    match fs.fs_type.as_str() {
        "btrfs" => format!("btrfs subvolume list -s {}", safe(&fs.mount_point)),
        "zfs" => {
            if !fs.source.is_empty() {
                format!(
                    "zfs list -t snapshot -o name,used -r {}",
                    textsafe::clean_str(&fs.source)
                )
            } else {
                "zfs list -t snapshot -o name,used".to_string()
            }
        }
        _ => String::new(),
    }
}

fn inode_line(fs: &FsInfo) -> Option<String> {
    if fs.inodes == 0 || fs.inodes_free > fs.inodes {
        return None;
    }
    let used = fs.inodes - fs.inodes_free;
    if used.saturating_mul(10) < fs.inodes.saturating_mul(9) {
        return None;
    }
    let pct = (used as f64) * 100.0 / (fs.inodes as f64);
    Some(format!(
        "  Inodes : {} utilisés ({} libres) — « No space left on device » possible malgré l'espace libre",
        percent(pct),
        fs.inodes_free
    ))
}

fn reserved_line(fs: &FsInfo) -> Option<String> {
    if fs.reserved <= 0 {
        return None;
    }
    let pct = if fs.total > 0 {
        format!(
            "{} — ",
            percent((fs.reserved as f64) * 100.0 / (fs.total as f64))
        )
    } else {
        String::new()
    };
    match fs.fs_type.as_str() {
        "ext2" | "ext3" | "ext4" => Some(format!(
            "  Réservé root : {} ({}invisible pour les utilisateurs non root ; ajustable : tune2fs -m)",
            fmt_signed_size(fs.reserved),
            pct
        )),
        "btrfs" => Some(format!(
            "  Libre mais non disponible : {} (estimation btrfs : profil RAID, réserve de métadonnées)",
            fmt_signed_size(fs.reserved)
        )),
        _ => Some(format!(
            "  Réservé : {} ({}blocs libres inutilisables par les utilisateurs non root)",
            fmt_signed_size(fs.reserved),
            pct
        )),
    }
}

fn table(indent: &str, labels: &[&str], values: &[i64]) -> Vec<String> {
    let lw = labels.iter().map(|l| l.chars().count()).max().unwrap_or(0);
    let sizes: Vec<String> = values.iter().map(|&v| fmt_signed_size(v)).collect();
    let vw = sizes.iter().map(|s| s.len()).max().unwrap_or(0);
    labels
        .iter()
        .zip(sizes.iter())
        .map(|(l, s)| format!("{}{}  {}", indent, pad_right(l, lw), pad_left(s, vw)))
        .collect()
}

fn fmt_signed_size(n: i64) -> String {
    if n < 0 {
        format!("-{}", format_size(-n))
    } else {
        format_size(n)
    }
}

fn percent(p: f64) -> String {
    if p < 1.0 {
        format!("{:.1} %", p)
    } else {
        format!("{:.0} %", p)
    }
}

fn safe(s: &str) -> String {
    if s.is_empty() {
        "?".to_string()
    } else {
        textsafe::clean_str(s).into_owned()
    }
}

fn pad_right(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n < width {
        format!("{}{}", s, " ".repeat(width - n))
    } else {
        s.to_string()
    }
}

fn pad_left(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n < width {
        format!("{}{}", " ".repeat(width - n), s)
    } else {
        s.to_string()
    }
}

fn hidden_hint() -> &'static str {
    if unsafe { libc::geteuid() } == 0 {
        "autre espace de noms ou restrictions du noyau"
    } else {
        "relancez en root pour une liste complète"
    }
}
