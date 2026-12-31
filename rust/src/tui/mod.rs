pub mod model;
pub mod term;
pub mod view;
#[cfg(test)]
mod tests;

use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::display::DiskInfo;
use crate::remote::Target;
use crate::scanner::{self, ScanOptions};
use crate::snapshot::{self, Snapshot};
use crate::{get_disk_info, load_history, remote_source, Config, Source, EXIT_FATAL, EXIT_OK, VERSION};

use model::{Action, Model};
use term::{terminal_size, RawTerminal};

enum BgMsg {
    Progress { current: String, elapsed: Duration },
    Done { res: Result<(scanner::ScanResult, DiskInfo), String> },
}

fn run_loop(mut m: Model, rx: mpsc::Receiver<BgMsg>) -> u8 {
    let raw = match RawTerminal::enter() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Erreur terminal : {}", e);
            return EXIT_FATAL;
        }
    };
    let (w, h) = terminal_size();
    m.width = w;
    m.height = h;
    let _ = raw.draw(&m.view());

    let mut last_tick = Instant::now();
    loop {
        // Drain background messages
        let mut dirty = false;
        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                BgMsg::Progress { current, elapsed } => {
                    m.progress.current = current;
                    m.progress.elapsed = elapsed;
                }
                BgMsg::Done { res } => match res {
                    Ok((scan_res, disk)) => {
                        m.load_scan(scan_res, disk);
                    }
                    Err(e) => {
                        m.fatal_err = Some(e);
                        break;
                    }
                },
            }
        }
        if let Some(err) = m.fatal_err {
            drop(raw);
            eprintln!("Erreur : {}", err);
            return EXIT_FATAL;
        }

        // Check terminal resize
        let (nw, nh) = terminal_size();
        if nw != m.width || nh != m.height {
            m.width = nw;
            m.height = nh;
            dirty = true;
        }

        if m.busy() && last_tick.elapsed() >= Duration::from_millis(100) {
            m.spin = m.spin.wrapping_add(1);
            last_tick = Instant::now();
            dirty = true;
        }

        if dirty {
            let _ = raw.draw(&m.view());
        }

        match raw.poll_key(Duration::from_millis(50)) {
            Ok(Some(key)) => match m.handle_key(key) {
                Action::Quit => break,
                Action::CopyOsc52(text) => {
                    raw.write_osc52(&text);
                    let _ = raw.draw(&m.view());
                }
                Action::None => {
                    let _ = raw.draw(&m.view());
                }
            },
            Ok(None) => {}
            Err(_) => break,
        }
    }
    EXIT_OK
}

pub fn run_local(cfg: &Config, opts: ScanOptions) -> u8 {
    let abs = scanner::abs_path_bytes(&cfg.path);
    let abs_str = String::from_utf8_lossy(&abs).into_owned();
    let hist = load_history(cfg, &abs);
    let expected = hist.prev.as_ref().map_or(0, |p| p.entries);
    let disk = get_disk_info(&cfg.path);

    let mut m = Model::new(
        abs_str,
        VERSION.to_string(),
        opts.clone(),
        cfg.read_only,
        false,
        hist.prev,
        disk,
    );
    m.progress.expected = expected;

    let (tx, rx) = mpsc::channel();
    let scan_path = cfg.path.clone();
    let hist_store = hist.store;
    let hist_id = hist.id;
    let hist_mode = hist.mode;
    thread::spawn(move || {
        let res = scanner::scan(&scan_path, &opts).map(|r| {
            if let Some(st) = hist_store {
                let snap = Snapshot::from_tree(
                    &r.tree,
                    &hist_id,
                    &hist_mode,
                    (r.files + r.dirs) as i64,
                    snapshot::now_sec(),
                );
                let _ = st.save(&snap);
            }
            let d = get_disk_info(&scan_path);
            (r, d)
        });
        let _ = tx.send(BgMsg::Done { res });
    });

    run_loop(m, rx)
}

pub fn run_from_source(cfg: &Config, src: Source) -> u8 {
    let label = String::from_utf8_lossy(&src.res.tree.path_bytes(src.res.tree.root)).into_owned();
    let full_label = if !src.host.is_empty() {
        format!("{}:{}", src.host, label)
    } else {
        label
    };
    let opts = ScanOptions {
        same_device: cfg.mode == "partition",
        excludes: Vec::new(),
        workers: cfg.scan_workers,
    };
    let mut m = Model::new(
        full_label,
        VERSION.to_string(),
        opts,
        true,
        true,
        src.hist.prev,
        src.disk,
    );
    m.load_scan(src.res, src.disk);
    let (_tx, rx) = mpsc::channel();
    run_loop(m, rx)
}

pub fn run_remote(cfg: &Config, target: Target) -> u8 {
    let label = target.display();
    let hist = load_history(cfg, label.as_bytes());
    let opts = ScanOptions {
        same_device: cfg.mode == "partition",
        excludes: Vec::new(),
        workers: cfg.scan_workers,
    };
    let m = Model::new(
        label,
        VERSION.to_string(),
        opts,
        true,
        true,
        hist.prev,
        DiskInfo::default(),
    );

    let (tx, rx) = mpsc::channel();
    let cfg_clone = cfg.clone();
    thread::spawn(move || {
        let start = Instant::now();
        let tx_prog = tx.clone();
        let res = remote_source(&cfg_clone, &target, |s| {
            let _ = tx_prog.send(BgMsg::Progress {
                current: s.to_string(),
                elapsed: start.elapsed(),
            });
        })
        .map(|src| (src.res, src.disk));
        let _ = tx.send(BgMsg::Done { res });
    });

    run_loop(m, rx)
}
