use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use crate::display::DiskInfo;
use crate::scanner::{self, ScanOptions};
use crate::snapshot::Snapshot;
use crate::tui::model::{Model, SortKey, State, UpdateState, ViewMode};
use crate::tui::term::Key;
use crate::tui::view::truncate_ansi;

fn temp_dir(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "disk_explorer_tui_{}_{}_{}",
        tag,
        std::process::id(),
        crate::timeutil::now_unix_nanos()
    ));
    fs::create_dir_all(&p).unwrap();
    p
}

fn scanned_model(dir: &PathBuf, read_only: bool, prev: Option<Snapshot>) -> Model {
    let opts = ScanOptions { same_device: false, excludes: Vec::new(), workers: 0 };
    let res = scanner::scan(dir.to_string_lossy().as_bytes(), &opts).unwrap();
    let mut m = Model::new(
        dir.to_string_lossy().into_owned(),
        "v1.0.0".to_string(),
        opts,
        read_only,
        false,
        prev,
        DiskInfo {
            total: 100 << 20,
            used: 40 << 20,
            avail: 60 << 20,
        },
    );
    m.width = 100;
    m.height = 24;
    m.load_scan(res, m.disk);
    m
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == 0x1b && i + 1 < b.len() && b[i + 1] == b'[' {
            i += 2;
            while i < b.len() && !(0x40..=0x7e).contains(&b[i]) {
                i += 1;
            }
            if i < b.len() {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[test]
fn tui_sort_size_name_reverse_deterministic() {
    let d = temp_dir("sort");
    fs::write(d.join("b_small.bin"), vec![0u8; 4096]).unwrap();
    fs::write(d.join("a_big.bin"), vec![0u8; 32768]).unwrap();
    fs::write(d.join("c_small.bin"), vec![0u8; 4096]).unwrap();

    let mut m = scanned_model(&d, false, None);
    let names = |m: &Model| -> Vec<String> {
        let t = m.tree.as_ref().unwrap();
        m.entries
            .iter()
            .map(|&id| String::from_utf8_lossy(t.name_bytes(id)).into_owned())
            .collect()
    };

    // Default: SortSize desc
    assert_eq!(names(&m)[0], "a_big.bin");

    // Reverse size: equal 4096B files must stay in deterministic name order (b_small < c_small)
    m.handle_key(Key::Char('s'));
    assert!(m.sort_reverse);
    assert_eq!(names(&m), vec!["b_small.bin", "c_small.bin", "a_big.bin"]);

    // Sort by name
    m.handle_key(Key::Char('n'));
    assert_eq!(m.sort_by, SortKey::Name);
    assert!(!m.sort_reverse);
    assert_eq!(names(&m), vec!["a_big.bin", "b_small.bin", "c_small.bin"]);

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_navigation_cache_and_here_line() {
    let d = temp_dir("nav");
    fs::create_dir_all(d.join("sub")).unwrap();
    fs::write(d.join("sub/x.bin"), vec![0u8; 16384]).unwrap();
    fs::write(d.join("z.bin"), vec![0u8; 4096]).unwrap();

    let mut m = scanned_model(&d, false, None);
    // At root, here line must NOT say "% du parent"
    let v_root = strip_ansi(&m.view());
    assert!(!v_root.contains("% du parent"), "root view: {}", v_root);

    // Move selection to second item, then back to "sub/" (largest) and enter
    m.handle_key(Key::Down);
    assert_eq!(m.selected, 1);
    m.handle_key(Key::Up);
    assert_eq!(m.selected, 0);
    m.handle_key(Key::Enter);
    assert!(m.path.ends_with("/sub"));

    // Nested: here line MUST include "% du parent"
    let v_sub = strip_ansi(&m.view());
    assert!(v_sub.contains("% du parent"), "nested view: {}", v_sub);

    // Leave back to root
    m.handle_key(Key::Backspace);
    assert_eq!(m.path, d.to_string_lossy());
    assert_eq!(m.selected, 0);

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_view_fits_height_and_sanitizes_ansi() {
    let d = temp_dir("height");
    fs::write(d.join("safe.bin"), vec![0u8; 4096]).unwrap();
    let mut m = scanned_model(&d, false, None);
    m.height = 14;
    m.width = 70;
    m.update_state = UpdateState::Ready;
    m.update_tag = "v9.9.9".to_string();
    m.set_status("ok", false);
    let rendered = m.view();
    let lines: Vec<&str> = rendered.split('\n').collect();
    assert_eq!(lines.len(), m.height);

    // Truncation preserves ANSI reset
    let trunc = truncate_ansi("\x1b[36mabcdefghij\x1b[0m", 5);
    assert!(trunc.ends_with("\x1b[0m"));
    assert_eq!(strip_ansi(&trunc), "abcd…");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_marks_plan_and_delete_confirm_and_read_only() {
    let d = temp_dir("del");
    fs::create_dir_all(d.join("dir_a")).unwrap();
    fs::write(d.join("dir_a/inside.bin"), vec![0u8; 16384]).unwrap();
    fs::write(d.join("keep.bin"), vec![0u8; 4096]).unwrap();

    // 1. Read-only strictly refuses delete
    let mut m_ro = scanned_model(&d, true, None);
    m_ro.handle_key(Key::Char('d'));
    assert!(m_ro.confirm.is_none());
    assert!(m_ro.status_err);
    assert!(d.join("dir_a").exists());

    // 2. Marks: marking dir_a and its child inside.bin -> marked_roots skips covered child
    let mut m = scanned_model(&d, false, None);
    let dir_a_id = m.entries[0]; // largest
    m.toggle_mark(dir_a_id);
    m.enter_dir(dir_a_id);
    let inside_id = m.entries[0];
    m.toggle_mark(inside_id);
    assert_eq!(m.marked_roots(), vec![dir_a_id]);

    // Plan text quotes paths safely
    let plan = m.plan_text(1_700_000_000);
    assert!(plan.contains("#!/bin/sh"));
    assert!(plan.contains("rm -rf -- '"));

    // 3. Delete with confirmation in /tmp
    m.leave_dir();
    m.handle_key(Key::Char('d'));
    assert!(m.confirm.is_some());
    // Cancel first
    m.handle_key(Key::Char('n'));
    assert!(m.confirm.is_none());
    assert!(d.join("dir_a").exists());
    // Confirm with 'o'
    m.handle_key(Key::Char('d'));
    m.handle_key(Key::Char('o'));
    assert!(!d.join("dir_a").exists());
    assert!(d.join("keep.bin").exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_filter_top_files_rescan_and_growth() {
    let d = temp_dir("feat");
    fs::create_dir_all(d.join("sub")).unwrap();
    fs::write(d.join("sub/big.bin"), vec![0u8; 32768]).unwrap();
    fs::write(d.join("alpha.txt"), vec![0u8; 4096]).unwrap();

    // First snapshot before growth
    let res1 = scanner::scan(d.to_string_lossy().as_bytes(), &ScanOptions { same_device: false, excludes: Vec::new(), workers: 0 }).unwrap();
    let prev = Snapshot::from_tree(&res1.tree, &d.to_string_lossy(), "global", 3, 1_700_000_000);

    // Grow alpha.txt
    fs::write(d.join("alpha.txt"), vec![1u8; 65536]).unwrap();
    let mut m = scanned_model(&d, false, Some(prev));

    // Growth sort puts alpha.txt first
    m.handle_key(Key::Char('c'));
    assert_eq!(m.sort_by, SortKey::Growth);
    let first_name = String::from_utf8_lossy(m.tree.as_ref().unwrap().name_bytes(m.entries[0])).into_owned();
    assert_eq!(first_name, "alpha.txt");

    // Search/filter '/'
    m.handle_key(Key::Char('/'));
    m.handle_key(Key::Char('s'));
    m.handle_key(Key::Char('u'));
    m.handle_key(Key::Char('b'));
    m.handle_key(Key::Enter);
    assert_eq!(m.entries.len(), 1);
    m.handle_key(Key::Esc);
    assert_eq!(m.entries.len(), 2);

    // Top-files overlay reveals file in its parent directory
    m.handle_key(Key::Char('f'));
    assert_eq!(m.mode, ViewMode::TopFiles);
    m.handle_key(Key::Down); // big.bin (32 KiB)
    m.handle_key(Key::Enter);
    assert_eq!(m.mode, ViewMode::List);
    assert!(m.path.ends_with("/sub"));

    // Rescan grafts fresh file added on disk
    fs::write(d.join("sub/fresh.bin"), vec![2u8; 8192]).unwrap();
    m.handle_key(Key::Char('r'));
    assert_eq!(m.entries.len(), 2);

    // Scanning progress view shows percent when expected > 0
    m.state = State::Scanning;
    m.progress.expected = 100;
    m.progress.files = 40;
    m.progress.dirs = 10;
    m.progress.elapsed = Duration::from_secs(2);
    let pv = strip_ansi(&m.view());
    assert!(pv.contains("50 %"), "progress view: {}", pv);

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_activity_opens_and_imported_refuses() {
    let d = temp_dir("act");
    fs::write(d.join("a.bin"), vec![0u8; 4096]).unwrap();
    let mut m = scanned_model(&d, false, None);
    let act = m.handle_key(Key::Char('a'));
    assert_eq!(act, crate::tui::model::Action::StartActivity);
    assert_eq!(m.mode, ViewMode::Activity);
    assert!(m.act_lines.is_none());
    let v = strip_ansi(&m.view());
    assert!(v.contains("ACTIVITÉ EN DIRECT (rafraîchie toutes les 2 s)"), "{}", v);
    assert!(v.contains("Première mesure"), "{}", v);
    m.act_lines = Some(vec![
        "  FICHIERS QUI GROSSISSENT SUR CE SYSTÈME DE FICHIERS".into(),
        "    (aucun parmi les fichiers ouverts par les plus gros écrivains)".into(),
    ]);
    let v2 = strip_ansi(&m.view());
    assert!(v2.contains("FICHIERS QUI GROSSISSENT"));
    m.handle_key(Key::Char('a'));
    assert_eq!(m.mode, ViewMode::List);

    m.live_enabled = false;
    m.imported = true;
    let act2 = m.handle_key(Key::Char('a'));
    assert_eq!(act2, crate::tui::model::Action::None);
    assert!(m.status.contains("indisponible"));
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_update_ready_install_and_dismiss() {
    let d = temp_dir("upd");
    fs::write(d.join("a.bin"), vec![0u8; 4096]).unwrap();
    let mut m = scanned_model(&d, true, None);
    m.update_state = UpdateState::Ready;
    m.update_tag = "v9.9.9".into();
    m.update_file = d.join("prefetched.tmp").to_string_lossy().into_owned();
    fs::write(&m.update_file, b"bin").unwrap();
    let v = strip_ansi(&m.view());
    assert!(v.contains("Mise à jour v9.9.9 prête"), "{}", v);
    // --read-only does not block accepting an update, same as Go.
    let act = m.handle_key(Key::Char('u'));
    assert_eq!(act, crate::tui::model::Action::InstallUpdate);
    assert_eq!(m.pending_update, m.update_file);

    let mut m2 = scanned_model(&d, false, None);
    let file = d.join("drop.tmp");
    fs::write(&file, b"x").unwrap();
    m2.update_state = UpdateState::Ready;
    m2.update_file = file.to_string_lossy().into_owned();
    m2.handle_key(Key::Char('i'));
    assert_eq!(m2.update_state, UpdateState::Dismissed);
    assert!(!file.exists());
    let _ = fs::remove_dir_all(&d);
}
