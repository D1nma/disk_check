#![allow(dead_code)]
use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrd};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::timeutil::now_unix;
pub use crate::tree::*;

pub const RECENT_WINDOW_SECS: i64 = 24 * 3600;
pub const MAX_ERRORS: usize = 1000;
/// `--top` takes any value: larger heaps grow as they fill.
const MAX_TOP_PREALLOC: usize = 4096;

#[derive(Clone, Debug)]
pub struct ScanError {
    pub path: Vec<u8>,
    pub err: String,
}

#[derive(Clone, Copy, Debug)]
struct LinkRef {
    ino: u64,
    dev: u64,
    node: NodeId,
    nlink: u32,
}

/// What one worker found.
struct Worker {
    arena: Arena,
    links: Vec<LinkRef>,
    errs: Vec<ScanError>,
    mount_devs: Vec<(NodeId, u64)>,
    files: usize,
    dirs: usize,
    error_count: usize,
}

impl Worker {
    fn new(numbers: Arc<Numbers>) -> Self {
        Self {
            arena: Arena::new(numbers),
            links: Vec::new(),
            errs: Vec::new(),
            mount_devs: Vec::new(),
            files: 0,
            dirs: 0,
            error_count: 0,
        }
    }

    fn add_error(&mut self, path: Vec<u8>, err: String) {
        self.error_count += 1;
        if self.errs.len() < MAX_ERRORS {
            self.errs.push(ScanError { path, err });
        }
    }

    fn unreadable_dir(&mut self, node: NodeId, path: Vec<u8>, errno: i32) {
        self.add_error(path, describe_errno(errno));
        self.arena.push_dir(Dir {
            node,
            first_child: NodeId::NONE,
            own_size: 0,
            size: 0,
            file_count: 0,
            dir_count: 0,
            flags: FLAG_UNREADABLE,
        });
    }
}

impl Tree {
    pub fn path_bytes(&self, id: NodeId) -> Vec<u8> {
        let mut chain = Vec::with_capacity(16);
        let mut cur = id;
        while !cur.is_none() {
            chain.push(cur);
            cur = self.parent(cur);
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
            cur = self.parent(cur);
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
            cur = self.parent(cur);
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

    pub fn top_files(&self, root: NodeId, limit: usize) -> Vec<NodeId> {
        if limit == 0 || root.is_none() {
            return Vec::new();
        }
        let mut heap: BinaryHeap<HeapItem> =
            BinaryHeap::with_capacity(limit.min(MAX_TOP_PREALLOC) + 1);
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
    let mut heap: BinaryHeap<HeapItem> = BinaryHeap::with_capacity(top_n.min(MAX_TOP_PREALLOC) + 1);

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
        // More threads than CPUs: with a cold cache they mostly wait for the
        // disk, and with a warm one the extra threads cost nothing measurable.
        (cpus * 4).min(64)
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

fn join_path(out: &mut Vec<u8>, dir: &[u8], name: &[u8]) {
    out.clear();
    out.reserve(dir.len() + 1 + name.len());
    out.extend_from_slice(dir);
    if dir != b"/" {
        out.push(b'/');
    }
    out.extend_from_slice(name);
}

/// Device and inode. Their types depend on the system.
#[allow(clippy::unnecessary_cast)]
#[inline]
fn stat_id(st: &libc::stat) -> (u64, u64) {
    (st.st_dev as u64, st.st_ino as u64)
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

/// What the parent directory already knows about a directory to visit.
#[derive(Clone, Copy)]
struct Found {
    node: NodeId,
    dev: u64,
    own_size: i64,
}

struct DirTask {
    path: Vec<u8>,
    dir: Found,
    /// Filesystem and device of the parent directory.
    fs_type: i64,
    parent_dev: u64,
}

/// A directory kept by the worker that found it. Its name is in the arena and
/// its siblings share the path of their parent, so that a directory with many
/// subdirectories does not need one path for each.
struct LocalDir {
    parent_path: Arc<Vec<u8>>,
    dir: Found,
    fs_type: i64,
    parent_dev: u64,
}

impl LocalDir {
    fn into_task(self, arena: &Arena) -> DirTask {
        let mut path = Vec::new();
        join_path(&mut path, &self.parent_path, arena.name(self.dir.node));
        DirTask {
            path,
            dir: self.dir,
            fs_type: self.fs_type,
            parent_dev: self.parent_dev,
        }
    }
}

struct WorkQueue {
    tasks: Vec<DirTask>,
    pending: usize,
    closed: bool,
}

/// Buffers that a worker uses again for each directory.
struct Scratch {
    #[cfg(target_os = "linux")]
    dirent_buf: Vec<u8>,
    subdirs: Vec<Found>,
    path: Vec<u8>,
}

impl Scratch {
    fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            dirent_buf: vec![0u8; 16 << 10],
            subdirs: Vec::new(),
            path: Vec::new(),
        }
    }
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO)
}

const OPEN_DIR: libc::c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;

/// Open directory, closed on drop.
struct DirFd(libc::c_int);

impl DirFd {
    fn open(path: &[u8]) -> Result<Self, i32> {
        let path = cstr_from_bytes(path)?;
        Self::check(unsafe { libc::open(path.as_ptr(), OPEN_DIR) })
    }

    fn open_child(&self, name: &[u8]) -> Result<Self, i32> {
        let name = cstr_from_bytes(name)?;
        Self::check(unsafe { libc::openat(self.0, name.as_ptr(), OPEN_DIR) })
    }

    fn check(fd: libc::c_int) -> Result<Self, i32> {
        if fd < 0 {
            Err(last_errno())
        } else {
            Ok(Self(fd))
        }
    }

    fn stat(&self) -> Result<libc::stat, i32> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(self.0, &mut st) } != 0 {
            return Err(last_errno());
        }
        Ok(st)
    }

    fn stat_child(&self, name: &CStr) -> Result<libc::stat, i32> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        let flags = libc::AT_SYMLINK_NOFOLLOW;
        if unsafe { libc::fstatat(self.0, name.as_ptr(), &mut st, flags) } != 0 {
            return Err(last_errno());
        }
        Ok(st)
    }

    #[cfg(target_os = "linux")]
    fn fs_type(&self) -> Result<i64, i32> {
        let mut st: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(self.0, &mut st) } != 0 {
            return Err(last_errno());
        }
        Ok(st.f_type as i64)
    }

    /// Filesystem types are only used on Linux.
    #[cfg(not(target_os = "linux"))]
    fn fs_type(&self) -> Result<i64, i32> {
        Ok(0)
    }

    #[cfg(target_os = "linux")]
    fn for_each_name(&self, buf: &mut Vec<u8>, mut f: impl FnMut(&CStr)) -> Result<(), i32> {
        loop {
            let n =
                unsafe { libc::syscall(libc::SYS_getdents64, self.0, buf.as_mut_ptr(), buf.len()) };
            if n < 0 {
                return Err(last_errno());
            }
            if n == 0 {
                return Ok(());
            }
            let n = n as usize;
            let mut off = 0usize;
            while off + 19 < n {
                let reclen = u16::from_ne_bytes([buf[off + 16], buf[off + 17]]) as usize;
                if reclen < 20 || off + reclen > n {
                    break;
                }
                let name = CStr::from_bytes_until_nul(&buf[off + 19..off + reclen]);
                off += reclen;
                if let Ok(name) = name {
                    f(name);
                }
            }
            if buf.len() < (128 << 10) && n >= buf.len() / 2 {
                buf.resize(128 << 10, 0);
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn for_each_name(&self, mut f: impl FnMut(&CStr)) -> Result<(), i32> {
        // closedir also closes its descriptor.
        let fd = unsafe { libc::fcntl(self.0, libc::F_DUPFD_CLOEXEC, 0) };
        if fd < 0 {
            return Err(last_errno());
        }
        let dir = unsafe { libc::fdopendir(fd) };
        if dir.is_null() {
            let e = last_errno();
            unsafe { libc::close(fd) };
            return Err(e);
        }
        loop {
            let ent = unsafe { libc::readdir(dir) };
            if ent.is_null() {
                break;
            }
            f(unsafe { CStr::from_ptr((*ent).d_name.as_ptr()) });
        }
        unsafe { libc::closedir(dir) };
        Ok(())
    }
}

impl Drop for DirFd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

/// Filesystems where opening a directory never mounts another one over it, so
/// that what its parent said about it (`Found`) still holds.
#[cfg(target_os = "linux")]
#[inline]
fn is_plain_fs(fs_type: i64) -> bool {
    matches!(
        fs_type as u32,
        0xef53          // ext2, ext3, ext4
        | 0x5846_5342   // xfs
        | 0x9123_683e   // btrfs
        | 0xf2f5_2010   // f2fs
        | 0x0102_1994 // tmpfs
    )
}

#[cfg(not(target_os = "linux"))]
#[inline]
fn is_plain_fs(_fs_type: i64) -> bool {
    false
}

struct SharedScan {
    queue: Mutex<WorkQueue>,
    cvar: Condvar,
    /// Workers that wait for a directory.
    idle: AtomicUsize,
    opts: ScanOptions,
    root_dev: u64,
    queue_cap: usize,
}

impl SharedScan {
    fn push_tasks(&self, tasks: impl Iterator<Item = DirTask>) {
        let mut q = self.queue.lock().unwrap();
        let before = q.tasks.len();
        q.tasks.extend(tasks);
        let pushed = q.tasks.len() - before;
        q.pending += pushed;
        drop(q);
        match pushed {
            0 => {}
            1 => self.cvar.notify_one(),
            _ => self.cvar.notify_all(),
        }
    }

    fn finish_task(&self) {
        let mut q = self.queue.lock().unwrap();
        q.pending -= 1;
        if q.pending == 0 {
            q.closed = true;
            self.cvar.notify_all();
        }
    }

    /// Visit directories until none is left.
    fn work(&self, w: &mut Worker, scratch: &mut Scratch) {
        loop {
            let task = {
                let mut q = self.queue.lock().unwrap();
                loop {
                    if let Some(t) = q.tasks.pop() {
                        break t;
                    }
                    if q.closed {
                        return;
                    }
                    self.idle.fetch_add(1, AtomicOrd::Relaxed);
                    q = self.cvar.wait(q).unwrap();
                    self.idle.fetch_sub(1, AtomicOrd::Relaxed);
                }
            };
            self.visit_tree(w, scratch, Some(task), VecDeque::new());
            self.finish_task();
        }
    }

    /// Visit a directory and what the queue does not take of its descendants.
    /// The last subdirectory is opened from its parent, with `openat`.
    fn visit_tree(
        &self,
        w: &mut Worker,
        scratch: &mut Scratch,
        first: Option<DirTask>,
        mut local: VecDeque<LocalDir>,
    ) {
        let mut next = first.map(|task| (task, None));
        loop {
            let (task, fd) = match next.take() {
                Some(n) => n,
                None => match local.pop_back() {
                    Some(d) => (d.into_task(&w.arena), None),
                    None => return,
                },
            };
            let node = task.dir.node;
            let visited = match fd.map_or_else(|| DirFd::open(&task.path), Ok) {
                Ok(fd) => self.visit(w, scratch, &task, &fd, false).map(|v| (v, fd)),
                Err(e) => Err(e),
            };
            match visited {
                Err(errno) => w.unreadable_dir(node, task.path, errno),
                Ok((None, _)) => {}
                Ok((Some((fs_type, dev)), fd)) => {
                    if let Some(last) = scratch.subdirs.pop() {
                        self.keep(w, scratch, &task.path, fs_type, dev, &mut local);
                        let mut path = task.path;
                        let name = w.arena.name(last.node);
                        let child = fd.open_child(name);
                        if path != b"/" {
                            path.push(b'/');
                        }
                        path.extend_from_slice(name);
                        match child {
                            Ok(child) => {
                                let task = DirTask {
                                    path,
                                    dir: last,
                                    fs_type,
                                    parent_dev: dev,
                                };
                                next = Some((task, Some(child)));
                            }
                            Err(errno) => w.unreadable_dir(last.node, path, errno),
                        }
                    }
                }
            }
            // Others ran out of work: give them the directories found first,
            // which are the closest to the root.
            let idle = self.idle.load(AtomicOrd::Relaxed);
            if idle > 0 && !local.is_empty() {
                let n = idle.min(local.len().div_ceil(2));
                let arena = &w.arena;
                self.push_tasks(local.drain(..n).map(|d| d.into_task(arena)));
            }
        }
    }

    /// Share the subdirectories just found between the queue and this worker.
    fn keep(
        &self,
        w: &Worker,
        scratch: &mut Scratch,
        path: &[u8],
        fs_type: i64,
        parent_dev: u64,
        local: &mut VecDeque<LocalDir>,
    ) {
        if scratch.subdirs.is_empty() {
            return;
        }
        let parent_path = Arc::new(path.to_vec());
        let mut found = scratch.subdirs.drain(..).map(|dir| LocalDir {
            parent_path: parent_path.clone(),
            dir,
            fs_type,
            parent_dev,
        });
        let room = {
            let q = self.queue.lock().unwrap();
            self.queue_cap.saturating_sub(q.tasks.len())
        };
        if room > 0 {
            self.push_tasks(found.by_ref().take(room).map(|d| d.into_task(&w.arena)));
        }
        local.extend(found);
    }

    /// List one directory: its children go to the arena and its subdirectories
    /// to `scratch.subdirs`. Returns its filesystem and device, or None when it
    /// belongs to the kernel and is left out.
    fn visit(
        &self,
        w: &mut Worker,
        scratch: &mut Scratch,
        task: &DirTask,
        fd: &DirFd,
        is_root: bool,
    ) -> Result<Option<(i64, u64)>, i32> {
        scratch.subdirs.clear();
        let mut dev = task.dir.dev;
        let mut own_size = task.dir.own_size;
        let mut fs_type = task.fs_type;
        if is_root || dev != task.parent_dev || !is_plain_fs(fs_type) {
            let st = fd.stat()?;
            own_size = stat_blocks_bytes(&st);
            let found_dev = dev;
            dev = stat_id(&st).0;
            if is_root || fs_type == 0 || dev != task.parent_dev || dev != found_dev {
                fs_type = fd.fs_type()?;
            }
        }
        if !is_root && is_kern_fs(fs_type) {
            return Ok(None);
        }

        let excludes = &self.opts.excludes;
        let path = &task.path;
        let may_exclude = excludes
            .iter()
            .any(|ex| ex.starts_with(path) || path.starts_with(ex));
        let only_dev = (self.opts.same_device && self.root_dev != 0).then_some(self.root_dev);
        let id = w.arena.next_dir();
        let links_before = w.links.len();
        let mut first_child = NodeId::NONE;
        let (mut files, mut stat_errs, mut stat_errno) = (0, 0usize, 0);

        let Scratch {
            subdirs,
            path: child_path,
            ..
        } = scratch;
        let on_name = |cname: &CStr| {
            let name = cname.to_bytes();
            if name.is_empty() || name == b"." || name == b".." {
                return;
            }
            let st = match fd.stat_child(cname) {
                Ok(st) => st,
                Err(libc::ENOENT) => return,
                Err(e) => {
                    stat_errs += 1;
                    if stat_errno == 0 {
                        stat_errno = e;
                    }
                    return;
                }
            };
            let (dev, ino) = stat_id(&st);
            if only_dev.is_some_and(|d| d != dev) {
                return;
            }
            if may_exclude {
                join_path(child_path, path, name);
                if is_excluded(child_path, excludes) {
                    return;
                }
            }
            let is_dir = (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let linked = !is_dir && st.st_nlink > 1;
            let size = stat_blocks_bytes(&st);
            let node = w.arena.push(
                id,
                &NewNode {
                    name,
                    dir: DirId::NONE,
                    size,
                    mod_time: stat_mtime_sec(&st),
                    flags: if is_dir {
                        FLAG_IS_DIR
                    } else if linked {
                        FLAG_HARDLINK
                    } else {
                        0
                    },
                },
            );
            if first_child.is_none() {
                first_child = node;
            }
            if is_dir {
                subdirs.push(Found {
                    node,
                    dev,
                    own_size: size,
                });
                return;
            }
            files += 1;
            if linked {
                w.links.push(LinkRef {
                    ino,
                    dev,
                    node,
                    nlink: u32::try_from(st.st_nlink).unwrap_or(u32::MAX),
                });
            }
        };
        #[cfg(target_os = "linux")]
        let listed = fd.for_each_name(&mut scratch.dirent_buf, on_name);
        #[cfg(not(target_os = "linux"))]
        let listed = fd.for_each_name(on_name);
        w.arena.end_children();
        if let Err(errno) = listed {
            // Nothing leads to the children already stored.
            w.links.truncate(links_before);
            scratch.subdirs.clear();
            return Err(errno);
        }

        let mut flags = 0u8;
        if is_root || dev != task.parent_dev {
            if !is_root {
                flags |= FLAG_MOUNT_ROOT;
            }
            w.mount_devs.push((task.dir.node, dev));
        }
        if stat_errs > 0 {
            flags |= FLAG_UNREADABLE;
            w.add_error(
                path.clone(),
                format!(
                    "{} entrée(s) illisible(s) : {}",
                    stat_errs,
                    describe_errno(stat_errno)
                ),
            );
        }
        w.files += files;
        w.dirs += scratch.subdirs.len();
        w.arena.push_dir(Dir {
            node: task.dir.node,
            first_child,
            own_size,
            size: 0,
            file_count: 0,
            dir_count: 0,
            flags,
        });
        Ok(Some((fs_type, dev)))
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

    let root_dev = stat_id(&root_st).0;
    let root_is_dir = (root_st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let root_mtime = stat_mtime_sec(&root_st);

    let numbers = Arc::new(Numbers::default());
    let mut worker = Worker::new(numbers.clone());
    let root_id = worker.arena.push(
        DirId::NONE,
        &NewNode {
            name: &abs,
            dir: DirId::NONE,
            size: stat_blocks_bytes(&root_st),
            mod_time: root_mtime,
            flags: if root_is_dir { FLAG_IS_DIR } else { 0 },
        },
    );
    worker.arena.end_children();

    if !root_is_dir {
        let sz = stat_blocks_bytes(&root_st);
        let mut dev_bytes = HashMap::new();
        dev_bytes.insert(root_dev, sz);
        let recent_since = now_unix() - RECENT_WINDOW_SECS;
        let top_files = if sz > 0 { vec![root_id] } else { Vec::new() };
        return Ok(ScanResult {
            tree: Tree::build(vec![worker.arena], root_id),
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
    let shared = SharedScan {
        queue: Mutex::new(WorkQueue {
            tasks: Vec::new(),
            // The subdirectories that this thread keeps.
            pending: 1,
            closed: false,
        }),
        cvar: Condvar::new(),
        idle: AtomicUsize::new(0),
        opts: opts.clone(),
        root_dev,
        queue_cap: target * 4,
    };

    // The root comes first and alone: its errors end the scan.
    let root_task = DirTask {
        path: abs,
        dir: Found {
            node: root_id,
            dev: root_dev,
            own_size: 0,
        },
        fs_type: 0,
        parent_dev: root_dev,
    };
    let mut scratch = Scratch::new();
    let (fs_type, dev) = DirFd::open(&root_task.path)
        .and_then(|fd| shared.visit(&mut worker, &mut scratch, &root_task, &fd, true))
        .map_err(|e| {
            format!(
                "{} : {}",
                String::from_utf8_lossy(&root_task.path),
                describe_errno(e)
            )
        })?
        .unwrap_or((0, root_dev));
    let mut local = VecDeque::new();
    shared.keep(
        &worker,
        &mut scratch,
        &root_task.path,
        fs_type,
        dev,
        &mut local,
    );

    let mut workers = Vec::with_capacity(n_workers);
    if worker.dirs > 0 {
        std::thread::scope(|s| {
            let handles: Vec<_> = (1..n_workers)
                .map(|_| {
                    let mut w = Worker::new(numbers.clone());
                    let shared = &shared;
                    s.spawn(move || {
                        shared.work(&mut w, &mut Scratch::new());
                        w
                    })
                })
                .collect();
            shared.visit_tree(&mut worker, &mut scratch, None, local);
            shared.finish_task();
            shared.work(&mut worker, &mut scratch);
            workers.extend(handles.into_iter().map(|h| h.join().unwrap()));
        });
    }
    workers.insert(0, worker);
    drop(scratch);

    let mut links = Vec::new();
    let mut scan_errs = Vec::new();
    let mut mount_devs = HashMap::new();
    let (mut total_files, mut total_dirs, mut error_count) = (0, 0, 0);
    let mut arenas = Vec::with_capacity(workers.len());
    for mut w in workers {
        links.append(&mut w.links);
        scan_errs.append(&mut w.errs);
        mount_devs.extend(w.mount_devs);
        total_files += w.files;
        total_dirs += w.dirs;
        error_count += w.error_count;
        arenas.push(w.arena);
    }
    let mut tree = Tree::build(arenas, root_id);

    scan_errs.sort_by(|a, b| a.path.cmp(&b.path));
    scan_errs.truncate(MAX_ERRORS);

    let pinned = attribute_hardlinks(&mut tree, &mut links);
    drop(links);
    let recent_since = now_unix() - RECENT_WINDOW_SECS;
    let agg = aggregate_tree(&mut tree, root_dev, &mount_devs, recent_since);

    Ok(ScanResult {
        files: total_files,
        dirs: total_dirs,
        size: tree.node(root_id).size,
        tree,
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

    /// A directory being added up, and its next child to look at.
    struct Frame {
        id: NodeId,
        next: NodeId,
        dev: u64,
        files: i64,
        dirs: i64,
        size: i64,
        recent: i64,
        partial: bool,
    }
    let enter = |tree: &Tree, id: NodeId, parent_dev: u64, dev_bytes: &mut HashMap<u64, i64>| {
        let dev = mount_devs.get(&id).copied().unwrap_or(parent_dev);
        let own = tree.node(id).own_size;
        *dev_bytes.entry(dev).or_insert(0) += own;
        Frame {
            id,
            next: tree.first_child(id),
            dev,
            files: 0,
            dirs: 0,
            size: own,
            recent: 0,
            partial: false,
        }
    };

    // No recursion: the depth of the tree is not under our control.
    let mut stack = vec![enter(tree, tree.root, root_dev, &mut dev_bytes)];
    while let Some(top) = stack.last_mut() {
        let mut file_bytes = 0i64;
        let mut subdir = NodeId::NONE;
        while !top.next.is_none() {
            let id = top.next;
            top.next = tree.next_sibling(id);
            let n = tree.node(id);
            if n.is_dir() {
                subdir = id;
                break;
            }
            top.files += 1;
            if n.size > 0 {
                file_bytes += n.size;
                if top_h.len() < TOP_CAP {
                    top_h.push(n.size, id);
                } else if top_h.min_size() < n.size {
                    top_h.pop();
                    top_h.push(n.size, id);
                }
                if n.mod_time >= recent_since {
                    top.recent += n.size;
                }
            }
        }
        if file_bytes > 0 {
            top.size += file_bytes;
            *dev_bytes.entry(top.dev).or_insert(0) += file_bytes;
        }
        if !subdir.is_none() {
            let dev = top.dev;
            stack.push(enter(tree, subdir, dev, &mut dev_bytes));
            continue;
        }

        let done = stack.pop().unwrap();
        if let Some(d) = tree.dir_mut(done.id) {
            d.size = done.size;
            d.file_count = done.files as i32;
            d.dir_count = done.dirs as i32;
        }
        if done.partial {
            tree.add_flags(done.id, FLAG_PARTIAL);
        }
        if done.recent > 0 {
            recent.insert(done.id, done.recent);
        }
        if let Some(parent) = stack.last_mut() {
            parent.files += done.files;
            parent.dirs += 1 + done.dirs;
            parent.size += done.size;
            parent.recent += done.recent;
            parent.partial |= tree.node(done.id).incomplete();
        }
    }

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
        id = tree.parent(id);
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
                tree.clear_size(l.node);
            }
        }
        if size == 0 {
            continue;
        }

        let stop = if group.len() as u64 >= group[0].nlink as u64 {
            lowest_common_ancestor(tree, group)
        } else {
            NodeId::NONE
        };
        let mut a = canon;
        while !a.is_none() && a != stop {
            *pinned.entry(a).or_insert(0) += size;
            a = tree.parent(a);
        }
    }
    pinned
}
