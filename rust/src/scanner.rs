#![allow(dead_code)]
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ffi::CString;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering as AtomicOrd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::timeutil::now_unix;

pub const RECENT_WINDOW_SECS: i64 = 24 * 3600;
pub const MAX_ERRORS: usize = 1000;

pub const FLAG_UNREADABLE: u8 = 1 << 0;
pub const FLAG_HARDLINK: u8 = 1 << 1;
pub const FLAG_MOUNT_ROOT: u8 = 1 << 2;
pub const FLAG_PARTIAL: u8 = 1 << 3;
pub const FLAG_IS_DIR: u8 = 1 << 4;

/// Compact 32-bit node handle: top 7 bits = arena/worker id (0..=126), low 25 bits = local index.
/// u32::MAX is NONE.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct NodeId(pub u32);

impl NodeId {
    pub const NONE: NodeId = NodeId(u32::MAX);

    #[inline(always)]
    pub fn new(arena: usize, idx: usize) -> Self {
        // Real asserts, not debug_assert: past these limits the packed id
        // would silently designate another node (release builds included).
        assert!(arena < 127, "arena id overflow: {arena}");
        assert!(idx < (1 << 25), "node index overflow in arena: {idx}");
        NodeId(((arena as u32) << 25) | (idx as u32))
    }

    #[inline(always)]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline(always)]
    pub fn arena(self) -> usize {
        (self.0 >> 25) as usize
    }

    #[inline(always)]
    pub fn idx(self) -> usize {
        (self.0 & 0x01ff_ffff) as usize
    }
}

/// Compact node stored contiguously in per-worker arenas (zero pointers, zero per-dir Vec).
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub name_off: u32,
    pub name_len: u32,
    pub size: i64,
    pub own_size: i64,
    pub mod_time: i64,
    pub parent: NodeId,
    pub first_child: NodeId,
    pub next_sibling: NodeId,
    pub file_count: i32,
    pub dir_count: i32,
    pub flags: u8,
}

impl Node {
    #[inline(always)]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_IS_DIR) != 0
    }

    #[inline(always)]
    pub fn incomplete(&self) -> bool {
        (self.flags & (FLAG_UNREADABLE | FLAG_PARTIAL)) != 0
    }
}

#[derive(Clone, Debug)]
pub struct ScanError {
    pub path: Vec<u8>,
    pub err: String,
}

#[derive(Clone, Copy, Debug)]
pub struct LinkRef {
    pub node: NodeId,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct DirPatch {
    pub node: NodeId,
    pub own_size: i64,
    pub flags: u8,
    pub first_child: NodeId,
}

pub struct WorkerArena {
    pub nodes: Vec<Node>,
    pub names: Vec<u8>,
    pub links: Vec<LinkRef>,
    pub errs: Vec<ScanError>,
    pub mount_devs: Vec<(NodeId, u64)>,
    pub patches: Vec<DirPatch>,
}

impl WorkerArena {
    pub fn new() -> Self {
        Self {
            nodes: Vec::with_capacity(256),
            names: Vec::with_capacity(8192),
            links: Vec::new(),
            errs: Vec::new(),
            mount_devs: Vec::new(),
            patches: Vec::new(),
        }
    }

    #[inline]
    pub fn alloc_node(
        &mut self,
        arena_id: usize,
        name: &[u8],
        parent: NodeId,
        is_dir: bool,
        mod_time: i64,
    ) -> NodeId {
        let off = self.names.len() as u32;
        self.names.extend_from_slice(name);
        let len = name.len() as u32;
        let idx = self.nodes.len();
        self.nodes.push(Node {
            name_off: off,
            name_len: len,
            size: 0,
            own_size: 0,
            mod_time,
            parent,
            first_child: NodeId::NONE,
            next_sibling: NodeId::NONE,
            file_count: 0,
            dir_count: 0,
            flags: if is_dir { FLAG_IS_DIR } else { 0 },
        });
        NodeId::new(arena_id, idx)
    }

    #[inline]
    pub fn add_error(&mut self, path: Vec<u8>, err: String) {
        if self.errs.len() < MAX_ERRORS {
            self.errs.push(ScanError { path, err });
        }
    }
}

pub struct Tree {
    pub arenas: Vec<WorkerArena>,
    pub root: NodeId,
}

impl Tree {
    #[inline(always)]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.arenas[id.arena()].nodes[id.idx()]
    }

    #[inline(always)]
    pub fn node_mut(&mut self, id: NodeId) -> &mut Node {
        &mut self.arenas[id.arena()].nodes[id.idx()]
    }

    #[inline(always)]
    pub fn name_bytes(&self, id: NodeId) -> &[u8] {
        let a = &self.arenas[id.arena()];
        let n = &a.nodes[id.idx()];
        let start = n.name_off as usize;
        let end = start + n.name_len as usize;
        &a.names[start..end]
    }

    pub fn children(&self, id: NodeId) -> ChildIter<'_> {
        ChildIter {
            tree: self,
            cur: self.node(id).first_child,
        }
    }

    pub fn path_bytes(&self, id: NodeId) -> Vec<u8> {
        let mut chain = Vec::with_capacity(16);
        let mut cur = id;
        while !cur.is_none() {
            chain.push(cur);
            cur = self.node(cur).parent;
        }
        chain.reverse();
        let mut out = Vec::with_capacity(64);
        for (i, cid) in chain.into_iter().enumerate() {
            let name = self.name_bytes(cid);
            if i == 0 {
                out.extend_from_slice(name);
            } else {
                if out != b"/" {
                    out.push(b'/');
                }
                out.extend_from_slice(name);
            }
        }
        out
    }

    pub fn rel_path_bytes(&self, root: NodeId, id: NodeId) -> Vec<u8> {
        if id == root {
            return Vec::new();
        }
        let mut chain = Vec::with_capacity(16);
        let mut cur = id;
        while !cur.is_none() && cur != root {
            chain.push(cur);
            cur = self.node(cur).parent;
        }
        chain.reverse();
        let mut out = Vec::with_capacity(64);
        for (i, cid) in chain.into_iter().enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            out.extend_from_slice(self.name_bytes(cid));
        }
        out
    }

    pub fn freeable(&self, id: NodeId, pinned: &HashMap<NodeId, i64>) -> i64 {
        let sz = self.node(id).size;
        let p = pinned.get(&id).copied().unwrap_or(0);
        (sz - p).max(0)
    }

    /// True when `id` climbs up to the root. The path of a detached node is
    /// relative: it must never be handed to the filesystem.
    pub fn is_attached(&self, id: NodeId) -> bool {
        let mut cur = id;
        while !cur.is_none() {
            if cur == self.root {
                return true;
            }
            cur = self.node(cur).parent;
        }
        false
    }

    /// Look up a descendant of `dir` by its names, outermost first.
    pub fn descend(&self, dir: NodeId, names: &[Vec<u8>]) -> Option<NodeId> {
        names.iter().try_fold(dir, |cur, name| {
            self.children(cur)
                .find(|&c| self.name_bytes(c) == name.as_slice())
        })
    }

    /// Unlink `id` from its parent and subtract its size/file/dir counts up to the root.
    pub fn remove_node(&mut self, id: NodeId) {
        if id.is_none() || id == self.root {
            return;
        }
        let n = *self.node(id);
        let parent = n.parent;
        if parent.is_none() {
            return;
        }
        // Unlink from parent's singly-linked child list
        let mut cur = self.node(parent).first_child;
        let mut prev = NodeId::NONE;
        while !cur.is_none() {
            let next = self.node(cur).next_sibling;
            if cur == id {
                if prev.is_none() {
                    self.node_mut(parent).first_child = next;
                } else {
                    self.node_mut(prev).next_sibling = next;
                }
                break;
            }
            prev = cur;
            cur = next;
        }
        self.node_mut(id).parent = NodeId::NONE;
        self.node_mut(id).next_sibling = NodeId::NONE;

        let d_size = n.size;
        let d_files = n.file_count + if n.is_dir() { 0 } else { 1 };
        let d_dirs = n.dir_count + if n.is_dir() { 1 } else { 0 };
        let mut anc = parent;
        while !anc.is_none() {
            let a = self.node_mut(anc);
            a.size = (a.size - d_size).max(0);
            a.file_count = (a.file_count - d_files).max(0);
            a.dir_count = (a.dir_count - d_dirs).max(0);
            anc = a.parent;
        }
    }

    /// Each graft adds an arena and `NodeId` only has 7 bits for it: past the
    /// limit, ids would wrap around and designate other files.
    pub fn can_graft(&self) -> bool {
        self.arenas.len() < 127
    }

    /// Replace `target`'s children and stats with those of `fresh.root`,
    /// grafting `fresh`'s arenas into `self` and propagating deltas up to root.
    /// The replaced nodes are detached (see `is_attached`).
    /// The caller checks `can_graft` first.
    pub fn graft_subtree(&mut self, target: NodeId, fresh: Tree) {
        let old = *self.node(target);
        let fr = *fresh.node(fresh.root);

        let mut stale = old.first_child;
        while !stale.is_none() {
            let n = self.node_mut(stale);
            n.parent = NodeId::NONE;
            stale = n.next_sibling;
        }

        // Merge all arenas of `fresh` into one new arena in `self` (keeps arena_id < 127).
        let new_arena_id = self.arenas.len();
        let mut merged = WorkerArena::new();
        let mut remap: HashMap<NodeId, NodeId> = HashMap::new();

        // BFS from fresh.root's children
        let mut queue: Vec<(NodeId, NodeId)> = Vec::new();
        let mut c = fresh.node(fresh.root).first_child;
        let mut top_children: Vec<NodeId> = Vec::new();
        while !c.is_none() {
            top_children.push(c);
            c = fresh.node(c).next_sibling;
        }
        for &old_cid in &top_children {
            let cn = *fresh.node(old_cid);
            let new_cid = merged.alloc_node(
                new_arena_id,
                fresh.name_bytes(old_cid),
                target,
                cn.is_dir(),
                cn.mod_time,
            );
            {
                let dst = &mut merged.nodes[new_cid.idx()];
                dst.size = cn.size;
                dst.own_size = cn.own_size;
                dst.file_count = cn.file_count;
                dst.dir_count = cn.dir_count;
                dst.flags = cn.flags;
            }
            remap.insert(old_cid, new_cid);
            queue.push((old_cid, new_cid));
        }

        let mut head = 0;
        while head < queue.len() {
            let (old_id, new_id) = queue[head];
            head += 1;
            let mut ch = fresh.node(old_id).first_child;
            let mut first_new = NodeId::NONE;
            let mut prev_new = NodeId::NONE;
            while !ch.is_none() {
                let cn = *fresh.node(ch);
                let new_ch = merged.alloc_node(
                    new_arena_id,
                    fresh.name_bytes(ch),
                    new_id,
                    cn.is_dir(),
                    cn.mod_time,
                );
                {
                    let dst = &mut merged.nodes[new_ch.idx()];
                    dst.size = cn.size;
                    dst.own_size = cn.own_size;
                    dst.file_count = cn.file_count;
                    dst.dir_count = cn.dir_count;
                    dst.flags = cn.flags;
                }
                if first_new.is_none() {
                    first_new = new_ch;
                } else {
                    merged.nodes[prev_new.idx()].next_sibling = new_ch;
                }
                prev_new = new_ch;
                remap.insert(ch, new_ch);
                queue.push((ch, new_ch));
                ch = cn.next_sibling;
            }
            merged.nodes[new_id.idx()].first_child = first_new;
        }

        // Link top_children in order
        let mut first_top = NodeId::NONE;
        let mut prev_top = NodeId::NONE;
        for &old_cid in &top_children {
            let new_cid = remap[&old_cid];
            if first_top.is_none() {
                first_top = new_cid;
            } else {
                merged.nodes[prev_top.idx()].next_sibling = new_cid;
            }
            prev_top = new_cid;
        }

        self.arenas.push(merged);
        {
            let t = self.node_mut(target);
            t.first_child = first_top;
            t.size = fr.size;
            t.own_size = fr.own_size;
            t.file_count = fr.file_count;
            t.dir_count = fr.dir_count;
            t.flags = fr.flags;
        }

        let d_size = fr.size - old.size;
        let d_files = fr.file_count - old.file_count;
        let d_dirs = fr.dir_count - old.dir_count;
        let mut anc = old.parent;
        while !anc.is_none() {
            let a = self.node_mut(anc);
            a.size = (a.size + d_size).max(0);
            a.file_count = (a.file_count + d_files).max(0);
            a.dir_count = (a.dir_count + d_dirs).max(0);
            anc = a.parent;
        }
    }

    // A heap cannot contain more entries than the tree has nodes.
    fn top_capacity(&self, limit: usize) -> usize {
        let nodes: usize = self.arenas.iter().map(|a| a.nodes.len()).sum();
        limit.min(nodes).saturating_add(1)
    }

    pub fn top_files(&self, root: NodeId, limit: usize) -> Vec<NodeId> {
        if limit == 0 || root.is_none() {
            return Vec::new();
        }
        let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(self.top_capacity(limit));
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            let n = self.node(id);
            if !n.is_dir() {
                if n.size > 0 {
                    if heap.len() < limit {
                        heap.push(HeapItem { size: n.size, id });
                    } else if let Some(top) = heap.peek() {
                        if top.size < n.size {
                            heap.pop();
                            heap.push(HeapItem { size: n.size, id });
                        }
                    }
                }
            } else {
                let mut kids = Vec::new();
                for c in self.children(id) {
                    kids.push(c);
                }
                for c in kids.into_iter().rev() {
                    stack.push(c);
                }
            }
        }
        let mut out = vec![NodeId::NONE; heap.len()];
        for i in (0..out.len()).rev() {
            out[i] = heap.pop().unwrap().id;
        }
        out
    }
}

pub struct ChildIter<'a> {
    tree: &'a Tree,
    cur: NodeId,
}

impl<'a> Iterator for ChildIter<'a> {
    type Item = NodeId;

    #[inline(always)]
    fn next(&mut self) -> Option<NodeId> {
        if self.cur.is_none() {
            None
        } else {
            let id = self.cur;
            self.cur = self.tree.node(id).next_sibling;
            Some(id)
        }
    }
}

/// Exact port of Go's container/heap over fileHeap (min-heap by size)
/// so tie-breaking on equal file sizes matches Go byte-for-byte.
struct GoFileHeap {
    data: Vec<(i64, NodeId)>,
}

impl GoFileHeap {
    fn with_capacity(cap: usize) -> Self {
        Self {
            data: Vec::with_capacity(cap),
        }
    }
    #[inline]
    fn len(&self) -> usize {
        self.data.len()
    }
    #[inline]
    fn min_size(&self) -> i64 {
        self.data[0].0
    }
    #[inline]
    fn push(&mut self, size: i64, id: NodeId) {
        self.data.push((size, id));
        self.up(self.data.len() - 1);
    }
    #[inline]
    fn pop(&mut self) -> NodeId {
        let n = self.data.len() - 1;
        self.data.swap(0, n);
        self.down(0, n);
        self.data.pop().unwrap().1
    }
    #[inline]
    fn up(&mut self, mut j: usize) {
        while j > 0 {
            let i = (j - 1) / 2;
            if i == j || !(self.data[j].0 < self.data[i].0) {
                break;
            }
            self.data.swap(i, j);
            j = i;
        }
    }
    #[inline]
    fn down(&mut self, i0: usize, n: usize) {
        let mut i = i0;
        loop {
            let j1 = 2 * i + 1;
            if j1 >= n {
                break;
            }
            let mut j = j1;
            let j2 = j1 + 1;
            if j2 < n && self.data[j2].0 < self.data[j1].0 {
                j = j2;
            }
            if !(self.data[j].0 < self.data[i].0) {
                break;
            }
            self.data.swap(i, j);
            i = j;
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct HeapItem {
    size: i64,
    id: NodeId,
}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        other.size.cmp(&self.size)
    }
}
impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Clone, Debug)]
pub struct ScanOptions {
    pub same_device: bool,
    pub excludes: Vec<Vec<u8>>,
    pub workers: usize,
}

pub struct ScanResult {
    pub tree: Tree,
    pub files: usize,
    pub dirs: usize,
    pub size: i64,
    pub top_files: Vec<NodeId>,
    pub errors: Vec<ScanError>,
    pub error_count: usize,
    pub dev_bytes: HashMap<u64, i64>,
    pub pinned: HashMap<NodeId, i64>,
    pub recent: HashMap<NodeId, i64>,
    pub recent_since: i64,
    pub elapsed: Duration,
}

pub struct Analysis {
    pub top_files: Vec<NodeId>,
    pub recent: HashMap<NodeId, i64>,
    pub errors: Vec<ScanError>,
    pub error_count: usize,
}

/// Recompute TopFiles, Recent, and Errors from an already aggregated tree (imported).
pub fn analyze(tree: &Tree, recent_since: i64, top_n: usize) -> Analysis {
    let mut recent = HashMap::new();
    let mut errors = Vec::new();
    let mut error_count = 0usize;
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(tree.top_capacity(top_n));

    // Accumulators passed explicitly (Go port, hot path): a context struct
    // would churn the two recursive walkers for no behavioural gain.
    #[allow(clippy::too_many_arguments)]
    fn walk(
        tree: &Tree,
        id: NodeId,
        recent_since: i64,
        top_n: usize,
        heap: &mut BinaryHeap<HeapItem>,
        recent: &mut HashMap<NodeId, i64>,
        errors: &mut Vec<ScanError>,
        error_count: &mut usize,
    ) -> i64 {
        let n = tree.node(id);
        if !n.is_dir() {
            if n.size > 0 {
                if heap.len() < top_n {
                    heap.push(HeapItem { size: n.size, id });
                } else if top_n > 0 {
                    if let Some(top) = heap.peek() {
                        if top.size < n.size {
                            heap.pop();
                            heap.push(HeapItem { size: n.size, id });
                        }
                    }
                }
                if n.mod_time >= recent_since {
                    return n.size;
                }
            }
            return 0;
        }
        if (n.flags & FLAG_UNREADABLE) != 0 {
            *error_count += 1;
            if errors.len() < MAX_ERRORS {
                errors.push(ScanError {
                    path: tree.path_bytes(id),
                    err: "illisible lors du scan".to_string(),
                });
            }
        }
        let mut rec = 0i64;
        for c in tree.children(id) {
            rec += walk(
                tree,
                c,
                recent_since,
                top_n,
                heap,
                recent,
                errors,
                error_count,
            );
        }
        if rec > 0 {
            recent.insert(id, rec);
        }
        rec
    }

    if !tree.root.is_none() {
        walk(
            tree,
            tree.root,
            recent_since,
            top_n,
            &mut heap,
            &mut recent,
            &mut errors,
            &mut error_count,
        );
    }

    let mut top_files = vec![NodeId::NONE; heap.len()];
    for i in (0..top_files.len()).rev() {
        top_files[i] = heap.pop().unwrap().id;
    }
    errors.sort_by(|a, b| a.path.cmp(&b.path));
    Analysis {
        top_files,
        recent,
        errors,
        error_count,
    }
}

pub fn describe_errno(errno: i32) -> String {
    match errno {
        libc::EACCES | libc::EPERM => "permission refusée".to_string(),
        libc::ENOENT => "introuvable".to_string(),
        libc::EIO => "erreur d'entrée/sortie".to_string(),
        libc::ELOOP => "trop de liens symboliques".to_string(),
        libc::ENOTDIR => "pas un dossier".to_string(),
        libc::ESTALE => "handle NFS périmé".to_string(),
        _ => std::io::Error::from_raw_os_error(errno).to_string(),
    }
}

fn worker_count(requested: usize) -> usize {
    if requested > 0 {
        requested.min(64)
    } else {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        (cpus * 2).min(64)
    }
}

fn available_workers(target: usize) -> usize {
    unsafe {
        let mut rlim: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rlim) != 0 {
            return target.min(16);
        }
        #[cfg(target_os = "linux")]
        let fd_dir = "/proc/self/fd";
        #[cfg(not(target_os = "linux"))]
        let fd_dir = "/dev/fd";

        let used = std::fs::read_dir(fd_dir)
            .map(|it| it.count() as u64)
            .unwrap_or(8);
        let reserved = used + 8;
        let cur = rlim.rlim_cur as u64;
        if cur <= reserved {
            return 1;
        }
        (target as u64).min(cur - reserved) as usize
    }
}

#[cfg(target_os = "linux")]
#[inline]
fn is_kern_fs(fs_type: i64) -> bool {
    matches!(
        fs_type,
        0x9fa0          // PROC_SUPER_MAGIC
        | 0x62656572    // SYSFS_MAGIC
        | 0x73636673    // SECURITYFS_MAGIC
        | 0x27e0eb      // CGROUP_SUPER_MAGIC
        | 0x63677270    // CGROUP2_SUPER_MAGIC
        | 0x64626720    // DEBUGFS_MAGIC
        | 0x74726163    // TRACEFS_MAGIC
        | 0x6165676c    // PSTOREFS_MAGIC
        | 0x1cd1 // DEVPTS_SUPER_MAGIC
    )
}

#[cfg(not(target_os = "linux"))]
#[inline]
fn is_kern_fs(_fs_type: i64) -> bool {
    false
}

#[inline]
fn is_excluded(path: &[u8], excludes: &[Vec<u8>]) -> bool {
    for ex in excludes {
        if path == ex.as_slice() {
            return true;
        }
        if path.len() > ex.len() && path.starts_with(ex) && path[ex.len()] == b'/' {
            return true;
        }
    }
    false
}

#[inline]
fn join_path_vec(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
    out.extend_from_slice(dir);
    if dir != b"/" {
        out.push(b'/');
    }
    out.extend_from_slice(name);
    out
}

#[inline]
fn stat_mtime_sec(st: &libc::stat) -> i64 {
    st.st_mtime
}

#[inline]
fn stat_blocks_bytes(st: &libc::stat) -> i64 {
    st.st_blocks * 512
}

fn cstr_from_bytes(b: &[u8]) -> Result<CString, i32> {
    CString::new(b).map_err(|_| libc::EINVAL)
}

pub fn abs_path_bytes(path: &[u8]) -> Vec<u8> {
    if path.starts_with(b"/") {
        return clean_path(path);
    }
    let cwd = std::env::current_dir()
        .map(|p| {
            use std::os::unix::ffi::OsStrExt;
            p.as_os_str().as_bytes().to_vec()
        })
        .unwrap_or_else(|_| b"/".to_vec());
    let mut full = cwd;
    if full != b"/" {
        full.push(b'/');
    }
    full.extend_from_slice(path);
    clean_path(&full)
}

pub fn clean_path(path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return b".".to_vec();
    }
    let rooted = path[0] == b'/';
    let mut parts: Vec<&[u8]> = Vec::new();
    for comp in path.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            if let Some(&last) = parts.last() {
                if last != b".." {
                    parts.pop();
                    continue;
                }
            }
            if !rooted {
                parts.push(b"..");
            }
        } else {
            parts.push(comp);
        }
    }
    if parts.is_empty() {
        return if rooted { b"/".to_vec() } else { b".".to_vec() };
    }
    let mut out = Vec::with_capacity(path.len());
    if rooted {
        out.push(b'/');
    }
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(p);
    }
    out
}

struct DirTask {
    path: Vec<u8>,
    node: NodeId,
    fs_type: i64,
    parent_dev: u64,
    dev_changed: bool,
}

struct WorkQueue {
    tasks: Vec<DirTask>,
    pending: usize,
    closed: bool,
}

struct WalkEntry {
    name_start: usize,
    name_len: usize,
    size: i64,
    mod_time: i64,
    is_dir: bool,
    dev: u64,
    ino: u64,
    nlink: u64,
}

struct DirInfo {
    size: i64,
    fs_type: i64,
    dev: u64,
    stat_errs: usize,
    stat_errno: i32,
}

struct ListScratch {
    #[cfg(target_os = "linux")]
    dirent_buf: Vec<u8>,
    entries: Vec<WalkEntry>,
    entry_names: Vec<u8>,
}

impl ListScratch {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            dirent_buf: vec![0u8; 16 << 10],
            entries: Vec::with_capacity(256),
            entry_names: Vec::with_capacity(4096),
        }
    }
}

#[cfg(target_os = "linux")]
fn open_dir_fd(path: &[u8]) -> Result<libc::c_int, i32> {
    let cpath = cstr_from_bytes(path)?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(fd)
    }
}

#[cfg(target_os = "linux")]
fn openat_dir_fd(parent_fd: libc::c_int, name_cstr: &[u8]) -> Result<libc::c_int, i32> {
    let fd = unsafe {
        libc::openat(
            parent_fd,
            name_cstr.as_ptr() as *const libc::c_char,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO))
    } else {
        Ok(fd)
    }
}

#[cfg(target_os = "linux")]
fn list_dir_fd(
    scratch: &mut ListScratch,
    fd: libc::c_int,
    want_statfs: bool,
    fs_hint: i64,
    allow_kern: bool,
) -> Result<DirInfo, i32> {
    let mut info = DirInfo {
        size: 0,
        fs_type: fs_hint,
        dev: 0,
        stat_errs: 0,
        stat_errno: 0,
    };

    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        info.size = stat_blocks_bytes(&st);
        info.dev = st.st_dev as u64;

        if want_statfs {
            let mut stfs: libc::statfs = std::mem::zeroed();
            if libc::fstatfs(fd, &mut stfs) != 0 {
                return Err(std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO));
            }
            info.fs_type = stfs.f_type as i64;
        }
        if !allow_kern && info.fs_type != 0 && is_kern_fs(info.fs_type) {
            scratch.entries.clear();
            scratch.entry_names.clear();
            return Ok(info);
        }

        scratch.entries.clear();
        scratch.entry_names.clear();

        loop {
            let n = libc::syscall(
                libc::SYS_getdents64,
                fd,
                scratch.dirent_buf.as_mut_ptr(),
                scratch.dirent_buf.len(),
            );
            if n < 0 {
                return Err(std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO));
            }
            if n == 0 {
                break;
            }
            let n = n as usize;
            let buf = &scratch.dirent_buf[..n];
            let mut off = 0usize;
            while off + 19 < n {
                let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
                if reclen < 20 || off + reclen > n {
                    break;
                }
                let name_ptr = buf.as_ptr().add(off + 19) as *const libc::c_char;
                let rec_name = &buf[off + 19..off + reclen];
                let name_len = match rec_name.iter().position(|&b| b == 0) {
                    Some(p) => p,
                    None => {
                        off += reclen;
                        continue;
                    }
                };
                off += reclen;
                if name_len == 0 {
                    continue;
                }
                let name = &rec_name[..name_len];
                if name[0] == b'.' && (name_len == 1 || (name_len == 2 && name[1] == b'.')) {
                    continue;
                }

                let mut cst: libc::stat = std::mem::zeroed();
                if libc::fstatat(fd, name_ptr, &mut cst, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                    let e = std::io::Error::last_os_error()
                        .raw_os_error()
                        .unwrap_or(libc::EIO);
                    if e != libc::ENOENT {
                        info.stat_errs += 1;
                        if info.stat_errno == 0 {
                            info.stat_errno = e;
                        }
                    }
                    continue;
                }

                let is_dir = (cst.st_mode & libc::S_IFMT) == libc::S_IFDIR;
                let sz = if is_dir { 0 } else { stat_blocks_bytes(&cst) };
                let name_start = scratch.entry_names.len();
                scratch.entry_names.extend_from_slice(name);
                scratch.entry_names.push(0); // NUL-terminated for openat
                scratch.entries.push(WalkEntry {
                    name_start,
                    name_len,
                    size: sz,
                    mod_time: stat_mtime_sec(&cst),
                    is_dir,
                    dev: cst.st_dev as u64,
                    ino: cst.st_ino as u64,
                    nlink: cst.st_nlink as u64,
                });
            }

            if scratch.dirent_buf.len() < (128 << 10) && n >= scratch.dirent_buf.len() / 2 {
                scratch.dirent_buf.resize(128 << 10, 0);
            }
        }
    }

    Ok(info)
}

#[cfg(not(target_os = "linux"))]
fn list_dir_path(
    scratch: &mut ListScratch,
    path: &[u8],
    want_statfs: bool,
    fs_hint: i64,
    allow_kern: bool,
) -> Result<DirInfo, i32> {
    let cpath = cstr_from_bytes(path)?;
    let mut info = DirInfo {
        size: 0,
        fs_type: fs_hint,
        dev: 0,
        stat_errs: 0,
        stat_errno: 0,
    };
    unsafe {
        let dir = libc::opendir(cpath.as_ptr());
        if dir.is_null() {
            return Err(std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO));
        }
        let fd = libc::dirfd(dir);
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0 {
            info.size = stat_blocks_bytes(&st);
            info.dev = st.st_dev as u64;
        }
        let _ = (want_statfs, allow_kern);
        scratch.entries.clear();
        scratch.entry_names.clear();
        loop {
            let ent = libc::readdir(dir);
            if ent.is_null() {
                break;
            }
            let name_ptr = (*ent).d_name.as_ptr();
            let name_cstr = std::ffi::CStr::from_ptr(name_ptr);
            let name = name_cstr.to_bytes();
            if name.is_empty() || name == b"." || name == b".." {
                continue;
            }
            let mut cst: libc::stat = std::mem::zeroed();
            if libc::fstatat(fd, name_ptr, &mut cst, libc::AT_SYMLINK_NOFOLLOW) != 0 {
                let e = std::io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if e != libc::ENOENT {
                    info.stat_errs += 1;
                    if info.stat_errno == 0 {
                        info.stat_errno = e;
                    }
                }
                continue;
            }
            let is_dir = (cst.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let sz = if is_dir { 0 } else { stat_blocks_bytes(&cst) };
            let name_start = scratch.entry_names.len();
            scratch.entry_names.extend_from_slice(name);
            scratch.entry_names.push(0);
            scratch.entries.push(WalkEntry {
                name_start,
                name_len: name.len(),
                size: sz,
                mod_time: stat_mtime_sec(&cst),
                is_dir,
                dev: cst.st_dev as u64,
                ino: cst.st_ino as u64,
                nlink: cst.st_nlink as u64,
            });
        }
        libc::closedir(dir);
    }
    Ok(info)
}

struct SharedScan {
    queue: Mutex<WorkQueue>,
    cvar: Condvar,
    opts: ScanOptions,
    root_dev: u64,
    queue_cap: usize,
    total_files: AtomicI64,
    total_dirs: AtomicI64,
    error_count: AtomicUsize,
}

#[inline]
fn finish_task(sh: &SharedScan) {
    let mut q = sh.queue.lock().unwrap();
    q.pending -= 1;
    if q.pending == 0 {
        q.closed = true;
        sh.cvar.notify_all();
    }
}

pub fn scan(root_path: &[u8], opts: &ScanOptions) -> Result<ScanResult, String> {
    let scan_start = Instant::now();
    let abs = abs_path_bytes(root_path);
    let c_abs = cstr_from_bytes(&abs)
        .map_err(|e| format!("{} : {}", String::from_utf8_lossy(&abs), describe_errno(e)))?;

    let mut root_st: libc::stat = unsafe { std::mem::zeroed() };
    let lstat_rc = unsafe { libc::lstat(c_abs.as_ptr(), &mut root_st) };
    if lstat_rc != 0 {
        let e = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        return Err(format!(
            "{} : {}",
            String::from_utf8_lossy(&abs),
            describe_errno(e)
        ));
    }

    let root_dev = root_st.st_dev as u64;
    let root_is_dir = (root_st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let root_mtime = stat_mtime_sec(&root_st);

    let mut root_arena = WorkerArena::new();
    let root_id = root_arena.alloc_node(0, &abs, NodeId::NONE, root_is_dir, root_mtime);

    if !root_is_dir {
        let sz = stat_blocks_bytes(&root_st);
        root_arena.nodes[0].size = sz;
        root_arena.nodes[0].file_count = 1;
        let mut dev_bytes = HashMap::new();
        dev_bytes.insert(root_dev, sz);
        let recent_since = now_unix() - RECENT_WINDOW_SECS;
        let top_files = if sz > 0 { vec![root_id] } else { Vec::new() };
        return Ok(ScanResult {
            tree: Tree {
                arenas: vec![root_arena],
                root: root_id,
            },
            files: 1,
            dirs: 0,
            size: sz,
            top_files,
            errors: Vec::new(),
            error_count: 0,
            dev_bytes,
            pinned: HashMap::new(),
            recent: HashMap::new(),
            recent_since,
            elapsed: scan_start.elapsed(),
        });
    }

    let target = worker_count(opts.workers);
    let n_workers = available_workers(target).max(1);
    let queue_cap = target * 4;

    let shared = Arc::new(SharedScan {
        queue: Mutex::new(WorkQueue {
            tasks: Vec::with_capacity(queue_cap),
            pending: 1,
            closed: false,
        }),
        cvar: Condvar::new(),
        opts: opts.clone(),
        root_dev,
        queue_cap,
        total_files: AtomicI64::new(0),
        total_dirs: AtomicI64::new(0),
        error_count: AtomicUsize::new(0),
    });

    let bg_count = n_workers.saturating_sub(1);
    let mut handles = Vec::with_capacity(bg_count);
    for wid in 1..=bg_count {
        let sh = Arc::clone(&shared);
        handles.push(std::thread::spawn(move || {
            let mut arena = WorkerArena::new();
            let mut scratch = ListScratch::new();
            loop {
                let task = {
                    let mut q = sh.queue.lock().unwrap();
                    loop {
                        if let Some(t) = q.tasks.pop() {
                            break Some(t);
                        }
                        if q.closed {
                            break None;
                        }
                        q = sh.cvar.wait(q).unwrap();
                    }
                };
                match task {
                    Some(t) => {
                        process_dir_loop(&sh, wid, &mut arena, &mut scratch, t, false, None);
                        finish_task(&sh);
                    }
                    None => break,
                }
            }
            arena
        }));
    }

    let mut scratch0 = ListScratch::new();
    let root_err = process_dir_loop(
        &shared,
        0,
        &mut root_arena,
        &mut scratch0,
        DirTask {
            path: abs,
            node: root_id,
            fs_type: 0,
            parent_dev: root_dev,
            dev_changed: true,
        },
        true,
        None,
    );
    finish_task(&shared);

    loop {
        let task = {
            let mut q = shared.queue.lock().unwrap();
            loop {
                if let Some(t) = q.tasks.pop() {
                    break Some(t);
                }
                if q.closed {
                    break None;
                }
                q = shared.cvar.wait(q).unwrap();
            }
        };
        match task {
            Some(t) => {
                process_dir_loop(&shared, 0, &mut root_arena, &mut scratch0, t, false, None);
                finish_task(&shared);
            }
            None => break,
        }
    }

    let mut arenas = Vec::with_capacity(1 + bg_count);
    arenas.push(root_arena);
    for h in handles {
        arenas.push(h.join().unwrap());
    }

    if let Some(err_msg) = root_err {
        return Err(err_msg);
    }

    // Apply DirPatches and collect links, errors, mount_devs
    let mut links = Vec::new();
    let mut scan_errs = Vec::new();
    let mut mount_devs = HashMap::new();
    let mut all_patches = Vec::new();
    for a in &mut arenas {
        links.append(&mut a.links);
        scan_errs.append(&mut a.errs);
        for (nid, dev) in a.mount_devs.drain(..) {
            mount_devs.insert(nid, dev);
        }
        all_patches.append(&mut a.patches);
    }

    let mut tree = Tree {
        arenas,
        root: root_id,
    };
    for p in all_patches {
        let n = tree.node_mut(p.node);
        n.own_size = p.own_size;
        n.size = p.own_size;
        n.flags |= p.flags;
        n.first_child = p.first_child;
    }

    scan_errs.sort_by(|a, b| a.path.cmp(&b.path));
    if scan_errs.len() > MAX_ERRORS {
        scan_errs.truncate(MAX_ERRORS);
    }

    let pinned = attribute_hardlinks(&mut tree, &mut links);
    let recent_since = now_unix() - RECENT_WINDOW_SECS;
    let agg = aggregate_tree(&mut tree, root_dev, &mount_devs, recent_since);

    let root_size = tree.node(root_id).size;
    let total_files = shared.total_files.load(AtomicOrd::Relaxed) as usize;
    let total_dirs = shared.total_dirs.load(AtomicOrd::Relaxed) as usize;
    let error_count = shared.error_count.load(AtomicOrd::Relaxed);

    Ok(ScanResult {
        tree,
        files: total_files,
        dirs: total_dirs,
        size: root_size,
        top_files: agg.top_files,
        errors: scan_errs,
        error_count,
        dev_bytes: agg.dev_bytes,
        pinned,
        recent: agg.recent,
        recent_since,
        elapsed: scan_start.elapsed(),
    })
}

/// Processes a directory and uses openat() + tail-iteration for inline children
/// so at most 1 fd is open per worker at any time and inline subdirs never call path-based open().
fn process_dir_loop(
    sh: &SharedScan,
    wid: usize,
    arena: &mut WorkerArena,
    scratch: &mut ListScratch,
    initial_task: DirTask,
    initial_is_root: bool,
    initial_fd: Option<libc::c_int>,
) -> Option<String> {
    let mut local_stack: Vec<(DirTask, bool, Option<libc::c_int>)> = Vec::new();
    let mut cur = Some((initial_task, initial_is_root, initial_fd));

    while let Some((task, is_root, preopened_fd)) = cur.take() {
        let want_statfs = is_root || task.fs_type == 0 || task.dev_changed;

        #[cfg(target_os = "linux")]
        let (info, open_fd) = {
            let fd_res = match preopened_fd {
                Some(fd) => Ok(fd),
                None => open_dir_fd(&task.path),
            };
            match fd_res {
                Ok(fd) => match list_dir_fd(scratch, fd, want_statfs, task.fs_type, is_root) {
                    Ok(info) => (info, Some(fd)),
                    Err(errno) => {
                        unsafe { libc::close(fd) };
                        if is_root {
                            return Some(format!(
                                "{} : {}",
                                String::from_utf8_lossy(&task.path),
                                describe_errno(errno)
                            ));
                        }
                        sh.error_count.fetch_add(1, AtomicOrd::Relaxed);
                        arena.add_error(task.path, describe_errno(errno));
                        arena.patches.push(DirPatch {
                            node: task.node,
                            own_size: 0,
                            flags: FLAG_UNREADABLE,
                            first_child: NodeId::NONE,
                        });
                        cur = local_stack.pop();
                        continue;
                    }
                },
                Err(errno) => {
                    if is_root {
                        return Some(format!(
                            "{} : {}",
                            String::from_utf8_lossy(&task.path),
                            describe_errno(errno)
                        ));
                    }
                    sh.error_count.fetch_add(1, AtomicOrd::Relaxed);
                    arena.add_error(task.path, describe_errno(errno));
                    arena.patches.push(DirPatch {
                        node: task.node,
                        own_size: 0,
                        flags: FLAG_UNREADABLE,
                        first_child: NodeId::NONE,
                    });
                    cur = local_stack.pop();
                    continue;
                }
            }
        };

        #[cfg(not(target_os = "linux"))]
        let (info, open_fd): (DirInfo, Option<libc::c_int>) = {
            let _ = preopened_fd;
            match list_dir_path(scratch, &task.path, want_statfs, task.fs_type, is_root) {
                Ok(info) => (info, None),
                Err(errno) => {
                    if is_root {
                        return Some(format!(
                            "{} : {}",
                            String::from_utf8_lossy(&task.path),
                            describe_errno(errno)
                        ));
                    }
                    sh.error_count.fetch_add(1, AtomicOrd::Relaxed);
                    arena.add_error(task.path, describe_errno(errno));
                    arena.patches.push(DirPatch {
                        node: task.node,
                        own_size: 0,
                        flags: FLAG_UNREADABLE,
                        first_child: NodeId::NONE,
                    });
                    cur = local_stack.pop();
                    continue;
                }
            }
        };

        if !is_root && is_kern_fs(info.fs_type) {
            if let Some(fd) = open_fd {
                unsafe { libc::close(fd) };
            }
            cur = local_stack.pop();
            continue;
        }

        let mut dir_flags = 0u8;
        if is_root || info.dev != task.parent_dev {
            if !is_root {
                dir_flags |= FLAG_MOUNT_ROOT;
            }
            arena.mount_devs.push((task.node, info.dev));
        }
        if info.stat_errs > 0 {
            dir_flags |= FLAG_UNREADABLE;
            sh.error_count.fetch_add(1, AtomicOrd::Relaxed);
            arena.add_error(
                task.path.clone(),
                format!(
                    "{} entrée(s) illisible(s) : {}",
                    info.stat_errs,
                    describe_errno(info.stat_errno)
                ),
            );
        }

        let has_excludes = !sh.opts.excludes.is_empty();
        let mut first_child = NodeId::NONE;
        let mut last_child = NodeId::NONE;
        let mut local_files = 0i64;
        let mut local_dirs = 0i64;
        let mut subdirs_to_visit: Vec<(NodeId, usize, usize, u64)> = Vec::new();

        for ent in &scratch.entries {
            if sh.opts.same_device && sh.root_dev != 0 && ent.dev != sh.root_dev {
                continue;
            }
            let name = &scratch.entry_names[ent.name_start..ent.name_start + ent.name_len];
            if has_excludes {
                let child_path = join_path_vec(&task.path, name);
                if is_excluded(&child_path, &sh.opts.excludes) {
                    continue;
                }
            }

            let cid = arena.alloc_node(wid, name, task.node, ent.is_dir, ent.mod_time);
            if !ent.is_dir {
                let cn = &mut arena.nodes[cid.idx()];
                cn.size = ent.size;
                cn.file_count = 1;
                if ent.nlink > 1 {
                    cn.flags |= FLAG_HARDLINK;
                    arena.links.push(LinkRef {
                        node: cid,
                        dev: ent.dev,
                        ino: ent.ino,
                        nlink: ent.nlink,
                    });
                }
                local_files += 1;
            } else {
                local_dirs += 1;
                subdirs_to_visit.push((cid, ent.name_start, ent.name_len, ent.dev));
            }

            if first_child.is_none() {
                first_child = cid;
            } else {
                arena.nodes[last_child.idx()].next_sibling = cid;
            }
            last_child = cid;
        }

        arena.patches.push(DirPatch {
            node: task.node,
            own_size: info.size,
            flags: dir_flags,
            first_child,
        });

        if local_files != 0 {
            sh.total_files.fetch_add(local_files, AtomicOrd::Relaxed);
        }
        if local_dirs != 0 {
            sh.total_dirs.fetch_add(local_dirs, AtomicOrd::Relaxed);
        }

        let inline_sub = subdirs_to_visit.pop();

        if !subdirs_to_visit.is_empty() {
            let mut to_push = Vec::with_capacity(subdirs_to_visit.len());
            for (cid, name_start, name_len, cdev) in subdirs_to_visit {
                let name = &scratch.entry_names[name_start..name_start + name_len];
                let child_path = join_path_vec(&task.path, name);
                to_push.push(DirTask {
                    path: child_path,
                    node: cid,
                    fs_type: info.fs_type,
                    parent_dev: info.dev,
                    dev_changed: cdev != info.dev,
                });
            }
            let mut q = sh.queue.lock().unwrap();
            let mut pushed = 0usize;
            for t in to_push {
                if q.tasks.len() < sh.queue_cap {
                    q.tasks.push(t);
                    q.pending += 1;
                    pushed += 1;
                } else {
                    local_stack.push((t, false, None));
                }
            }
            if pushed > 0 {
                if pushed == 1 {
                    sh.cvar.notify_one();
                } else {
                    sh.cvar.notify_all();
                }
            }
        }

        let mut next_inline: Option<(DirTask, bool, Option<libc::c_int>)> = None;
        if let Some((cid, name_start, name_len, cdev)) = inline_sub {
            let name = &scratch.entry_names[name_start..name_start + name_len];
            let child_path = join_path_vec(&task.path, name);

            #[cfg(target_os = "linux")]
            let child_fd_res = if let Some(fd) = open_fd {
                let name_cstr = &scratch.entry_names[name_start..name_start + name_len + 1];
                Some(openat_dir_fd(fd, name_cstr))
            } else {
                None
            };

            #[cfg(not(target_os = "linux"))]
            let child_fd_res: Option<Result<libc::c_int, i32>> = None;

            if let Some(fd) = open_fd {
                unsafe { libc::close(fd) };
            }

            match child_fd_res {
                Some(Ok(cfd)) => {
                    next_inline = Some((
                        DirTask {
                            path: child_path,
                            node: cid,
                            fs_type: info.fs_type,
                            parent_dev: info.dev,
                            dev_changed: cdev != info.dev,
                        },
                        false,
                        Some(cfd),
                    ));
                }
                Some(Err(errno)) => {
                    sh.error_count.fetch_add(1, AtomicOrd::Relaxed);
                    arena.add_error(child_path, describe_errno(errno));
                    arena.patches.push(DirPatch {
                        node: cid,
                        own_size: 0,
                        flags: FLAG_UNREADABLE,
                        first_child: NodeId::NONE,
                    });
                }
                None => {
                    next_inline = Some((
                        DirTask {
                            path: child_path,
                            node: cid,
                            fs_type: info.fs_type,
                            parent_dev: info.dev,
                            dev_changed: cdev != info.dev,
                        },
                        false,
                        None,
                    ));
                }
            }
        } else if let Some(fd) = open_fd {
            unsafe { libc::close(fd) };
        }

        cur = next_inline.or_else(|| local_stack.pop());
    }
    None
}

struct AggregateResult {
    top_files: Vec<NodeId>,
    dev_bytes: HashMap<u64, i64>,
    recent: HashMap<NodeId, i64>,
}

fn aggregate_tree(
    tree: &mut Tree,
    root_dev: u64,
    mount_devs: &HashMap<NodeId, u64>,
    recent_since: i64,
) -> AggregateResult {
    const TOP_CAP: usize = 32;
    let mut top_h = GoFileHeap::with_capacity(TOP_CAP + 1);
    let mut dev_bytes: HashMap<u64, i64> = HashMap::new();
    let mut recent: HashMap<NodeId, i64> = HashMap::new();

    #[allow(clippy::too_many_arguments)]
    fn walk(
        tree: &mut Tree,
        id: NodeId,
        mut dev: u64,
        mount_devs: &HashMap<NodeId, u64>,
        recent_since: i64,
        top_h: &mut GoFileHeap,
        dev_bytes: &mut HashMap<u64, i64>,
        recent: &mut HashMap<NodeId, i64>,
    ) -> i64 {
        let (is_dir, size, mod_time, first_child) = {
            let n = tree.node(id);
            (n.is_dir(), n.size, n.mod_time, n.first_child)
        };
        if !is_dir {
            if size > 0 {
                *dev_bytes.entry(dev).or_insert(0) += size;
                if top_h.len() < TOP_CAP {
                    top_h.push(size, id);
                } else if top_h.min_size() < size {
                    top_h.pop();
                    top_h.push(size, id);
                }
                if mod_time >= recent_since {
                    return size;
                }
            }
            return 0;
        }

        if let Some(&d) = mount_devs.get(&id) {
            dev = d;
        }
        let own = size;
        *dev_bytes.entry(dev).or_insert(0) += own;

        let mut files = 0i64;
        let mut dirs = 0i64;
        let mut sz = 0i64;
        let mut rec = 0i64;
        let mut partial = false;

        let mut child = first_child;
        while !child.is_none() {
            let next = tree.node(child).next_sibling;
            rec += walk(
                tree,
                child,
                dev,
                mount_devs,
                recent_since,
                top_h,
                dev_bytes,
                recent,
            );
            let cn = tree.node(child);
            sz += cn.size;
            if cn.is_dir() {
                files += cn.file_count as i64;
                dirs += 1 + cn.dir_count as i64;
                if cn.incomplete() {
                    partial = true;
                }
            } else {
                files += 1;
            }
            child = next;
        }

        let n = tree.node_mut(id);
        n.size = own + sz;
        n.file_count = files as i32;
        n.dir_count = dirs as i32;
        if partial {
            n.flags |= FLAG_PARTIAL;
        }
        if rec > 0 {
            recent.insert(id, rec);
        }
        rec
    }

    let root = tree.root;
    walk(
        tree,
        root,
        root_dev,
        mount_devs,
        recent_since,
        &mut top_h,
        &mut dev_bytes,
        &mut recent,
    );

    let mut top_files = vec![NodeId::NONE; top_h.len()];
    for i in (0..top_files.len()).rev() {
        top_files[i] = top_h.pop();
    }
    AggregateResult {
        top_files,
        dev_bytes,
        recent,
    }
}

fn chain(tree: &Tree, mut id: NodeId, buf: &mut Vec<NodeId>) {
    buf.clear();
    while !id.is_none() {
        buf.push(id);
        id = tree.node(id).parent;
    }
    buf.reverse();
}

fn compare_paths(
    tree: &Tree,
    a: NodeId,
    b: NodeId,
    buf_a: &mut Vec<NodeId>,
    buf_b: &mut Vec<NodeId>,
) -> Ordering {
    chain(tree, a, buf_a);
    chain(tree, b, buf_b);
    let len = buf_a.len().min(buf_b.len());
    for i in 0..len {
        if buf_a[i] == buf_b[i] {
            continue;
        }
        let c = tree.name_bytes(buf_a[i]).cmp(tree.name_bytes(buf_b[i]));
        if c != Ordering::Equal {
            return c;
        }
    }
    buf_a.len().cmp(&buf_b.len())
}

fn lowest_common_ancestor(tree: &Tree, group: &[LinkRef]) -> NodeId {
    let mut base = Vec::new();
    chain(tree, group[0].node, &mut base);
    let mut depth = base.len();
    let mut buf = Vec::new();
    for l in &group[1..] {
        chain(tree, l.node, &mut buf);
        let mut i = 0;
        while i < depth && i < buf.len() && base[i] == buf[i] {
            i += 1;
        }
        depth = i;
    }
    if depth == 0 {
        NodeId::NONE
    } else {
        base[depth - 1]
    }
}

fn attribute_hardlinks(tree: &mut Tree, links: &mut [LinkRef]) -> HashMap<NodeId, i64> {
    let mut pinned = HashMap::new();
    if links.is_empty() {
        return pinned;
    }
    links.sort_unstable_by(|a, b| a.dev.cmp(&b.dev).then_with(|| a.ino.cmp(&b.ino)));

    let mut buf_a = Vec::new();
    let mut buf_b = Vec::new();
    let mut start = 0;
    while start < links.len() {
        let mut end = start + 1;
        while end < links.len()
            && links[end].dev == links[start].dev
            && links[end].ino == links[start].ino
        {
            end += 1;
        }
        let group = &links[start..end];
        start = end;

        let mut canon = group[0].node;
        for l in &group[1..] {
            if compare_paths(tree, l.node, canon, &mut buf_a, &mut buf_b) == Ordering::Less {
                canon = l.node;
            }
        }
        let size = tree.node(canon).size;
        for l in group {
            if l.node != canon {
                tree.node_mut(l.node).size = 0;
            }
        }
        if size == 0 {
            continue;
        }

        let stop = if (group.len() as u64) >= group[0].nlink {
            lowest_common_ancestor(tree, group)
        } else {
            NodeId::NONE
        };
        let mut a = canon;
        while !a.is_none() && a != stop {
            *pinned.entry(a).or_insert(0) += size;
            a = tree.node(a).parent;
        }
    }
    pinned
}
