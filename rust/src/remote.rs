use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::export_ncdu::{self, Meta};
use crate::scanner::Tree;
use crate::updater;

const EXIT_SETUP: i32 = 125;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub path: String,
}

impl Target {
    pub fn display(&self) -> String {
        format!("{}:{}", self.host, self.path)
    }
}

fn is_valid_host(host: &str) -> bool {
    let mut chars = host.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphanumeric() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '@' | '-'))
}

pub fn check_remote_arg(s: &str) -> Result<(), String> {
    for c in s.chars() {
        if (c as u32) < 0x20 || c as u32 == 0x7f || matches!(c, '\'' | '"' | '`' | '$' | '\\') {
            return Err(format!(
                "{:?} : caractère non pris en charge dans un chemin distant",
                s
            ));
        }
    }
    Ok(())
}

/// Clean an absolute POSIX path the same way Go's filepath.Clean does.
fn clean_posix_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Parse "[user@]host[:/path]".
pub fn parse_target(s: &str) -> Result<Target, String> {
    let (host, path) = match s.find(':') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, "/"),
    };
    if !is_valid_host(host) {
        return Err(format!(
            "hôte invalide {:?} (attendu : [utilisateur@]hôte[:/chemin])",
            host
        ));
    }
    let path = if path.is_empty() { "/" } else { path };
    if !path.starts_with('/') {
        return Err(format!("{} : le chemin distant doit être absolu", s));
    }
    check_remote_arg(path)?;
    Ok(Target {
        host: host.to_string(),
        path: clean_posix_path(path),
    })
}

pub struct Options {
    pub ssh_opts: Vec<String>,
    pub sudo: bool,
    pub mode: String,
    pub excludes: Vec<String>,
    pub timeout: Duration,
    pub version: String,
    pub binary: String,
    pub cache_dir: String,
}

#[allow(dead_code)]
pub struct RemoteResult {
    pub target: Target,
    pub tree: Tree,
    pub meta: Meta,
    pub partial: bool,
    pub platform: String,
    pub elapsed: Duration,
}

impl Options {
    fn ssh_args(&self, ctl_path: &str) -> Vec<String> {
        let secs = if self.timeout.is_zero() {
            10
        } else {
            self.timeout.as_secs().max(1)
        };
        let mut args = vec![
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            format!("ConnectTimeout={}", secs),
            "-o".to_string(),
            "ServerAliveInterval=15".to_string(),
        ];
        if !ctl_path.is_empty() {
            args.push("-o".to_string());
            args.push("ControlMaster=auto".to_string());
            args.push("-o".to_string());
            args.push(format!("ControlPath={}", ctl_path));
            args.push("-o".to_string());
            args.push("ControlPersist=60".to_string());
        }
        args.extend(self.ssh_opts.iter().cloned());
        args
    }
}

pub fn platform_from_uname(s: &str) -> Result<(String, String), String> {
    let f: Vec<&str> = s.split_whitespace().collect();
    if f.len() != 2 {
        return Err(format!("réponse inattendue de uname : {:?}", s));
    }
    let goos = match f[0] {
        "Linux" => "linux",
        "Darwin" => "darwin",
        other => return Err(format!("système distant non pris en charge : {}", other)),
    };
    let goarch = match f[1] {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        "i386" | "i486" | "i586" | "i686" | "x86" => "386",
        m if m.starts_with("armv") || m == "arm" => "arm",
        "riscv64" => "riscv64",
        "ppc64le" => "ppc64le",
        "s390x" => "s390x",
        "loongarch64" => "loong64",
        "mips" => "mips",
        "mipsel" | "mipsle" => "mipsle",
        "mips64" => "mips64",
        "mips64el" | "mips64le" => "mips64le",
        other => {
            return Err(format!(
                "architecture distante non prise en charge : {}",
                other
            ))
        }
    };
    Ok((goos.to_string(), goarch.to_string()))
}

fn first_line(s: &str) -> &str {
    match s.find('\n') {
        Some(i) => &s[..i],
        None => s,
    }
}

fn probe(host: &str, ssh_base: &[String]) -> Result<(String, String), String> {
    let mut cmd = Command::new("ssh");
    cmd.args(ssh_base).arg("--").arg(host).arg("uname -sm");
    let out = cmd
        .output()
        .map_err(|e| format!("{} : connexion SSH impossible : {}", host, e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let msg = stderr.trim();
        let shown = if msg.is_empty() {
            format!("exit status {}", out.status.code().unwrap_or(-1))
        } else {
            first_line(msg).to_string()
        };
        return Err(format!("{} : connexion SSH impossible : {}", host, shown));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    platform_from_uname(stdout.trim())
}

fn user_cache_dir() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg));
        }
    }
    let home = std::env::var("HOME").map_err(|_| "HOME non défini".to_string())?;
    Ok(PathBuf::from(home).join(".cache"))
}

fn binary_for<F>(goos: &str, goarch: &str, o: &Options, status: &F) -> Result<PathBuf, String>
where
    F: Fn(&str),
{
    let own_exe = || std::env::current_exe().map_err(|e| e.to_string());
    let same_platform = (goos, goarch) == updater::current_platform();
    if same_platform && can_send_own_exe(cfg!(target_env = "gnu"), &o.version) {
        return own_exe();
    }
    match static_binary(goos, goarch, o, status) {
        Err(e) if same_platform => {
            status(&format!(
                "{} ; envoi du binaire local, qui exige glibc sur l'hôte",
                e
            ));
            own_exe()
        }
        res => res,
    }
}

/// The host may be Alpine or have an older glibc: a released glibc build sends
/// the static binary instead of itself. A development build has no release to
/// download it from.
pub(crate) fn can_send_own_exe(glibc_build: bool, version: &str) -> bool {
    !glibc_build || !updater::is_valid_release_tag(version)
}

/// Static binary of this release, from the cache or downloaded.
fn static_binary<F>(goos: &str, goarch: &str, o: &Options, status: &F) -> Result<PathBuf, String>
where
    F: Fn(&str),
{
    if !o.version.starts_with('v') {
        return Err(format!(
            "l'hôte est en {}/{} : une version de développement ne peut pas télécharger ce binaire ; compilez-le (GOOS={} GOARCH={} CGO_ENABLED=0 go build ./cmd/disk-explorer) et passez-le avec --ssh-binary",
            goos, goarch, goos, goarch
        ));
    }
    let dir = if !o.cache_dir.is_empty() {
        PathBuf::from(&o.cache_dir)
    } else {
        user_cache_dir()?
            .join("disk-explorer")
            .join("bin")
            .join(&o.version)
    };
    // Same cache directory as Go, hence the Rust-specific file name.
    let path = dir.join(updater::asset_name(goos, goarch));
    if let Ok(meta) = fs::metadata(&path) {
        if meta.is_file() && meta.len() > 0 {
            return Ok(path);
        }
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    status(&format!(
        "téléchargement du binaire {}/{} ({})…",
        goos, goarch, o.version
    ));
    let tmp = PathBuf::from(format!("{}.tmp", path.display()));
    updater::fetch_binary(&updater::download_base(), &o.version, goos, goarch, &tmp)
        .map_err(|e| format!("binaire {}/{} : {}", goos, goarch, e))?;
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(e.to_string());
    }
    Ok(path)
}

fn remote_command(t: &Target, o: &Options) -> String {
    let mut args = vec![
        "--export".to_string(),
        "-".to_string(),
        "--no-snapshot".to_string(),
    ];
    if !o.mode.is_empty() {
        args.push("--mode".to_string());
        args.push(o.mode.clone());
    }
    for ex in &o.excludes {
        args.push("--exclude".to_string());
        args.push(ex.clone());
    }
    args.push("--".to_string());
    args.push(t.path.clone());
    let quoted: Vec<String> = args.iter().map(|a| format!("\"{}\"", a)).collect();
    let mut run = format!("\"$d/de\" {}", quoted.join(" "));
    if o.sudo {
        run = format!("sudo -n {}", run);
    }
    let script = [
        "umask 077".to_string(),
        "src=".to_string(),
        "for base in \"${TMPDIR:-/tmp}\" /var/tmp /dev/shm \"$HOME\"; do".to_string(),
        "  d=$(mktemp -d \"$base/disk-explorer.XXXXXX\" 2>/dev/null) || continue".to_string(),
        "  if [ -z \"$src\" ]; then cat > \"$d/de\" || { rm -rf \"$d\"; exit 125; }; src=\"$d/de\";".to_string(),
        "  else cp \"$src\" \"$d/de\" 2>/dev/null || { rm -rf \"$d\"; continue; }; fi".to_string(),
        "  chmod 700 \"$d/de\"".to_string(),
        "  if \"$d/de\" --version >/dev/null 2>&1; then".to_string(),
        "    if [ \"$src\" != \"$d/de\" ]; then rm -rf \"${src%/de}\"; fi".to_string(),
        "    trap \"rm -rf $d; exit 129\" HUP INT TERM".to_string(),
        format!("    {} </dev/null; rc=$?", run),
        "    rm -rf \"$d\"; exit $rc".to_string(),
        "  fi".to_string(),
        "  if [ \"$src\" != \"$d/de\" ]; then rm -rf \"$d\"; fi".to_string(),
        "done".to_string(),
        "if [ -n \"$src\" ]; then rm -rf \"${src%/de}\"; fi".to_string(),
        "echo \"disk-explorer : aucun dossier temporaire exécutable (noexec ?) ni mktemp\" >&2".to_string(),
        "exit 125".to_string(),
    ]
    .join("\n");
    format!("sh -c '{}'", script)
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_temp_ctl_dir() -> io::Result<PathBuf> {
    let base = std::env::temp_dir();
    let pid = std::process::id();
    for attempt in 0u64..1000 {
        let ns = crate::timeutil::now_unix_nanos().wrapping_add(attempt as i128);
        let p = base.join(format!("disk-explorer-ssh-{}-{}", pid, ns));
        match fs::create_dir(&p) {
            Ok(()) => return Ok(p),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "impossible de créer un dossier temporaire SSH",
    ))
}

pub fn scan<F>(t: &Target, o: &Options, status: F) -> Result<RemoteResult, String>
where
    F: Fn(&str),
{
    let start = Instant::now();
    for ex in &o.excludes {
        check_remote_arg(ex)?;
    }
    if !o.mode.is_empty() && o.mode != "global" && o.mode != "partition" {
        return Err(format!("mode invalide {:?}", o.mode));
    }

    let ctl_dir = make_temp_ctl_dir().map_err(|e| e.to_string())?;
    let _guard = TempDirGuard(ctl_dir.clone());
    let ctl_path = ctl_dir.join("c");
    let ssh_base = o.ssh_args(&ctl_path.to_string_lossy());

    struct CtlExit {
        ssh_base: Vec<String>,
        host: String,
    }
    impl Drop for CtlExit {
        fn drop(&mut self) {
            let _ = Command::new("ssh")
                .args(&self.ssh_base)
                .arg("-O")
                .arg("exit")
                .arg(&self.host)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ctl_exit = CtlExit {
        ssh_base: ssh_base.clone(),
        host: t.host.clone(),
    };

    status(&format!("{} : connexion…", t.host));
    let (goos, goarch) = probe(&t.host, &ssh_base)?;
    let platform = format!("{}/{}", goos, goarch);

    let bin: PathBuf = if !o.binary.is_empty() {
        PathBuf::from(&o.binary)
    } else {
        binary_for(&goos, &goarch, o, &status)?
    };
    let bin_file = File::open(&bin).map_err(|e| e.to_string())?;
    if let Ok(meta) = bin_file.metadata() {
        let mib = (meta.len() as f64) / ((1u64 << 20) as f64);
        status(&format!(
            "{} ({}) : envoi du binaire ({:.1} MiB) puis scan de {}…",
            t.host, platform, mib, t.path
        ));
    }

    let mut child = Command::new("ssh")
        .args(&ssh_base)
        .arg("--")
        .arg(&t.host)
        .arg(remote_command(t, o))
        .stdin(Stdio::from(bin_file))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("ssh : {}", e))?;

    let mut child_stderr = child.stderr.take().unwrap();
    let stderr_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut limited = (&mut child_stderr).take(64 << 10);
        let _ = limited.read_to_end(&mut buf);
        let _ = io::copy(&mut child_stderr, &mut io::sink());
        buf
    });

    let mut child_stdout = child.stdout.take().unwrap();
    let read_res = {
        let mut br = BufReader::with_capacity(1 << 20, &mut child_stdout);
        export_ncdu::read_ncdu(&mut br)
    };
    let _ = io::copy(&mut child_stdout, &mut io::sink());
    let wait_status = child.wait().map_err(|e| format!("{} : {}", t.host, e))?;
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stderr_str = String::from_utf8_lossy(&stderr_bytes);
    let msg = stderr_str.trim();

    let code = wait_status.code().unwrap_or(-1);
    if code == 255 {
        return Err(format!(
            "{} : connexion SSH impossible : {}",
            t.host,
            first_line(msg)
        ));
    }
    if code == EXIT_SETUP {
        return Err(format!(
            "{} : préparation distante impossible : {}",
            t.host,
            first_line(msg)
        ));
    }
    if code != 0 && code != 2 {
        let shown = if msg.is_empty() {
            format!("code de sortie {}", code)
        } else {
            first_line(msg).to_string()
        };
        return Err(format!("{} : échec du scan distant : {}", t.host, shown));
    }

    let (tree, mut meta) = match read_res {
        Ok(v) => v,
        Err(e) => {
            return Err(format!(
                "{} : réponse illisible : {} {}",
                t.host,
                e,
                first_line(msg)
            ));
        }
    };
    if meta.host.is_empty() {
        meta.host = t.host.clone();
    }
    Ok(RemoteResult {
        target: t.clone(),
        tree,
        meta,
        partial: code == 2,
        platform,
        elapsed: start.elapsed(),
    })
}

/// Parse a Go-style duration string like "10s", "1m30s", "500ms", or plain seconds.
pub fn parse_duration(s: &str) -> Result<Duration, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err(format!("durée invalide {:?}", s));
    }
    if let Ok(secs) = s.parse::<u64>() {
        return Ok(Duration::from_secs(secs));
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut total_ms: u64 = 0;
    while i < bytes.len() {
        let num_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
            i += 1;
        }
        if i == num_start {
            return Err(format!("durée invalide {:?}", s));
        }
        let val: f64 = s[num_start..i]
            .parse()
            .map_err(|_| format!("durée invalide {:?}", s))?;
        let unit_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_digit() {
            i += 1;
        }
        let mult_ms: f64 = match &s[unit_start..i] {
            "ms" => 1.0,
            "s" => 1000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            _ => return Err(format!("durée invalide {:?}", s)),
        };
        total_ms = total_ms.saturating_add((val * mult_ms) as u64);
    }
    Ok(Duration::from_millis(total_ms))
}
