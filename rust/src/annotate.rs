#![allow(dead_code)]
use std::collections::HashMap;
use std::path::Path;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Annotation {
    pub label: String,
    pub cleanup: String,
    pub regen: bool,
}

impl Annotation {
    fn new(label: &str, cleanup: &str, regen: bool) -> Self {
        Self {
            label: label.to_string(),
            cleanup: cleanup.to_string(),
            regen,
        }
    }
}

pub struct Annotator {
    root: String,
    darwin: bool,
    cache: HashMap<(String, bool), Option<Annotation>>,
}

const DOCKER_ROOT: &str = "/var/lib/docker";
const PODMAN_ROOT: &str = "/var/lib/containers/storage";
const ROOTLESS_PODMAN: &str = ".local/share/containers/storage";
const KUBELET_PODS: &str = "/var/lib/kubelet/pods";

const MANAGED_ROOTS: &[&str] = &[
    DOCKER_ROOT,
    PODMAN_ROOT,
    "/var/lib/containerd",
    "/var/lib/rancher",
    KUBELET_PODS,
    "/nix/store",
    "/var/lib/flatpak",
    "/var/lib/snapd",
];

impl Annotator {
    pub fn new(root: &str) -> Self {
        Self {
            root: if root.is_empty() {
                "/".to_string()
            } else {
                root.trim_end_matches('/').to_string()
            },
            darwin: cfg!(target_os = "macos"),
            cache: HashMap::new(),
        }
    }

    pub fn lookup(&mut self, abs_path: &str, is_dir: bool) -> Option<Annotation> {
        let p = self.normalize(abs_path)?;
        let key = (p.clone(), is_dir);
        if let Some(hit) = self.cache.get(&key) {
            return hit.clone();
        }
        let res = self.evaluate(&p, is_dir);
        if self.cache.len() >= 8192 {
            self.cache.clear();
        }
        self.cache.insert(key, res.clone());
        res
    }

    fn normalize(&self, p: &str) -> Option<String> {
        if !p.starts_with('/') {
            return None;
        }
        let mut s = p.trim_end_matches('/').to_string();
        if s.is_empty() {
            s.push('/');
        }
        if self.darwin {
            for pref in ["/private/var", "/private/tmp", "/private/etc"] {
                if s == pref || s.starts_with(&format!("{}/", pref)) {
                    s = s["/private".len()..].to_string();
                    break;
                }
            }
        }
        Some(s)
    }

    fn host_path(&self, abs: &str) -> String {
        if self.root == "/" || self.root.is_empty() {
            abs.to_string()
        } else {
            format!("{}{}", self.root, abs)
        }
    }

    fn is_file(&self, abs: &str) -> bool {
        Path::new(&self.host_path(abs)).is_file()
    }

    fn evaluate(&self, p: &str, is_dir: bool) -> Option<Annotation> {
        let (dir, name) = match p.rfind('/') {
            Some(0) => ("/", &p[1..]),
            Some(i) => (&p[..i], &p[i + 1..]),
            None => ("", p),
        };
        if let Some(a) = self.match_containers(p, is_dir) {
            return Some(a);
        }
        if let Some(a) = self.match_system(p, dir, is_dir) {
            return Some(a);
        }
        if let Some(a) = self.match_rotated_log(p, name, is_dir) {
            return Some(a);
        }
        if let Some(a) = self.match_home(p, is_dir) {
            return Some(a);
        }
        self.match_dev_artifact(p, dir, name, is_dir)
    }

    fn match_containers(&self, p: &str, is_dir: bool) -> Option<Annotation> {
        // Docker
        if p == DOCKER_ROOT && is_dir {
            return Some(Annotation::new(
                "données Docker",
                "docker system df  puis  docker system prune",
                false,
            ));
        }
        if let Some(rest) = p.strip_prefix("/var/lib/docker/") {
            if is_dir {
                return match rest {
                    "overlay2" => Some(Annotation::new(
                        "couches overlay2 Docker",
                        "docker system df  puis  docker system prune",
                        false,
                    )),
                    "buildkit" => Some(Annotation::new(
                        "cache de build Docker",
                        "docker builder prune",
                        true,
                    )),
                    "containers" => Some(Annotation::new(
                        "conteneurs Docker (config et logs)",
                        "docker container prune  (conteneurs arrêtés)",
                        false,
                    )),
                    "volumes" => Some(Annotation::new(
                        "volumes Docker",
                        "docker volume ls -f dangling=true  (volumes orphelins)",
                        false,
                    )),
                    "image" => Some(Annotation::new(
                        "métadonnées des images Docker",
                        "docker image prune -a  (images inutilisées)",
                        false,
                    )),
                    _ => None,
                };
            }
        }
        // Podman / CRI-O
        if p == PODMAN_ROOT && is_dir {
            return Some(Annotation::new(
                "stockage podman / CRI-O",
                "podman system df  puis  podman system prune",
                false,
            ));
        }
        if p == "/var/lib/containers/storage/overlay" && is_dir {
            return Some(Annotation::new(
                "couches overlay podman",
                "podman system prune",
                false,
            ));
        }
        // Containerd
        if p == "/var/lib/containerd" && is_dir {
            return Some(Annotation::new(
                "données containerd",
                "crictl rmi --prune",
                false,
            ));
        }
        // Kubernetes
        if p == KUBELET_PODS && is_dir {
            return Some(Annotation::new("pods Kubernetes (kubelet)", "", false));
        }
        if p == "/var/log/pods" && is_dir {
            return Some(Annotation::new(
                "logs des pods Kubernetes",
                "kubectl logs / rotation kubelet",
                false,
            ));
        }
        None
    }

    fn match_system(&self, p: &str, dir: &str, is_dir: bool) -> Option<Annotation> {
        if is_dir {
            let hit = match p {
                "/var/log/journal" | "/run/log/journal" => Some(Annotation::new(
                    "journal systemd",
                    "journalctl --vacuum-size=500M",
                    false,
                )),
                "/var/log/audit" => Some(Annotation::new(
                    "logs auditd",
                    "réduire max_log_file / num_logs (auditd.conf)",
                    false,
                )),
                "/var/cache/apt/archives" => Some(Annotation::new(
                    "cache de paquets apt",
                    "apt-get clean",
                    true,
                )),
                "/var/cache/apt" => Some(Annotation::new("cache apt", "apt-get clean", true)),
                "/var/lib/apt/lists" => Some(Annotation::new(
                    "index des dépôts apt",
                    "régénéré par apt-get update",
                    true,
                )),
                "/var/cache/dnf" => Some(Annotation::new(
                    "cache de paquets dnf",
                    "dnf clean all",
                    true,
                )),
                "/var/cache/libdnf5" => Some(Annotation::new(
                    "cache de paquets dnf5",
                    "dnf clean all",
                    true,
                )),
                "/var/cache/yum" => Some(Annotation::new(
                    "cache de paquets yum",
                    "yum clean all",
                    true,
                )),
                "/var/cache/zypp" => Some(Annotation::new(
                    "cache de paquets zypper",
                    "zypper clean",
                    true,
                )),
                "/var/cache/pacman/pkg" => Some(Annotation::new(
                    "cache de paquets pacman",
                    "paccache -r",
                    true,
                )),
                "/var/lib/systemd/coredump" | "/var/crash" => Some(Annotation::new(
                    "core dumps",
                    "coredumpctl list ; supprimer les anciens dumps",
                    false,
                )),
                "/var/lib/snapd/snaps" => Some(Annotation::new(
                    "paquets snap (révisions)",
                    "snap set system refresh.retain=2",
                    false,
                )),
                "/nix/store" => Some(Annotation::new(
                    "store Nix",
                    "nix-collect-garbage -d",
                    false,
                )),
                "/var/lib/flatpak" => Some(Annotation::new(
                    "flatpak (applications et runtimes)",
                    "flatpak uninstall --unused",
                    false,
                )),
                "/tmp" | "/var/tmp" => Some(Annotation::new(
                    "fichiers temporaires",
                    "systemd-tmpfiles --clean",
                    false,
                )),
                _ => None,
            };
            if hit.is_some() {
                return hit;
            }
        }
        match dir {
            "/var/log/journal" | "/run/log/journal" => Some(Annotation::new(
                "journal systemd",
                "journalctl --vacuum-size=500M",
                false,
            )),
            "/var/lib/systemd/coredump" | "/var/crash" => Some(Annotation::new(
                "core dump",
                "coredumpctl list ; supprimer les anciens dumps",
                false,
            )),
            _ => None,
        }
    }

    fn match_rotated_log(&self, p: &str, name: &str, is_dir: bool) -> Option<Annotation> {
        if is_dir || !p.starts_with("/var/log/") || !is_rotated_log_name(name) {
            return None;
        }
        Some(Annotation::new(
            "log archivé (rotation)",
            "vérifier logrotate ; supprimable si plus utile",
            false,
        ))
    }

    fn match_home(&self, p: &str, is_dir: bool) -> Option<Annotation> {
        if !is_dir {
            return None;
        }
        let rel = split_home(p)?;
        match rel {
            ".cache" => Some(Annotation::new("cache utilisateur", "", true)),
            ".cache/go-build" => Some(Annotation::new(
                "cache de build Go",
                "go clean -cache",
                true,
            )),
            ".cache/pip" => Some(Annotation::new("cache pip", "pip cache purge", true)),
            ".npm/_cacache" => Some(Annotation::new(
                "cache npm",
                "npm cache clean --force",
                true,
            )),
            ".gradle/caches" => Some(Annotation::new("cache Gradle", "", true)),
            ".m2/repository" => Some(Annotation::new("dépôt Maven local", "", true)),
            "go/pkg/mod" => Some(Annotation::new(
                "cache de modules Go",
                "go clean -modcache",
                true,
            )),
            ".cargo/registry" => Some(Annotation::new("registre Cargo (cache)", "", true)),
            "Library/Caches" => Some(Annotation::new("cache utilisateur (macOS)", "", true)),
            ".local/share/Trash" => Some(Annotation::new("corbeille", "vider la corbeille", false)),
            ".local/share/flatpak" => Some(Annotation::new(
                "flatpak utilisateur",
                "flatpak uninstall --user --unused",
                false,
            )),
            _ => None,
        }
    }

    fn in_managed_storage(&self, p: &str) -> bool {
        for r in MANAGED_ROOTS {
            if within(p, r) {
                return true;
            }
        }
        if let Some(rel) = split_home(p) {
            if within(rel, ROOTLESS_PODMAN) {
                return true;
            }
        }
        false
    }

    fn match_dev_artifact(
        &self,
        p: &str,
        dir: &str,
        name: &str,
        is_dir: bool,
    ) -> Option<Annotation> {
        if !is_dir {
            return None;
        }
        let (marker, inside, ann) = match name {
            "node_modules" => (
                Some("package.json"),
                false,
                Annotation::new("dépendances npm", "npm ci pour reconstruire", true),
            ),
            "target" => (
                Some("Cargo.toml"),
                false,
                Annotation::new("build Rust", "cargo clean", true),
            ),
            "__pycache__" => (
                None,
                false,
                Annotation::new("cache bytecode Python", "", true),
            ),
            ".venv" | "venv" => (
                Some("pyvenv.cfg"),
                true,
                Annotation::new("virtualenv Python", "", true),
            ),
            _ => return None,
        };
        if self.in_managed_storage(p) {
            return None;
        }
        if let Some(m) = marker {
            let base = if inside { p } else { dir };
            let check = if base == "/" {
                format!("/{}", m)
            } else {
                format!("{}/{}", base, m)
            };
            if !self.is_file(&check) {
                return None;
            }
        }
        Some(ann)
    }
}

fn within(p: &str, root: &str) -> bool {
    p == root || (p.len() > root.len() && p.starts_with(root) && p.as_bytes()[root.len()] == b'/')
}

fn split_home(p: &str) -> Option<&str> {
    if let Some(rest) = p.strip_prefix("/root/") {
        return Some(rest);
    }
    for pref in ["/home/", "/Users/", "/var/home/"] {
        if let Some(rest) = p.strip_prefix(pref) {
            if let Some((_, rel)) = rest.split_once('/') {
                if !rel.is_empty() {
                    return Some(rel);
                }
            }
        }
    }
    None
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_rotated_log_name(name: &str) -> bool {
    for ext in [".gz", ".xz", ".zst", ".bz2", ".old"] {
        if name.len() > ext.len() && name.ends_with(ext) {
            return true;
        }
    }
    if let Some(i) = name.rfind('.') {
        if i > 0 && is_digits(&name[i + 1..]) {
            return true;
        }
    }
    if let Some(i) = name.rfind('-') {
        if i > 0 {
            let d = &name[i + 1..];
            if (d.len() == 8 || d.len() == 10)
                && is_digits(d)
                && (d.starts_with("19") || d.starts_with("20"))
            {
                return true;
            }
        }
    }
    false
}
