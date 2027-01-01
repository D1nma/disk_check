mod annotate;
mod display;
mod export_ncdu;
mod export_prom;
mod fleet;
mod live;
mod reconcile;
mod remote;
mod scanner;
mod snapshot;
#[cfg(test)]
mod tests;
mod textsafe;
mod timeutil;
mod tui;
mod updater;

use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use display::{DiskInfo, SummaryData};
use export_ncdu::{Meta, DEFAULT_PROGNAME};
use export_prom::{PromOptions, DEFAULT_PROM_MAX_DEPTH};
use scanner::{NodeId, ScanOptions, ScanResult, RECENT_WINDOW_SECS};
use snapshot::{Snapshot, Store};
use timeutil::{fmt_datetime_file, now_unix};

/// Release tag injected at build time (see release.yml). "dev" builds never
/// look for updates.
pub(crate) const VERSION: &str = match option_env!("DISK_EXPLORER_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => "dev",
};

pub(crate) const EXIT_OK: u8 = 0;
pub(crate) const EXIT_FATAL: u8 = 1;
pub(crate) const EXIT_PARTIAL: u8 = 2;
pub(crate) const EXIT_USAGE: u8 = 64;

#[derive(Clone, Default, Debug)]
pub(crate) struct Config {
    mode: String,
    excludes: Vec<Vec<u8>>,
    do_summary: bool,
    pub(crate) do_report: bool,
    do_tree: bool,
    pub(crate) do_json: bool,
    do_why: bool,
    do_update: bool,
    do_rollback: bool,
    show_version: bool,
    tree_depth: usize,
    pub(crate) top_n: usize,
    report_dir: String,
    scan_workers: usize,
    no_snapshot: bool,
    read_only: bool,
    path: Vec<u8>,
    path_given: bool,
    pub(crate) export_file: String,
    import_file: String,
    pub(crate) prom_file: String,
    prom_depth: usize,
    pub(crate) targets: Vec<String>,
    pub(crate) hosts_file: String,
    pub(crate) ssh_opts: Vec<String>,
    pub(crate) ssh_sudo: bool,
    pub(crate) ssh_binary: String,
    pub(crate) ssh_jobs: usize,
    pub(crate) ssh_timeout: std::time::Duration,
}

fn print_usage() {
    let mut err = io::stderr().lock();
    let _ = writeln!(err, "Usage of disk-explorer:");
    let _ = writeln!(err, "  -exclude string      Chemin à ignorer (répétable)");
    let _ = writeln!(
        err,
        "  -export string       Écrit le scan au format JSON de ncdu (- = sortie standard)"
    );
    let _ = writeln!(
        err,
        "  -import string       Lit un export JSON (ncdu ou disk-explorer, - = entrée standard)"
    );
    let _ = writeln!(
        err,
        "  -json                Résumé au format JSON sur la sortie standard"
    );
    let _ = writeln!(
        err,
        "  -mode string         global ou partition (default \"global\")"
    );
    let _ = writeln!(err, "  -no-snapshot         N'enregistre pas d'instantané");
    let _ = writeln!(err, "  -prom string         Écrit des métriques Prometheus");
    let _ = writeln!(
        err,
        "  -prom-depth int      Profondeur des dossiers exportés par --prom (default 2)"
    );
    let _ = writeln!(err, "  -read-only           TUI : interdit la suppression");
    let _ = writeln!(
        err,
        "  -report              Écrit le résumé dans un fichier et quitte"
    );
    let _ = writeln!(
        err,
        "  -report-dir string   Dossier de sortie pour --report (default \".\")"
    );
    let _ = writeln!(err, "  -rollback            Remet la version Go sauvegardée à côté de l'exécutable, puis quitte");
    let _ = writeln!(
        err,
        "  -scan-workers int    Workers de scan max (0 = automatique, 1-64)"
    );
    let _ = writeln!(err, "  -summary             Affiche un résumé et quitte");
    let _ = writeln!(
        err,
        "  -top int             Nombre d'entrées dans --summary/--report/--json (default 20)"
    );
    let _ = writeln!(
        err,
        "  -tree                Affiche l'arborescence et quitte"
    );
    let _ = writeln!(
        err,
        "  -tree-depth int      Profondeur max pour --tree (default 3)"
    );
    let _ = writeln!(
        err,
        "  -update              Télécharge et installe la dernière version, puis quitte"
    );
    let _ = writeln!(err, "  -version             Affiche la version et quitte");
    let _ = writeln!(
        err,
        "  -why                 Explique l'écart entre df et le contenu réel"
    );
}

// Config is large and ParseOutcome is built once per run: boxing the Ok
// variant would ripple through every caller for no measurable gain.
#[allow(clippy::large_enum_variant)]
enum ParseOutcome {
    Ok(Config),
    Help,
    Err(String),
}

fn parse_args(args: &[std::ffi::OsString]) -> ParseOutcome {
    let mut cfg = Config {
        mode: "global".to_string(),
        tree_depth: 3,
        top_n: 20,
        report_dir: ".".to_string(),
        prom_depth: DEFAULT_PROM_MAX_DEPTH,
        path: b".".to_vec(),
        ssh_jobs: 4,
        ssh_timeout: std::time::Duration::from_secs(10),
        ..Config::default()
    };

    let mut i = 0usize;
    let mut rest: Vec<Vec<u8>> = Vec::new();
    let mut workers_i64: i64 = 0;
    let mut top_i64: i64 = 20;
    let mut tree_depth_i64: i64 = 3;
    let mut prom_depth_i64: i64 = DEFAULT_PROM_MAX_DEPTH as i64;
    let mut ssh_jobs_i64: i64 = 4;

    while i < args.len() {
        let raw = args[i].as_bytes();
        if raw == b"--" {
            for a in &args[i + 1..] {
                rest.push(a.as_bytes().to_vec());
            }
            break;
        }
        if !raw.starts_with(b"-") || raw == b"-" {
            for a in &args[i..] {
                rest.push(a.as_bytes().to_vec());
            }
            break;
        }

        let stripped = if raw.starts_with(b"--") {
            &raw[2..]
        } else {
            &raw[1..]
        };
        let (name_b, eq_val): (&[u8], Option<&[u8]>) =
            match stripped.iter().position(|&b| b == b'=') {
                Some(pos) => (&stripped[..pos], Some(&stripped[pos + 1..])),
                None => (stripped, None),
            };
        let name = String::from_utf8_lossy(name_b);

        if name == "h" || name == "help" {
            print_usage();
            return ParseOutcome::Help;
        }

        let next_val = |idx: &mut usize, eq: Option<&[u8]>| -> Result<Vec<u8>, String> {
            if let Some(v) = eq {
                return Ok(v.to_vec());
            }
            *idx += 1;
            if *idx >= args.len() {
                return Err(format!("flag needs an argument: -{}", name));
            }
            Ok(args[*idx].as_bytes().to_vec())
        };

        let parse_bool = |eq: Option<&[u8]>| -> Result<bool, String> {
            match eq {
                None => Ok(true),
                Some(v) => match std::str::from_utf8(v).unwrap_or("") {
                    "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
                    "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
                    _ => Err(format!("invalid boolean value for flag -{}", name)),
                },
            }
        };

        match name.as_ref() {
            "version" => match parse_bool(eq_val) {
                Ok(b) => cfg.show_version = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "update" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_update = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "rollback" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_rollback = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "summary" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_summary = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "report" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_report = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "tree" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_tree = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "json" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_json = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "why" => match parse_bool(eq_val) {
                Ok(b) => cfg.do_why = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "no-snapshot" => match parse_bool(eq_val) {
                Ok(b) => cfg.no_snapshot = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "read-only" => match parse_bool(eq_val) {
                Ok(b) => cfg.read_only = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh-sudo" => match parse_bool(eq_val) {
                Ok(b) => cfg.ssh_sudo = b,
                Err(e) => return ParseOutcome::Err(e),
            },
            "mode" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.mode = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "exclude" => match next_val(&mut i, eq_val) {
                Ok(v) => {
                    if v.is_empty() {
                        return ParseOutcome::Err(
                            "le chemin à exclure ne peut pas être vide".to_string(),
                        );
                    }
                    cfg.excludes.push(v);
                }
                Err(e) => return ParseOutcome::Err(e),
            },
            "report-dir" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.report_dir = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "export" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.export_file = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "import" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.import_file = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "prom" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.prom_file = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "hosts-file" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.hosts_file = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh" => match next_val(&mut i, eq_val) {
                Ok(v) => {
                    let s = String::from_utf8_lossy(&v);
                    for t in s.split(',') {
                        let t = t.trim();
                        if !t.is_empty() {
                            cfg.targets.push(t.to_string());
                        }
                    }
                }
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh-opt" => match next_val(&mut i, eq_val) {
                Ok(v) => {
                    let s = String::from_utf8_lossy(&v);
                    for tok in s.split_whitespace() {
                        cfg.ssh_opts.push(tok.to_string());
                    }
                }
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh-binary" => match next_val(&mut i, eq_val) {
                Ok(v) => cfg.ssh_binary = String::from_utf8_lossy(&v).into_owned(),
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh-timeout" => match next_val(&mut i, eq_val) {
                Ok(v) => {
                    let s = String::from_utf8_lossy(&v);
                    match remote::parse_duration(&s) {
                        Ok(d) => cfg.ssh_timeout = d,
                        Err(e) => return ParseOutcome::Err(e),
                    }
                }
                Err(e) => return ParseOutcome::Err(e),
            },
            "tree-depth" => match next_val(&mut i, eq_val) {
                Ok(v) => match std::str::from_utf8(&v)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    Some(n) => tree_depth_i64 = n,
                    None => {
                        return ParseOutcome::Err(format!(
                            "invalid value {:?} for flag -tree-depth",
                            String::from_utf8_lossy(&v)
                        ))
                    }
                },
                Err(e) => return ParseOutcome::Err(e),
            },
            "top" => match next_val(&mut i, eq_val) {
                Ok(v) => match std::str::from_utf8(&v)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    Some(n) => top_i64 = n,
                    None => {
                        return ParseOutcome::Err(format!(
                            "invalid value {:?} for flag -top",
                            String::from_utf8_lossy(&v)
                        ))
                    }
                },
                Err(e) => return ParseOutcome::Err(e),
            },
            "scan-workers" => match next_val(&mut i, eq_val) {
                Ok(v) => match std::str::from_utf8(&v)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    Some(n) => workers_i64 = n,
                    None => {
                        return ParseOutcome::Err(format!(
                            "invalid value {:?} for flag -scan-workers",
                            String::from_utf8_lossy(&v)
                        ))
                    }
                },
                Err(e) => return ParseOutcome::Err(e),
            },
            "prom-depth" => match next_val(&mut i, eq_val) {
                Ok(v) => match std::str::from_utf8(&v)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    Some(n) => prom_depth_i64 = n,
                    None => {
                        return ParseOutcome::Err(format!(
                            "invalid value {:?} for flag -prom-depth",
                            String::from_utf8_lossy(&v)
                        ))
                    }
                },
                Err(e) => return ParseOutcome::Err(e),
            },
            "ssh-jobs" => match next_val(&mut i, eq_val) {
                Ok(v) => match std::str::from_utf8(&v)
                    .ok()
                    .and_then(|s| s.parse::<i64>().ok())
                {
                    Some(n) => ssh_jobs_i64 = n,
                    None => {
                        return ParseOutcome::Err(format!(
                            "invalid value {:?} for flag -ssh-jobs",
                            String::from_utf8_lossy(&v)
                        ))
                    }
                },
                Err(e) => return ParseOutcome::Err(e),
            },
            _ => return ParseOutcome::Err(format!("flag provided but not defined: -{}", name)),
        }
        i += 1;
    }

    if !(0..=64).contains(&workers_i64) {
        return ParseOutcome::Err("--scan-workers doit être entre 0 et 64".to_string());
    }
    if cfg.mode != "global" && cfg.mode != "partition" {
        return ParseOutcome::Err(format!(
            "--mode invalide {:?} (global ou partition)",
            cfg.mode
        ));
    }
    if top_i64 < 1 {
        return ParseOutcome::Err("--top doit être >= 1".to_string());
    }
    if top_i64 > 10_000 {
        return ParseOutcome::Err("--top doit être <= 10000".to_string());
    }
    if ssh_jobs_i64 < 1 {
        return ParseOutcome::Err("--ssh-jobs doit être >= 1".to_string());
    }
    cfg.scan_workers = workers_i64 as usize;
    cfg.top_n = top_i64 as usize;
    cfg.tree_depth = tree_depth_i64.max(0) as usize;
    cfg.prom_depth = prom_depth_i64.max(0) as usize;
    cfg.ssh_jobs = ssh_jobs_i64 as usize;

    match rest.len() {
        0 => {}
        1 => {
            cfg.path = rest.remove(0);
            cfg.path_given = true;
        }
        _ => {
            let joined: Vec<String> = rest
                .iter()
                .map(|r| String::from_utf8_lossy(r).into_owned())
                .collect();
            return ParseOutcome::Err(format!(
                "un seul chemin attendu, reçu : {}",
                joined.join(" ")
            ));
        }
    }

    if !cfg.hosts_file.is_empty() {
        match fs::read_to_string(&cfg.hosts_file) {
            Ok(data) => {
                for line in data.lines() {
                    let line = line.split('#').next().unwrap_or("").trim();
                    if !line.is_empty() {
                        cfg.targets.push(line.to_string());
                    }
                }
            }
            Err(e) => return ParseOutcome::Err(e.to_string()),
        }
    }
    if !cfg.import_file.is_empty() && !cfg.targets.is_empty() {
        return ParseOutcome::Err("--import et --ssh sont incompatibles".to_string());
    }
    if cfg.export_file == "-" && (cfg.do_summary || cfg.do_json || cfg.do_tree) {
        return ParseOutcome::Err(
            "--export - occupe la sortie standard : incompatible avec --summary/--json/--tree"
                .to_string(),
        );
    }

    ParseOutcome::Ok(cfg)
}

pub(crate) fn get_disk_info(path: &[u8]) -> DiskInfo {
    let cpath = match std::ffi::CString::new(path) {
        Ok(c) => c,
        Err(_) => return DiskInfo::default(),
    };
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(cpath.as_ptr(), &mut st) } != 0 {
        return DiskInfo::default();
    }
    let bs = st.f_bsize as i64;
    DiskInfo {
        total: (st.f_blocks as i64).saturating_mul(bs),
        used: ((st.f_blocks as i64) - (st.f_bfree as i64)).saturating_mul(bs),
        avail: (st.f_bavail as i64).saturating_mul(bs),
    }
}

pub(crate) fn get_hostname() -> String {
    let mut buf = [0u8; 256];
    let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if rc != 0 {
        return String::new();
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

fn snapshot_id(root: &[u8], excludes: &[Vec<u8>]) -> String {
    let root_s = String::from_utf8_lossy(root).into_owned();
    if excludes.is_empty() {
        return root_s;
    }
    let mut ex: Vec<String> = excludes
        .iter()
        .map(|e| String::from_utf8_lossy(e).into_owned())
        .collect();
    ex.sort();
    format!("{}|exclude:{}", root_s, ex.join(":"))
}

pub(crate) struct History {
    pub(crate) store: Option<Store>,
    pub(crate) id: String,
    pub(crate) mode: String,
    pub(crate) prev: Option<Snapshot>,
}

pub(crate) fn load_history(cfg: &Config, root: &[u8]) -> History {
    let id = snapshot_id(root, &cfg.excludes);
    let mut h = History {
        store: None,
        id: id.clone(),
        mode: cfg.mode.clone(),
        prev: None,
    };
    if cfg.no_snapshot || !snapshot::enabled() {
        return h;
    }
    if let Ok(st) = Store::default_store() {
        h.prev = st.latest(&id, &cfg.mode);
        h.store = Some(st);
    }
    h
}

pub(crate) struct Source {
    pub(crate) res: ScanResult,
    pub(crate) disk: DiskInfo,
    pub(crate) hist: History,
    pub(crate) host: String,
    pub(crate) imported: bool,
    pub(crate) platform: String,
    pub(crate) elapsed: std::time::Duration,
}

fn write_atomic_mode<F>(path: &Path, exclusive: bool, f: F) -> io::Result<()>
where
    F: FnOnce(&mut BufWriter<File>) -> io::Result<()>,
{
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or("file");
    let pid = std::process::id();
    let ns = timeutil::now_unix_nanos();
    let tmp_path = dir.join(format!(".{}.{}.{}.tmp", base, pid, ns));

    let res = (|| -> io::Result<()> {
        let file = File::create(&tmp_path)?;
        let mut bw = BufWriter::with_capacity(1 << 20, file);
        f(&mut bw)?;
        bw.flush()?;
        let file = bw.into_inner().map_err(|e| e.into_error())?;
        file.set_permissions(fs::Permissions::from_mode(0o644))?;
        drop(file);
        if exclusive {
            fs::hard_link(&tmp_path, path)?;
            let _ = fs::remove_file(&tmp_path);
            Ok(())
        } else {
            fs::rename(&tmp_path, path)
        }
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    res
}

fn report_safe_name(src: &Source) -> String {
    let root_path = src.res.tree.path_bytes(src.res.tree.root);
    let p = Path::new(std::ffi::OsStr::from_bytes(&root_path));
    let mut name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "root".to_string());
    if name.is_empty() || name == "." || name == "/" {
        name = "root".to_string();
    }
    if src.imported && !src.host.is_empty() {
        name = format!("{}_{}", src.host, name);
    }
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_alphabetic() || ch.is_numeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
        if out.len() >= 80 {
            break;
        }
    }
    let trimmed = out.trim_matches(|c| c == '_' || c == '-');
    if trimmed.is_empty() {
        "root".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn write_report(cfg: &Config, src: &Source) -> io::Result<PathBuf> {
    let dir = Path::new(&cfg.report_dir);
    fs::create_dir_all(dir)?;
    let safe = report_safe_name(src);
    let ts = fmt_datetime_file(now_unix());

    let growth = src
        .hist
        .prev
        .as_ref()
        .map(|p| p.top_growth(&src.res.tree, cfg.top_n))
        .unwrap_or_default();
    let since = src.hist.prev.as_ref().map(|p| p.time_sec).unwrap_or(0);
    let top_files_owned;
    let top_files: &[NodeId] = if cfg.top_n > src.res.top_files.len() {
        top_files_owned = src.res.tree.top_files(src.res.tree.root, cfg.top_n);
        &top_files_owned
    } else {
        &src.res.top_files
    };
    let sdata = SummaryData {
        tree: &src.res.tree,
        top_files,
        disk: src.disk,
        top_n: cfg.top_n,
        error_count: src.res.error_count,
        errors: &src.res.errors,
        recent: src.res.recent.get(&src.res.tree.root).copied().unwrap_or(0),
        pinned: &src.res.pinned,
        growth: &growth,
        since,
        now: 0,
        annotate: !src.imported,
    };

    for i in 1usize.. {
        let name = if i == 1 {
            format!("Report_{}_{}.txt", safe, ts)
        } else {
            format!("Report_{}_{}-{}.txt", safe, ts, i)
        };
        let report_path = dir.join(name);
        match write_atomic_mode(&report_path, true, |bw| display::summary(bw, &sdata)) {
            Ok(()) => return Ok(report_path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM) | Some(libc::ENOTSUP)) => {
                if fs::symlink_metadata(&report_path).is_ok() {
                    continue;
                }
                write_atomic_mode(&report_path, false, |bw| display::summary(bw, &sdata))?;
                return Ok(report_path);
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn run_why(cfg: &Config, opts: &ScanOptions) -> u8 {
    let p = Path::new(std::ffi::OsStr::from_bytes(&cfg.path));
    let fs_info = match reconcile::stat_fs(p) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("Erreur : {} : {}", String::from_utf8_lossy(&cfg.path), e);
            return EXIT_FATAL;
        }
    };
    let mut why_opts = opts.clone();
    why_opts.same_device = true;
    let res = match scanner::scan(fs_info.mount_point.as_bytes(), &why_opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Erreur : {}", e);
            return EXIT_FATAL;
        }
    };
    let scanned = res.dev_bytes.get(&fs_info.dev).copied().unwrap_or(0);
    let (deleted, hidden) = reconcile::deleted_open(fs_info.dev);
    let rep = reconcile::build(fs_info, scanned, true, res.error_count, deleted, hidden);
    let mut out = io::stdout().lock();
    let _ = reconcile::render(&mut out, &rep, 20);
    if res.error_count > 0 {
        EXIT_PARTIAL
    } else {
        EXIT_OK
    }
}

fn import_source(cfg: &Config) -> Result<Source, String> {
    let (tree, meta) = if cfg.import_file == "-" {
        let stdin = io::stdin();
        export_ncdu::read_ncdu(stdin.lock()).map_err(|e| e.to_string())?
    } else {
        let f = File::open(&cfg.import_file).map_err(|e| e.to_string())?;
        export_ncdu::read_ncdu(f).map_err(|e| e.to_string())?
    };

    let root_node = tree.node(tree.root);
    let since = if meta.timestamp > 0 {
        meta.timestamp - RECENT_WINDOW_SECS
    } else {
        now_unix() - RECENT_WINDOW_SECS
    };
    let a = scanner::analyze(&tree, since, 32);
    let files = root_node.file_count as usize;
    let dirs = root_node.dir_count as usize;
    let size = root_node.size;

    let mut label = tree.path_bytes(tree.root);
    if !meta.host.is_empty() {
        let mut prefixed = meta.host.as_bytes().to_vec();
        prefixed.push(b':');
        prefixed.extend_from_slice(&label);
        label = prefixed;
    }
    let mut hist = load_history(cfg, &label);
    hist.store = None; // imports are never saved as snapshots

    let res = ScanResult {
        tree,
        files,
        dirs,
        size,
        top_files: a.top_files,
        errors: a.errors,
        error_count: a.error_count,
        dev_bytes: HashMap::new(),
        pinned: HashMap::new(),
        recent: a.recent,
        recent_since: since,
        elapsed: std::time::Duration::ZERO,
    };
    let disk = DiskInfo {
        total: meta.fs_total,
        used: meta.fs_used,
        avail: meta.fs_avail,
    };
    Ok(Source {
        res,
        disk,
        hist,
        host: meta.host,
        imported: true,
        platform: String::new(),
        elapsed: std::time::Duration::ZERO,
    })
}

fn local_source(cfg: &Config, opts: &ScanOptions) -> Result<Source, String> {
    let abs = scanner::abs_path_bytes(&cfg.path);
    let hist = load_history(cfg, &abs);
    let res = scanner::scan(&cfg.path, opts)?;
    if let Some(ref st) = hist.store {
        let snap = Snapshot::from_tree(
            &res.tree,
            &hist.id,
            &hist.mode,
            (res.files + res.dirs) as i64,
            snapshot::now_sec(),
        );
        if let Err(e) = st.save(&snap) {
            eprintln!("Avertissement : instantané non enregistré : {}", e);
        }
    }
    let disk = get_disk_info(&cfg.path);
    let host = get_hostname();
    let elapsed = res.elapsed;
    Ok(Source {
        res,
        disk,
        hist,
        host,
        imported: false,
        platform: String::new(),
        elapsed,
    })
}

pub(crate) fn target_for(cfg: &Config, s: &str) -> Result<remote::Target, String> {
    if !s.contains(':') && cfg.path_given {
        let p = String::from_utf8_lossy(&cfg.path);
        remote::parse_target(&format!("{}:{}", s, p))
    } else {
        remote::parse_target(s)
    }
}

pub(crate) fn remote_source<F>(
    cfg: &Config,
    t: &remote::Target,
    status: F,
) -> Result<Source, String>
where
    F: Fn(&str),
{
    let label = t.display();
    let hist = load_history(cfg, label.as_bytes());
    let opts = remote::Options {
        ssh_opts: cfg.ssh_opts.clone(),
        sudo: cfg.ssh_sudo,
        mode: cfg.mode.clone(),
        excludes: cfg
            .excludes
            .iter()
            .map(|e| String::from_utf8_lossy(e).into_owned())
            .collect(),
        timeout: cfg.ssh_timeout,
        version: VERSION.to_string(),
        binary: cfg.ssh_binary.clone(),
        cache_dir: String::new(),
    };
    let r = remote::scan(t, &opts, status)?;

    let root_node = r.tree.node(r.tree.root);
    let since = if r.meta.timestamp > 0 {
        r.meta.timestamp - RECENT_WINDOW_SECS
    } else {
        now_unix() - RECENT_WINDOW_SECS
    };
    let a = scanner::analyze(&r.tree, since, 32);
    let files = root_node.file_count as usize;
    let dirs = root_node.dir_count as usize;
    let size = root_node.size;
    let res = ScanResult {
        tree: r.tree,
        files,
        dirs,
        size,
        top_files: a.top_files,
        errors: a.errors,
        error_count: a.error_count,
        dev_bytes: HashMap::new(),
        pinned: HashMap::new(),
        recent: a.recent,
        recent_since: since,
        elapsed: r.elapsed,
    };
    if let Some(ref st) = hist.store {
        let snap = Snapshot::from_tree(
            &res.tree,
            &hist.id,
            &hist.mode,
            (res.files + res.dirs) as i64,
            snapshot::now_sec(),
        );
        let _ = st.save(&snap);
    }
    let disk = DiskInfo {
        total: r.meta.fs_total,
        used: r.meta.fs_used,
        avail: r.meta.fs_avail,
    };
    Ok(Source {
        res,
        disk,
        hist,
        host: t.host.clone(),
        imported: true,
        platform: r.platform,
        elapsed: r.elapsed,
    })
}

fn write_outputs(cfg: &Config, src: &Source) -> u8 {
    let code = if src.res.error_count > 0 {
        EXIT_PARTIAL
    } else {
        EXIT_OK
    };

    if !cfg.export_file.is_empty() {
        let meta = Meta {
            progname: DEFAULT_PROGNAME.to_string(),
            progver: VERSION.to_string(),
            timestamp: now_unix(),
            host: src.host.clone(),
            fs_total: src.disk.total,
            fs_used: src.disk.used,
            fs_avail: src.disk.avail,
        };
        let res = if cfg.export_file == "-" {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            export_ncdu::write_ncdu(&mut lock, &src.res.tree, meta)
        } else {
            write_atomic_mode(Path::new(&cfg.export_file), false, |bw| {
                export_ncdu::write_ncdu(bw, &src.res.tree, meta)
            })
        };
        if let Err(e) = res {
            eprintln!("Erreur : {}", e);
            return EXIT_FATAL;
        }
    }

    if !cfg.prom_file.is_empty() {
        let mut labels = BTreeMap::new();
        if !src.host.is_empty() {
            labels.insert("host".to_string(), src.host.clone());
        }
        let opts = PromOptions {
            max_depth: cfg.prom_depth,
            min_bytes: 0,
            labels,
            timestamp: now_unix(),
        };
        if let Err(e) = write_atomic_mode(Path::new(&cfg.prom_file), false, |bw| {
            export_prom::write_prom(bw, &src.res.tree, &opts)
        }) {
            eprintln!("Erreur : {}", e);
            return EXIT_FATAL;
        }
    }

    if cfg.do_report {
        match write_report(cfg, src) {
            Ok(p) => println!("Rapport créé : {}", p.display()),
            Err(e) => {
                eprintln!("Erreur : {}", e);
                return EXIT_FATAL;
            }
        }
    }

    let growth = src
        .hist
        .prev
        .as_ref()
        .map(|p| p.top_growth(&src.res.tree, cfg.top_n))
        .unwrap_or_default();
    let since = src.hist.prev.as_ref().map(|p| p.time_sec).unwrap_or(0);
    let top_files_owned;
    let top_files: &[NodeId] = if cfg.top_n > src.res.top_files.len() {
        top_files_owned = src.res.tree.top_files(src.res.tree.root, cfg.top_n);
        &top_files_owned
    } else {
        &src.res.top_files
    };
    let sdata = SummaryData {
        tree: &src.res.tree,
        top_files,
        disk: src.disk,
        top_n: cfg.top_n,
        error_count: src.res.error_count,
        errors: &src.res.errors,
        recent: src.res.recent.get(&src.res.tree.root).copied().unwrap_or(0),
        pinned: &src.res.pinned,
        growth: &growth,
        since,
        now: 0,
        annotate: !src.imported,
    };

    let stdout = io::stdout();
    let mut out = stdout.lock();
    if cfg.do_json {
        if let Err(e) = display::summary_json(&mut out, &sdata) {
            eprintln!("Erreur : {}", e);
            return EXIT_FATAL;
        }
    } else if cfg.do_tree {
        if let Err(e) = display::tree_view(&mut out, &src.res.tree, cfg.tree_depth) {
            eprintln!("Erreur : {}", e);
            return EXIT_FATAL;
        }
        if src.res.error_count > 0 {
            eprintln!(
                "Avertissement : {} dossier(s) illisible(s), tailles sous-estimées",
                src.res.error_count
            );
        }
    } else if cfg.do_summary {
        let _ = display::summary(&mut out, &sdata);
    } else if cfg.do_report || !cfg.export_file.is_empty() || !cfg.prom_file.is_empty() {
        // file outputs only: stay quiet
    } else {
        let _ = display::summary(&mut out, &sdata);
    }

    code
}

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut cfg = match parse_args(&args) {
        ParseOutcome::Ok(c) => c,
        ParseOutcome::Help => return ExitCode::from(EXIT_OK),
        ParseOutcome::Err(msg) => {
            if msg.starts_with("flag ") || msg.starts_with("invalid ") {
                eprintln!("{}", msg);
                print_usage();
            } else {
                eprintln!("Erreur : {}", msg);
            }
            return ExitCode::from(EXIT_USAGE);
        }
    };

    if cfg.show_version {
        println!("disk-explorer {}", VERSION);
        return ExitCode::from(EXIT_OK);
    }
    if cfg.do_rollback {
        let res = std::env::current_exe()
            .map_err(|e| e.to_string())
            .and_then(|exe| updater::rollback(&exe));
        return ExitCode::from(match res {
            Ok((version, hold)) => {
                println!(
                    "{} (version Go) restauré. Historique et options inchangés.",
                    version
                );
                println!(
                    "Les mises à jour restent en Go. Pour repasser à Rust : supprimez {} puis lancez --update",
                    hold.display()
                );
                EXIT_OK
            }
            Err(e) => {
                eprintln!(
                    "Erreur : retour à la version Go impossible, rien n'est modifié : {}",
                    e
                );
                EXIT_FATAL
            }
        });
    }
    if cfg.do_update {
        if !updater::is_valid_release_tag(VERSION) {
            println!(
                "Version de développement ({}) : mise à jour automatique désactivée",
                VERSION
            );
            return ExitCode::from(EXIT_OK);
        }
        match updater::latest_release() {
            Err(e) => {
                eprintln!(
                    "Erreur : impossible de vérifier la dernière version : {}",
                    e
                );
                return ExitCode::from(EXIT_FATAL);
            }
            Ok(tag) => {
                if !updater::newer(&tag, VERSION) {
                    println!("Déjà à jour ({} ; dernière publiée : {})", VERSION, tag);
                    return ExitCode::from(EXIT_OK);
                }
                if let Err(e) = updater::self_update(&tag) {
                    eprintln!("Erreur de mise à jour : {}", e);
                    return ExitCode::from(EXIT_FATAL);
                }
                return ExitCode::from(EXIT_OK);
            }
        }
    }
    let remote_mode = !cfg.targets.is_empty();
    if !remote_mode {
        for ex in &mut cfg.excludes {
            *ex = scanner::abs_path_bytes(ex);
        }
    }

    let opts = ScanOptions {
        same_device: cfg.mode == "partition",
        excludes: cfg.excludes.clone(),
        workers: cfg.scan_workers,
    };

    if cfg.do_why {
        if remote_mode || !cfg.import_file.is_empty() {
            eprintln!("Erreur : --why analyse la machine locale (pas --ssh ni --import)");
            return ExitCode::from(EXIT_USAGE);
        }
        return ExitCode::from(run_why(&cfg, &opts));
    }

    if cfg.targets.len() > 1 {
        return ExitCode::from(fleet::run_fleet(&cfg));
    }

    let wants_output = cfg.do_summary
        || cfg.do_json
        || cfg.do_tree
        || cfg.do_report
        || !cfg.export_file.is_empty()
        || !cfg.prom_file.is_empty();
    let interactive = !wants_output && tui::term::is_terminal_stdout();

    let src = if remote_mode {
        let target = match target_for(&cfg, &cfg.targets[0]) {
            Ok(t) => t,
            Err(e) => {
                eprintln!("Erreur : {}", e);
                return ExitCode::from(EXIT_USAGE);
            }
        };
        if interactive {
            return ExitCode::from(tui::run_remote(&cfg, target));
        }
        match remote_source(&cfg, &target, |s| eprintln!("{}", s)) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Erreur : {}", e);
                return ExitCode::from(EXIT_FATAL);
            }
        }
    } else if !cfg.import_file.is_empty() {
        let s = match import_source(&cfg) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Erreur : {}", e);
                return ExitCode::from(EXIT_FATAL);
            }
        };
        if interactive {
            return ExitCode::from(tui::run_from_source(&cfg, s));
        }
        s
    } else if interactive {
        return ExitCode::from(tui::run_local(&cfg, opts));
    } else {
        match local_source(&cfg, &opts) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("Erreur : {}", e);
                return ExitCode::from(EXIT_FATAL);
            }
        }
    };

    ExitCode::from(write_outputs(&cfg, &src))
}
