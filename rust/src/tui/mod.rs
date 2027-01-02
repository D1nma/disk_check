pub mod model;
pub mod term;
#[cfg(test)]
mod tests;
pub mod view;

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::display::DiskInfo;
use crate::remote::Target;
use crate::scanner::{self, ScanOptions};
use crate::snapshot::{self, Snapshot};
use crate::{
    get_disk_info, load_history, remote_source, Config, Source, EXIT_FATAL, EXIT_OK, VERSION,
};

use model::{Action, Model};
use term::{terminal_size, RawTerminal};

// Messages are moved once per event through a channel; boxing the large
// variant would complicate every send/receive site.
#[allow(clippy::large_enum_variant)]
enum BgMsg {
    Progress {
        current: String,
        elapsed: Duration,
    },
    Done {
        res: Result<(scanner::ScanResult, DiskInfo), String>,
    },
    Activity {
        gen: u64,
        path: String,
        lines: Vec<String>,
    },
    Fill {
        path: String,
        text: String,
    },
    UpdateAvailable {
        tag: String,
    },
    UpdatePrefetched {
        file: String,
        err: Option<String>,
    },
}

/// Messages of the background threads. Sending one also writes to a pipe that
/// the event loop polls with the keyboard, so it is handled without delay.
#[derive(Clone)]
struct Tx {
    msgs: mpsc::Sender<BgMsg>,
    wake: Option<Arc<UnixStream>>,
}

impl Tx {
    fn send(&self, msg: BgMsg) -> Result<(), ()> {
        self.msgs.send(msg).map_err(drop)?;
        if let Some(w) = &self.wake {
            // A full pipe already wakes the loop.
            let _ = (&**w).write(&[0]);
        }
        Ok(())
    }
}

struct Rx {
    msgs: mpsc::Receiver<BgMsg>,
    wake: Option<UnixStream>,
}

impl Rx {
    fn try_recv(&self) -> Result<BgMsg, mpsc::TryRecvError> {
        self.msgs.try_recv()
    }

    /// Forget past wake-ups. Done before reading the messages, so that one sent
    /// meanwhile wakes the loop again.
    fn clear_wake(&self) {
        if let Some(w) = &self.wake {
            let mut buf = [0u8; 64];
            while matches!((&*w).read(&mut buf), Ok(n) if n > 0) {}
        }
    }
}

fn channel() -> (Tx, Rx) {
    let (tx, rx) = mpsc::channel();
    // Without a pipe, messages wait for the next turn of the loop (50 ms).
    let (out, wake) = match UnixStream::pair() {
        Ok((a, b)) if a.set_nonblocking(true).is_ok() && b.set_nonblocking(true).is_ok() => {
            (Some(Arc::new(a)), Some(b))
        }
        _ => (None, None),
    };
    (
        Tx {
            msgs: tx,
            wake: out,
        },
        Rx { msgs: rx, wake },
    )
}

/// Background update download. Cancelling kills curl, and the thread then
/// removes the partial file before ending.
struct Download {
    cancel: Arc<AtomicBool>,
    handle: thread::JoinHandle<()>,
}

impl Download {
    fn start(base: String, tag: String, dir: PathBuf, tx: Tx) -> Self {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let handle = thread::spawn(move || {
            let (file, err) = match crate::updater::prefetch(&base, &tag, &dir, &flag) {
                Ok(f) => (f.to_string_lossy().into_owned(), None),
                Err(e) => (String::new(), Some(e)),
            };
            let _ = tx.send(BgMsg::UpdatePrefetched { file, err });
        });
        Self { cancel, handle }
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Leaving the TUI: unless an install was accepted, no download may keep
/// running and no downloaded file may stay on disk.
fn discard_update(m: &Model, rx: &Rx, dl: Option<Download>) {
    if let Some(dl) = dl {
        dl.cancel();
        let _ = dl.handle.join();
    }
    // Finished download whose message was not handled yet.
    while let Ok(msg) = rx.try_recv() {
        if let BgMsg::UpdatePrefetched { file, .. } = msg {
            if !file.is_empty() {
                let _ = std::fs::remove_file(&file);
            }
        }
    }
    if m.pending_update.is_empty() && !m.update_file.is_empty() {
        let _ = std::fs::remove_file(&m.update_file);
    }
}

fn run_loop(mut m: Model, rx: Rx, tx: Tx, updates: bool) -> (u8, String) {
    let raw = match RawTerminal::enter() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("Erreur terminal : {}", e);
            return (EXIT_FATAL, String::new());
        }
    };
    let (w, h) = terminal_size();
    m.width = w;
    m.height = h;
    let _ = raw.draw(&m.view());

    let live = std::sync::Arc::new(std::sync::Mutex::new(crate::live::LiveState::new()));
    let mut next_fill = Instant::now();
    let mut next_activity: Option<Instant> = None;
    let mut activity_gen = 0u64;

    if updates && crate::updater::check_enabled() {
        let txu = tx.clone();
        let ver = m.version.clone();
        thread::spawn(move || {
            if let Some(tag) = crate::updater::update_available(&ver) {
                let _ = txu.send(BgMsg::UpdateAvailable { tag });
            }
        });
    }
    if m.live_enabled {
        let txf = tx.clone();
        let livef = live.clone();
        let path = m.path.clone();
        thread::spawn(move || {
            let text = livef.lock().unwrap().fill_header(&path);
            let _ = txf.send(BgMsg::Fill { path, text });
        });
    }

    let mut download: Option<Download> = None;
    let mut last_tick = Instant::now();
    loop {
        // Drain background messages
        let mut dirty = false;
        rx.clear_wake();
        while let Ok(msg) = rx.try_recv() {
            dirty = true;
            match msg {
                BgMsg::Progress { current, elapsed } => {
                    m.progress.current = current;
                    m.progress.elapsed = elapsed;
                }
                BgMsg::Activity { gen, path, lines } => {
                    if m.mode == model::ViewMode::Activity && gen == m.act_gen && path == m.path {
                        m.act_lines = Some(lines);
                    }
                }
                BgMsg::Fill { path, text } => {
                    if path == m.path {
                        m.fill_text = text;
                    }
                }
                BgMsg::UpdateAvailable { tag } => {
                    m.update_tag = tag.clone();
                    if !crate::updater::can_self_update() {
                        m.update_state = model::UpdateState::Notice;
                    } else {
                        m.update_state = model::UpdateState::Downloading;
                        match crate::updater::exe_dir() {
                            Ok(dir) => {
                                let base = crate::updater::download_base();
                                download = Some(Download::start(base, tag, dir, tx.clone()));
                            }
                            Err(e) => {
                                m.update_state = model::UpdateState::Failed;
                                m.update_err = e;
                            }
                        }
                    }
                }
                BgMsg::UpdatePrefetched { file, err } => {
                    if m.update_state == model::UpdateState::Dismissed {
                        if !file.is_empty() {
                            let _ = std::fs::remove_file(&file);
                        }
                    } else if let Some(e) = err {
                        m.update_state = model::UpdateState::Failed;
                        m.update_err = e;
                    } else {
                        m.update_state = model::UpdateState::Ready;
                        m.update_file = file;
                    }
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
        if let Some(err) = m.fatal_err.take() {
            discard_update(&m, &rx, download);
            drop(raw);
            eprintln!("Erreur : {}", err);
            return (EXIT_FATAL, String::new());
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

        if m.live_enabled && Instant::now() >= next_fill {
            next_fill = Instant::now() + Duration::from_secs(2);
            let txf = tx.clone();
            let livef = live.clone();
            let path = m.path.clone();
            thread::spawn(move || {
                let text = livef.lock().unwrap().fill_header(&path);
                let _ = txf.send(BgMsg::Fill { path, text });
            });
        }
        if m.mode == model::ViewMode::Activity && m.live_enabled {
            if activity_gen != m.act_gen {
                activity_gen = m.act_gen;
                next_activity = Some(Instant::now());
            }
            if next_activity.map(|t| Instant::now() >= t).unwrap_or(false) {
                next_activity = Some(Instant::now() + Duration::from_secs(2));
                let txa = tx.clone();
                let livea = live.clone();
                let path = m.path.clone();
                let gen = m.act_gen;
                thread::spawn(move || {
                    let lines = livea.lock().unwrap().activity(&path);
                    let _ = txa.send(BgMsg::Activity { gen, path, lines });
                });
            }
        } else {
            next_activity = None;
        }

        if dirty {
            let _ = raw.draw(&m.view());
        }

        match raw.poll_key(Duration::from_millis(50), rx.wake.as_ref()) {
            Ok(Some(key)) => {
                match m.handle_key(key) {
                    Action::Quit | Action::InstallUpdate => break,
                    Action::CopyOsc52(text) => raw.write_osc52(&text),
                    Action::StartActivity | Action::None => {}
                }
                if m.update_state == model::UpdateState::Dismissed {
                    if let Some(dl) = &download {
                        dl.cancel();
                    }
                }
                let _ = raw.draw(&m.view());
            }
            Ok(None) => {}
            Err(_) => break,
        }
    }
    discard_update(&m, &rx, download);
    (EXIT_OK, m.pending_update.clone())
}

fn finish_update(code: u8, pending: String) -> u8 {
    if code != EXIT_OK || pending.is_empty() {
        return code;
    }
    // Save the path before installing: on Linux /proc/self/exe points to
    // "<path> (deleted)" once the running executable has been replaced.
    let exe = std::env::current_exe()
        .ok()
        .or_else(|| std::env::args_os().next().map(std::path::PathBuf::from))
        .unwrap_or_else(|| std::path::PathBuf::from("disk-explorer"));
    if let Err(e) = crate::updater::install(std::path::Path::new(&pending), &exe) {
        eprintln!("Erreur pendant l'installation de la mise à jour : {}", e);
        return EXIT_FATAL;
    }
    println!("Mise à jour installée — relance de dfwhy…");
    use std::os::unix::process::CommandExt;
    let err = std::process::Command::new(&exe)
        .args(std::env::args_os().skip(1))
        .exec();
    eprintln!(
        "Erreur au redémarrage ({}) — relancez {} manuellement",
        err,
        crate::updater::program_name()
    );
    EXIT_FATAL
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

    let (tx, rx) = channel();
    let scan_path = cfg.path.clone();
    let hist_store = hist.store;
    let hist_id = hist.id;
    let hist_mode = hist.mode;
    let tx_scan = tx.clone();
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
        let _ = tx_scan.send(BgMsg::Done { res });
    });

    let (code, pending) = run_loop(m, rx, tx, true);
    finish_update(code, pending)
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
    let (tx, rx) = channel();
    let (code, pending) = run_loop(m, rx, tx, false);
    finish_update(code, pending)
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

    let (tx, rx) = channel();
    let cfg_clone = cfg.clone();
    let tx_remote = tx.clone();
    thread::spawn(move || {
        let start = Instant::now();
        let tx_prog = tx_remote.clone();
        let res = remote_source(&cfg_clone, &target, |s| {
            let _ = tx_prog.send(BgMsg::Progress {
                current: s.to_string(),
                elapsed: start.elapsed(),
            });
        })
        .map(|src| (src.res, src.disk));
        let _ = tx_remote.send(BgMsg::Done { res });
    });

    let (code, pending) = run_loop(m, rx, tx, false);
    finish_update(code, pending)
}
