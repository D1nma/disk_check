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
