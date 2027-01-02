use std::time::Duration;

use crate::display::format_size;
use crate::scanner::{NodeId, FLAG_HARDLINK, FLAG_MOUNT_ROOT, FLAG_PARTIAL, FLAG_UNREADABLE};
use crate::textsafe::clean_str;
use crate::timeutil::fmt_datetime_short_dm;

use super::model::{Model, SortKey, State, UpdateState, ViewMode};

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub const HELP_LINES: &[&str] = &[
    "NAVIGATION",
    "  ↑ ↓  k j          déplacer la sélection        PgUp PgDn  g G   page / début / fin",
    "  Entrée → l        ouvrir le dossier            ← h Retour       dossier parent",
    "  /                 filtrer le dossier courant   Échap            effacer le filtre",
    "TRI",
    "  s taille   n nom   t date   c croissance depuis le dernier scan (même touche : inverser)",
    "VUES",
    "  f  plus gros fichiers sous le dossier courant",
    "  e  dossiers illisibles (scan incomplet)",
    "  w  pourquoi df ≠ scan : fichiers supprimés encore ouverts, réservé root, …",
    "  a  activité en direct : qui écrit, quels fichiers grossissent",
    "  ?  cette aide                                  Échap  revenir à la liste",
    "ACTIONS",
    "  espace  marquer / démarquer                    m  revoir les éléments marqués",
    "  dans la vue m : x écrire un plan de nettoyage (script shell à relire), D tout supprimer",
    "  d  supprimer la sélection (confirmation)       r  rescanner le dossier courant",
    "  y  copier le chemin dans le presse-papiers (OSC 52, fonctionne via SSH)",
    "  q  quitter",
    "COLONNES",
    "  taille · % du dossier · barre · Δ depuis le dernier scan · nom · ⚠ incomplet · ★ marqué",
];

fn bold(s: &str) -> String {
    format!("\x1b[1m{}\x1b[0m", s)
}
fn selected(s: &str) -> String {
    format!("\x1b[1;92m{}\x1b[0m", s)
}
fn dim(s: &str) -> String {
    format!("\x1b[90m{}\x1b[0m", s)
}
fn cyan(s: &str) -> String {
    format!("\x1b[36m{}\x1b[0m", s)
}
fn yellow(s: &str) -> String {
    format!("\x1b[93m{}\x1b[0m", s)
}
fn red(s: &str) -> String {
    format!("\x1b[91m{}\x1b[0m", s)
}
fn red_bold(s: &str) -> String {
    format!("\x1b[1;91m{}\x1b[0m", s)
}
fn green(s: &str) -> String {
    format!("\x1b[32m{}\x1b[0m", s)
}
fn mark_style(s: &str) -> String {
    format!("\x1b[1;95m{}\x1b[0m", s)
}

pub fn render_bar(filled: i64, total: i64, width: usize) -> String {
    let total = if total <= 0 { 1 } else { total };
    let n = ((filled.max(0) as i128) * (width as i128) / (total as i128)).clamp(0, width as i128)
        as usize;
    let mut s = String::with_capacity(width * 3);
    for _ in 0..n {
        s.push('█');
    }
    for _ in n..width {
        s.push('░');
    }
    s
}

pub fn human_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        format!("{:.1} s", d.as_secs_f64())
    } else if secs < 3600 {
        format!("{} min {:02} s", secs / 60, secs % 60)
    } else {
        format!("{} h {:02} min", secs / 3600, (secs % 3600) / 60)
    }
}

pub fn signed_size(d: i64) -> String {
    if d > 0 {
        format!("+{}", format_size(d))
    } else if d < 0 {
        format!("-{}", format_size(-d))
    } else {
        "±0".to_string()
    }
}

/// Truncate an ANSI-styled string to at most `max_cols` visible Unicode scalar cells,
/// appending `…` if truncated and closing any open SGR sequence.
pub fn truncate_ansi(s: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    let mut visible = 0usize;
    let mut has_ansi = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut cut_idx: Option<usize> = None;
    let mut overflow = false;

    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            has_ansi = true;
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        let ch_len = ch.len_utf8();
        if visible == max_cols.saturating_sub(1) && cut_idx.is_none() {
            cut_idx = Some(i);
        }
        visible += 1;
        if visible > max_cols {
            overflow = true;
            break;
        }
        i += ch_len;
    }

    if !overflow {
        return s.to_string();
    }
    let cut = cut_idx.unwrap_or(0);
    let mut out = String::with_capacity(cut + 8);
    out.push_str(&s[..cut]);
    out.push('…');
    if has_ansi {
        out.push_str("\x1b[0m");
    }
    out
}

impl Model {
    pub fn view_width(&self) -> usize {
        if self.width < 40 {
            80
        } else {
            self.width
        }
    }

    pub fn header_lines(&self) -> Vec<String> {
        let w = self.view_width();
        let mut lines = Vec::new();

        let scan_mark = if self.busy() {
            format!(" {}", SPINNER_FRAMES[self.spin % SPINNER_FRAMES.len()])
        } else {
            String::new()
        };
        let sort_name = match self.sort_by {
            SortKey::Size => "taille",
            SortKey::Name => "nom",
            SortKey::Date => "date",
            SortKey::Growth => "croissance",
        };
        let sort_label = if self.sort_reverse {
            format!("{} ↑", sort_name)
        } else {
            format!("{} ↓", sort_name)
        };
        let mode_label = if self.same_device {
            "PARTITION"
        } else {
            "TOUT"
        };
        let mut ver = String::new();
        if !self.version.is_empty() && self.version != "dev" {
            ver.push_str("  ");
            ver.push_str(&dim(&self.version));
        }
        if self.imported {
            ver.push_str("  ");
            ver.push_str(&dim("distant/importé · lecture seule"));
        } else if self.read_only {
            ver.push_str("  ");
            ver.push_str(&dim("lecture seule"));
        }
        let header = format!(
            "DISK EXPLORER  {}  {} · {}{}",
            clean_str(&format!("{}{}", self.host_prefix, self.path)),
            mode_label,
            sort_label,
            scan_mark
        );
        lines.push(format!("{}{}", bold(&header), ver));

        if self.disk.total > 0 {
            let pct = (self.disk.used * 100) / self.disk.total;
            let bar = cyan(&render_bar(self.disk.used, self.disk.total, 20));
            let mut disk_line = format!(
                "{} {}%  {} / {}  · libre {}",
                bar,
                pct,
                format_size(self.disk.used),
                format_size(self.disk.total),
                format_size(self.disk.avail)
            );
            if self.disk.avail < self.disk.total / 10 {
                disk_line = yellow(&disk_line);
            }
            if !self.fill_text.is_empty() {
                disk_line.push_str("  ");
                disk_line.push_str(&yellow(&self.fill_text));
            }
            lines.push(disk_line);
        }

        if self.state == State::Browsing {
            if let Some(tree) = &self.tree {
                if !self.current.is_none() {
                    let cur = tree.node(self.current);
                    let mut parts = vec![format_size(cur.size)];
                    let parent = tree.parent(self.current);
                    if !parent.is_none() {
                        let par = tree.node(parent);
                        if par.size > 0 {
                            parts.push(format!("{}% du parent", cur.size * 100 / par.size));
                        }
                    }
                    if self.disk.total > 0 {
                        parts.push(format!("{}% du disque", cur.size * 100 / self.disk.total));
                    }
                    parts.push(format!("{} fichiers", cur.file_count));
                    parts.push(format!("{} dossiers", cur.dir_count));
                    if let Some(&r) = self.recent.get(&self.current) {
                        if r > 0 {
                            parts.push(format!("modifié < 24 h : {}", format_size(r)));
                        }
                    }
                    let mut here = dim(&format!("  {}", parts.join("  ")));
                    if self.error_count > 0 {
                        here.push_str("  ");
                        here.push_str(&yellow(&format!("⚠ {} illisible(s) [e]", self.error_count)));
                    }
                    if self.filter_active || !self.filter.is_empty() {
                        let flt = if self.filter_active {
                            format!("  /{}_", clean_str(&self.filter))
                        } else {
                            format!("  filtre: /{}", clean_str(&self.filter))
                        };
                        here.push_str(&cyan(&flt));
                    }
                    lines.push(here);
                }
            }
        }
        lines.push(dim(&"─".repeat(w)));
        lines
    }

    pub fn footer_lines(&self) -> Vec<String> {
        let w = self.view_width();
        let mut lines = vec![dim(&"─".repeat(w))];

        if self.state == State::Browsing {
            if let Some(d) = self.detail_line() {
                lines.push(d);
            }
            if !self.marks.is_empty() {
                let roots = self.marked_roots();
                let (total, free) = self.mark_totals();
                lines.push(mark_style(&format!(
                    "★ {} marqué(s) — {}, libère ~{}  · [m] revoir / plan",
                    roots.len(),
                    format_size(total),
                    format_size(free)
                )));
            }
        }

        let keys = if self.state == State::Scanning {
            "[q] quitter"
        } else if self.filter_active {
            "[Entrée] valider filtre  [Échap] annuler  [Retour] effacer"
        } else {
            match self.mode {
                ViewMode::List => "[?] aide  [⏎] ouvrir  [←] retour  [/] filtrer  [s/n/t/c] tri  [espace] marquer  [d] suppr  [f] gros fichiers  [w] df≠du  [a] activité  [r] rescan  [y] copier  [q] quitter",
                ViewMode::Marks => "[x] écrire le plan  [D] tout supprimer  [espace] démarquer  [⏎] aller à  [Échap] retour",
                ViewMode::TopFiles => "[⏎] aller au fichier  [espace] marquer  [d] supprimer  [y] copier  [Échap] retour",
                ViewMode::Errors => "[⏎] aller au dossier  [y] copier  [Échap] retour",
                _ => "[Échap] retour  [q] quitter",
            }
        };
        lines.push(dim(keys));

        if let Some(c) = &self.confirm {
            let what = if c.nodes.len() > 1 {
                format!("{} éléments", c.nodes.len())
            } else if let Some(tree) = &self.tree {
                clean_str(&String::from_utf8_lossy(&tree.path_bytes(c.nodes[0]))).into_owned()
            } else {
                String::new()
            };
            lines.push(red_bold(&format!(
                "Supprimer définitivement {} ({}, libère ~{}) ? [o]ui / [N]on",
                what,
                format_size(c.total),
                format_size(c.free)
            )));
        } else if !self.status.is_empty() {
            if self.status_err {
                lines.push(red(&format!("  {}", self.status)));
            } else {
                lines.push(green(&format!("  {}", self.status)));
            }
        }

        match self.update_state {
            UpdateState::Downloading => lines.push(yellow(&format!(
                "  ⬇ Mise à jour {} : téléchargement en cours…",
                self.update_tag
            ))),
            UpdateState::Ready => lines.push(yellow(&format!(
                "  Mise à jour {} prête — [u] installer et redémarrer  ·  [i] ignorer cette session",
                self.update_tag
            ))),
            UpdateState::Failed => lines.push(yellow(&format!(
                "  Mise à jour {} indisponible : {}",
                self.update_tag,
                clean_str(&self.update_err)
            ))),
            UpdateState::Notice => lines.push(yellow(&format!(
                "  Version {} disponible (binaire non modifiable ici : utilisez votre gestionnaire de paquets ou --update avec les droits) · [i] masquer",
                self.update_tag
            ))),
            UpdateState::None | UpdateState::Dismissed => {}
        }
        lines
    }

    fn selected_node(&self) -> Option<NodeId> {
        match self.mode {
            ViewMode::List => self.entries.get(self.selected).copied(),
            ViewMode::TopFiles => self.current_top_files().get(self.over_sel).copied(),
            ViewMode::Marks => self.marked_roots().get(self.over_sel).copied(),
            _ => None,
        }
    }

    pub fn detail_line(&self) -> Option<String> {
        let tree = self.tree.as_ref()?;
        let id = self.selected_node()?;
        let e = tree.node(id);
        let mut parts: Vec<String> = Vec::new();
        let f = tree.freeable(id, &self.pinned);
        if f != e.size {
            parts.push(format!("libère {} (liens durs ailleurs)", format_size(f)));
        }
        if (e.flags & FLAG_HARDLINK) != 0 {
            if e.size == 0 {
                parts.push("lien dur (taille comptée sur un autre lien)".to_string());
            } else {
                parts.push("lien dur".to_string());
            }
        }
        if e.is_dir() {
            if let Some(&r) = self.recent.get(&id) {
                if r > 0 {
                    parts.push(format!("modifié < 24 h : {}", format_size(r)));
                }
            }
        } else if e.mod_time >= self.recent_since && self.recent_since > 0 {
            parts.push("modifié < 24 h".to_string());
        }
        if let Some(prev) = &self.prev {
            let (d, exact) = prev.delta(tree, id);
            if d != 0 {
                let mut s = format!(
                    "Δ {} depuis le {}",
                    signed_size(d),
                    fmt_datetime_short_dm(prev.time_sec)
                );
                if !exact {
                    s.push_str(" (nouveau)");
                }
                parts.push(s);
            }
        }
        if (e.flags & FLAG_UNREADABLE) != 0 {
            parts.push("⚠ illisible : taille minimale".to_string());
        } else if (e.flags & FLAG_PARTIAL) != 0 {
            parts.push("⚠ contient des dossiers illisibles".to_string());
        }
        if (e.flags & FLAG_MOUNT_ROOT) != 0 {
            parts.push("point de montage".to_string());
        }
        let mut line = parts.join(" · ");
        if let Some(ann) = &self.annotator {
            let pb = tree.path_bytes(id);
            let path_s = String::from_utf8_lossy(&pb);
            if let Some(a) = ann.borrow_mut().lookup(&path_s, e.is_dir()) {
                let mut label = clean_str(&a.label).into_owned();
                if !a.cleanup.is_empty() {
                    label.push_str(" → ");
                    label.push_str(&clean_str(&a.cleanup));
                }
                if !line.is_empty() {
                    line = format!("{} · {}", label, line);
                } else {
                    line = label;
                }
            }
        }
        if line.is_empty() {
            None
        } else {
            Some(cyan(&format!("  {}", line)))
        }
    }

    pub fn list_height(&self) -> usize {
        let used = self.header_lines().len() + self.footer_lines().len();
        self.height.saturating_sub(used).max(1)
    }

    pub fn view(&self) -> String {
        let w = self.view_width();
        let header = self.header_lines();
        let footer = self.footer_lines();
        let visible = self
            .height
            .saturating_sub(header.len() + footer.len())
            .max(1);

        let mut body = if self.state == State::Scanning {
            self.progress_lines()
        } else if self.mode == ViewMode::List {
            self.list_lines(visible)
        } else {
            self.overlay_lines(visible)
        };
        while body.len() < visible {
            body.push(String::new());
        }
        body.truncate(visible);

        let mut all = Vec::with_capacity(header.len() + body.len() + footer.len());
        all.extend(header);
        all.extend(body);
        all.extend(footer);
        for line in &mut all {
            *line = truncate_ansi(line, w);
        }
        all.join("\n")
    }

    fn progress_lines(&self) -> Vec<String> {
        let p = &self.progress;
        let mut lines = vec![
            String::new(),
            format!(
                "  Analyse en cours : {}",
                clean_str(&format!("{}{}", self.host_prefix, self.path))
            ),
            String::new(),
        ];
        let seen = (p.files + p.dirs) as i64;
        if p.expected > 0 {
            let frac = ((seen as f64) / (p.expected as f64)).clamp(0.0, 0.99);
            let eta = if frac > 0.02 && p.elapsed > Duration::from_secs(1) {
                let left = Duration::from_secs_f64(p.elapsed.as_secs_f64() * (1.0 - frac) / frac);
                format!("  ~{} restantes", human_duration(left))
            } else {
                String::new()
            };
            let bar = cyan(&render_bar((frac * 1000.0) as i64, 1000, 30));
            lines.push(format!(
                "  {} {:3.0} %{}  (≈ {} entrées attendues)",
                bar,
                frac * 100.0,
                eta,
                p.expected
            ));
            lines.push(String::new());
        }
        lines.push(format!("  Fichiers : {}", p.files));
        lines.push(format!("  Dossiers : {}", p.dirs));
        lines.push(format!("  Taille   : {}", format_size(p.size)));
        lines.push(format!("  Écoulé   : {}", human_duration(p.elapsed)));
        if p.error_count > 0 {
            lines.push(yellow(&format!("  Illisibles : {}", p.error_count)));
        }
        lines.push(String::new());
        if !p.current.is_empty() {
            lines.push(dim(&format!("  En cours : {}", clean_str(&p.current))));
        }
        lines
    }

    fn list_lines(&self, visible: usize) -> Vec<String> {
        let Some(tree) = &self.tree else {
            return vec![dim("  (vide)")];
        };
        if self.entries.is_empty() {
            return vec![dim("  (vide)")];
        }
        let dir_size = if !self.current.is_none() {
            tree.node(self.current).size
        } else {
            0
        };
        let mut lines = Vec::new();
        let end = (self.offset + visible).min(self.entries.len());
        for i in self.offset..end {
            let id = self.entries[i];
            let e = tree.node(id);
            let cursor = if i == self.selected { "> " } else { "  " };
            let is_marked = self.marks.contains(&id);
            let mark = if is_marked { "★ " } else { "  " };
            let bar = render_bar(e.size, self.max_size, 10);
            let pct_str = if dir_size > 0 {
                format!("{:5.1}%", (e.size as f64) * 100.0 / (dir_size as f64))
            } else {
                "  0.0%".to_string()
            };
            let delta = if let Some(prev) = &self.prev {
                let (d, exact) = prev.delta(tree, id);
                let raw = if d != 0 {
                    if exact {
                        signed_size(d)
                    } else {
                        "+nouveau".to_string()
                    }
                } else {
                    String::new()
                };
                format!("{:>11}  ", raw)
            } else {
                String::new()
            };
            let mut name = clean_str(&String::from_utf8_lossy(tree.name_bytes(id))).into_owned();
            if e.is_dir() {
                name.push('/');
            }
            let flags = if e.incomplete() { " ⚠" } else { "" };
            let label = if let Some(ann) = &self.annotator {
                let pb = tree.path_bytes(id);
                let p = String::from_utf8_lossy(&pb);
                match ann.borrow_mut().lookup(&p, e.is_dir()) {
                    Some(a) if !a.label.is_empty() => format!("  · {}", clean_str(&a.label)),
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            if i == self.selected {
                let line = format!(
                    "{}{}{:>10}  {}  {}  {}{}{}{}",
                    cursor,
                    mark,
                    format_size(e.size),
                    pct_str,
                    bar,
                    delta,
                    name,
                    flags,
                    label
                );
                lines.push(selected(&line));
            } else {
                let delta_styled = if delta.contains('+') {
                    yellow(&delta)
                } else if delta.contains('-') {
                    green(&delta)
                } else {
                    delta
                };
                let mark_styled = if is_marked {
                    mark_style(mark)
                } else {
                    mark.to_string()
                };
                let flag_styled = if !flags.is_empty() {
                    yellow(flags)
                } else {
                    String::new()
                };
                let label_styled = if !label.is_empty() {
                    dim(&label)
                } else {
                    String::new()
                };
                lines.push(format!(
                    "{}{}{:>10}  {}  {}  {}{}{}{}",
                    cursor,
                    mark_styled,
                    format_size(e.size),
                    pct_str,
                    cyan(&bar),
                    delta_styled,
                    name,
                    flag_styled,
                    label_styled
                ));
            }
        }
        lines
    }

    fn overlay_lines(&self, visible: usize) -> Vec<String> {
        let mut title = String::new();
        let mut items: Vec<String> = Vec::new();
        match self.mode {
            ViewMode::Help => {
                title = "AIDE".to_string();
                items = HELP_LINES.iter().map(|s| s.to_string()).collect();
            }
            ViewMode::TopFiles => {
                let files = self.current_top_files();
                title = format!(
                    "PLUS GROS FICHIERS sous {} ({})",
                    clean_str(&self.path),
                    files.len()
                );
                if let Some(tree) = &self.tree {
                    for &fid in &files {
                        let f = tree.node(fid);
                        let mark = if self.marks.contains(&fid) {
                            "★ "
                        } else {
                            "  "
                        };
                        let rel = relative_to(tree, self.current, fid);
                        items.push(format!(
                            "{}{:>10}  {}",
                            mark,
                            format_size(f.size),
                            clean_str(&rel)
                        ));
                    }
                }
                if items.is_empty() {
                    items.push("  (aucun fichier)".to_string());
                }
            }
            ViewMode::Errors => {
                title = format!(
                    "DOSSIERS ILLISIBLES ({}) — les tailles au-dessus sont sous-estimées ; relancer avec sudo pour tout voir",
                    self.error_count
                );
                for e in &self.scan_errs {
                    items.push(format!(
                        "  {} : {}",
                        clean_str(&String::from_utf8_lossy(&e.path)),
                        e.err
                    ));
                }
                if self.error_count > self.scan_errs.len() {
                    items.push(format!(
                        "  … et {} autre(s) non listé(s)",
                        self.error_count - self.scan_errs.len()
                    ));
                }
            }
            ViewMode::Marks => {
                let marked = self.marked_roots();
                let (total, free) = self.mark_totals();
                title = format!(
                    "PLAN DE NETTOYAGE — {} élément(s), {}, libère ~{}",
                    marked.len(),
                    format_size(total),
                    format_size(free)
                );
                if let Some(tree) = &self.tree {
                    for &id in &marked {
                        let n = tree.node(id);
                        let pb = tree.path_bytes(id);
                        let p = String::from_utf8_lossy(&pb);
                        let mut line = format!("  {:>10}  {}", format_size(n.size), clean_str(&p));
                        if let Some(ann) = &self.annotator {
                            if let Some(a) = ann.borrow_mut().lookup(&p, n.is_dir()) {
                                if !a.cleanup.is_empty() {
                                    line.push_str("  → ");
                                    line.push_str(&clean_str(&a.cleanup));
                                }
                            }
                        }
                        items.push(line);
                    }
                }
                if items.is_empty() {
                    items.push(
                        "  (aucun élément marqué — appuyez sur Espace dans la liste)".to_string(),
                    );
                }
            }
            ViewMode::Why => {
                title = format!("POURQUOI DF ≠ SCAN — {}", clean_str(&self.path));
                items = match &self.why_lines {
                    Some(l) => l.clone(),
                    None => vec!["  analyse en cours…".to_string()],
                };
            }
            ViewMode::Activity => {
                title = format!(
                    "ACTIVITÉ EN DIRECT (rafraîchie toutes les 2 s) — {}",
                    clean_str(&self.path)
                );
                items = match &self.act_lines {
                    Some(l) => l.clone(),
                    None => vec!["  Première mesure… les débits apparaissent au relevé suivant (2 s), les fichiers au troisième.".to_string()],
                };
            }
            ViewMode::List => {}
        }

        let mut lines = vec![bold(&title)];
        let rows = visible.saturating_sub(1);
        let selectable = matches!(
            self.mode,
            ViewMode::TopFiles | ViewMode::Errors | ViewMode::Marks
        );
        let end = (self.over_off + rows).min(items.len());
        for (off, l) in items[self.over_off..end].iter().enumerate() {
            let i = self.over_off + off;
            if selectable && i == self.over_sel {
                let trimmed = l.strip_prefix(' ').unwrap_or(l);
                lines.push(selected(&format!(">{}", trimmed)));
            } else {
                lines.push(l.clone());
            }
        }
        lines
    }
}

pub fn relative_to(tree: &crate::scanner::Tree, base: NodeId, mut n: NodeId) -> String {
    let mut parts: Vec<String> = Vec::new();
    while !n.is_none() && n != base {
        parts.push(String::from_utf8_lossy(tree.name_bytes(n)).into_owned());
        n = tree.parent(n);
    }
    parts.reverse();
    parts.join("/")
}
