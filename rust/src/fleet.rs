use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::display::{self, format_size, SummaryData};
use crate::remote::Target;
use crate::textsafe::clean_str as clean;
use crate::timeutil::fmt_datetime_hm as fmt_datetime_short;
use crate::{
    remote_source, target_for, write_report, Config, Source, EXIT_FATAL, EXIT_OK, EXIT_PARTIAL,
    EXIT_USAGE,
};

/// One fleet slot: (source, error), filled by exactly one worker.
type FleetSlot = Option<(Option<Source>, Option<String>)>;

struct FleetRow {
    target: Target,
    src: Option<Source>,
    err: Option<String>,
}

pub fn run_fleet(cfg: &Config) -> u8 {
    let mut stderr = io::stderr().lock();
    if !cfg.export_file.is_empty() || !cfg.prom_file.is_empty() {
        let _ = writeln!(
            stderr,
            "Erreur : --export et --prom ne prennent qu'un seul hôte à la fois"
        );
        return EXIT_USAGE;
    }
    let mut targets = Vec::with_capacity(cfg.targets.len());
    for s in &cfg.targets {
        match target_for(cfg, s) {
            Ok(t) => targets.push(t),
            Err(e) => {
                let _ = writeln!(stderr, "Erreur : {}", e);
                return EXIT_USAGE;
            }
        }
    }
    drop(stderr);

    let status_mu = Arc::new(Mutex::new(()));
    let print_status = |msg: &str| {
        let _g = status_mu.lock().unwrap();
        let mut e = io::stderr().lock();
        let _ = writeln!(e, "{}", clean(msg));
    };

    let n = targets.len();
    let results: Arc<Mutex<Vec<FleetSlot>>> = Arc::new(Mutex::new((0..n).map(|_| None).collect()));
    let next_idx = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let workers = cfg.ssh_jobs.min(n).max(1);

    thread::scope(|scope| {
        for _ in 0..workers {
            let targets_ref = &targets;
            let results_ref = Arc::clone(&results);
            let next_ref = Arc::clone(&next_idx);
            let status_ref = &print_status;
            scope.spawn(move || loop {
                let idx = next_ref.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if idx >= targets_ref.len() {
                    break;
                }
                let target = &targets_ref[idx];
                match remote_source(cfg, target, status_ref) {
                    Ok(src) => {
                        let root_sz = src.res.tree.node(src.res.tree.root).size;
                        status_ref(&format!(
                            "✓ {} : {} en {:.1} s",
                            target.display(),
                            format_size(root_sz),
                            src.elapsed.as_secs_f64()
                        ));
                        results_ref.lock().unwrap()[idx] = Some((Some(src), None));
                    }
                    Err(e) => {
                        status_ref(&format!("✗ {}", e));
                        results_ref.lock().unwrap()[idx] = Some((None, Some(e)));
                    }
                }
            });
        }
    });

    let mut locked = results.lock().unwrap();
    let mut rows: Vec<FleetRow> = Vec::with_capacity(n);
    for (idx, target) in targets.into_iter().enumerate() {
        let (src, err) = locked[idx]
            .take()
            .unwrap_or((None, Some("interrompu".to_string())));
        rows.push(FleetRow { target, src, err });
    }
    drop(locked);

    let mut code = EXIT_OK;
    for r in &rows {
        if r.err.is_some() {
            code = EXIT_FATAL;
        } else if let Some(src) = &r.src {
            if src.res.error_count > 0 && code == EXIT_OK {
                code = EXIT_PARTIAL;
            }
        }
    }

    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    if cfg.do_report {
        for r in &rows {
            let Some(src) = &r.src else { continue };
            match write_report(cfg, src) {
                Ok(path) => {
                    let _ = writeln!(stdout, "Rapport créé : {}", path.display());
                }
                Err(e) => {
                    let _ = writeln!(stderr, "Erreur : {}", e);
                    code = EXIT_FATAL;
                }
            }
        }
    }
    if cfg.do_json {
        if let Err(e) = fleet_json(&mut stdout, &rows, cfg) {
            let _ = writeln!(stderr, "Erreur : {}", e);
            return EXIT_FATAL;
        }
        return code;
    }
    let _ = fleet_table(&mut stdout, &rows);
    code
}

fn short_err<'a>(err: &'a str, host: &str) -> &'a str {
    let prefix = format!("{} : ", host);
    err.strip_prefix(&prefix).unwrap_or(err)
}

fn signed(d: i64) -> String {
    if d > 0 {
        format!("+{}", format_size(d))
    } else if d < 0 {
        format!("-{}", format_size(-d))
    } else {
        "±0".to_string()
    }
}

fn biggest_child(src: &Source) -> String {
    let tree = &src.res.tree;
    let mut best: Option<(i64, String)> = None;
    for cid in tree.children(tree.root) {
        let c = tree.node(cid);
        if !c.is_dir() {
            continue;
        }
        if best.as_ref().is_none_or(|(sz, _)| c.size > *sz) {
            best = Some((
                c.size,
                clean(&String::from_utf8_lossy(tree.name_bytes(cid))).into_owned(),
            ));
        }
    }
    match best {
        Some((sz, name)) => format!("{}/ {}", name, format_size(sz)),
        None => "—".to_string(),
    }
}

fn write_tab_rows<W: Write>(w: &mut W, rows: &[Vec<String>]) -> io::Result<()> {
    let ncols = rows.first().map_or(0, |r| r.len());
    let mut widths = vec![2usize; ncols];
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            if c + 1 < ncols {
                let len = cell.chars().count();
                if len > widths[c] {
                    widths[c] = len;
                }
            }
        }
    }
    for row in rows {
        for (c, cell) in row.iter().enumerate() {
            w.write_all(cell.as_bytes())?;
            if c + 1 < ncols {
                let pad = widths[c] - cell.chars().count() + 2;
                for _ in 0..pad {
                    w.write_all(b" ")?;
                }
            }
        }
        w.write_all(b"\n")?;
    }
    Ok(())
}

fn fleet_table<W: Write>(w: &mut W, rows: &[FleetRow]) -> io::Result<()> {
    let mut table_rows: Vec<Vec<String>> = Vec::with_capacity(rows.len() + 1);
    table_rows.push(vec![
        "HÔTE".to_string(),
        "PLATEFORME".to_string(),
        "TAILLE".to_string(),
        "DISQUE".to_string(),
        "Δ DERNIER SCAN".to_string(),
        "ÉTAT".to_string(),
        "PLUS GROS DOSSIER".to_string(),
    ]);
    for r in rows {
        if let Some(err) = &r.err {
            table_rows.push(vec![
                r.target.display(),
                "—".to_string(),
                "—".to_string(),
                "—".to_string(),
                "—".to_string(),
                "ÉCHEC".to_string(),
                clean(short_err(err, &r.target.host)).into_owned(),
            ]);
            continue;
        }
        let src = r.src.as_ref().unwrap();
        let root_sz = src.res.tree.node(src.res.tree.root).size;
        let disk = if src.disk.total > 0 {
            format!(
                "{}% ({} libres)",
                src.disk.used * 100 / src.disk.total,
                format_size(src.disk.avail)
            )
        } else {
            "—".to_string()
        };
        let delta = match &src.hist.prev {
            Some(p) => signed(root_sz - p.size),
            None => "—".to_string(),
        };
        let state = if src.res.error_count > 0 {
            format!("partiel ({} illisibles)", src.res.error_count)
        } else {
            "OK".to_string()
        };
        table_rows.push(vec![
            r.target.display(),
            src.platform.clone(),
            format_size(root_sz),
            disk,
            delta,
            state,
            biggest_child(src),
        ]);
    }
    write_tab_rows(w, &table_rows)?;

    for r in rows {
        let Some(src) = &r.src else { continue };
        let Some(prev) = &src.hist.prev else { continue };
        let growth = prev.top_growth(&src.res.tree, 3);
        if growth.is_empty() {
            continue;
        }
        writeln!(
            w,
            "\n{} — croissance depuis le {} :",
            r.target.display(),
            fmt_datetime_short(prev.time_sec)
        )?;
        for g in growth {
            writeln!(
                w,
                "  {:>10}  {}",
                format!("+{}", format_size(g.delta)),
                clean(&String::from_utf8_lossy(&g.path))
            )?;
        }
    }
    Ok(())
}

fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn fleet_json<W: Write>(w: &mut W, rows: &[FleetRow], cfg: &Config) -> io::Result<()> {
    writeln!(w, "[")?;
    for (idx, r) in rows.iter().enumerate() {
        writeln!(w, "  {{")?;
        let mut fields: Vec<String> = Vec::new();
        fields.push(format!(
            "    \"target\": {}",
            json_escape_str(&r.target.display())
        ));
        if let Some(err) = &r.err {
            fields.push(format!("    \"error\": {}", json_escape_str(err)));
        } else if let Some(src) = &r.src {
            if !src.platform.is_empty() {
                fields.push(format!(
                    "    \"platform\": {}",
                    json_escape_str(&src.platform)
                ));
            }
            let growth = src
                .hist
                .prev
                .as_ref()
                .map(|p| p.top_growth(&src.res.tree, cfg.top_n))
                .unwrap_or_default();
            let since = src.hist.prev.as_ref().map(|p| p.time_sec).unwrap_or(0);
            let top_files_owned;
            let top_files = if cfg.top_n > src.res.top_files.len() {
                top_files_owned = src.res.tree.top_files(src.res.tree.root, cfg.top_n);
                &top_files_owned[..]
            } else {
                &src.res.top_files[..]
            };
            let sdata = SummaryData {
                tree: &src.res.tree,
                top_files,
                disk: src.disk,
                top_n: cfg.top_n,
                error_count: src.res.error_count,
                errors: &src.res.errors,
                recent: src.res.recent.get(&src.res.tree.root).copied().unwrap_or(0),
                pinned: &src.res.pinned,
                growth: &growth,
                since,
                now: 0,
                annotate: false,
            };
            let mut buf = Vec::new();
            display::summary_json(&mut buf, &sdata)?;
            let raw = String::from_utf8_lossy(&buf);
            let trimmed = raw.trim();
            let mut indented = String::new();
            for (li, line) in trimmed.lines().enumerate() {
                if li > 0 {
                    indented.push('\n');
                    indented.push_str("    ");
                }
                indented.push_str(line);
            }
            fields.push(format!("    \"summary\": {}", indented));
        }
        writeln!(w, "{}", fields.join(",\n"))?;
        if idx + 1 < rows.len() {
            writeln!(w, "  }},")?;
        } else {
            writeln!(w, "  }}")?;
        }
    }
    writeln!(w, "]")
}
