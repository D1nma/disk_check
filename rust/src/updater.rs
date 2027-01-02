#![allow(dead_code)]
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

pub const REPO_URL: &str = "https://github.com/D1nma/disk_check";
const API_URL: &str = "https://api.github.com/repos/D1nma/disk_check/releases/latest";

/// Matches ^v[0-9]+(\.[0-9]+)*(-[0-9A-Za-z.]+)?$
pub fn is_valid_release_tag(s: &str) -> bool {
    let rest = match s.strip_prefix('v') {
        Some(r) if !r.is_empty() => r,
        _ => return false,
    };
    let (nums, pre) = match rest.split_once('-') {
        Some((n, p)) => (n, Some(p)),
        None => (rest, None),
    };
    if nums.is_empty() {
        return false;
    }
    for part in nums.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
    }
    if let Some(p) = pre {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.') {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SemVer {
    num: [u32; 3],
    pre: String,
}

fn parse_version(s: &str) -> Option<SemVer> {
    if !is_valid_release_tag(s) {
        return None;
    }
    let rest = s.strip_prefix('v')?;
    let (nums, pre) = match rest.split_once('-') {
        Some((n, p)) => (n, p.to_string()),
        None => (rest, String::new()),
    };
    let parts: Vec<&str> = nums.split('.').collect();
    if parts.len() > 3 {
        return None;
    }
    let mut num = [0u32; 3];
    for (i, p) in parts.iter().enumerate() {
        let v: u32 = p.parse().ok()?;
        if v > (1 << 24) {
            return None;
        }
        num[i] = v;
    }
    Some(SemVer { num, pre })
}

/// Exact port of Go's updater.Newer(a, b): strictly newer release tag.
pub fn newer(a: &str, b: &str) -> bool {
    let (va, vb) = match (parse_version(a), parse_version(b)) {
        (Some(x), Some(y)) => (x, y),
        _ => return false,
    };
    for i in 0..3 {
        if va.num[i] != vb.num[i] {
            return va.num[i] > vb.num[i];
        }
    }
    if va.pre == vb.pre {
        return false;
    }
    if va.pre.is_empty() {
        return true; // release > pre-release
    }
    if vb.pre.is_empty() {
        return false;
    }
    va.pre > vb.pre
}

pub fn check_enabled() -> bool {
    std::env::var_os("DISK_EXPLORER_NO_UPDATE")
        .map(|v| v.is_empty())
        .unwrap_or(true)
}

pub fn latest_release() -> Result<String, String> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "5",
            "-H",
            "Accept: application/vnd.github+json",
            "-H",
            "User-Agent: disk-explorer",
            &api_url(),
        ])
        .output()
        .map_err(|e| format!("curl introuvable ou échec : {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "requête GitHub échouée ({})",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let body = String::from_utf8_lossy(&out.stdout);
    extract_tag_name(&body).ok_or_else(|| "tag_name introuvable dans la réponse GitHub".to_string())
}

pub fn extract_tag_name(json: &str) -> Option<String> {
    let key = "\"tag_name\"";
    let pos = json.find(key)?;
    let rest = &json[pos + key.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let after = after.strip_prefix('"')?;
    let end = after.find('"')?;
    Some(after[..end].to_string())
}

pub fn verify_checksum(path: &Path, name: &str, sums: &str) -> Result<(), String> {
    let mut expected = None;
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(fname), None) = (parts.next(), parts.next(), parts.next()) {
            if fname == name {
                expected = Some(hash.to_string());
                break;
            }
        }
    }
    let expected = expected.ok_or_else(|| format!("no checksum entry for {}", name))?;

    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 << 10];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let dig = hasher.finalize();
    let actual: String = dig.iter().map(|b| format!("{:02x}", b)).collect();
    if actual != expected {
        return Err(format!("SHA256 attendu {}, obtenu {}", expected, actual));
    }
    Ok(())
}

/// Oldest glibc the published glibc binaries run on (Debian 11). Read by
/// scripts/build-rust-release.sh, which fails if a binary needs more.
pub const MIN_GLIBC: (u32, u32) = (2, 31);

/// Release asset of the Rust build, static (musl): runs on any Linux.
/// `disk-explorer-<os>-<arch>` is the Go binary: using that name here would
/// replace Rust with Go.
pub fn asset_name(goos: &str, goarch: &str) -> String {
    format!("disk-explorer-rust-{}-{}", goos, goarch)
}

/// glibc build of the same asset: faster, but needs `MIN_GLIBC`.
pub fn glibc_asset_name(goos: &str, goarch: &str) -> String {
    format!("{}-gnu", asset_name(goos, goarch))
}

/// Version announced by the contents of a glibc `libc.so.6`:
/// "GNU C Library (Debian GLIBC 2.36-9) stable release version 2.36."
pub fn parse_glibc_banner(libc: &[u8]) -> Option<(u32, u32)> {
    const NAME: &[u8] = b"GNU C Library (";
    const VERSION: &str = " release version ";
    let mut starts = libc
        .windows(NAME.len())
        .enumerate()
        .filter(|(_, w)| *w == NAME);
    starts.find_map(|(i, _)| {
        let line = &libc[i..libc.len().min(i + 256)];
        let end = line
            .iter()
            .position(|&b| b == b'\n' || b == 0)
            .unwrap_or(line.len());
        let line = std::str::from_utf8(&line[..end]).ok()?;
        let version = &line[line.find(VERSION)? + VERSION.len()..];
        let mut parts = version.split(|c: char| !c.is_ascii_digit());
        Some((parts.next()?.parse().ok()?, parts.next()?.parse().ok()?))
    })
}

/// glibc of the system under `root` ("/" except in tests), None when absent or
/// unknown. Starts from the loader the glibc binary would use. That loader
/// existing proves nothing (Alpine's gcompat installs one over musl), so the
/// libc next to it must identify itself as glibc. Runs no external program.
pub fn detect_glibc(root: &Path, goarch: &str) -> Option<(u32, u32)> {
    let loader = match goarch {
        "amd64" => "lib64/ld-linux-x86-64.so.2",
        "arm64" => "lib/ld-linux-aarch64.so.1",
        _ => return None,
    };
    let loader = fs::canonicalize(root.join(loader)).ok()?;
    let libc = loader.parent()?.join("libc.so.6");
    let meta = fs::metadata(&libc).ok()?;
    if !meta.is_file() || meta.len() > 64 << 20 {
        return None;
    }
    parse_glibc_banner(&fs::read(&libc).ok()?)
}

/// Assets this system can run, best first. musl always closes the list.
pub fn asset_candidates(goos: &str, goarch: &str, glibc: Option<(u32, u32)>) -> Vec<String> {
    let mut names = Vec::new();
    if goos == "linux" && matches!(goarch, "amd64" | "arm64") && glibc >= Some(MIN_GLIBC) {
        names.push(glibc_asset_name(goos, goarch));
    }
    names.push(asset_name(goos, goarch));
    names
}

/// Run curl, killing it as soon as `cancel` is set. Only for small stdout
/// (SHA256SUMS): the pipe is read once curl has exited.
fn run_curl(args: &[&str], cancel: &AtomicBool) -> Result<Output, String> {
    // No limit here: every call passes --max-time.
    run_cancellable(Command::new("curl").args(args), Duration::MAX, cancel)
}

fn run_cancellable(
    cmd: &mut Command,
    limit: Duration,
    cancel: &AtomicBool,
) -> Result<Output, String> {
    let start = Instant::now();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            format!(
                "{} introuvable ou échec : {}",
                cmd.get_program().to_string_lossy(),
                e
            )
        })?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("téléchargement annulé".to_string());
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return Err("délai dépassé".to_string());
        }
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().map_err(|e| e.to_string()),
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
    }
}

/// Name printed by `-version` and in "run it again" messages. Installed
/// versions only accept an update that answers `disk-explorer <tag>`, and they
/// run it as `disk-explorer-*.tmp`: only a binary called dfwhy may answer with
/// the new name.
pub fn program_name() -> &'static str {
    program_name_for(&std::env::args_os().next().unwrap_or_default())
}

pub(crate) fn program_name_for(argv0: &std::ffi::OsStr) -> &'static str {
    let name = Path::new(argv0).file_name().unwrap_or_default();
    if name.as_encoded_bytes().starts_with(b"dfwhy") {
        "dfwhy"
    } else {
        "disk-explorer"
    }
}

/// Last word on a glibc binary, once its checksum is verified: it must start
/// here (loader, libgcc_s.so.1, symbols) and be the expected release.
fn starts_here(path: &Path, tag: &str, cancel: &AtomicBool) -> bool {
    run_cancellable(
        Command::new(path).arg("-version"),
        Duration::from_secs(5),
        cancel,
    )
    .is_ok_and(|o| o.status.success() && o.stdout == format!("disk-explorer {}\n", tag).as_bytes())
}

/// Static binary, for any host of this platform (SSH targets).
pub fn fetch_binary(
    base_url: &str,
    tag: &str,
    goos: &str,
    goarch: &str,
    dest: &Path,
) -> Result<(), String> {
    let assets = asset_candidates(goos, goarch, None);
    fetch_assets(base_url, tag, &assets, dest, &AtomicBool::new(false))
}

/// Best binary for the machine we are running on.
fn fetch_for_this_system(
    base_url: &str,
    tag: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let (goos, goarch) = current_platform();
    let assets = asset_candidates(goos, goarch, detect_glibc(Path::new("/"), goarch));
    fetch_assets(base_url, tag, &assets, dest, cancel)
}

/// Download to `dest` the first of `assets` that the release has and that runs
/// here. `dest` never survives an error or a cancellation.
pub fn fetch_assets(
    base_url: &str,
    tag: &str,
    assets: &[String],
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let res = download_verified(base_url, tag, assets, dest, cancel);
    if res.is_err() {
        let _ = fs::remove_file(dest);
    }
    res
}

fn download_verified(
    base_url: &str,
    tag: &str,
    assets: &[String],
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if !is_valid_release_tag(tag) {
        return Err(format!("tag de release invalide : {:?}", tag));
    }
    let sums_url = format!("{}/releases/download/{}/SHA256SUMS", base_url, tag);
    let sums_out = run_curl(
        &[
            "-fsSL",
            "--max-time",
            "10",
            "-A",
            "disk-explorer",
            &sums_url,
        ],
        cancel,
    )?;
    if !sums_out.status.success() {
        return Err(format!(
            "SHA256SUMS introuvable pour {} ({})",
            tag,
            String::from_utf8_lossy(&sums_out.stderr).trim()
        ));
    }
    let sums = String::from_utf8_lossy(&sums_out.stdout);
    let dest_str = dest.to_str().ok_or("chemin destination invalide")?;

    for asset in assets {
        if !sums
            .lines()
            .any(|l| l.split_whitespace().nth(1) == Some(asset.as_str()))
        {
            continue;
        }
        let bin_url = format!("{}/releases/download/{}/{}", base_url, tag, asset);
        let bin_out = run_curl(
            &[
                "-fsSL",
                "--max-time",
                "120",
                "-A",
                "disk-explorer",
                "-o",
                dest_str,
                &bin_url,
            ],
            cancel,
        )?;
        if !bin_out.status.success() {
            return Err(format!(
                "téléchargement échoué pour {} ({})",
                bin_url,
                String::from_utf8_lossy(&bin_out.stderr).trim()
            ));
        }
        // A bad checksum is an error, never a reason to try the next asset.
        verify_checksum(dest, asset, &sums)?;
        fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
        if !asset.ends_with("-gnu") || starts_here(dest, tag, cancel) {
            return Ok(());
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("téléchargement annulé".to_string());
        }
        fs::remove_file(dest).map_err(|e| e.to_string())?;
    }
    Err(format!(
        "la release {} ne contient aucun binaire utilisable ici ({})",
        tag,
        assets.join(", ")
    ))
}

pub fn self_update(tag: &str) -> Result<(), String> {
    let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("dossier exécutable introuvable")?;
    let tmp = dir.join(format!("disk-explorer-{}.tmp", std::process::id()));
    fetch_for_this_system(&download_base(), tag, &tmp, &AtomicBool::new(false))?;
    if let Err(e) = fs::rename(&tmp, &exe) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    eprintln!(
        "Mise à jour installée : relancez {} pour utiliser {}",
        program_name(),
        tag
    );
    Ok(())
}

pub fn current_platform() -> (&'static str, &'static str) {
    let goos = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let goarch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        "x86" => "386",
        "powerpc64" => "ppc64le",
        "loongarch64" => "loong64",
        other => other,
    };
    (goos, goarch)
}

pub fn update_available(current: &str) -> Option<String> {
    if current == "dev" || current.is_empty() || !current.starts_with('v') {
        return None;
    }
    let latest = latest_release().ok()?;
    if latest.is_empty() || !newer(&latest, current) {
        return None;
    }
    Some(latest)
}

pub fn can_self_update() -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let Some(dir) = exe.parent() else {
        return false;
    };
    let probe = dir.join(format!(".disk-explorer-write-test-{}", std::process::id()));
    match fs::File::create(&probe) {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(feature = "test-update-url")]
pub fn download_base() -> String {
    std::env::var("DISK_EXPLORER_UPDATE_BASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| REPO_URL.to_string())
}

#[cfg(not(feature = "test-update-url"))]
pub fn download_base() -> String {
    REPO_URL.to_string()
}

pub fn exe_dir() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    exe.parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "dossier exécutable introuvable".to_string())
}

/// Download and verify the release into `dir` (the running executable's
/// directory, so that `install` is a same-filesystem rename).
pub fn prefetch(
    base_url: &str,
    tag: &str,
    dir: &Path,
    cancel: &AtomicBool,
) -> Result<PathBuf, String> {
    let tmp = dir.join(format!(
        "disk-explorer-{}-{}.tmp",
        std::process::id(),
        crate::timeutil::now_unix_nanos()
    ));
    fetch_for_this_system(base_url, tag, &tmp, cancel)?;
    Ok(tmp)
}

/// Replace `exe` with the downloaded `file`, which is removed on failure.
pub fn install(file: &Path, exe: &Path) -> Result<(), String> {
    fs::set_permissions(file, fs::Permissions::from_mode(0o755))
        .and_then(|()| fs::rename(file, exe))
        .map_err(|e| {
            let _ = fs::remove_file(file);
            e.to_string()
        })
}

/// Files next to the executable, named by the Go bridge
/// (internal/updater/migrate.go): the Go binary it saved before installing
/// Rust, and the file that keeps this installation on Go after a rollback.
/// Rust updates never touch them.
pub const BACKUP_SUFFIX: &str = ".go-backup";
pub const HOLD_SUFFIX: &str = ".go-hold";

fn beside(exe: &Path, suffix: &str) -> PathBuf {
    let mut name = exe.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Put the saved Go binary back in place of `exe`, with a single rename.
/// Returns its version line and the hold file. Nothing changes on error.
pub fn rollback(exe: &Path) -> Result<(String, PathBuf), String> {
    let backup = beside(exe, BACKUP_SUFFIX);
    if !fs::symlink_metadata(&backup).is_ok_and(|m| m.is_file()) {
        return Err(format!(
            "aucune version Go sauvegardée ({} introuvable)",
            backup.display()
        ));
    }
    let version = run_cancellable(
        Command::new(&backup).arg("-version"),
        Duration::from_secs(5),
        &AtomicBool::new(false),
    )
    .ok()
    .filter(|o| o.status.success())
    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    .filter(|v| v.starts_with("disk-explorer ") || v.starts_with("dfwhy "))
    .ok_or_else(|| format!("la sauvegarde {} ne démarre pas", backup.display()))?;

    // The hold file comes first: Go must never run without it, or its next
    // update would bring Rust back.
    let hold = beside(exe, HOLD_SUFFIX);
    let created = !hold.exists();
    File::options()
        .create(true)
        .append(true)
        .open(&hold)
        .map_err(|e| format!("{} : {}", hold.display(), e))?;
    if let Err(e) = fs::rename(&backup, exe) {
        if created {
            let _ = fs::remove_file(&hold);
        }
        return Err(e.to_string());
    }
    Ok((version, hold))
}

#[cfg(feature = "test-update-url")]
fn api_url() -> String {
    std::env::var("DISK_EXPLORER_UPDATE_API")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| API_URL.to_string())
}

#[cfg(not(feature = "test-update-url"))]
fn api_url() -> String {
    API_URL.to_string()
}
