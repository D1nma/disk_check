//! Live filesystem activity: port of Go internal/live (Linux /proc).
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

use crate::display::format_size;
use crate::textsafe::clean_str;

const MAX_WRITERS: usize = 10;
const MAX_FILES: usize = 15;
const MAX_FDS_PER_PROC: usize = 4096;
const MIN_SHOWN_RATE: f64 = (64 << 10) as f64;
const DEFAULT_WINDOW: Duration = Duration::from_secs(60);
const MIN_VALID_SPAN: Duration = Duration::from_secs(4);
const MAX_ETA_SECS: f64 = 30.0 * 24.0 * 3600.0;

#[derive(Clone, Debug)]
pub struct Writer {
    pub pid: i32,
    pub comm: String,
    pub write_bps: f64,
}

#[derive(Clone, Debug)]
pub struct GrowingFile {
    pub path: String,
    pub deleted: bool,
    pub size: i64,
    pub growth_bps: f64,
    pub pid: i32,
    pub comm: String,
    pub fd: i32,
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    pub writers: Vec<Writer>,
    pub files: Vec<GrowingFile>,
    pub hidden: usize,
    pub warmup: bool,
}

#[derive(Clone, Copy)]
struct ProcEntry {
    start: u64,
    write_bytes: u64,
}

pub struct Tracker {
    proc_root: String,
    dev: u64,
    last: Option<Instant>,
    procs: HashMap<i32, ProcEntry>,
    next_procs: HashMap<i32, ProcEntry>,
    files: HashMap<(u64, u64), i64>,
    next_files: HashMap<(u64, u64), i64>,
}

impl Tracker {
    pub fn new(proc_root: &str, dev: u64) -> Self {
        let root = if proc_root.is_empty() {
            "/proc"
        } else {
            proc_root
        };
        Self {
            proc_root: root.trim_end_matches('/').to_string(),
            dev,
            last: None,
            procs: HashMap::new(),
            next_procs: HashMap::new(),
            files: HashMap::new(),
            next_files: HashMap::new(),
        }
    }

    pub fn poll(&mut self, now: Instant) -> Result<Status, String> {
        let names = match read_dir_names(&self.proc_root, None) {
            Ok(n) => n,
            Err(e) => return Err(format!("live: {}", e)),
        };
        let warm = match self.last {
            None => true,
            Some(prev) => now <= prev,
        };
        let dt = if warm {
            0.0
        } else {
            now.duration_since(self.last.unwrap()).as_secs_f64()
        };
        let mut st = Status {
            warmup: warm,
            ..Status::default()
        };
        self.next_procs.clear();
        let mut cands: Vec<Writer> = Vec::new();
        for name in names {
            let Some(pid) = parse_num(&name) else {
                continue;
            };
            let dir = format!("{}/{}", self.proc_root, name);
            let data = match read_small(&format!("{}/io", dir)) {
                Ok(d) => d,
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        st.hidden += 1;
                    }
                    continue;
                }
            };
            let Some(wb) = parse_write_bytes(&data) else {
                continue;
            };
            let prev = self.procs.get(&pid).copied();
            if let Some(p) = prev {
                if wb == p.write_bytes {
                    self.next_procs.insert(pid, p);
                    continue;
                }
            }
            let Ok(stat) = read_small(&format!("{}/stat", dir)) else {
                continue;
            };
            let Some((start, comm)) = parse_stat(&stat) else {
                continue;
            };
            self.next_procs.insert(
                pid,
                ProcEntry {
                    start,
                    write_bytes: wb,
                },
            );
            let known = prev.is_some();
            if warm || !known || prev.unwrap().start != start || wb < prev.unwrap().write_bytes {
                continue;
            }
            cands.push(Writer {
                pid,
                comm,
                write_bps: (wb - prev.unwrap().write_bytes) as f64 / dt,
            });
        }
        std::mem::swap(&mut self.procs, &mut self.next_procs);
        cands.sort_by(|a, b| {
            b.write_bps
                .partial_cmp(&a.write_bps)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.pid.cmp(&b.pid))
        });
        if !cands.is_empty() {
            st.writers = cands.into_iter().take(MAX_WRITERS).collect();
        }
        self.next_files.clear();
        let writers = st.writers.clone();
        for w in &writers {
            self.scan_fds(w, dt, &mut st);
        }
        std::mem::swap(&mut self.files, &mut self.next_files);
        self.last = Some(now);
        st.files.sort_by(|a, b| {
            b.growth_bps
                .partial_cmp(&a.growth_bps)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.path.cmp(&b.path))
                .then(a.pid.cmp(&b.pid))
        });
        st.files.truncate(MAX_FILES);
        Ok(st)
    }

    fn scan_fds(&mut self, w: &Writer, dt: f64, st: &mut Status) {
        let fd_dir = format!("{}/{}/fd", self.proc_root, w.pid);
        let names = match read_dir_names(&fd_dir, Some(MAX_FDS_PER_PROC)) {
            Ok(n) => n,
            Err(e) => {
                if e.kind() == std::io::ErrorKind::PermissionDenied {
                    st.hidden += 1;
                }
                return;
            }
        };
        for name in names {
            let Some(fd) = parse_num(&name) else { continue };
            let link = format!("{}/{}", fd_dir, name);
            let Some(target) = read_link(&link) else {
                continue;
            };
            if target.is_empty() || target[0] != b'/' {
                continue;
            }
            let Some(sst) = stat_follow(&link) else {
                continue;
            };
            if (sst.st_mode & libc::S_IFMT) != libc::S_IFREG {
                continue;
            }
            let key = (sst.st_dev, sst.st_ino);
            if self.dev != 0 && key.0 != self.dev {
                continue;
            }
            if self.next_files.contains_key(&key) {
                continue;
            }
            let size = sst.st_blocks * 512;
            self.next_files.insert(key, size);
            let Some(&prev) = self.files.get(&key) else {
                continue;
            };
            if size <= prev {
                continue;
            }
            let target_s = String::from_utf8_lossy(&target).into_owned();
            let unlinked = sst.st_nlink == 0;
            let (path, deleted) = if unlinked {
                (
                    target_s
                        .strip_suffix(" (deleted)")
                        .unwrap_or(&target_s)
                        .to_string(),
                    true,
                )
            } else {
                (target_s, false)
            };
            st.files.push(GrowingFile {
                path,
                deleted,
                size,
                growth_bps: (size - prev) as f64 / dt,
                pid: w.pid,
                comm: w.comm.clone(),
                fd,
            });
        }
    }
}

fn read_dir_names(dir: &str, limit: Option<usize>) -> std::io::Result<Vec<String>> {
    let mut names = Vec::new();
    for ent in fs::read_dir(dir)? {
        let ent = ent?;
        names.push(ent.file_name().to_string_lossy().into_owned());
        if let Some(n) = limit {
            if names.len() >= n {
                break;
            }
        }
    }
    Ok(names)
}

fn read_small(path: &str) -> std::io::Result<Vec<u8>> {
    let c = CString::new(path).map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
    let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut buf = vec![0u8; 4096];
    let mut n = 0usize;
    while n < buf.len() {
        let m = unsafe {
            libc::read(
                fd,
                buf[n..].as_mut_ptr() as *mut libc::c_void,
                buf.len() - n,
            )
        };
        if m < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            unsafe { libc::close(fd) };
            return Err(err);
        }
        if m == 0 {
            break;
        }
        n += m as usize;
        if n < buf.len() {
            break;
        }
    }
    unsafe { libc::close(fd) };
    buf.truncate(n);
    Ok(buf)
}

fn read_link(link: &str) -> Option<Vec<u8>> {
    let c = CString::new(link).ok()?;
    let mut buf = vec![0u8; libc::PATH_MAX as usize + 1];
    let n = unsafe { libc::readlink(c.as_ptr(), buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if n < 0 {
        return None;
    }
    if (n as usize) < buf.len() {
        buf.truncate(n as usize);
        return Some(buf);
    }
    fs::read_link(link)
        .ok()
        .map(|p| p.as_os_str().as_bytes().to_vec())
}

fn stat_follow(path: &str) -> Option<libc::stat> {
    let c = CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st)
}

fn parse_num(name: &str) -> Option<i32> {
    let b = name.as_bytes();
    if b.is_empty() || !b[0].is_ascii_digit() {
        return None;
    }
    name.parse::<i32>().ok()
}

fn parse_uint(b: &[u8]) -> Option<u64> {
    if b.is_empty() {
        return None;
    }
    let mut n: u64 = 0;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        let d = (c - b'0') as u64;
        n = n.checked_mul(10)?.checked_add(d)?;
    }
    Some(n)
}

fn parse_write_bytes(data: &[u8]) -> Option<u64> {
    for line in data.split(|&c| c == b'\n') {
        if let Some(rest) = line.strip_prefix(b"write_bytes:") {
            let trimmed = trim_ascii(rest);
            return parse_uint(trimmed);
        }
    }
    None
}

fn trim_ascii(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && b[s].is_ascii_whitespace() {
        s += 1;
    }
    while e > s && b[e - 1].is_ascii_whitespace() {
        e -= 1;
    }
    &b[s..e]
}

fn parse_stat(data: &[u8]) -> Option<(u64, String)> {
    let open = data.iter().position(|&c| c == b'(')?;
    let end = data.iter().rposition(|&c| c == b')')?;
    if end < open {
        return None;
    }
    let comm = String::from_utf8_lossy(&data[open + 1..end]).into_owned();
    let rest = &data[end + 1..];
    let mut field = 0;
    let mut i = 0;
    while i < rest.len() {
        while i < rest.len() && (rest[i] == b' ' || rest[i] == b'\n') {
            i += 1;
        }
        let j0 = i;
        while i < rest.len() && rest[i] != b' ' && rest[i] != b'\n' {
            i += 1;
        }
        if i == j0 {
            break;
        }
        field += 1;
        if field == 20 {
            let start = parse_uint(&rest[j0..i])?;
            return Some((start, comm));
        }
    }
    None
}

pub fn format_rate(bps: f64) -> String {
    if bps.is_nan() || bps.is_infinite() {
        return "? B/s".to_string();
    }
    let mut sign = "";
    let mut v = bps;
    if v < 0.0 {
        sign = "-";
        v = -v;
    }
    let units = ["B/s", "KiB/s", "MiB/s", "GiB/s", "TiB/s"];
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{}{:.0} {}", sign, v, units[0])
    } else {
        format!("{}{:.1} {}", sign, v, units[i])
    }
}

pub fn format_eta(d: Duration) -> String {
    if d.is_zero() {
        return String::new();
    }
    let s = d.as_secs_f64().round() as i64;
    if s < 60 {
        format!("{}s", s.max(1))
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86400 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d{:02}h", s / 86400, (s % 86400) / 3600)
    }
}

#[derive(Clone, Copy)]
struct FillSample {
    at: Instant,
    used: i64,
    avail: i64,
}

#[derive(Clone, Copy, Default)]
pub struct Fill {
    pub avail: i64,
    pub rate_bps: f64,
    pub eta: Duration,
    pub valid: bool,
}

pub struct FillMeter {
    path: String,
    window: Duration,
    samples: Vec<FillSample>,
}

impl FillMeter {
    pub fn new(path: &str) -> Self {
        Self {
            path: path.to_string(),
            window: DEFAULT_WINDOW,
            samples: Vec::new(),
        }
    }

    pub fn sample(&mut self, now: Instant) -> Option<Fill> {
        let (used, avail) = statfs_usage(&self.path)?;
        Some(self.add(FillSample {
            at: now,
            used,
            avail,
        }))
    }

    fn add(&mut self, s: FillSample) -> Fill {
        if let Some(last) = self.samples.last().copied() {
            if s.at == last.at {
                *self.samples.last_mut().unwrap() = s;
            } else if s.at < last.at {
                self.samples.clear();
                self.samples.push(s);
            } else {
                self.samples.push(s);
            }
        } else {
            self.samples.push(s);
        }
        let mut drop = 0;
        while drop + 1 < self.samples.len()
            && s.at.duration_since(self.samples[drop].at) > self.window
        {
            drop += 1;
        }
        if drop > 0 {
            self.samples.drain(..drop);
        }
        compute_fill(&self.samples)
    }
}

fn compute_fill(samples: &[FillSample]) -> Fill {
    if samples.is_empty() {
        return Fill::default();
    }
    let last = samples[samples.len() - 1];
    let mut f = Fill {
        avail: last.avail,
        ..Fill::default()
    };
    if samples.len() < 2 {
        return f;
    }
    f.rate_bps = slope(samples);
    f.valid = last.at.duration_since(samples[0].at) >= MIN_VALID_SPAN;
    if f.valid && f.rate_bps > 0.0 && f.avail > 0 {
        let secs = f.avail as f64 / f.rate_bps;
        if secs <= MAX_ETA_SECS {
            f.eta = Duration::from_secs_f64(secs);
        }
    }
    f
}

fn slope(samples: &[FillSample]) -> f64 {
    let t0 = samples[0].at;
    let u0 = samples[0].used;
    let n = samples.len() as f64;
    let mut sx = 0.0;
    let mut sy = 0.0;
    for s in samples {
        sx += s.at.duration_since(t0).as_secs_f64();
        sy += (s.used - u0) as f64;
    }
    let mx = sx / n;
    let my = sy / n;
    let mut sxx = 0.0;
    let mut sxy = 0.0;
    for s in samples {
        let dx = s.at.duration_since(t0).as_secs_f64() - mx;
        let dy = (s.used - u0) as f64 - my;
        sxx += dx * dx;
        sxy += dx * dy;
    }
    if sxx == 0.0 {
        0.0
    } else {
        sxy / sxx
    }
}

fn statfs_usage(path: &str) -> Option<(i64, i64)> {
    let c = CString::new(path).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let mut bs = st.f_frsize as i64;
    if bs <= 0 {
        bs = st.f_bsize as i64;
    }
    if bs <= 0 {
        return Some((0, 0));
    }
    let blocks = st.f_blocks as u64;
    let bfree = st.f_bfree as u64;
    let used = if bfree < blocks {
        (blocks - bfree) as i64 * bs
    } else {
        0
    };
    Some((used, st.f_bavail as i64 * bs))
}

pub fn fill_text(f: Fill) -> String {
    if !f.valid {
        return String::new();
    }
    if f.rate_bps >= MIN_SHOWN_RATE {
        let mut s = format!("▲ +{}", format_rate(f.rate_bps));
        if !f.eta.is_zero() {
            s.push_str(" → plein dans ");
            s.push_str(&format_eta(f.eta));
        } else if f.avail <= 0 {
            s.push_str(" → PLEIN");
        }
        return s;
    }
    if f.rate_bps <= -MIN_SHOWN_RATE {
        return format!("▼ libère {}", format_rate(-f.rate_bps));
    }
    String::new()
}

pub fn dev_of(path: &str) -> Option<u64> {
    let c = CString::new(path).ok()?;
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.st_dev as u64)
}

pub fn activity_lines(st: &Status, err: Option<&str>) -> Vec<String> {
    if let Some(e) = err {
        return vec![format!("  Erreur : {}", clean_str(e))];
    }
    if st.warmup {
        return vec!["  Première mesure… les débits apparaissent au relevé suivant (2 s), les fichiers au troisième.".to_string()];
    }
    let mut lines = vec!["  FICHIERS QUI GROSSISSENT SUR CE SYSTÈME DE FICHIERS".to_string()];
    if st.files.is_empty() {
        lines
            .push("    (aucun parmi les fichiers ouverts par les plus gros écrivains)".to_string());
    }
    for f in &st.files {
        let del = if f.deleted {
            "  [SUPPRIMÉ mais ouvert : l'espace ne sera libéré qu'à la fermeture]"
        } else {
            ""
        };
        lines.push(format!(
            "    {:>12}  {:>10}  {} — {} (pid {}, fd {}){}",
            format!("+{}", format_rate(f.growth_bps)),
            format_size(f.size),
            clean_str(&f.path),
            clean_str(&f.comm),
            f.pid,
            f.fd,
            del
        ));
    }
    lines.push(String::new());
    lines.push(
        "  PROCESSUS QUI ÉCRIVENT (tous systèmes de fichiers confondus, indicatif)".to_string(),
    );
    if st.writers.is_empty() {
        lines.push("    (aucune écriture mesurée)".to_string());
    }
    for w in &st.writers {
        lines.push(format!(
            "    {:>12}  {} (pid {})",
            format_rate(w.write_bps),
            clean_str(&w.comm),
            w.pid
        ));
    }
    if st.hidden > 0 {
        let hint = if unsafe { libc::geteuid() } == 0 {
            "autre espace de noms ou restrictions du noyau"
        } else {
            "relancez en root pour une vue complète"
        };
        lines.push(String::new());
        lines.push(format!(
            "  {} processus non inspectés : {}.",
            st.hidden, hint
        ));
    }
    lines
}

/// Per-device trackers and fill meters, matching Go localHooks.
pub struct LiveState {
    trackers: HashMap<u64, Tracker>,
    meters: HashMap<u64, FillMeter>,
}

impl LiveState {
    pub fn new() -> Self {
        Self {
            trackers: HashMap::new(),
            meters: HashMap::new(),
        }
    }

    fn fill_for(&mut self, path: &str) -> Option<Fill> {
        let dev = dev_of(path)?;
        let m = self
            .meters
            .entry(dev)
            .or_insert_with(|| FillMeter::new(path));
        m.sample(Instant::now())
    }

    pub fn fill_header(&mut self, path: &str) -> String {
        match self.fill_for(path) {
            Some(f) => fill_text(f),
            None => String::new(),
        }
    }

    pub fn activity(&mut self, path: &str) -> Vec<String> {
        let Some(dev) = dev_of(path) else {
            return vec![format!("  impossible de lire {}", clean_str(path))];
        };
        let t = self
            .trackers
            .entry(dev)
            .or_insert_with(|| Tracker::new("/proc", dev));
        let (st, err) = match t.poll(Instant::now()) {
            Ok(s) => (s, None),
            Err(e) => (Status::default(), Some(e)),
        };
        let mut lines = Vec::new();
        if let Some(f) = self.fill_for(path) {
            let s = fill_text(f);
            if !s.is_empty() {
                lines.push(format!("  Remplissage : {}", s));
                lines.push(String::new());
            }
        }
        lines.extend(activity_lines(&st, err.as_deref()));
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_io_and_stat() {
        let io = b"rchar: 1\nwchar: 2\nwrite_bytes: 4096\ncancelled_write_bytes: 9\n";
        assert_eq!(parse_write_bytes(io), Some(4096));
        let stat = b"12 (my proc) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 4242 0";
        let (start, comm) = parse_stat(stat).unwrap();
        assert_eq!(comm, "my proc");
        assert_eq!(start, 4242);
    }

    #[test]
    fn rates_and_eta() {
        assert_eq!(format_rate(512.0), "512 B/s");
        assert_eq!(format_rate(20.0 * 1024.0 * 1024.0), "20.0 MiB/s");
        assert_eq!(format_eta(Duration::from_secs(45)), "45s");
        assert_eq!(format_eta(Duration::from_secs(38 * 60)), "38m");
        assert_eq!(format_eta(Duration::from_secs(2 * 3600 + 5 * 60)), "2h05m");
    }

    #[test]
    fn warmup_message() {
        let st = Status {
            warmup: true,
            ..Status::default()
        };
        let lines = activity_lines(&st, None);
        assert!(lines[0].contains("Première mesure"));
    }
}
