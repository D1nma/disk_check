use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::annotate::Annotator;
use crate::display::{format_size, DiskInfo};
use crate::reconcile;
use crate::scanner::{self, NodeId, ScanError, ScanOptions, ScanResult, Tree};
use crate::snapshot::Snapshot;
use crate::textsafe::clean_str;
use crate::timeutil::{fmt_datetime, fmt_datetime_file, now_unix};

use super::term::Key;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortKey {
    Size,
    Name,
    Date,
    Growth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Scanning,
    Browsing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewMode {
    List,
    TopFiles,
    Errors,
    Marks,
    Help,
    Why,
    Activity,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum UpdateState {
    None,
    Downloading,
    Ready,
    Failed,
    Dismissed,
    Notice,
}

#[derive(Clone, Debug, Default)]
pub struct ProgressView {
    pub files: usize,
    pub dirs: usize,
    pub size: i64,
    pub error_count: usize,
    pub expected: i64,
    pub elapsed: Duration,
    pub current: String,
}

#[derive(Clone, Copy, Debug)]
pub struct DirViewCache {
    pub selected: usize,
    pub offset: usize,
}

#[derive(Clone, Debug)]
pub struct ConfirmState {
    pub nodes: Vec<NodeId>,
    pub total: i64,
    pub free: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    CopyOsc52(String),
    StartActivity,
    InstallUpdate,
}

pub struct Model {
    pub path: String,
    pub host_prefix: String,
    pub version: String,
    pub state: State,
    pub mode: ViewMode,
    pub same_device: bool,
    pub read_only: bool,
    pub imported: bool,
    pub scan_opts: ScanOptions,

    pub width: usize,
    pub height: usize,
    pub spin: usize,
    pub rescanning: bool,

    pub tree: Option<Tree>,
    pub current: NodeId,
    pub entries: Vec<NodeId>,
    pub max_size: i64,
    pub selected: usize,
    pub offset: usize,
    pub sort_by: SortKey,
    pub sort_reverse: bool,
    pub cache: HashMap<NodeId, DirViewCache>,

    pub filter: String,
    pub filter_active: bool,

    pub disk: DiskInfo,
    pub recent: HashMap<NodeId, i64>,
    pub recent_since: i64,
    pub pinned: HashMap<NodeId, i64>,
    pub dev_bytes: HashMap<u64, i64>,
    pub scan_errs: Vec<ScanError>,
    pub error_count: usize,
    pub top_files_cache: Option<(NodeId, Vec<NodeId>)>,

    pub prev: Option<Snapshot>,
    pub annotator: Option<RefCell<Annotator>>,

    pub marks: HashSet<NodeId>,
    pub mark_order: Vec<NodeId>,

    pub over_sel: usize,
    pub over_off: usize,
    pub why_lines: Option<Vec<String>>,
    pub act_lines: Option<Vec<String>>,

    pub confirm: Option<ConfirmState>,
    pub status: String,
    pub status_err: bool,
    pub fatal_err: Option<String>,

    pub progress: ProgressView,

    pub update_state: UpdateState,
    pub update_tag: String,
    pub update_err: String,
    pub update_file: String,
    pub pending_update: String,
    pub fill_text: String,
    pub act_gen: u64,
    pub live_enabled: bool,
}

impl Model {
    pub fn new(
        path: String,
        version: String,
        scan_opts: ScanOptions,
        read_only: bool,
        imported: bool,
        prev: Option<Snapshot>,
        disk: DiskInfo,
    ) -> Self {
        let host_prefix = if imported {
            if let Some(i) = path.find(':') {
                format!("{}:", &path[..i])
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        let display_path = if !host_prefix.is_empty() {
            path[host_prefix.len()..].to_string()
        } else {
            path
        };
        Self {
            path: display_path,
            host_prefix,
            version,
            state: State::Scanning,
            mode: ViewMode::List,
            same_device: scan_opts.same_device,
            read_only,
            imported,
            scan_opts,
            width: 80,
            height: 24,
            spin: 0,
            rescanning: false,
            tree: None,
            current: NodeId::NONE,
            entries: Vec::new(),
            max_size: 0,
            selected: 0,
            offset: 0,
            sort_by: SortKey::Size,
            sort_reverse: false,
            cache: HashMap::new(),
            filter: String::new(),
            filter_active: false,
            disk,
            recent: HashMap::new(),
            recent_since: 0,
            pinned: HashMap::new(),
            dev_bytes: HashMap::new(),
            scan_errs: Vec::new(),
            error_count: 0,
            top_files_cache: None,
            prev,
            annotator: if imported {
                None
            } else {
                Some(RefCell::new(Annotator::new("")))
            },
            marks: HashSet::new(),
            mark_order: Vec::new(),
            over_sel: 0,
            over_off: 0,
            why_lines: None,
            act_lines: None,
            confirm: None,
            status: String::new(),
            status_err: false,
            fatal_err: None,
            progress: ProgressView::default(),
            update_state: UpdateState::None,
            update_tag: String::new(),
            update_err: String::new(),
            update_file: String::new(),
            pending_update: String::new(),
            fill_text: String::new(),
            act_gen: 0,
            live_enabled: !imported,
        }
    }

    pub fn busy(&self) -> bool {
        self.state == State::Scanning || self.rescanning
    }

    pub fn load_scan(&mut self, res: ScanResult, disk: DiskInfo) {
        let root = res.tree.root;
        self.path = String::from_utf8_lossy(&res.tree.path_bytes(root)).into_owned();
        self.tree = Some(res.tree);
        self.current = root;
        self.recent = res.recent;
        self.recent_since = res.recent_since;
        self.pinned = res.pinned;
        self.dev_bytes = res.dev_bytes;
        self.scan_errs = res.errors;
        self.error_count = res.error_count;
        if disk.total > 0 {
            self.disk = disk;
        }
        self.state = State::Browsing;
        self.mode = ViewMode::List;
        self.selected = 0;
        self.offset = 0;
        self.top_files_cache = None;
        self.refresh_entries();
    }

    pub fn refresh_entries(&mut self) {
        let Some(tree) = &self.tree else {
            self.entries.clear();
            self.max_size = 0;
            return;
        };
        if self.current.is_none() {
            self.entries.clear();
            self.max_size = 0;
            return;
        }
        let flt = self.filter.to_lowercase();
        let mut list: Vec<NodeId> = tree
            .children(self.current)
            .filter(|&cid| {
                if flt.is_empty() {
                    return true;
                }
                let name = String::from_utf8_lossy(tree.name_bytes(cid)).to_lowercase();
                name.contains(&flt)
            })
            .collect();

        let sort_by = self.sort_by;
        let rev = self.sort_reverse;
        let prev_ref = self.prev.as_ref();

        list.sort_by(|&a, &b| {
            let na = tree.node(a);
            let nb = tree.node(b);
            let ord = match sort_by {
                SortKey::Size => nb.size.cmp(&na.size),
                SortKey::Name => tree
                    .name_bytes(a)
                    .to_ascii_lowercase()
                    .cmp(&tree.name_bytes(b).to_ascii_lowercase())
                    .then_with(|| tree.name_bytes(a).cmp(tree.name_bytes(b))),
                SortKey::Date => nb.mod_time.cmp(&na.mod_time),
                SortKey::Growth => {
                    let da = prev_ref.map(|p| p.delta(tree, a).0).unwrap_or(0);
                    let db = prev_ref.map(|p| p.delta(tree, b).0).unwrap_or(0);
                    db.cmp(&da)
                }
            };
            let ord = if rev { ord.reverse() } else { ord };
            // Deterministic tie-breaker (matching Go's TestSortReverseEqualValuesDeterministic)
            ord.then_with(|| tree.name_bytes(a).cmp(tree.name_bytes(b)))
        });

        self.max_size = list.iter().map(|&id| tree.node(id).size).max().unwrap_or(0);
        self.entries = list;
        if self.entries.is_empty() {
            self.selected = 0;
            self.offset = 0;
        } else if self.selected >= self.entries.len() {
            self.selected = self.entries.len() - 1;
        }
        self.clamp_offset();
    }

    fn clamp_offset(&mut self) {
        let vis = self.list_height();
        if self.selected < self.offset {
            self.offset = self.selected;
        } else if self.selected >= self.offset + vis {
            self.offset = self.selected + 1 - vis;
        }
    }

    fn clamp_overlay(&mut self) {
        let len = self.overlay_len();
        if len == 0 {
            self.over_sel = 0;
            self.over_off = 0;
            return;
        }
        if self.over_sel >= len {
            self.over_sel = len - 1;
        }
        let rows = self.list_height().saturating_sub(1).max(1);
        if self.over_sel < self.over_off {
            self.over_off = self.over_sel;
        } else if self.over_sel >= self.over_off + rows {
            self.over_off = self.over_sel + 1 - rows;
        }
    }

    pub fn current_top_files(&self) -> Vec<NodeId> {
        let Some(tree) = &self.tree else {
            return Vec::new();
        };
        if let Some((cached_dir, ref files)) = self.top_files_cache {
            if cached_dir == self.current {
                return files.clone();
            }
        }
        tree.top_files(self.current, 100)
    }

    pub fn overlay_len(&self) -> usize {
        match self.mode {
            ViewMode::TopFiles => self.current_top_files().len(),
            ViewMode::Errors => self.scan_errs.len(),
            ViewMode::Marks => self.marked_roots().len(),
            ViewMode::Why => self.why_lines.as_ref().map_or(1, |v| v.len()),
            ViewMode::Activity => self.act_lines.as_ref().map_or(1, |v| v.len()),
            ViewMode::Help => super::view::HELP_LINES.len(),
            ViewMode::List => 0,
        }
    }

    pub fn handle_key(&mut self, key: Key) -> Action {
        if key == Key::CtrlC {
            return Action::Quit;
        }

        // Delete confirmation modal has priority
        if let Some(confirm) = self.confirm.take() {
            match key {
                Key::Char('o') | Key::Char('O') | Key::Char('y') | Key::Char('Y') => {
                    self.apply_delete(confirm.nodes);
                }
                _ => {
                    self.set_status("Suppression annulée", false);
                }
            }
            return Action::None;
        }

        // Update keys work while scanning, like Go, but are plain text in a filter.
        if key == Key::Char('u') && !self.filter_active && self.update_state == UpdateState::Ready {
            self.pending_update = self.update_file.clone();
            return Action::InstallUpdate;
        }
        if key == Key::Char('i')
            && !self.filter_active
            && matches!(
                self.update_state,
                UpdateState::Downloading | UpdateState::Ready | UpdateState::Notice
            )
        {
            if !self.update_file.is_empty() {
                let _ = std::fs::remove_file(&self.update_file);
            }
            self.update_state = UpdateState::Dismissed;
            self.update_file.clear();
            return Action::None;
        }

        // While scanning, only 'q' quits
        if self.state == State::Scanning {
            if key == Key::Char('q') {
                return Action::Quit;
            }
            return Action::None;
        }

        // Incremental search/filter input mode
        if self.filter_active {
            match key {
                Key::Esc => {
                    self.filter.clear();
                    self.filter_active = false;
                    self.selected = 0;
                    self.offset = 0;
                    self.refresh_entries();
                }
                Key::Enter => {
                    self.filter_active = false;
                }
                Key::Backspace => {
                    self.filter.pop();
                    self.selected = 0;
                    self.offset = 0;
                    self.refresh_entries();
                }
                Key::Char(c) if !c.is_control() => {
                    self.filter.push(c);
                    self.selected = 0;
                    self.offset = 0;
                    self.refresh_entries();
                }
                _ => {}
            }
            return Action::None;
        }

        if key == Key::Char('q') {
            return Action::Quit;
        }

        if self.mode != ViewMode::List {
            return self.handle_overlay_key(key);
        }

        self.status.clear();
        self.status_err = false;

        match key {
            Key::Char('/') => {
                self.filter_active = true;
            }
            Key::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.selected = 0;
                    self.offset = 0;
                    self.refresh_entries();
                }
            }
            Key::Up | Key::Char('k') => {
                if self.selected > 0 {
                    self.selected -= 1;
                    self.clamp_offset();
                }
            }
            Key::Down | Key::Char('j') => {
                if self.selected + 1 < self.entries.len() {
                    self.selected += 1;
                    self.clamp_offset();
                }
            }
            Key::PgUp | Key::CtrlB => {
                let page = self.list_height();
                self.selected = self.selected.saturating_sub(page);
                self.clamp_offset();
            }
            Key::PgDown | Key::CtrlF | Key::CtrlD => {
                let page = self.list_height();
                if !self.entries.is_empty() {
                    self.selected = (self.selected + page).min(self.entries.len() - 1);
                    self.clamp_offset();
                }
            }
            Key::Home | Key::Char('g') => {
                self.selected = 0;
                self.clamp_offset();
            }
            Key::End | Key::Char('G') => {
                if !self.entries.is_empty() {
                    self.selected = self.entries.len() - 1;
                    self.clamp_offset();
                }
            }
            Key::Char('s') => self.toggle_sort(SortKey::Size),
            Key::Char('n') => self.toggle_sort(SortKey::Name),
            Key::Char('t') => self.toggle_sort(SortKey::Date),
            Key::Char('c') => {
                if self.prev.is_none() {
                    self.set_status("Pas d'instantané précédent pour la croissance", false);
                } else {
                    self.toggle_sort(SortKey::Growth);
                }
            }
            Key::Enter | Key::Right | Key::Char('l') => {
                if let Some(&id) = self.entries.get(self.selected) {
                    let is_dir = self.tree.as_ref().is_some_and(|t| t.node(id).is_dir());
                    if is_dir {
                        self.enter_dir(id);
                    }
                }
            }
            Key::Backspace | Key::Left | Key::Char('h') => {
                self.leave_dir();
            }
            Key::Char(' ') => {
                if let Some(&id) = self.entries.get(self.selected) {
                    self.toggle_mark(id);
                }
            }
            Key::Char('m') => {
                self.mode = ViewMode::Marks;
                self.over_sel = 0;
                self.over_off = 0;
            }
            Key::Char('d') | Key::Delete => {
                if let Some(&id) = self.entries.get(self.selected) {
                    self.request_delete(vec![id]);
                }
            }
            Key::Char('f') => {
                let files = self.current_top_files();
                self.top_files_cache = Some((self.current, files));
                self.mode = ViewMode::TopFiles;
                self.over_sel = 0;
                self.over_off = 0;
            }
            Key::Char('e') => {
                if self.error_count == 0 {
                    self.set_status("Aucun dossier illisible", false);
                } else {
                    self.mode = ViewMode::Errors;
                    self.over_sel = 0;
                    self.over_off = 0;
                }
            }
            Key::Char('?') => {
                self.mode = ViewMode::Help;
                self.over_sel = 0;
                self.over_off = 0;
            }
            Key::Char('w') => {
                self.open_why();
            }
            Key::Char('a') => {
                if !self.live_enabled {
                    self.set_status("Activité en direct indisponible sur ce système", true);
                } else {
                    self.mode = ViewMode::Activity;
                    self.over_sel = 0;
                    self.over_off = 0;
                    self.act_lines = None;
                    self.act_gen = self.act_gen.wrapping_add(1);
                    return Action::StartActivity;
                }
            }
            Key::Char('y') => {
                if let Some(&id) = self.entries.get(self.selected) {
                    if let Some(tree) = &self.tree {
                        let p = String::from_utf8_lossy(&tree.path_bytes(id)).into_owned();
                        self.set_status(&format!("Chemin copié : {}", clean_str(&p)), false);
                        return Action::CopyOsc52(p);
                    }
                }
            }
            Key::Char('r') => {
                self.rescan_current();
            }
            _ => {}
        }
        Action::None
    }

    fn handle_overlay_key(&mut self, key: Key) -> Action {
        match key {
            Key::Esc | Key::Backspace | Key::Left | Key::Char('h') => {
                self.mode = ViewMode::List;
                return Action::None;
            }
            Key::Char('?') if self.mode == ViewMode::Help => {
                self.mode = ViewMode::List;
                return Action::None;
            }
            Key::Up | Key::Char('k') => {
                if self.over_sel > 0 {
                    self.over_sel -= 1;
                    self.clamp_overlay();
                }
                return Action::None;
            }
            Key::Down | Key::Char('j') => {
                let len = self.overlay_len();
                if self.over_sel + 1 < len {
                    self.over_sel += 1;
                    self.clamp_overlay();
                }
                return Action::None;
            }
            Key::PgUp | Key::CtrlB => {
                let page = self.list_height().saturating_sub(1).max(1);
                self.over_sel = self.over_sel.saturating_sub(page);
                self.clamp_overlay();
                return Action::None;
            }
            Key::PgDown | Key::CtrlF | Key::CtrlD => {
                let page = self.list_height().saturating_sub(1).max(1);
                let len = self.overlay_len();
                if len > 0 {
                    self.over_sel = (self.over_sel + page).min(len - 1);
                    self.clamp_overlay();
                }
                return Action::None;
            }
            Key::Home | Key::Char('g') => {
                self.over_sel = 0;
                self.clamp_overlay();
                return Action::None;
            }
            Key::End | Key::Char('G') => {
                let len = self.overlay_len();
                if len > 0 {
                    self.over_sel = len - 1;
                    self.clamp_overlay();
                }
                return Action::None;
            }
            _ => {}
        }

        match self.mode {
            ViewMode::TopFiles => match key {
                Key::Char('f') => self.mode = ViewMode::List,
                Key::Enter | Key::Right | Key::Char('l') => {
                    if let Some(&id) = self.current_top_files().get(self.over_sel) {
                        self.mode = ViewMode::List;
                        self.reveal(id);
                    }
                }
                Key::Char(' ') => {
                    if let Some(&id) = self.current_top_files().get(self.over_sel) {
                        self.toggle_mark(id);
                    }
                }
                Key::Char('d') | Key::Delete => {
                    if let Some(&id) = self.current_top_files().get(self.over_sel) {
                        self.request_delete(vec![id]);
                    }
                }
                Key::Char('y') => {
                    if let Some(&id) = self.current_top_files().get(self.over_sel) {
                        if let Some(tree) = &self.tree {
                            let p = String::from_utf8_lossy(&tree.path_bytes(id)).into_owned();
                            self.set_status(&format!("Chemin copié : {}", clean_str(&p)), false);
                            return Action::CopyOsc52(p);
                        }
                    }
                }
                _ => {}
            },
            ViewMode::Errors => match key {
                Key::Char('e') => self.mode = ViewMode::List,
                Key::Char('y') => {
                    if let Some(e) = self.scan_errs.get(self.over_sel) {
                        let p = String::from_utf8_lossy(&e.path).into_owned();
                        self.set_status(&format!("Chemin copié : {}", clean_str(&p)), false);
                        return Action::CopyOsc52(p);
                    }
                }
                _ => {}
            },
            ViewMode::Marks => match key {
                Key::Char('m') => self.mode = ViewMode::List,
                Key::Char('x') => match self.write_plan() {
                    Ok(p) => self.set_status(&format!("Plan écrit : {}", p.display()), false),
                    Err(e) => self.set_status(&format!("Erreur écriture plan : {}", e), true),
                },
                Key::Char('D') => {
                    let roots = self.marked_roots();
                    if !roots.is_empty() {
                        self.request_delete(roots);
                    }
                }
                Key::Char(' ') | Key::Delete => {
                    if let Some(&id) = self.marked_roots().get(self.over_sel) {
                        self.toggle_mark(id);
                        self.clamp_overlay();
                    }
                }
                Key::Enter | Key::Right | Key::Char('l') => {
                    if let Some(&id) = self.marked_roots().get(self.over_sel) {
                        self.mode = ViewMode::List;
                        self.reveal(id);
                    }
                }
                Key::Char('y') => {
                    if let Some(&id) = self.marked_roots().get(self.over_sel) {
                        if let Some(tree) = &self.tree {
                            let p = String::from_utf8_lossy(&tree.path_bytes(id)).into_owned();
                            self.set_status(&format!("Chemin copié : {}", clean_str(&p)), false);
                            return Action::CopyOsc52(p);
                        }
                    }
                }
                _ => {}
            },
            ViewMode::Why => {
                if key == Key::Char('w') {
                    self.mode = ViewMode::List;
                }
            }
            ViewMode::Activity if key == Key::Char('a') => {
                self.mode = ViewMode::List;
            }
            _ => {}
        }
        Action::None
    }

    pub fn toggle_sort(&mut self, key: SortKey) {
        if self.sort_by == key {
            self.sort_reverse = !self.sort_reverse;
        } else {
            self.sort_by = key;
            self.sort_reverse = false;
        }
        self.selected = 0;
        self.offset = 0;
        self.refresh_entries();
    }

    fn attached(&self, id: NodeId) -> bool {
        self.tree.as_ref().is_some_and(|t| t.is_attached(id))
    }

    /// Show the root again when the current directory left the tree.
    fn leave_detached_dir(&mut self) {
        if self.attached(self.current) {
            return;
        }
        if let Some(root) = self.tree.as_ref().map(|t| t.root) {
            self.enter_dir(root);
        }
    }

    pub fn enter_dir(&mut self, dir: NodeId) {
        if !self.attached(dir) {
            return;
        }
        if !self.current.is_none() {
            self.cache.insert(
                self.current,
                DirViewCache {
                    selected: self.selected,
                    offset: self.offset,
                },
            );
        }
        self.current = dir;
        self.filter.clear();
        self.filter_active = false;
        if let Some(tree) = &self.tree {
            self.path = String::from_utf8_lossy(&tree.path_bytes(dir)).into_owned();
        }
        if let Some(&cached) = self.cache.get(&dir) {
            self.selected = cached.selected;
            self.offset = cached.offset;
        } else {
            self.selected = 0;
            self.offset = 0;
        }
        self.top_files_cache = None;
        self.refresh_entries();
        if !self.imported {
            self.refresh_disk_info();
        }
    }

    pub fn leave_dir(&mut self) {
        let parent = match &self.tree {
            Some(tree) if !self.current.is_none() => tree.parent(self.current),
            _ => NodeId::NONE,
        };
        if parent.is_none() {
            return;
        }
        let child = self.current;
        self.enter_dir(parent);
        if let Some(pos) = self.entries.iter().position(|&id| id == child) {
            self.selected = pos;
            self.clamp_offset();
        }
    }

    pub fn reveal(&mut self, target: NodeId) {
        let parent = match &self.tree {
            Some(tree) => tree.parent(target),
            None => NodeId::NONE,
        };
        if parent.is_none() {
            return;
        }
        self.enter_dir(parent);
        if let Some(pos) = self.entries.iter().position(|&id| id == target) {
            self.selected = pos;
            self.clamp_offset();
        }
    }

    fn refresh_disk_info(&mut self) {
        let d = crate::get_disk_info(self.path.as_bytes());
        if d.total > 0 {
            self.disk = d;
        }
    }

    pub fn toggle_mark(&mut self, id: NodeId) {
        let is_root = self.tree.as_ref().is_none_or(|t| t.root == id);
        if id.is_none() || is_root || !self.attached(id) {
            return;
        }
        if self.marks.remove(&id) {
            if let Some(pos) = self.mark_order.iter().position(|&x| x == id) {
                self.mark_order.remove(pos);
            }
        } else {
            self.marks.insert(id);
            self.mark_order.push(id);
        }
    }

    /// Marked nodes not covered by a marked ancestor; never a detached one.
    pub fn marked_roots(&self) -> Vec<NodeId> {
        let Some(tree) = &self.tree else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for &id in &self.mark_order {
            if !self.marks.contains(&id) {
                continue;
            }
            let mut covered = false;
            let mut top = id;
            let mut anc = tree.parent(id);
            while !anc.is_none() {
                if self.marks.contains(&anc) {
                    covered = true;
                    break;
                }
                top = anc;
                anc = tree.parent(anc);
            }
            if !covered && top == tree.root {
                out.push(id);
            }
        }
        out
    }

    pub fn mark_totals(&self) -> (i64, i64) {
        let Some(tree) = &self.tree else {
            return (0, 0);
        };
        let mut total = 0i64;
        let mut free = 0i64;
        for id in self.marked_roots() {
            total += tree.node(id).size;
            free += tree.freeable(id, &self.pinned);
        }
        (total, free)
    }

    pub fn plan_text(&self, now_sec: i64) -> String {
        let marked = self.marked_roots();
        let (total, free) = self.mark_totals();
        let host = if self.imported {
            let h = self.host_prefix.trim_end_matches(':');
            if h.is_empty() {
                "(import)".to_string()
            } else {
                h.to_string()
            }
        } else {
            crate::get_hostname()
        };
        let mut out = String::new();
        out.push_str("#!/bin/sh\n");
        out.push_str(&format!(
            "# Plan de nettoyage généré par disk-explorer {} le {}\n",
            clean_str(&self.version),
            fmt_datetime(now_sec)
        ));
        if let Some(tree) = &self.tree {
            let rp_bytes = tree.path_bytes(tree.root);
            let rp = String::from_utf8_lossy(&rp_bytes);
            out.push_str(&format!(
                "# Hôte : {} — racine analysée : {}\n",
                clean_str(&host),
                clean_str(&rp)
            ));
        }
        out.push_str(&format!(
            "# {} élément(s), {} au total, environ {} réellement libérés\n",
            marked.len(),
            format_size(total),
            format_size(free)
        ));
        out.push_str(
            "# RELISEZ AVANT D'EXÉCUTER. Les suggestions spécifiques (commandes dédiées)\n",
        );
        out.push_str("# sont préférables à rm quand elles existent.\n");
        out.push_str("set -eu\n");
        if let Some(tree) = &self.tree {
            for id in marked {
                let n = tree.node(id);
                let path = String::from_utf8_lossy(&tree.path_bytes(id)).into_owned();
                out.push('\n');
                out.push_str(&format!(
                    "# {} — {}\n",
                    format_size(n.size),
                    clean_str(&path)
                ));
                let f = tree.freeable(id, &self.pinned);
                if f < n.size {
                    out.push_str(&format!(
                        "# libère seulement {} (liens durs ailleurs)\n",
                        format_size(f)
                    ));
                }
                if let Some(ann) = &self.annotator {
                    if let Some(a) = ann.borrow_mut().lookup(&path, n.is_dir()) {
                        if !a.label.is_empty() {
                            out.push_str(&format!("# {}\n", clean_str(&a.label)));
                        }
                        if !a.cleanup.is_empty() {
                            out.push_str(&format!("# suggestion : {}\n", clean_str(&a.cleanup)));
                        }
                    }
                }
                if has_control(&path) {
                    out.push_str("# IGNORÉ : le chemin contient des caractères de contrôle (saut de ligne…),\n");
                    out.push_str("# à supprimer manuellement après vérification.\n");
                    continue;
                }
                if n.is_dir() {
                    out.push_str(&format!("rm -rf -- {}\n", shell_quote(&path)));
                } else {
                    out.push_str(&format!("rm -f -- {}\n", shell_quote(&path)));
                }
            }
        }
        out
    }

    pub fn write_plan(&self) -> std::io::Result<PathBuf> {
        let dir = std::env::var("DISK_EXPLORER_PLAN_DIR")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ".".to_string());
        let now = now_unix();
        let name =
            Path::new(&dir).join(format!("disk-explorer-plan-{}.sh", fmt_datetime_file(now)));
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&name)?;
        f.write_all(self.plan_text(now).as_bytes())?;
        Ok(fs::canonicalize(&name).unwrap_or(name))
    }

    pub fn request_delete(&mut self, nodes: Vec<NodeId>) {
        if self.imported {
            self.set_status("Mode distant/importé : suppression impossible ici (utilisez [m] puis [x] pour écrire un plan)", true);
            return;
        }
        if self.read_only {
            self.set_status(
                "Mode lecture seule (--read-only) : suppression interdite",
                true,
            );
            return;
        }
        let Some(tree) = &self.tree else { return };
        let filtered: Vec<NodeId> = nodes
            .into_iter()
            .filter(|&id| id != tree.root && tree.is_attached(id))
            .collect();
        if filtered.is_empty() {
            return;
        }
        let mut total = 0i64;
        let mut free = 0i64;
        for &id in &filtered {
            total += tree.node(id).size;
            free += tree.freeable(id, &self.pinned);
        }
        self.confirm = Some(ConfirmState {
            nodes: filtered,
            total,
            free,
        });
    }

    pub fn apply_delete(&mut self, nodes: Vec<NodeId>) {
        if self.imported || self.read_only {
            self.set_status("Suppression interdite en lecture seule", true);
            return;
        }
        let mut removed = 0usize;
        let mut errs: Vec<String> = Vec::new();
        for id in nodes {
            let (path_bytes, is_dir) = match &self.tree {
                Some(t) if id != t.root && t.is_attached(id) => {
                    (t.path_bytes(id), t.node(id).is_dir())
                }
                Some(_) => {
                    errs.push("élément hors de l'arbre analysé, suppression refusée".to_string());
                    continue;
                }
                None => continue,
            };
            let p = Path::new(std::ffi::OsStr::from_bytes(&path_bytes));
            let res = if is_dir {
                fs::remove_dir_all(p)
            } else {
                fs::remove_file(p)
            };
            match res {
                Ok(()) => {
                    if let Some(t) = &mut self.tree {
                        t.remove_node(id);
                    }
                    removed += 1;
                }
                Err(e) => {
                    errs.push(format!("{} : {}", String::from_utf8_lossy(&path_bytes), e));
                }
            }
        }
        // Marks of the deleted nodes and of all their descendants.
        if let Some(t) = &self.tree {
            self.marks.retain(|&id| t.is_attached(id));
        }
        self.mark_order.retain(|id| self.marks.contains(id));
        self.top_files_cache = None;
        self.leave_detached_dir();
        self.refresh_entries();
        self.clamp_overlay();
        self.refresh_disk_info();
        if errs.is_empty() {
            self.set_status(&format!("{} élément(s) supprimé(s)", removed), false);
        } else {
            self.set_status(
                &format!(
                    "{} supprimé(s), {} erreur(s) : {}",
                    removed,
                    errs.len(),
                    errs[0]
                ),
                true,
            );
        }
    }

    /// Marks strictly below the current directory, with their names from it.
    fn marks_below_current(&self) -> HashMap<NodeId, Vec<Vec<u8>>> {
        let mut out = HashMap::new();
        let Some(tree) = &self.tree else { return out };
        for &id in &self.mark_order {
            let mut names = Vec::new();
            let mut cur = id;
            while !cur.is_none() && cur != self.current {
                names.push(tree.name_bytes(cur).to_vec());
                cur = tree.parent(cur);
            }
            if cur == self.current && !names.is_empty() {
                names.reverse();
                out.insert(id, names);
            }
        }
        out
    }

    /// After a rescan, move marks to the fresh nodes. A mark whose path is
    /// gone, or changed between file and directory, is dropped.
    fn remap_marks(&mut self, below: HashMap<NodeId, Vec<Vec<u8>>>) {
        let Some(tree) = &self.tree else { return };
        let current = self.current;
        self.mark_order.retain_mut(|id| match below.get(id) {
            None => true,
            Some(names) => match tree.descend(current, names) {
                Some(new) if tree.node(new).is_dir() == tree.node(*id).is_dir() => {
                    *id = new;
                    true
                }
                _ => false,
            },
        });
        self.marks = self.mark_order.iter().copied().collect();
    }

    pub fn rescan_current(&mut self) {
        if self.imported {
            self.set_status("Rescan indisponible sur un arbre distant/importé", true);
            return;
        }
        if self.current.is_none() {
            return;
        }
        if !self.attached(self.current) {
            self.leave_detached_dir();
            self.set_status("Dossier hors de l'arbre analysé : retour à la racine", true);
            return;
        }
        let path_bytes = match &self.tree {
            Some(t) => t.path_bytes(self.current),
            None => return,
        };
        self.rescanning = true;
        match scanner::scan(&path_bytes, &self.scan_opts) {
            Ok(fresh) if !self.tree.as_ref().is_some_and(|t| t.can_graft(&fresh.tree)) => {
                self.set_status(
                    "Trop de rescans dans cette session : relancez disk-explorer",
                    true,
                );
            }
            Ok(fresh) => {
                let below = self.marks_below_current();
                if let Some(tree) = &mut self.tree {
                    tree.graft_subtree(self.current, fresh.tree);
                }
                self.remap_marks(below);
                self.top_files_cache = None;
                self.refresh_entries();
                self.refresh_disk_info();
                self.set_status("Dossier rescanné", false);
            }
            Err(e) => {
                self.set_status(&format!("Erreur rescan : {}", e), true);
            }
        }
        self.rescanning = false;
    }

    fn open_why(&mut self) {
        if self.imported {
            self.set_status("--why analyse uniquement la machine locale", true);
            return;
        }
        let p = Path::new(&self.path);
        match reconcile::stat_fs(p) {
            Ok(fs_info) => {
                let scanned = self.dev_bytes.get(&fs_info.dev).copied().unwrap_or(0);
                let whole_fs = self
                    .tree
                    .as_ref()
                    .map(|t| String::from_utf8_lossy(&t.path_bytes(t.root)) == fs_info.mount_point)
                    .unwrap_or(false)
                    && self.same_device;
                let (deleted, hidden) = reconcile::deleted_open(fs_info.dev);
                let rep = reconcile::build(
                    fs_info,
                    scanned,
                    whole_fs,
                    self.error_count,
                    deleted,
                    hidden,
                );
                let mut buf = Vec::new();
                let _ = reconcile::render(&mut buf, &rep, 20);
                let text = String::from_utf8_lossy(&buf);
                self.why_lines = Some(text.lines().map(|l| l.to_string()).collect());
                self.mode = ViewMode::Why;
                self.over_sel = 0;
                self.over_off = 0;
            }
            Err(e) => {
                self.set_status(&format!("--why impossible : {}", e), true);
            }
        }
    }

    pub fn set_status(&mut self, msg: &str, is_err: bool) {
        // Messages embed file names and system errors: untrusted.
        self.status = clean_str(msg).into_owned();
        self.status_err = is_err;
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn has_control(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7f)
}
