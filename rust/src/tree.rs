//! The scanned tree, in memory.
//!
//! One entry costs 14 bytes plus its name, rounded up to 4; a directory adds a
//! 40-byte `Dir`. The children of a directory are consecutive records, so
//! neither a "next sibling" nor a name pointer is stored:
//!
//! ```text
//! parent DirId | size in 512-byte blocks (directory: its DirId) | mtime | flags | name length | name
//! 4 bytes        4 bytes                                          4       1       1
//! ```
//!
//! Records live in 256 KiB chunks that never move. A `NodeId` is the address of
//! a record in 4-byte units: the chunk number in the high 16 bits, the place in
//! the chunk in the low 16. Each worker fills its own chunks without locking.
//! Values that do not fit (files over 2 TiB, dates out of 1970-2106, names over
//! 255 bytes) are kept aside in `Wide`.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

pub const FLAG_UNREADABLE: u8 = 1 << 0;
pub const FLAG_HARDLINK: u8 = 1 << 1;
pub const FLAG_MOUNT_ROOT: u8 = 1 << 2;
pub const FLAG_PARTIAL: u8 = 1 << 3;
pub const FLAG_IS_DIR: u8 = 1 << 4;
const PUBLIC_FLAGS: u8 = (1 << 5) - 1;
/// Last child of its directory.
const LAST: u8 = 1 << 5;
const DELETED: u8 = 1 << 6;
const WIDE: u8 = 1 << 7;
/// Not an entry: the siblings continue at the `NodeId` stored in the first
/// field. No entry has every flag (a directory is never a hard link).
const JUMP: u8 = 0xff;

const HEADER: usize = 14;
const CHUNK_BITS: u32 = 16;
const CHUNK_BYTES: usize = 4 << CHUNK_BITS;
const MAX_RECORD: usize = (HEADER + 255 + 3) & !3;
const JUMP_BYTES: usize = (HEADER + 3) & !3;
const DIR_BITS: u32 = 12;
const DIRS_PER_CHUNK: usize = 1 << DIR_BITS;
/// The last chunk number of each kind is never used, so that `NONE` is free.
const MAX_CHUNKS: usize = (1 << (32 - CHUNK_BITS)) - 1;
const MAX_DIR_CHUNKS: usize = (1 << (32 - DIR_BITS)) - 1;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct NodeId(u32);

impl NodeId {
    pub const NONE: NodeId = NodeId(u32::MAX);

    #[inline(always)]
    pub fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline(always)]
    fn chunk(self) -> usize {
        (self.0 >> CHUNK_BITS) as usize
    }

    #[inline(always)]
    fn offset(self) -> usize {
        ((self.0 & ((1 << CHUNK_BITS) - 1)) as usize) * 4
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DirId(u32);

impl DirId {
    pub const NONE: DirId = DirId(u32::MAX);

    #[inline(always)]
    fn is_none(self) -> bool {
        self.0 == u32::MAX
    }

    #[inline(always)]
    fn split(self) -> (usize, usize) {
        (
            (self.0 >> DIR_BITS) as usize,
            self.0 as usize & (DIRS_PER_CHUNK - 1),
        )
    }
}

/// Contents of a directory. `flags` only carries what its scan found out until
/// `Tree::build` moves it to the record of the directory.
#[derive(Clone, Copy, Debug)]
pub struct Dir {
    pub node: NodeId,
    pub first_child: NodeId,
    pub own_size: i64,
    pub size: i64,
    pub file_count: i32,
    pub dir_count: i32,
    pub flags: u8,
}

/// What an entry looks like to the rest of the program.
#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub size: i64,
    pub own_size: i64,
    pub mod_time: i64,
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

/// An entry about to be stored.
#[derive(Clone, Copy)]
pub struct NewNode<'a> {
    pub name: &'a [u8],
    /// Directory: its `DirId` when already known.
    pub dir: DirId,
    /// Ignored for a directory.
    pub size: i64,
    pub mod_time: i64,
    pub flags: u8,
}

struct Wide {
    size: i64,
    mod_time: i64,
    /// None when the name is in the record.
    name: Option<Box<[u8]>>,
}

/// Hands out chunk numbers to the workers of one tree.
#[derive(Default)]
pub struct Numbers {
    chunks: AtomicUsize,
    dir_chunks: AtomicUsize,
}

fn take(counter: &AtomicUsize, max: usize) -> usize {
    let n = counter.fetch_add(1, Ordering::Relaxed);
    // A real assert: past the limit, ids would designate other files.
    assert!(n < max, "trop d'entrées pour un seul scan");
    n
}

#[inline(always)]
fn get_u32(b: &[u8], at: usize) -> u32 {
    u32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
}

#[inline(always)]
fn put_u32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_ne_bytes());
}

#[inline(always)]
fn record_len(name_len: usize) -> usize {
    (HEADER + name_len + 3) & !3
}

/// Part of a tree filled by one thread.
pub struct Arena {
    numbers: Arc<Numbers>,
    chunks: Vec<(usize, Vec<u8>)>,
    dirs: Vec<(usize, Vec<Dir>)>,
    wide: Vec<(NodeId, Wide)>,
    /// Flags byte of the last child stored since `end_children`.
    last: Option<(usize, usize)>,
}

impl Arena {
    pub fn new(numbers: Arc<Numbers>) -> Self {
        Self {
            numbers,
            chunks: Vec::new(),
            dirs: Vec::new(),
            wide: Vec::new(),
            last: None,
        }
    }

    /// Store the next child of the directory `parent`. Children of one
    /// directory are stored in a row, ended by `end_children`.
    #[inline]
    pub fn push(&mut self, parent: DirId, n: &NewNode) -> NodeId {
        let room = match self.chunks.last() {
            Some((_, c)) => c.len() + MAX_RECORD + JUMP_BYTES <= CHUNK_BYTES,
            None => false,
        };
        if !room {
            self.new_chunk();
        }
        let is_dir = n.flags & FLAG_IS_DIR != 0;
        let blocks = if n.size & 511 == 0 {
            u32::try_from(n.size >> 9).ok()
        } else {
            None
        };
        let mtime = u32::try_from(n.mod_time).ok();
        let long = n.name.len() > 255;
        let wide = long || mtime.is_none() || (!is_dir && blocks.is_none());
        let name = if long { &[][..] } else { n.name };
        let size = if is_dir { n.dir.0 } else { blocks.unwrap_or(0) };

        let index = self.chunks.len() - 1;
        let (number, c) = &mut self.chunks[index];
        let at = c.len();
        let id = NodeId(((*number as u32) << CHUNK_BITS) | (at / 4) as u32);
        let mut h = [0u8; HEADER];
        put_u32(&mut h, 0, parent.0);
        put_u32(&mut h, 4, size);
        put_u32(&mut h, 8, mtime.unwrap_or(0));
        h[12] = n.flags | if wide { WIDE } else { 0 };
        h[13] = name.len() as u8;
        c.extend_from_slice(&h);
        c.extend_from_slice(name);
        c.resize(at + record_len(name.len()), 0);
        self.last = Some((index, at + 12));
        if wide {
            self.wide.push((
                id,
                Wide {
                    size: if is_dir { 0 } else { n.size },
                    mod_time: n.mod_time,
                    name: long.then(|| n.name.into()),
                },
            ));
        }
        id
    }

    #[cold]
    fn new_chunk(&mut self) {
        let number = take(&self.numbers.chunks, MAX_CHUNKS);
        if self.last.is_some() {
            let (_, c) = self.chunks.last_mut().unwrap();
            let mut h = [0u8; JUMP_BYTES];
            put_u32(&mut h, 0, (number as u32) << CHUNK_BITS);
            h[12] = JUMP;
            c.extend_from_slice(&h);
        }
        // Large enough for malloc to map it: untouched pages cost nothing.
        self.chunks.push((number, Vec::with_capacity(CHUNK_BYTES)));
    }

    pub fn end_children(&mut self) {
        if let Some((chunk, at)) = self.last.take() {
            self.chunks[chunk].1[at] |= LAST;
        }
    }

    /// Name of a node stored by this arena.
    pub fn name(&self, id: NodeId) -> &[u8] {
        // Numbers only grow within an arena.
        let i = self.chunks.binary_search_by_key(&id.chunk(), |(n, _)| *n);
        let r = &self.chunks[i.expect("node of another arena")].1[id.offset()..];
        &r[HEADER..HEADER + r[13] as usize]
    }

    /// Id of the directory that the next `push_dir` stores.
    pub fn next_dir(&mut self) -> DirId {
        if self
            .dirs
            .last()
            .is_none_or(|(_, d)| d.len() == DIRS_PER_CHUNK)
        {
            let number = take(&self.numbers.dir_chunks, MAX_DIR_CHUNKS);
            self.dirs.push((number, Vec::with_capacity(DIRS_PER_CHUNK)));
        }
        let (number, d) = self.dirs.last().unwrap();
        DirId(((*number as u32) << DIR_BITS) | d.len() as u32)
    }

    pub fn push_dir(&mut self, d: Dir) -> DirId {
        let id = self.next_dir();
        self.dirs.last_mut().unwrap().1.push(d);
        id
    }

    /// A directory stored by this arena.
    pub fn dir_mut(&mut self, id: DirId) -> &mut Dir {
        let (number, i) = id.split();
        // Numbers only grow within an arena.
        let at = self.dirs.binary_search_by_key(&number, |(n, _)| *n);
        &mut self.dirs[at.expect("directory of another arena")].1[i]
    }
}

pub struct Tree {
    chunks: Vec<Vec<u8>>,
    dirs: Vec<Vec<Dir>>,
    wide: HashMap<NodeId, Wide>,
    pub root: NodeId,
}

impl Tree {
    /// Assemble the arenas that share the same `Numbers`.
    pub fn build(arenas: Vec<Arena>, root: NodeId) -> Self {
        let mut t = Tree {
            chunks: Vec::new(),
            dirs: Vec::new(),
            wide: HashMap::new(),
            root,
        };
        for a in arenas {
            for (n, c) in a.chunks {
                if t.chunks.len() <= n {
                    t.chunks.resize_with(n + 1, Vec::new);
                }
                t.chunks[n] = c;
            }
            for (n, d) in a.dirs {
                if t.dirs.len() <= n {
                    t.dirs.resize_with(n + 1, Vec::new);
                }
                t.dirs[n] = d;
            }
            t.wide.extend(a.wide);
        }
        for (ci, dirs) in t.dirs.iter_mut().enumerate() {
            for (i, d) in dirs.iter_mut().enumerate() {
                let (c, at) = (&mut t.chunks[d.node.chunk()], d.node.offset());
                put_u32(c, at + 4, ((ci << DIR_BITS) | i) as u32);
                c[at + 12] |= std::mem::take(&mut d.flags);
            }
        }
        t
    }

    #[inline(always)]
    fn rec(&self, id: NodeId) -> &[u8] {
        &self.chunks[id.chunk()][id.offset()..]
    }

    #[inline(always)]
    fn rec_mut(&mut self, id: NodeId) -> &mut [u8] {
        &mut self.chunks[id.chunk()][id.offset()..]
    }

    #[inline(always)]
    fn dir_of(&self, r: &[u8]) -> Option<&Dir> {
        let id = DirId(get_u32(r, 4));
        if id.is_none() {
            return None;
        }
        let (c, i) = id.split();
        Some(&self.dirs[c][i])
    }

    #[inline(always)]
    pub fn node(&self, id: NodeId) -> Node {
        let r = self.rec(id);
        let flags = r[12];
        let mut n = Node {
            size: 0,
            own_size: 0,
            mod_time: get_u32(r, 8) as i64,
            file_count: 0,
            dir_count: 0,
            flags: flags & PUBLIC_FLAGS,
        };
        if flags & FLAG_IS_DIR == 0 {
            n.size = (get_u32(r, 4) as i64) << 9;
            n.file_count = 1;
        } else if let Some(d) = self.dir_of(r) {
            n.size = d.size;
            n.own_size = d.own_size;
            n.file_count = d.file_count;
            n.dir_count = d.dir_count;
        }
        if flags & WIDE != 0 {
            let w = &self.wide[&id];
            n.mod_time = w.mod_time;
            if flags & FLAG_IS_DIR == 0 {
                n.size = w.size;
            }
        }
        n
    }

    /// Contents of a directory; None for a file, or a directory left out of
    /// the scan (/proc, /sys...).
    #[inline(always)]
    pub fn dir_mut(&mut self, id: NodeId) -> Option<&mut Dir> {
        let r = self.rec(id);
        let dir = DirId(get_u32(r, 4));
        if r[12] & FLAG_IS_DIR == 0 || dir.is_none() {
            return None;
        }
        let (c, i) = dir.split();
        Some(&mut self.dirs[c][i])
    }

    pub fn add_flags(&mut self, id: NodeId, flags: u8) {
        self.rec_mut(id)[12] |= flags & PUBLIC_FLAGS;
    }

    /// A file whose blocks are counted elsewhere (hard link).
    pub fn clear_size(&mut self, id: NodeId) {
        let r = self.rec_mut(id);
        debug_assert!(r[12] & FLAG_IS_DIR == 0);
        put_u32(r, 4, 0);
        if r[12] & WIDE != 0 {
            self.wide.get_mut(&id).unwrap().size = 0;
        }
    }

    #[inline(always)]
    pub fn name_bytes(&self, id: NodeId) -> &[u8] {
        let r = self.rec(id);
        if r[12] & WIDE != 0 {
            if let Some(name) = &self.wide[&id].name {
                return name;
            }
        }
        &r[HEADER..HEADER + r[13] as usize]
    }

    #[inline(always)]
    pub fn parent(&self, id: NodeId) -> NodeId {
        let d = DirId(get_u32(self.rec(id), 0));
        if d.is_none() {
            return NodeId::NONE;
        }
        let (c, i) = d.split();
        self.dirs[c][i].node
    }

    /// `id` itself, or the next sibling that still exists.
    #[inline(always)]
    fn skip_deleted(&self, id: NodeId) -> NodeId {
        if id.is_none() || self.rec(id)[12] & DELETED == 0 {
            id
        } else {
            self.next_sibling(id)
        }
    }

    #[inline(always)]
    pub fn first_child(&self, id: NodeId) -> NodeId {
        let r = self.rec(id);
        if r[12] & FLAG_IS_DIR == 0 {
            return NodeId::NONE;
        }
        match self.dir_of(r) {
            Some(d) => self.skip_deleted(d.first_child),
            None => NodeId::NONE,
        }
    }

    #[inline(always)]
    pub fn next_sibling(&self, id: NodeId) -> NodeId {
        let mut id = id;
        loop {
            let r = self.rec(id);
            if r[12] & LAST != 0 {
                return NodeId::NONE;
            }
            id = NodeId(id.0 + (record_len(r[13] as usize) / 4) as u32);
            let mut flags = self.rec(id)[12];
            if flags == JUMP {
                id = NodeId(get_u32(self.rec(id), 0));
                flags = self.rec(id)[12];
            }
            if flags & DELETED == 0 {
                return id;
            }
        }
    }

    pub fn children(&self, id: NodeId) -> ChildIter<'_> {
        ChildIter {
            tree: self,
            cur: self.first_child(id),
        }
    }

    /// Unlink `id` from its parent and subtract its size/file/dir counts up to the root.
    pub fn remove_node(&mut self, id: NodeId) {
        if id.is_none() || id == self.root {
            return;
        }
        let parent = self.parent(id);
        if parent.is_none() {
            return;
        }
        let n = self.node(id);
        let r = self.rec_mut(id);
        r[12] |= DELETED;
        put_u32(r, 0, DirId::NONE.0);
        let (files, dirs) = if n.is_dir() {
            (n.file_count, n.dir_count + 1)
        } else {
            (1, 0)
        };
        self.add_up(parent, -n.size, -files, -dirs);
    }

    /// Add to the totals of `id` and of every directory above it.
    fn add_up(&mut self, id: NodeId, size: i64, files: i32, dirs: i32) {
        let mut cur = id;
        while !cur.is_none() {
            if let Some(d) = self.dir_mut(cur) {
                d.size = (d.size + size).max(0);
                d.file_count = (d.file_count + files).max(0);
                d.dir_count = (d.dir_count + dirs).max(0);
            }
            cur = self.parent(cur);
        }
    }

    /// Whether the ids of `fresh` still fit after those of this tree.
    pub fn can_graft(&self, fresh: &Tree) -> bool {
        self.chunks.len() + fresh.chunks.len() <= MAX_CHUNKS
            && self.dirs.len() + fresh.dirs.len() <= MAX_DIR_CHUNKS
    }

    /// Replace the contents of the directory `target` with those of
    /// `fresh.root`, and update the totals up to the root. The replaced nodes
    /// are detached (see `is_attached`). The caller checks `can_graft` first.
    pub fn graft_subtree(&mut self, target: NodeId, mut fresh: Tree) {
        assert!(self.can_graft(&fresh));
        let old = self.node(target);
        let new = fresh.node(fresh.root);

        // The chunks move here as they are, only their ids are shifted.
        let node_shift = (self.chunks.len() as u32) << CHUNK_BITS;
        let dir_shift = (self.dirs.len() as u32) << DIR_BITS;
        let shift = |v: u32, by: u32| if v == u32::MAX { v } else { v + by };
        for c in &mut fresh.chunks {
            let mut at = 0;
            while at < c.len() {
                let flags = c[at + 12];
                let first = get_u32(c, at);
                if flags == JUMP {
                    put_u32(c, at, first + node_shift);
                    break;
                }
                put_u32(c, at, shift(first, dir_shift));
                if flags & FLAG_IS_DIR != 0 {
                    let dir = get_u32(c, at + 4);
                    put_u32(c, at + 4, shift(dir, dir_shift));
                }
                at += record_len(c[at + 13] as usize);
            }
        }
        for d in fresh.dirs.iter_mut().flatten() {
            d.node.0 += node_shift;
            d.first_child.0 = shift(d.first_child.0, node_shift);
        }
        let fresh_root = NodeId(fresh.root.0 + node_shift);
        self.chunks.append(&mut fresh.chunks);
        self.dirs.append(&mut fresh.dirs);
        self.wide.extend(
            fresh
                .wide
                .into_iter()
                .map(|(id, w)| (NodeId(id.0 + node_shift), w)),
        );

        // The former children lead to a directory that is nowhere.
        if let Some(d) = self.dir_mut(target) {
            d.node = NodeId::NONE;
        }
        if let Some(d) = self.dir_mut(fresh_root) {
            d.node = target;
        }
        let dir = get_u32(self.rec(fresh_root), 4);
        let r = self.rec_mut(target);
        put_u32(r, 4, dir);
        r[12] = (r[12] & !PUBLIC_FLAGS) | new.flags;

        self.add_up(
            self.parent(target),
            new.size - old.size,
            new.file_count - old.file_count,
            new.dir_count - old.dir_count,
        );
    }
}

pub struct ChildIter<'a> {
    tree: &'a Tree,
    cur: NodeId,
}

impl Iterator for ChildIter<'_> {
    type Item = NodeId;

    #[inline(always)]
    fn next(&mut self) -> Option<NodeId> {
        if self.cur.is_none() {
            return None;
        }
        let id = self.cur;
        self.cur = self.tree.next_sibling(id);
        Some(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(node: NodeId) -> Dir {
        Dir {
            node,
            first_child: NodeId::NONE,
            own_size: 0,
            size: 0,
            file_count: 0,
            dir_count: 0,
            flags: 0,
        }
    }

    fn file(name: &[u8], size: i64) -> NewNode<'_> {
        NewNode {
            name,
            dir: DirId::NONE,
            size,
            mod_time: 1_700_000_000,
            flags: 0,
        }
    }

    /// A root directory with these files, totals included.
    fn flat(files: &[NewNode]) -> Tree {
        let mut a = Arena::new(Arc::default());
        let root = a.push(
            DirId::NONE,
            &NewNode {
                flags: FLAG_IS_DIR,
                ..file(b"/r", 0)
            },
        );
        a.end_children();
        let id = a.next_dir();
        let mut d = dir(root);
        for f in files {
            let n = a.push(id, f);
            if d.first_child.is_none() {
                d.first_child = n;
            }
            d.size += f.size;
            d.file_count += 1;
        }
        a.end_children();
        a.push_dir(d);
        Tree::build(vec![a], root)
    }

    fn names(t: &Tree, id: NodeId) -> Vec<String> {
        t.children(id)
            .map(|c| String::from_utf8_lossy(t.name_bytes(c)).into_owned())
            .collect()
    }

    #[test]
    fn children_continue_in_the_next_chunk() {
        let expected: Vec<String> = (0..30_000).map(|i| format!("file-{i}")).collect();
        let files: Vec<NewNode> = expected.iter().map(|n| file(n.as_bytes(), 512)).collect();
        let t = flat(&files);
        assert!(t.chunks.len() > 2);
        assert!(t.chunks.iter().all(|c| c.len() <= CHUNK_BYTES));
        assert_eq!(names(&t, t.root), expected);
        assert!(t.children(t.root).all(|c| t.parent(c) == t.root));
    }

    #[test]
    fn values_out_of_the_compact_range_are_kept() {
        let long = vec![b'n'; 70_000];
        let cases = [
            (b"a".as_slice(), 3 << 40, 1),
            (b"b", 4096, -5),
            (b"c", 4096, 1 << 40),
            (b"d", 1000, 2), // imports can carry any size
            (b"e", (u32::MAX as i64) << 9, u32::MAX as i64),
            (b"", 0, 0),
            (&long, 512, 3),
            (&long[..255], 512, 4),
        ];
        let files: Vec<NewNode> = cases
            .iter()
            .map(|&(name, size, mod_time)| NewNode {
                mod_time,
                ..file(name, size)
            })
            .collect();
        let mut t = flat(&files);
        let ids: Vec<NodeId> = t.children(t.root).collect();
        assert_eq!(ids.len(), cases.len());
        for (&id, &(name, size, mod_time)) in ids.iter().zip(&cases) {
            let n = t.node(id);
            assert_eq!(
                (t.name_bytes(id), n.size, n.mod_time),
                (name, size, mod_time)
            );
        }
        t.clear_size(ids[0]);
        assert_eq!(t.node(ids[0]).size, 0);
        assert_eq!(t.node(ids[0]).mod_time, 1);
    }

    #[test]
    fn removed_children_disappear_in_any_order() {
        let all = ["a", "b", "c", "d"];
        for first in 0..4 {
            for second in (0..4).filter(|&s| s != first) {
                let files: Vec<NewNode> = all.iter().map(|n| file(n.as_bytes(), 512)).collect();
                let mut t = flat(&files);
                let ids: Vec<NodeId> = t.children(t.root).collect();
                t.remove_node(ids[first]);
                t.remove_node(ids[second]);
                t.remove_node(ids[second]); // no effect
                let left: Vec<&str> = (0..4)
                    .filter(|&i| i != first && i != second)
                    .map(|i| all[i])
                    .collect();
                assert_eq!(names(&t, t.root), left);
                let root = t.node(t.root);
                assert_eq!((root.size, root.file_count), (1024, 2));
                assert!(!t.is_attached(ids[first]));
                ids.iter().for_each(|&id| t.remove_node(id));
                assert!(t.first_child(t.root).is_none());
            }
        }
    }

    #[test]
    fn graft_replaces_children_and_detaches_the_old_ones() {
        let mut t = flat(&[file(b"old", 512)]);
        let old = t.first_child(t.root);
        let many: Vec<String> = (0..20_000).map(|i| format!("new-{i}")).collect();
        let mut files: Vec<NewNode> = many.iter().map(|n| file(n.as_bytes(), 1024)).collect();
        files[7].size = 3 << 40;
        let size = files.iter().map(|f| f.size).sum();
        t.graft_subtree(t.root, flat(&files));
        assert_eq!(names(&t, t.root), many);
        assert!(t.children(t.root).all(|c| t.parent(c) == t.root));
        let root = t.node(t.root);
        assert_eq!((root.size, root.file_count), (size, 20_000));
        let wide = t.children(t.root).nth(7).unwrap();
        assert_eq!(t.node(wide).size, 3 << 40);
        assert!(!t.is_attached(old));
    }

    #[test]
    fn graft_is_refused_when_ids_run_out() {
        let mut t = flat(&[]);
        let fresh = flat(&[]);
        t.chunks.resize_with(MAX_CHUNKS - 1, Vec::new);
        assert!(t.can_graft(&fresh));
        t.chunks.push(Vec::new());
        assert!(!t.can_graft(&fresh));
    }
}
