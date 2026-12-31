#![allow(dead_code)]
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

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

/// Release asset of the Rust build. `disk-explorer-<os>-<arch>` is the Go
/// binary: using that name here would replace Rust with Go.
pub fn asset_name(goos: &str, goarch: &str) -> String {
    format!("disk-explorer-rust-{}-{}", goos, goarch)
}

/// Run curl, killing it as soon as `cancel` is set. Only for small stdout
/// (SHA256SUMS): the pipe is read once curl has exited.
fn run_curl(args: &[&str], cancel: &AtomicBool) -> Result<Output, String> {
    let mut child = Command::new("curl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl introuvable ou échec : {}", e))?;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("téléchargement annulé".to_string());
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

pub fn fetch_binary(base_url: &str, tag: &str, goos: &str, goarch: &str, dest: &Path) -> Result<(), String> {
    fetch_binary_cancellable(base_url, tag, goos, goarch, dest, &AtomicBool::new(false))
}

/// `dest` never survives an error or a cancellation.
fn fetch_binary_cancellable(
    base_url: &str,
    tag: &str,
    goos: &str,
    goarch: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let res = download_verified(base_url, tag, goos, goarch, dest, cancel);
    if res.is_err() {
        let _ = fs::remove_file(dest);
    }
    res
}

fn download_verified(
    base_url: &str,
    tag: &str,
    goos: &str,
    goarch: &str,
    dest: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if !is_valid_release_tag(tag) {
        return Err(format!("tag de release invalide : {:?}", tag));
    }
    let asset = asset_name(goos, goarch);
    let sums_url = format!("{}/releases/download/{}/SHA256SUMS", base_url, tag);
    let bin_url = format!("{}/releases/download/{}/{}", base_url, tag, asset);

    let sums_out = run_curl(&["-fsSL", "--max-time", "10", "-A", "disk-explorer", &sums_url], cancel)?;
    if !sums_out.status.success() {
        return Err(format!(
            "SHA256SUMS introuvable pour {} ({})",
            tag,
            String::from_utf8_lossy(&sums_out.stderr).trim()
        ));
    }
    let sums = String::from_utf8_lossy(&sums_out.stdout);
    if !sums.lines().any(|l| l.split_whitespace().nth(1) == Some(asset.as_str())) {
        return Err(format!("la release {} ne contient pas {}", tag, asset));
    }

    let dest_str = dest.to_str().ok_or("chemin destination invalide")?;
    let bin_out = run_curl(
        &["-fsSL", "--max-time", "120", "-A", "disk-explorer", "-o", dest_str, &bin_url],
        cancel,
    )?;
    if !bin_out.status.success() {
        return Err(format!(
            "téléchargement échoué pour {} ({})",
            bin_url,
            String::from_utf8_lossy(&bin_out.stderr).trim()
        ));
    }
    verify_checksum(dest, &asset, &sums)?;
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

pub fn self_update(tag: &str) -> Result<(), String> {
    let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("dossier exécutable introuvable")?;
    let tmp = dir.join(format!("disk-explorer-{}.tmp", std::process::id()));
    let (goos, goarch) = current_platform();
    fetch_binary(&download_base(), tag, goos, goarch, &tmp)?;
    if let Err(e) = fs::rename(&tmp, &exe) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    eprintln!("Mise à jour installée : relancez disk-explorer pour utiliser {}", tag);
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
    let Ok(exe) = std::env::current_exe() else { return false };
    let Some(dir) = exe.parent() else { return false };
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
pub fn prefetch(base_url: &str, tag: &str, dir: &Path, cancel: &AtomicBool) -> Result<PathBuf, String> {
    let tmp = dir.join(format!(
        "disk-explorer-{}-{}.tmp",
        std::process::id(),
        crate::timeutil::now_unix_nanos()
    ));
    let (goos, goarch) = current_platform();
    fetch_binary_cancellable(base_url, tag, goos, goarch, &tmp, cancel)?;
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
