use std::fs;
use std::path::{Path, PathBuf};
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

fn scanned_model(dir: &Path, read_only: bool, prev: Option<Snapshot>) -> Model {
    let opts = ScanOptions {
        same_device: false,
        excludes: Vec::new(),
        workers: 0,
    };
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
    let res1 = scanner::scan(
        d.to_string_lossy().as_bytes(),
        &ScanOptions {
            same_device: false,
            excludes: Vec::new(),
            workers: 0,
        },
    )
    .unwrap();
    let prev = Snapshot::from_tree(&res1.tree, &d.to_string_lossy(), "global", 3, 1_700_000_000);

    // Grow alpha.txt
    fs::write(d.join("alpha.txt"), vec![1u8; 65536]).unwrap();
    let mut m = scanned_model(&d, false, Some(prev));

    // Growth sort puts alpha.txt first
    m.handle_key(Key::Char('c'));
    assert_eq!(m.sort_by, SortKey::Growth);
    let first_name =
        String::from_utf8_lossy(m.tree.as_ref().unwrap().name_bytes(m.entries[0])).into_owned();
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
    assert!(
        v.contains("ACTIVITÉ EN DIRECT (rafraîchie toutes les 2 s)"),
        "{}",
        v
    );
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

/// Select the entry called `name` in the current list.
fn select(m: &mut Model, name: &str) {
    let t = m.tree.as_ref().unwrap();
    let pos = m
        .entries
        .iter()
        .position(|&id| t.name_bytes(id) == name.as_bytes());
    m.selected = pos.unwrap_or_else(|| panic!("{} absent de la liste", name));
}

fn keys(m: &mut Model, s: &str) {
    for c in s.chars() {
        m.handle_key(Key::Char(c));
    }
}

fn tree_with_dir_a(tag: &str) -> PathBuf {
    let d = temp_dir(tag);
    fs::create_dir_all(d.join("dir_a/deep")).unwrap();
    fs::write(d.join("dir_a/inside.bin"), vec![0u8; 16384]).unwrap();
    fs::write(d.join("dir_a/deep/x.bin"), vec![0u8; 4096]).unwrap();
    fs::write(d.join("keep.bin"), vec![0u8; 4096]).unwrap();
    d
}

#[test]
fn tui_delete_dir_drops_marks_of_descendants() {
    let d = tree_with_dir_a("scen_a");
    let mut m = scanned_model(&d, false, None);
    select(&mut m, "keep.bin");
    keys(&mut m, " ");
    let keep = m.entries[m.selected];
    select(&mut m, "dir_a");
    m.handle_key(Key::Enter);
    select(&mut m, "inside.bin");
    keys(&mut m, " ");
    select(&mut m, "deep");
    m.handle_key(Key::Enter);
    select(&mut m, "x.bin");
    keys(&mut m, " ");
    m.handle_key(Key::Backspace);
    m.handle_key(Key::Backspace);
    select(&mut m, "dir_a");
    keys(&mut m, "do");
    assert!(!d.join("dir_a").exists());

    let plan = m.plan_text(1_700_000_000);
    assert!(
        !plan.contains("inside.bin") && !plan.contains("x.bin"),
        "{}",
        plan
    );
    assert_eq!(m.mark_order, vec![keep]);
    assert_eq!(m.marks.len(), 1);
    // [m] [D] only targets what is left inside the scanned tree.
    keys(&mut m, "mD");
    assert_eq!(m.confirm.as_ref().unwrap().nodes, vec![keep]);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_delete_current_dir_returns_to_root() {
    // The current directory is the deleted one, then a descendant of it.
    for sub in [&["dir_a"][..], &["dir_a", "deep"][..]] {
        let d = tree_with_dir_a("scen_b");
        let mut m = scanned_model(&d, false, None);
        select(&mut m, "dir_a");
        keys(&mut m, " ");
        for name in sub {
            select(&mut m, name);
            m.handle_key(Key::Enter);
        }
        keys(&mut m, "mDo");
        assert!(!d.join("dir_a").exists());
        assert_eq!(m.current, m.tree.as_ref().unwrap().root);
        assert_eq!(m.path, d.to_string_lossy());
        assert_eq!(m.entries.len(), 1);
        m.handle_key(Key::Esc);
        keys(&mut m, "r");
        assert!(!m.status_err, "{}", m.status);
        assert_eq!(m.path, d.to_string_lossy());
        let _ = fs::remove_dir_all(&d);
    }
}

#[test]
fn tui_detached_node_is_refused_everywhere() {
    let d = tree_with_dir_a("detached");
    let mut m = scanned_model(&d, false, None);
    select(&mut m, "dir_a");
    let dir_a = m.entries[m.selected];
    let inside = {
        let t = m.tree.as_ref().unwrap();
        let id = t
            .children(dir_a)
            .find(|&c| t.name_bytes(c) == b"inside.bin");
        id.unwrap()
    };
    // Detach without touching the disk: the path of `inside` is now relative.
    m.tree.as_mut().unwrap().remove_node(dir_a);
    m.refresh_entries();
    let root = m.current;

    m.apply_delete(vec![inside]);
    assert!(m.status_err);
    assert!(m.status.contains("hors de l'arbre"), "{}", m.status);
    assert!(d.join("dir_a/inside.bin").exists());

    m.request_delete(vec![inside]);
    assert!(m.confirm.is_none());
    m.marks.insert(inside);
    m.mark_order.push(inside);
    assert!(m.marked_roots().is_empty());
    assert!(!m.plan_text(1_700_000_000).contains("rm -"));
    m.enter_dir(dir_a);
    assert_eq!(m.current, root);
    m.reveal(inside);
    assert_eq!(m.current, root);

    // A rescan from a detached directory never reads the launch directory.
    m.current = dir_a;
    m.rescan_current();
    assert!(m.status_err);
    assert_eq!(m.current, root);
    assert_eq!(m.path, d.to_string_lossy());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_rescan_keeps_marks_on_live_nodes() {
    let d = tree_with_dir_a("remap");
    let mut m = scanned_model(&d, false, None);
    select(&mut m, "dir_a");
    m.handle_key(Key::Enter);
    for name in ["inside.bin", "deep"] {
        select(&mut m, name);
        keys(&mut m, " ");
    }
    m.handle_key(Key::Backspace);
    fs::remove_dir_all(d.join("dir_a/deep")).unwrap();
    keys(&mut m, "r");
    // inside.bin still exists: its mark follows it. deep is gone: mark dropped.
    assert_eq!(m.marked_roots().len(), 1);
    keys(&mut m, "mDo");
    assert!(!d.join("dir_a/inside.bin").exists());
    m.handle_key(Key::Esc);
    select(&mut m, "dir_a");
    m.handle_key(Key::Enter);
    assert!(m.entries.is_empty(), "le fichier supprimé reste affiché");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_rescans_are_not_limited() {
    let d = tree_with_dir_a("rescans");
    let mut m = scanned_model(&d, false, None);
    let size = m.tree.as_ref().unwrap().node(m.current).size;
    for _ in 0..200 {
        keys(&mut m, "r");
        assert!(!m.status_err, "{}", m.status);
    }
    assert_eq!(m.entries.len(), 2);
    assert_eq!(m.tree.as_ref().unwrap().node(m.current).size, size);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_update_keys_are_text_while_filtering() {
    let d = temp_dir("filter_keys");
    fs::write(d.join("ubuntu.iso"), vec![0u8; 4096]).unwrap();
    let mut m = scanned_model(&d, false, None);
    let file = d.join("prefetched.tmp");
    fs::write(&file, b"bin").unwrap();
    m.update_state = UpdateState::Ready;
    m.update_file = file.to_string_lossy().into_owned();
    keys(&mut m, "/");
    assert_eq!(
        m.handle_key(Key::Char('u')),
        crate::tui::model::Action::None
    );
    assert_eq!(
        m.handle_key(Key::Char('i')),
        crate::tui::model::Action::None
    );
    assert_eq!(m.filter, "ui");
    assert_eq!(m.update_state, UpdateState::Ready);
    assert!(m.pending_update.is_empty());
    assert!(file.exists());
    // Once the filter is validated, the keys act again.
    m.handle_key(Key::Enter);
    assert_eq!(
        m.handle_key(Key::Char('u')),
        crate::tui::model::Action::InstallUpdate
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn tui_status_neutralises_file_names() {
    let d = temp_dir("status");
    let mut m = scanned_model(&d, false, None);
    m.set_status("a\x1b]52;c;eA==\x07\u{202e}b", true);
    assert_eq!(m.status, "a?]52;c;eA==??b");
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn update_file_removed_on_exit_without_install() {
    let d = temp_dir("discard");
    let mut m = scanned_model(&d, false, None);
    let ready = d.join("ready.tmp");
    let unread = d.join("unread.tmp");
    fs::write(&ready, b"x").unwrap();
    fs::write(&unread, b"x").unwrap();
    m.update_state = UpdateState::Ready;
    m.update_file = ready.to_string_lossy().into_owned();
    let (tx, rx) = super::channel();
    // Download finished but the loop never handled its message.
    let file = unread.to_string_lossy().into_owned();
    assert!(tx
        .send(super::BgMsg::UpdatePrefetched { file, err: None })
        .is_ok());
    super::discard_update(&m, &rx, None);
    assert!(!ready.exists());
    assert!(!unread.exists());

    // Accepted update: the file must survive until the install.
    fs::write(&ready, b"x").unwrap();
    m.pending_update = m.update_file.clone();
    super::discard_update(&m, &rx, None);
    assert!(ready.exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn update_file_removed_when_install_fails() {
    let d = temp_dir("install");
    let file = d.join("new.tmp");
    fs::write(&file, b"x").unwrap();
    assert!(crate::updater::install(&file, &d.join("missing/exe")).is_err());
    assert!(!file.exists());
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn update_download_is_killed_on_exit() {
    use std::io::{Read, Write};
    let d = temp_dir("kill");
    let m = scanned_model(&d, false, None);
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", srv.local_addr().unwrap());
    let (started_tx, started) = std::sync::mpsc::channel();
    let (closed_tx, closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let (goos, goarch) = crate::updater::current_platform();
        let sums: String = ["", "rust-"]
            .iter()
            .map(|p| {
                format!(
                    "{}  disk-explorer-{}{}-{}\n",
                    "0".repeat(64),
                    p,
                    goos,
                    goarch
                )
            })
            .collect();
        let (mut c, _) = srv.accept().unwrap();
        let _ = c.read(&mut buf);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            sums.len()
        );
        let _ = c.write_all(head.as_bytes());
        let _ = c.write_all(sums.as_bytes());
        drop(c);
        // Binary: send a few bytes, then stall until curl goes away.
        let (mut c, _) = srv.accept().unwrap();
        let _ = c.read(&mut buf);
        let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000000\r\n\r\npartial");
        let _ = started_tx.send(());
        let _ = c.read(&mut buf);
        let _ = closed_tx.send(());
    });
    let (tx, rx) = super::channel();
    let dl = super::Download::start(base, "v9.9.9".into(), d.clone(), tx);
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    super::discard_update(&m, &rx, Some(dl));
    assert!(
        closed.recv_timeout(Duration::from_secs(2)).is_ok(),
        "curl tourne encore"
    );
    assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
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
