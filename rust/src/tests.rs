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
    // Root ignores mode 0o000: the unreadable-dir assertions below cannot
    // hold (error_count stays 0). Skip instead of failing in root containers.
    if unsafe { libc::geteuid() } == 0 {
        eprintln!("test ignoré : exécuté en root, un dossier 0o000 reste lisible");
        return;
    }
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

    let opts = ScanOptions {
        same_device: false,
        excludes: vec![],
        workers: 2,
    };
    let res = scanner::scan(root.to_str().unwrap().as_bytes(), &opts).unwrap();
    // Cleanup permissions before assertions so temp dir can always be deleted
    fs::set_permissions(&no_read, fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(res.error_count, 1);
    assert_eq!(res.errors.len(), 1);
    // Hardlink counted only once: a.bin (8192) vs sub/a_link.bin (0)
    assert!(res.tree.node(res.tree.root).incomplete());

    // Round-trip ncdu export + import
    let mut buf = Vec::new();
    export_ncdu::write_ncdu(
        &mut buf,
        &res.tree,
        Meta {
            timestamp: 1700000000,
            ..Meta::default()
        },
    )
    .unwrap();
    let (imp_tree, imp_meta) = export_ncdu::read_ncdu(&buf[..]).unwrap();
    assert_eq!(imp_meta.timestamp, 1700000000);
    assert_eq!(
        imp_tree.node(imp_tree.root).size,
        res.tree.node(res.tree.root).size
    );
    assert_eq!(
        imp_tree.node(imp_tree.root).file_count,
        res.tree.node(res.tree.root).file_count
    );

    // Prometheus export
    let mut prom = Vec::new();
    let mut labels = BTreeMap::new();
    labels.insert("host".to_string(), "testhost".to_string());
    export_prom::write_prom(
        &mut prom,
        &res.tree,
        &PromOptions {
            max_depth: 2,
            min_bytes: -1,
            labels,
            timestamp: 1700000000,
        },
    )
    .unwrap();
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
    assert!(String::from_utf8(jout)
        .unwrap()
        .contains("\"incomplete\": true"));
    let mut tout = Vec::new();
    display::tree_view(&mut tout, &res.tree, 3).unwrap();
    assert!(String::from_utf8(tout).unwrap().contains("TREE SIZE VIEW"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn test_large_top_matches_available_files() {
    let input = concat!(
        r#"[1,2,{},[{"name":"/root"},"#,
        r#"{"name":"a","asize":100,"dsize":100},"#,
        r#"{"name":"b","asize":200,"dsize":200}]]"#
    );
    let (tree, _) = export_ncdu::read_ncdu(input.as_bytes()).unwrap();
    let expected = tree.top_files(tree.root, 20);
    assert_eq!(expected.len(), 2);
    for n in [10_001_u64, i64::MAX as u64] {
        let args: Vec<std::ffi::OsString> = ["--top".to_string(), n.to_string()]
            .into_iter()
            .map(Into::into)
            .collect();
        match crate::parse_args(&args) {
            crate::ParseOutcome::Ok(cfg) => assert_eq!(cfg.top_n, n as usize),
            _ => panic!("--top {n} should be accepted"),
        }
        assert_eq!(tree.top_files(tree.root, n as usize), expected);
        assert_eq!(scanner::analyze(&tree, 0, n as usize).top_files, expected);
    }
    assert_eq!(tree.top_files(tree.root, usize::MAX), expected);
    assert_eq!(scanner::analyze(&tree, 0, usize::MAX).top_files, expected);
}

#[test]
fn test_ncdu_error_cases() {
    assert!(matches!(
        export_ncdu::read_ncdu(&b""[..]),
        Err(NcduError::TruncatedEmpty)
    ));
    assert!(matches!(
        export_ncdu::read_ncdu(&b"[1,2,{\"progname\":\"x\"},[{\"name\":\"/\""[..]),
        Err(NcduError::TruncatedAt(_))
    ));
    assert!(matches!(
        export_ncdu::read_ncdu(&b"\xbfncduEX1abc"[..]),
        Err(NcduError::Format(_))
    ));
    assert!(matches!(
        export_ncdu::read_ncdu(&b"[2,0,{},[{\"name\":\"/\"}]]"[..]),
        Err(NcduError::UnsupportedVersion(_))
    ));
    assert!(matches!(
        export_ncdu::read_ncdu(&b"[1,2,{},[{\"name\":\"/\"}]] extra"[..]),
        Err(NcduError::Format(_))
    ));
}

#[test]
fn test_ncdu_deep_nesting_rejected() {
    // Unknown metadata values go through the recursive skipper: a crafted
    // export must be rejected, not overflow the stack.
    let mut s = String::from("[1,2,{\"x\":");
    s.push_str(&"[".repeat(5000));
    s.push_str(&"]".repeat(5000));
    s.push_str("},{\"name\":\"/\"}]");
    assert!(matches!(
        export_ncdu::read_ncdu(s.as_bytes()),
        Err(NcduError::Format(_))
    ));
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

    let opts = ScanOptions {
        same_device: false,
        excludes: vec![],
        workers: 1,
    };
    let r1 = scanner::scan(root.to_str().unwrap().as_bytes(), &opts).unwrap();
    let store = Store {
        dir: state.join("snapshots"),
    };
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

/// Go and Rust share the history: names must survive both ways.
#[test]
fn snapshot_names_are_quoted_like_go() {
    use crate::snapshot::{go_quote, go_unquote, Snapshot, Store};
    // Left: strconv.Quote output.
    for (go, name) in [
        (r#""a b/é""#, "a b/é".as_bytes()),
        (r#""nbsp\u00a0""#, "nbsp\u{a0}".as_bytes()),
        (r#""\U000e0001""#, "\u{e0001}".as_bytes()),
        (r#""latin\xe9""#, b"latin\xe9"),
        (
            r#""\a\b\f\n\r\t\v\x1b\"\\'""#,
            b"\x07\x08\x0c\n\r\t\x0b\x1b\"\\'",
        ),
    ] {
        assert_eq!(go_unquote(go).as_deref(), Some(name), "{}", go);
        assert_eq!(go_unquote(&go_quote(name)).as_deref(), Some(name), "{}", go);
    }
    // Raw in Go too; {:?} would write \u{301}, which Go refuses.
    assert_eq!(go_quote("e\u{301}".as_bytes()), "\"e\u{301}\"");
    assert_eq!(go_quote(b"\n\xe9\""), r#""\x0a\xe9\"""#);
    for bad in [
        "",
        "\"",
        "abc",
        r#""\""#,
        r#""\u{301}""#,
        r#""\x4""#,
        r#""\xé""#,
        r#""\ud800""#,
        r#""\é""#,
    ] {
        assert_eq!(go_unquote(bad), None, "{}", bad);
    }

    let state = temp_dir("snap_names");
    let store = Store {
        dir: state.join("new/snapshots"),
    };
    let name = b"d/\xe9 \"x\"\n\x1b".to_vec();
    let snap = Snapshot {
        id: "/srv/e\u{301}".into(),
        mode: "global".into(),
        time_sec: 1,
        entries: 2,
        size: 3,
        sizes: [(name.clone(), 1 << 20)].into(),
    };
    store.save(&snap).unwrap();
    let back = store.latest(&snap.id, "global").unwrap();
    assert_eq!((back.id, back.sizes), (snap.id, snap.sizes));
    // Same permissions as Go: names are private.
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = fs::read_dir(&store.dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    assert_eq!(
        (mode(&store.dir), mode(&dir), mode(&file)),
        (0o700, 0o700, 0o600)
    );
    let _ = fs::remove_dir_all(&state);
}

#[test]
fn rollback_restores_go_or_changes_nothing() {
    use crate::updater::rollback;
    let dir = temp_dir("rollback");
    let exe = dir.join("disk-explorer");
    let backup = dir.join("disk-explorer.go-backup");
    let hold = dir.join("disk-explorer.go-hold");
    let script = |p: &std::path::Path, body: &str| {
        fs::write(p, body).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    fs::write(&exe, "rust").unwrap();

    // No backup, or one that does not start: Rust stays, no hold file.
    assert!(rollback(&exe).is_err());
    for bad in [
        "#!/bin/sh\nexit 1\n",
        "#!/no/such/loader\n",
        "#!/bin/sh\necho other\n",
    ] {
        script(&backup, bad);
        assert!(rollback(&exe).is_err(), "{}", bad);
        assert!(backup.exists());
    }
    assert_eq!(fs::read(&exe).unwrap(), b"rust");
    assert!(!hold.exists());

    let go = "#!/bin/sh\necho disk-explorer v3.0.0\n";
    script(&backup, go);
    assert_eq!(
        rollback(&exe).unwrap(),
        ("disk-explorer v3.0.0".to_string(), hold.clone())
    );
    assert_eq!(fs::read_to_string(&exe).unwrap(), go);
    assert!(hold.exists() && !backup.exists());

    // The rename fails (exe is a directory): no hold file of ours remains.
    let exe2 = dir.join("other");
    fs::create_dir_all(exe2.join("x")).unwrap();
    script(&dir.join("other.go-backup"), go);
    assert!(rollback(&exe2).is_err());
    assert!(!dir.join("other.go-hold").exists() && dir.join("other.go-backup").exists());
    let _ = fs::remove_dir_all(&dir);
}

/// A release that only carries the Go binary must never replace the Rust one.
#[test]
fn updater_never_installs_the_go_asset() {
    use crate::updater;
    use sha2::{Digest, Sha256};
    let root = temp_dir("asset");
    let rel = root.join("releases/download/v9.9.9");
    fs::create_dir_all(&rel).unwrap();
    let sum = |b: &[u8]| -> String {
        Sha256::digest(b)
            .iter()
            .map(|x| format!("{:02x}", x))
            .collect()
    };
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

const DEBIAN_11: &[u8] = b"\x7fELF\0GNU C Library (Debian GLIBC 2.31-13+deb11u10) stable release version 2.31.\nCopyright";

#[test]
fn glibc_banner_parsing() {
    use crate::updater::parse_glibc_banner;
    assert_eq!(parse_glibc_banner(DEBIAN_11), Some((2, 31)));
    // Arch / CachyOS, and a development snapshot.
    assert_eq!(
        parse_glibc_banner(b"GNU C Library (GNU libc) stable release version 2.42.\n"),
        Some((2, 42))
    );
    assert_eq!(
        parse_glibc_banner(b"GNU C Library (GNU libc) development release version 2.43.9000.\n"),
        Some((2, 43))
    );
    for unknown in [
        &b""[..],
        b"musl libc (x86_64)\nVersion 1.2.5\n",
        b"GNU C Library (",
        b"GNU C Library (x) stable release version ",
        b"GNU C Library (x) stable release version 2",
        b"GNU C Library (x)\n stable release version 2.36.",
        b"GNU C Library (\xff) stable release version 2.36.",
        b"GNU C Library (x) stable release version 99999999999.1.",
    ] {
        assert_eq!(
            parse_glibc_banner(unknown),
            None,
            "{:?}",
            String::from_utf8_lossy(unknown)
        );
    }
}

/// Fake systems, with the file layout of the real ones.
#[test]
fn glibc_detection_by_system() {
    use crate::updater::detect_glibc;
    use std::os::unix::fs::symlink;
    let root = temp_dir("libc");
    let sys = |name: &str, dirs: &[&str]| {
        let r = root.join(name);
        dirs.iter()
            .for_each(|d| fs::create_dir_all(r.join(d)).unwrap());
        r
    };

    let deb = sys(
        "debian",
        &["lib64", "lib/x86_64-linux-gnu", "lib/aarch64-linux-gnu"],
    );
    for (link, dir, ld) in [
        (
            "lib64/ld-linux-x86-64.so.2",
            "lib/x86_64-linux-gnu",
            "ld-2.31.so",
        ),
        (
            "lib/ld-linux-aarch64.so.1",
            "lib/aarch64-linux-gnu",
            "ld-2.31.so",
        ),
    ] {
        fs::write(deb.join(dir).join(ld), b"ld").unwrap();
        fs::write(deb.join(dir).join("libc-2.31.so"), DEBIAN_11).unwrap();
        symlink("libc-2.31.so", deb.join(dir).join("libc.so.6")).unwrap();
        symlink(deb.join(dir).join(ld), deb.join(link)).unwrap();
    }
    assert_eq!(detect_glibc(&deb, "amd64"), Some((2, 31)));
    assert_eq!(detect_glibc(&deb, "arm64"), Some((2, 31)));
    assert_eq!(detect_glibc(&deb, "riscv64"), None);

    // CachyOS: everything in /usr/lib, /lib64 is a link.
    let arch = sys("arch", &["usr/lib"]);
    symlink("usr/lib", arch.join("lib64")).unwrap();
    fs::write(arch.join("usr/lib/ld-linux-x86-64.so.2"), b"ld").unwrap();
    fs::write(
        arch.join("usr/lib/libc.so.6"),
        b"GNU C Library (GNU libc) stable release version 2.42.\n",
    )
    .unwrap();
    assert_eq!(detect_glibc(&arch, "amd64"), Some((2, 42)));

    let alpine = sys("alpine", &["lib"]);
    fs::write(alpine.join("lib/ld-musl-x86_64.so.1"), b"musl libc").unwrap();
    assert_eq!(detect_glibc(&alpine, "amd64"), None);
    // gcompat: glibc loader names, no glibc behind, with or without a libc.so.6.
    symlink("lib", alpine.join("lib64")).unwrap();
    fs::write(alpine.join("lib/ld-linux-x86-64.so.2"), b"gcompat").unwrap();
    fs::write(alpine.join("lib/ld-linux-aarch64.so.1"), b"gcompat").unwrap();
    assert_eq!(detect_glibc(&alpine, "amd64"), None);
    symlink("ld-musl-x86_64.so.1", alpine.join("lib/libc.so.6")).unwrap();
    assert_eq!(detect_glibc(&alpine, "amd64"), None);
    assert_eq!(detect_glibc(&alpine, "arm64"), None);
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn update_candidates_by_glibc() {
    use crate::updater::{asset_candidates, MIN_GLIBC};
    let musl = vec!["disk-explorer-rust-linux-amd64".to_string()];
    let both = vec![
        "disk-explorer-rust-linux-amd64-gnu".to_string(),
        musl[0].clone(),
    ];
    let (major, minor) = MIN_GLIBC;
    assert_eq!(asset_candidates("linux", "amd64", Some(MIN_GLIBC)), both);
    assert_eq!(
        asset_candidates("linux", "amd64", Some((major, minor + 9))),
        both
    );
    assert_eq!(
        asset_candidates("linux", "amd64", Some((major + 1, 0))),
        both
    );
    assert_eq!(
        asset_candidates("linux", "amd64", Some((major, minor - 1))),
        musl
    );
    assert_eq!(asset_candidates("linux", "amd64", None), musl);
    assert_eq!(
        asset_candidates("linux", "riscv64", Some(MIN_GLIBC)),
        ["disk-explorer-rust-linux-riscv64"]
    );
    assert_eq!(
        asset_candidates("darwin", "arm64", Some(MIN_GLIBC)),
        ["disk-explorer-rust-darwin-arm64"]
    );
}

#[test]
fn update_picks_glibc_and_falls_back_to_musl() {
    use crate::updater::{asset_candidates, fetch_assets, MIN_GLIBC};
    use sha2::{Digest, Sha256};
    use std::sync::atomic::AtomicBool;
    let root = temp_dir("variant");
    let rel = root.join("releases/download/v9.9.9");
    fs::create_dir_all(&rel).unwrap();
    let base = format!("file://{}", root.display());
    let dest = root.join("out.tmp");
    let publish = |assets: &[(&str, &str)]| {
        let mut sums = String::new();
        for (suffix, body) in assets {
            let name = format!("disk-explorer-rust-linux-amd64{}", suffix);
            let hex: String = Sha256::digest(body.as_bytes())
                .iter()
                .map(|b| format!("{:02x}", b))
                .collect();
            sums += &format!("{}  {}\n", hex, name);
            fs::write(rel.join(name), body).unwrap();
        }
        fs::write(rel.join("SHA256SUMS"), sums).unwrap();
    };
    let fetch = |glibc| {
        let assets = asset_candidates("linux", "amd64", glibc);
        fetch_assets(&base, "v9.9.9", &assets, &dest, &AtomicBool::new(false))
            .map(|()| fs::read_to_string(&dest).unwrap())
    };
    let good = "#!/bin/sh\necho disk-explorer v9.9.9\n";

    publish(&[("-gnu", good), ("", "musl")]);
    assert_eq!(fetch(Some(MIN_GLIBC)).unwrap(), good);
    assert_eq!(fetch(Some((2, 17))).unwrap(), "musl");
    assert_eq!(fetch(None).unwrap(), "musl");

    // Does not start (missing library, wrong loader), or is another release.
    for bad in [
        "#!/bin/sh\nexit 127\n",
        "#!/no/such/loader\n",
        "#!/bin/sh\necho disk-explorer v1.0.0\n",
    ] {
        publish(&[("-gnu", bad), ("", "musl")]);
        assert_eq!(fetch(Some(MIN_GLIBC)).unwrap(), "musl", "{}", bad);
    }
    // Release without a glibc build.
    publish(&[("", "musl")]);
    assert_eq!(fetch(Some(MIN_GLIBC)).unwrap(), "musl");

    // A tampered glibc binary is an error: neither run nor replaced by musl.
    publish(&[("-gnu", good), ("", "musl")]);
    let ran = root.join("ran");
    fs::write(
        rel.join("disk-explorer-rust-linux-amd64-gnu"),
        format!("#!/bin/sh\ntouch {}\n", ran.display()),
    )
    .unwrap();
    assert!(fetch(Some(MIN_GLIBC)).unwrap_err().contains("SHA256"));
    assert!(!ran.exists() && !dest.exists());

    // Nothing usable: no file left behind.
    publish(&[("-gnu", "#!/bin/sh\nexit 1\n")]);
    assert!(fetch(Some(MIN_GLIBC)).is_err());
    assert!(!dest.exists());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn released_glibc_build_never_sends_itself_over_ssh() {
    use crate::remote::can_send_own_exe;
    assert!(can_send_own_exe(false, "v1.2.3"));
    assert!(!can_send_own_exe(true, "v1.2.3"));
    assert!(can_send_own_exe(true, "dev"));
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

/// Installed versions reject an update that does not answer "disk-explorer".
#[test]
fn test_program_name() {
    for (argv0, want) in [
        ("dfwhy", "dfwhy"),
        ("/usr/local/bin/dfwhy", "dfwhy"),
        ("dfwhy.go-backup", "dfwhy"),
        ("disk-explorer", "disk-explorer"),
        ("/opt/dfwhy/disk-explorer-12.tmp", "disk-explorer"),
        ("disk-explorer-rust-linux-amd64", "disk-explorer"),
        ("", "disk-explorer"),
    ] {
        assert_eq!(
            crate::updater::program_name_for(argv0.as_ref()),
            want,
            "{argv0}"
        );
    }
}
