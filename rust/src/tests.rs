use crate::display::{self, DiskInfo, SummaryData};
use crate::export_ncdu::{self, Meta, NcduError};
use crate::export_prom::{self, PromOptions};
use crate::scanner::{self, ScanOptions};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("de_rs_test_{}_{}", tag, std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    p
}

#[test]
fn test_scan_hardlinks_symlinks_perms() {
    let root = temp_dir("basic");
    fs::create_dir_all(root.join("sub")).unwrap();
    fs::write(root.join("a.bin"), vec![b'x'; 8192]).unwrap();
    fs::hard_link(root.join("a.bin"), root.join("sub/a_link.bin")).unwrap();
    std::os::unix::fs::symlink(root.join("a.bin"), root.join("sym_ok")).unwrap();
    std::os::unix::fs::symlink("/does/not/exist", root.join("sym_broken")).unwrap();
    std::os::unix::fs::symlink(&root, root.join("sub/sym_loop")).unwrap();

    let no_read = root.join("no_read");
    fs::create_dir_all(&no_read).unwrap();
    fs::write(no_read.join("hidden.txt"), vec![b'z'; 4096]).unwrap();
    fs::set_permissions(&no_read, fs::Permissions::from_mode(0o000)).unwrap();

    let opts = ScanOptions { same_device: false, excludes: vec![], workers: 2 };
    let res = scanner::scan(root.to_str().unwrap().as_bytes(), &opts).unwrap();
    // Cleanup permissions before assertions so temp dir can always be deleted
    fs::set_permissions(&no_read, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(res.error_count, 1);
    assert_eq!(res.errors.len(), 1);
    // Hardlink counted only once: a.bin (8192) vs sub/a_link.bin (0)
    assert!(res.tree.node(res.tree.root).incomplete());

    // Round-trip ncdu export + import
    let mut buf = Vec::new();
    export_ncdu::write_ncdu(&mut buf, &res.tree, Meta { timestamp: 1700000000, ..Meta::default() }).unwrap();
    let (imp_tree, imp_meta) = export_ncdu::read_ncdu(&buf[..]).unwrap();
    assert_eq!(imp_meta.timestamp, 1700000000);
    assert_eq!(imp_tree.node(imp_tree.root).size, res.tree.node(res.tree.root).size);
    assert_eq!(imp_tree.node(imp_tree.root).file_count, res.tree.node(res.tree.root).file_count);

    // Prometheus export
    let mut prom = Vec::new();
    let mut labels = BTreeMap::new();
    labels.insert("host".to_string(), "testhost".to_string());
    export_prom::write_prom(&mut prom, &res.tree, &PromOptions { max_depth: 2, min_bytes: -1, labels, timestamp: 1700000000 }).unwrap();
    let prom_s = String::from_utf8(prom).unwrap();
    assert!(prom_s.contains("disk_explorer_directory_bytes{host=\"testhost\",path=\""));
    assert!(prom_s.contains("disk_explorer_scan_timestamp_seconds{host=\"testhost\"} 1700000000"));

    // Summary & JSON & Tree
    let mut out = Vec::new();
    let sdata = SummaryData {
        tree: &res.tree,
        top_files: &res.top_files,
        disk: DiskInfo::default(),
        top_n: 10,
        error_count: res.error_count,
        errors: &res.errors,
        recent: 0,
        pinned: &res.pinned,
        growth: &[],
        since: 0,
        now: 1700000000,
        annotate: false,
    };
    display::summary(&mut out, &sdata).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("SCAN INCOMPLET"));
    let mut jout = Vec::new();
    display::summary_json(&mut jout, &sdata).unwrap();
    assert!(String::from_utf8(jout).unwrap().contains("\"incomplete\": true"));
    let mut tout = Vec::new();
    display::tree_view(&mut tout, &res.tree, 3).unwrap();
    assert!(String::from_utf8(tout).unwrap().contains("TREE SIZE VIEW"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn test_ncdu_error_cases() {
    assert!(matches!(export_ncdu::read_ncdu(&b""[..]), Err(NcduError::TruncatedEmpty)));
    assert!(matches!(export_ncdu::read_ncdu(&b"[1,2,{\"progname\":\"x\"},[{\"name\":\"/\""[..]), Err(NcduError::TruncatedAt(_))));
    assert!(matches!(export_ncdu::read_ncdu(&b"\xbfncduEX1abc"[..]), Err(NcduError::Format(_))));
    assert!(matches!(export_ncdu::read_ncdu(&b"[2,0,{},[{\"name\":\"/\"}]]"[..]), Err(NcduError::UnsupportedVersion(_))));
    assert!(matches!(export_ncdu::read_ncdu(&b"[1,2,{},[{\"name\":\"/\"}]] extra"[..]), Err(NcduError::Format(_))));
}


#[test]
fn test_reconcile_lines_branches() {
    use crate::reconcile::{self, DeletedFile, FsInfo};

    let fs = FsInfo {
        mount_point: "/var".to_string(),
        source: "/dev/sda1".to_string(),
        fs_type: "ext4".to_string(),
        dev: 1,
        total: 100 << 30,
        used: 50 << 30,
        avail: 45 << 30,
        reserved: 5 << 30,
        inodes: 1000,
        inodes_free: 50, // 95% used -> inode warning
    };
    let del = vec![DeletedFile {
        pid: 1234,
        comm: "java".to_string(),
        fd: 7,
        holders: 3,
        path: "/var/log/app.log".to_string(),
        size: 10 << 30,
        dev: 1,
        ino: 99,
    }];
    let rep = reconcile::build(fs, 30 << 30, true, 2, del, 1);
    let out = reconcile::lines(&rep, 10).join("\n");
    assert!(out.contains("Système de fichiers : /var (ext4, /dev/sda1)"));
    assert!(out.contains("fichiers supprimés mais encore ouverts (1)"));
    assert!(out.contains("java (pid 1234, fd 7, +2 autres)"));
    assert!(out.contains("truncate -s 0 /proc/1234/fd/7"));
    assert!(out.contains("mount --bind /var /mnt"));
    assert!(out.contains("2 dossiers illisibles"));
    assert!(out.contains("1 processus non inspecté"));
    assert!(out.contains("Inodes : 95 % utilisés (50 libres)"));
    assert!(out.contains("Réservé root : 5.0 GiB (5 % — invisible"));

    // Negative gap + !covers + btrfs hint
    let fs_btrfs = FsInfo {
        mount_point: "/data".to_string(),
        source: "/dev/sdb1".to_string(),
        fs_type: "btrfs".to_string(),
        dev: 2,
        total: 100 << 30,
        used: 20 << 30,
        avail: 75 << 30,
        reserved: 5 << 30,
        inodes: 0,
        inodes_free: 0,
    };
    let rep_neg = reconcile::build(fs_btrfs.clone(), 25 << 30, true, 0, vec![], 0);
    let out_neg = reconcile::lines(&rep_neg, 10).join("\n");
    assert!(out_neg.contains("Le scan trouve 5.0 GiB de plus que df"));
    assert!(out_neg.contains("Libre mais non disponible : 5.0 GiB (estimation btrfs"));

    let rep_uncov = reconcile::build(fs_btrfs, 10 << 30, false, 1, vec![], 0);
    let out_uncov = reconcile::lines(&rep_uncov, 10).join("\n");
    assert!(out_uncov.contains("Écart non calculable"));
    assert!(out_uncov.contains("1 dossier illisible"));
}

#[test]
fn test_snapshot_roundtrip_and_growth() {
    use crate::snapshot::{Snapshot, Store};
    let root = temp_dir("snap");
    let state = temp_dir("snap_state");
    fs::create_dir_all(root.join("logs")).unwrap();
    fs::write(root.join("logs/a.log"), vec![0u8; 2 << 20]).unwrap();

    let opts = ScanOptions { same_device: false, excludes: vec![], workers: 1 };
    let r1 = scanner::scan(root.to_str().unwrap().as_bytes(), &opts).unwrap();
    let store = Store { dir: state.join("snapshots") };
    let s1 = Snapshot::from_tree(&r1.tree, root.to_str().unwrap(), "global", 2, 1700000000);
    store.save(&s1).unwrap();

    // Grow logs/b.log by 3 MiB
    fs::write(root.join("logs/b.log"), vec![0u8; 3 << 20]).unwrap();
    let r2 = scanner::scan(root.to_str().unwrap().as_bytes(), &opts).unwrap();
    let prev = store.latest(root.to_str().unwrap(), "global").unwrap();
    let growth = prev.top_growth(&r2.tree, 10);
    assert_eq!(growth.len(), 1);
    assert_eq!(growth[0].path, b"logs/b.log");
    assert!(growth[0].delta >= (3 << 20));
    assert!(!growth[0].exact);

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn test_updater_semver_and_checksum() {
    use crate::updater;
    assert!(updater::is_valid_release_tag("v2.3.0"));
    assert!(updater::is_valid_release_tag("v2.3.0-rc.1"));
    assert!(!updater::is_valid_release_tag("dev"));
    assert!(!updater::is_valid_release_tag("v2.3.0/../../etc"));
    assert!(updater::newer("v2.4.0", "v2.3.0"));
    assert!(updater::newer("v2.3.0", "v2.3.0-rc.1"));
    assert!(!updater::newer("v2.3.0", "v2.3.0"));
    assert!(!updater::newer("v2.3.0", "dev"));

    let root = temp_dir("upd");
    let f = root.join("bin");
    fs::write(&f, b"hello").unwrap();
    // sha256("hello") = 2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824
    let sums = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824  disk-explorer-linux-amd64\n";
    assert!(updater::verify_checksum(&f, "disk-explorer-linux-amd64", sums).is_ok());
    assert!(updater::verify_checksum(&f, "other", sums).is_err());
    let _ = fs::remove_dir_all(&root);
}

/// A release that only carries the Go binary must never replace the Rust one.
#[test]
fn updater_never_installs_the_go_asset() {
    use crate::updater;
    use sha2::{Digest, Sha256};
    let root = temp_dir("asset");
    let rel = root.join("releases/download/v9.9.9");
    fs::create_dir_all(&rel).unwrap();
    let sum = |b: &[u8]| -> String { Sha256::digest(b).iter().map(|x| format!("{:02x}", x)).collect() };
    let go_line = format!("{}  disk-explorer-linux-amd64\n", sum(b"go"));
    fs::write(rel.join("disk-explorer-linux-amd64"), b"go").unwrap();
    fs::write(rel.join("SHA256SUMS"), &go_line).unwrap();
    let base = format!("file://{}", root.display());
    let dest = root.join("out.tmp");
    let fetch = || updater::fetch_binary(&base, "v9.9.9", "linux", "amd64", &dest);
    assert!(fetch().is_err());
    assert!(!dest.exists());

    let rust_line = format!("{}  disk-explorer-rust-linux-amd64\n", sum(b"rust"));
    fs::write(rel.join("SHA256SUMS"), format!("{}{}", go_line, rust_line)).unwrap();
    fs::write(rel.join("disk-explorer-rust-linux-amd64"), b"rust").unwrap();
    fetch().unwrap();
    assert_eq!(fs::read(&dest).unwrap(), b"rust");

    // Tampered binary: refused and removed.
    fs::write(rel.join("disk-explorer-rust-linux-amd64"), b"evil").unwrap();
    assert!(fetch().is_err());
    assert!(!dest.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn test_annotate_rules() {
    use crate::annotate::Annotator;
    let mut ann = Annotator::new("/");
    let a = ann.lookup("/var/log/journal", true).unwrap();
    assert_eq!(a.label, "journal systemd");
    assert_eq!(a.cleanup, "journalctl --vacuum-size=500M");

    let a2 = ann.lookup("/var/log/syslog.1", false).unwrap();
    assert_eq!(a2.label, "log archivé (rotation)");

    let a3 = ann.lookup("/var/lib/docker/buildkit", true).unwrap();
    assert_eq!(a3.label, "cache de build Docker");
    assert_eq!(a3.cleanup, "docker builder prune");

    let a4 = ann.lookup("/home/alice/.cache/pip", true).unwrap();
    assert_eq!(a4.label, "cache pip");
}

#[test]
fn remote_parse_target_and_uname() {
    let t = crate::remote::parse_target("srv1:/var/log/").unwrap();
    assert_eq!(t.host, "srv1");
    assert_eq!(t.path, "/var/log");
    let t2 = crate::remote::parse_target("admin@prod-01").unwrap();
    assert_eq!(t2.host, "admin@prod-01");
    assert_eq!(t2.path, "/");
    assert!(crate::remote::parse_target("-bad:/tmp").is_err());
    assert!(crate::remote::parse_target("srv1:relative").is_err());
    assert!(crate::remote::parse_target("srv1:/tmp/a'b").is_err());

    assert_eq!(
        crate::remote::platform_from_uname("Linux x86_64").unwrap(),
        ("linux".to_string(), "amd64".to_string())
    );
    assert_eq!(
        crate::remote::platform_from_uname("Linux aarch64").unwrap(),
        ("linux".to_string(), "arm64".to_string())
    );
    assert_eq!(
        crate::remote::platform_from_uname("Darwin arm64").unwrap(),
        ("darwin".to_string(), "arm64".to_string())
    );
    assert!(crate::remote::platform_from_uname("FreeBSD amd64").is_err());

    assert_eq!(
        crate::remote::parse_duration("10s").unwrap(),
        std::time::Duration::from_secs(10)
    );
    assert_eq!(
        crate::remote::parse_duration("1m30s").unwrap(),
        std::time::Duration::from_secs(90)
    );
}
