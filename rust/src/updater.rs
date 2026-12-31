#![allow(dead_code)]
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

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

fn current_goos() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else {
        std::env::consts::OS
    }
}

fn current_goarch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "x86" => "386",
        "aarch64" => "arm64",
        "arm" => "arm",
        "loongarch64" => "loong64",
        "powerpc64" => "ppc64le",
        "riscv64" => "riscv64",
        "s390x" => "s390x",
        other => other,
    }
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

pub fn fetch_binary(base_url: &str, tag: &str, goos: &str, goarch: &str, dest: &Path) -> Result<(), String> {
    if !is_valid_release_tag(tag) {
        return Err(format!("tag de release invalide : {:?}", tag));
    }
    let asset = format!("disk-explorer-{}-{}", goos, goarch);
    let sums_url = format!("{}/releases/download/{}/SHA256SUMS", base_url, tag);
    let bin_url = format!("{}/releases/download/{}/{}", base_url, tag, asset);

    let sums_out = Command::new("curl")
        .args(["-fsSL", "--max-time", "10", "-A", "disk-explorer", &sums_url])
        .output()
        .map_err(|e| format!("échec téléchargement SHA256SUMS : {}", e))?;
    if !sums_out.status.success() {
        return Err(format!(
            "SHA256SUMS introuvable pour {} ({})",
            tag,
            String::from_utf8_lossy(&sums_out.stderr).trim()
        ));
    }
    let sums = String::from_utf8_lossy(&sums_out.stdout);

    let bin_status = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "120",
            "-A",
            "disk-explorer",
            "-o",
            dest.to_str().ok_or("chemin destination invalide")?,
            &bin_url,
        ])
        .status()
        .map_err(|e| format!("échec téléchargement binaire : {}", e))?;
    if !bin_status.success() {
        let _ = fs::remove_file(dest);
        return Err(format!("téléchargement échoué pour {}", bin_url));
    }

    if let Err(e) = verify_checksum(dest, &asset, &sums) {
        let _ = fs::remove_file(dest);
        return Err(e);
    }
    fs::set_permissions(dest, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    Ok(())
}

pub fn self_update(tag: &str) -> Result<(), String> {
    let exe: PathBuf = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("dossier exécutable introuvable")?;
    let tmp = dir.join(format!("disk-explorer-{}.tmp", std::process::id()));
    fetch_binary(REPO_URL, tag, current_goos(), current_goarch(), &tmp)?;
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
fn download_base() -> String {
    std::env::var("DISK_EXPLORER_UPDATE_BASE")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| REPO_URL.to_string())
}

#[cfg(not(feature = "test-update-url"))]
fn download_base() -> String {
    REPO_URL.to_string()
}

/// Download and verify the release next to the running executable.
pub fn prefetch(tag: &str) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let dir = exe.parent().ok_or("dossier exécutable introuvable")?;
    let tmp = dir.join(format!(
        "disk-explorer-{}-{}.tmp",
        std::process::id(),
        crate::timeutil::now_unix_nanos()
    ));
    let (goos, goarch) = current_platform();
    fetch_binary(&download_base(), tag, goos, goarch, &tmp)?;
    Ok(tmp)
}

pub fn install(file: &Path, exe: &Path) -> Result<(), String> {
    fs::set_permissions(file, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    fs::rename(file, &exe).map_err(|e| e.to_string())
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
