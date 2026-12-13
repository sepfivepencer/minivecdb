//! A B+ tree whose nodes are buffer-pool pages.
//!
//! - Keys and values are byte strings. Keys compare with plain byte order,
//!   so encode integers big-endian if you want numeric order.
//! - Every node is one page. Inner nodes hold separator keys and child page
//!   ids; all values live in leaves; leaves are linked left to right for
//!   range scans.
//! - Nodes are split and merged by **bytes**, not by key count, because
//!   entries have variable length.
//! - The root page id never changes: when the root splits, its contents move
//!   to a new page and the root becomes the new parent. Other layers can
//!   store a tree's root id once and rely on it.
//!
//! Modifications decode a node into a [`Node`] value, change it, and encode
//! it back. Point lookups scan the page bytes directly without allocating.
//!
//! Page formats (little endian):
//!
//! ```text
//! leaf:     [1u8][n: u16][next_leaf: u32] n × ([klen: u16][vlen: u16][key][value])
//! internal: [2u8][n: u16][child_0: u32]   n × ([klen: u16][key][child_i+1: u32])
//! ```
//!
//! In an internal node, `child_i` holds keys `k` with `key_{i-1} <= k < key_i`.

use std::io;
use std::ops::Bound;

use crate::buffer_pool::BufferPool;
use crate::meta;
use crate::page::{PageBuf, PageId, PAGE_SIZE};
use crate::pager::Pager;

/// Longest allowed key in bytes.
pub const MAX_KEY_LEN: usize = 256;
/// Longest allowed value in bytes. Larger values need overflow pages
/// (planned for the query layer).
pub const MAX_VALUE_LEN: usize = 1024;

const LEAF: u8 = 1;
const INTERNAL: u8 = 2;
const HEADER: usize = 7;
/// Bytes available for entries in one node.
const CAPACITY: usize = PAGE_SIZE - HEADER;
/// A node smaller than this asks its parent to merge or rebalance it.
const MIN_FILL: usize = CAPACITY / 4;

// With entries of at most `MAX_ENTRY` bytes, a balanced split of an
// overflowing node always yields two halves that fit in a page.
const MAX_ENTRY: usize = 4 + MAX_KEY_LEN + MAX_VALUE_LEN;
const _: () = assert!(3 * MAX_ENTRY <= CAPACITY);

/// "No next leaf". Page 0 is the file header, so it is never a leaf.
const NO_PAGE: PageId = 0;

fn corrupt(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// A decoded node.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Leaf {
        keys: Vec<Vec<u8>>,
        vals: Vec<Vec<u8>>,
        next: PageId,
    },
    Internal {
        keys: Vec<Vec<u8>>,
        children: Vec<PageId>,
    },
}

fn leaf_entry_size(k: &[u8], v: &[u8]) -> usize {
    4 + k.len() + v.len()
}

fn internal_entry_size(k: &[u8]) -> usize {
    2 + k.len() + 4
}

impl Node {
    fn empty_leaf() -> Self {
        Node::Leaf {
            keys: Vec::new(),
            vals: Vec::new(),
            next: NO_PAGE,
        }
    }

    /// Bytes used by entries (excluding the fixed header).
    fn body_size(&self) -> usize {
        match self {
            Node::Leaf { keys, vals, .. } => keys
                .iter()
                .zip(vals)
                .map(|(k, v)| leaf_entry_size(k, v))
                .sum(),
            Node::Internal { keys, .. } => keys.iter().map(|k| internal_entry_size(k)).sum(),
        }
    }

    fn encode(&self, p: &mut PageBuf) {
        debug_assert!(self.body_size() <= CAPACITY);
        p.fill(0);
        let mut at = HEADER;
        let mut put = |p: &mut PageBuf, bytes: &[u8]| {
            p[at..at + bytes.len()].copy_from_slice(bytes);
            at += bytes.len();
        };
        match self {
            Node::Leaf { keys, vals, next } => {
                p[0] = LEAF;
                p[1..3].copy_from_slice(&(keys.len() as u16).to_le_bytes());
                p[3..7].copy_from_slice(&next.to_le_bytes());
                for (k, v) in keys.iter().zip(vals) {
                    put(p, &(k.len() as u16).to_le_bytes());
                    put(p, &(v.len() as u16).to_le_bytes());
                    put(p, k);
                    put(p, v);
                }
            }
            Node::Internal { keys, children } => {
                p[0] = INTERNAL;
                p[1..3].copy_from_slice(&(keys.len() as u16).to_le_bytes());
                p[3..7].copy_from_slice(&children[0].to_le_bytes());
                for (k, c) in keys.iter().zip(&children[1..]) {
                    put(p, &(k.len() as u16).to_le_bytes());
                    put(p, k);
                    put(p, &c.to_le_bytes());
                }
            }
        }
    }

    fn decode(p: &PageBuf) -> io::Result<Self> {
        let mut r = Reader { p, at: HEADER };
        let n = u16::from_le_bytes([p[1], p[2]]) as usize;
        let word = u32::from_le_bytes([p[3], p[4], p[5], p[6]]);
        match p[0] {
            LEAF => {
                let mut keys = Vec::with_capacity(n);
                let mut vals = Vec::with_capacity(n);
                for _ in 0..n {
                    let kl = r.u16()? as usize;
                    let vl = r.u16()? as usize;
                    keys.push(r.bytes(kl)?.to_vec());
                    vals.push(r.bytes(vl)?.to_vec());
                }
                Ok(Node::Leaf {
                    keys,
                    vals,
                    next: word,
                })
            }
            INTERNAL => {
                let mut keys = Vec::with_capacity(n);
                let mut children = Vec::with_capacity(n + 1);
                children.push(word);
                for _ in 0..n {
                    let kl = r.u16()? as usize;
                    keys.push(r.bytes(kl)?.to_vec());
                    children.push(r.u32()?);
                }
                Ok(Node::Internal { keys, children })
            }
            t => Err(corrupt(format!("page is not a B+ tree node (tag {t})"))),
        }
    }
}

/// Bounds-checked cursor over page bytes, so a corrupt page gives an error
/// instead of a panic.
struct Reader<'a> {
    p: &'a PageBuf,
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self
            .p
            .get(self.at..self.at + n)
            .ok_or_else(|| corrupt("node entry runs past end of page"))?;
        self.at += n;
        Ok(s)
    }
    fn u16(&mut self) -> io::Result<u16> {
        let b = self.bytes(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> io::Result<u32> {
        let b = self.bytes(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
}

enum Step {
    Child(PageId),
    Done(Option<Vec<u8>>),
}

/// One step of a point lookup on raw page bytes: in an internal node, the
/// child to follow; in a leaf, the value (if present). No allocation except
/// the returned value.
fn lookup_step(p: &PageBuf, key: &[u8]) -> io::Result<Step> {
    let n = u16::from_le_bytes([p[1], p[2]]) as usize;
    let mut r = Reader { p, at: HEADER };
    match p[0] {
        LEAF => {
            for _ in 0..n {
                let kl = r.u16()? as usize;
                let vl = r.u16()? as usize;
                let k = r.bytes(kl)?;
                match k.cmp(key) {
                    std::cmp::Ordering::Less => {
                        r.bytes(vl)?;
                    }
                    std::cmp::Ordering::Equal => {
                        return Ok(Step::Done(Some(r.bytes(vl)?.to_vec())))
                    }
                    std::cmp::Ordering::Greater => break,
                }
            }
            Ok(Step::Done(None))
        }
        INTERNAL => {
            let mut child = u32::from_le_bytes([p[3], p[4], p[5], p[6]]);
            for _ in 0..n {
                let kl = r.u16()? as usize;
                let k = r.bytes(kl)?;
                let c = r.u32()?;
                if k <= key {
                    child = c;
                } else {
                    break;
                }
            }
            Ok(Step::Child(child))
        }
        t => Err(corrupt(format!("page is not a B+ tree node (tag {t})"))),
    }
}

/// Index of the child that may contain `key`.
fn child_index(keys: &[Vec<u8>], key: &[u8]) -> usize {
    keys.partition_point(|k| k.as_slice() <= key)
}

/// Split point `i` in `1..sizes.len()` that makes `sum(sizes[..i])` and
/// `sum(sizes[i..])` as equal as possible.
fn balanced_split(sizes: &[usize]) -> usize {
    let total: usize = sizes.iter().sum();
    let mut best = (usize::MAX, 1);
    let mut left = 0;
    for (i, s) in sizes.iter().enumerate().take(sizes.len() - 1) {
        left += s;
        let diff = left.abs_diff(total - left);
        if diff < best.0 {
            best = (diff, i + 1);
        }
    }
    best.1
}

/// Middle key index `m` for an internal split: keys `[..m]` go left, key `m`
/// moves up, keys `[m+1..]` go right. Chooses `m` to balance bytes.
fn internal_split_point(keys: &[Vec<u8>]) -> usize {
    debug_assert!(keys.len() >= 3);
    let sizes: Vec<usize> = keys.iter().map(|k| internal_entry_size(k)).collect();
    let total: usize = sizes.iter().sum();
    let mut best = (usize::MAX, 1);
    let mut left = 0;
    for m in 1..keys.len() - 1 {
        left += sizes[m - 1];
        let right = total - left - sizes[m];
        let diff = left.abs_diff(right);
        if diff < best.0 {
            best = (diff, m);
        }
    }
    best.1
}

/// Result of changing a node, reported to its parent.
enum Status {
    Fine,
    /// The node split: insert `(separator, new right page)` into the parent.
    Split(Vec<u8>, PageId),
    /// The node is under-full: the parent should merge or rebalance it.
    Underflow,
}

/// A handle to one B+ tree inside a file. It only stores the root page id;
/// every call borrows the buffer pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BTree {
    root: PageId,
}

impl BTree {
    /// Create an empty tree. The file header must already exist
    /// ([`meta::init`]).
    pub fn create<P: Pager>(pool: &mut BufferPool<P>) -> io::Result<Self> {
        let root = meta::alloc_page(pool)?;
        write_node(pool, root, &Node::empty_leaf())?;
        Ok(Self { root })
    }

    /// Handle to an existing tree.
    pub fn open(root: PageId) -> Self {
        Self { root }
    }

    /// The root page id. It never changes for the life of the tree.
    pub fn root(&self) -> PageId {
        self.root
    }

    /// Look up `key`.
    pub fn get<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        key: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        let mut id = self.root;
        loop {
            match pool.read_page(id, |p| lookup_step(p, key))?? {
                Step::Child(c) => id = c,
                Step::Done(v) => return Ok(v),
            }
        }
    }

    /// If `id` is an internal node, the child to follow for `key`; `None`
    /// for a leaf. Scans page bytes without decoding the node.
    fn child_for<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        id: PageId,
        key: &[u8],
    ) -> io::Result<Option<PageId>> {
        pool.read_page(id, |p| -> io::Result<Option<PageId>> {
            if p[0] == INTERNAL {
                match lookup_step(p, key)? {
                    Step::Child(c) => Ok(Some(c)),
                    Step::Done(_) => unreachable!(),
                }
            } else {
                Ok(None)
            }
        })?
    }

    /// Insert or overwrite. Returns the previous value, if any.
    pub fn insert<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        key: &[u8],
        value: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        if key.is_empty() || key.len() > MAX_KEY_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("key length must be 1..={MAX_KEY_LEN}"),
            ));
        }
        if value.len() > MAX_VALUE_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("value length must be at most {MAX_VALUE_LEN}"),
            ));
        }
        let (old, status) = self.insert_rec(pool, self.root, key, value)?;
        if let Status::Split(sep, right) = status {
            self.grow_root(pool, sep, right)?;
        }
        Ok(old)
    }

    fn insert_rec<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        id: PageId,
        key: &[u8],
        value: &[u8],
    ) -> io::Result<(Option<Vec<u8>>, Status)> {
        // Internal node: recurse first, and only decode this node if the
        // child split. Most inserts touch nothing above the leaf.
        if let Some(child) = self.child_for(pool, id, key)? {
            let (old, status) = self.insert_rec(pool, child, key, value)?;
            let Status::Split(sep, right) = status else {
                return Ok((old, Status::Fine));
            };
            let mut node = read_node(pool, id)?;
            let Node::Internal { keys, children } = &mut node else {
                return Err(corrupt("node changed type during insert"));
            };
            let i = child_index(keys, key);
            keys.insert(i, sep);
            children.insert(i + 1, right);
            return Ok((old, store(pool, id, node)?));
        }
        let mut node = read_node(pool, id)?;
        let old = match &mut node {
            Node::Leaf { keys, vals, .. } => match keys.binary_search_by(|k| k.as_slice().cmp(key))
            {
                Ok(i) => Some(std::mem::replace(&mut vals[i], value.to_vec())),
                Err(i) => {
                    keys.insert(i, key.to_vec());
                    vals.insert(i, value.to_vec());
                    None
                }
            },
            Node::Internal { .. } => unreachable!("handled above"),
        };
        let status = store(pool, id, node)?;
        Ok((old, status))
    }

    /// Delete `key`. Returns its value if it was present.
    pub fn delete<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        key: &[u8],
    ) -> io::Result<Option<Vec<u8>>> {
        let (old, status) = self.delete_rec(pool, self.root, key)?;
        if let Status::Split(sep, right) = status {
            // Rebalancing can lengthen a separator and overflow the root.
            self.grow_root(pool, sep, right)?;
        }
        self.shrink_root(pool)?;
        Ok(old)
    }

    fn delete_rec<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        id: PageId,
        key: &[u8],
    ) -> io::Result<(Option<Vec<u8>>, Status)> {
        if let Some(child) = self.child_for(pool, id, key)? {
            let (old, status) = self.delete_rec(pool, child, key)?;
            if let Status::Fine = status {
                return Ok((old, Status::Fine));
            }
            let mut node = read_node(pool, id)?;
            let Node::Internal { keys, children } = &mut node else {
                return Err(corrupt("node changed type during delete"));
            };
            let i = child_index(keys, key);
            let changed = match status {
                Status::Fine => false,
                Status::Split(sep, right) => {
                    keys.insert(i, sep);
                    children.insert(i + 1, right);
                    true
                }
                Status::Underflow => fix_child(pool, keys, children, i)?,
            };
            if !changed {
                return Ok((old, Status::Fine));
            }
            return Ok((old, store(pool, id, node)?));
        }
        let mut node = read_node(pool, id)?;
        let Node::Leaf { keys, vals, .. } = &mut node else {
            return Err(corrupt("expected a leaf"));
        };
        let Ok(i) = keys.binary_search_by(|k| k.as_slice().cmp(key)) else {
            return Ok((None, Status::Fine));
        };
        keys.remove(i);
        let old = vals.remove(i);
        Ok((Some(old), store(pool, id, node)?))
    }

    /// The root split into (root, right). Move the root's contents to a new
    /// page and turn the root into their parent.
    fn grow_root<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        sep: Vec<u8>,
        right: PageId,
    ) -> io::Result<()> {
        let left_node = read_node(pool, self.root)?;
        let left = meta::alloc_page(pool)?;
        write_node(pool, left, &left_node)?;
        write_node(
            pool,
            self.root,
            &Node::Internal {
                keys: vec![sep],
                children: vec![left, right],
            },
        )
    }

    /// While the root is an internal node with a single child, pull that
    /// child up into the root page.
    fn shrink_root<P: Pager>(&self, pool: &mut BufferPool<P>) -> io::Result<()> {
        loop {
            match read_node(pool, self.root)? {
                Node::Internal { keys, children } if keys.is_empty() => {
                    let child = children[0];
                    let child_node = read_node(pool, child)?;
                    write_node(pool, self.root, &child_node)?;
                    meta::free_page(pool, child)?;
                }
                _ => return Ok(()),
            }
        }
    }

    /// Iterate over entries with keys in `(lo, hi)` bounds, in key order.
    pub fn range<'a, P: Pager>(
        &self,
        pool: &'a mut BufferPool<P>,
        lo: Bound<&[u8]>,
        hi: Bound<&[u8]>,
    ) -> io::Result<Range<'a, P>> {
        let mut id = self.root;
        loop {
            match read_node(pool, id)? {
                Node::Internal { keys, children } => {
                    id = match lo {
                        Bound::Unbounded => children[0],
                        Bound::Included(k) | Bound::Excluded(k) => children[child_index(&keys, k)],
                    };
                }
                Node::Leaf { keys, vals, next } => {
                    let pos = match lo {
                        Bound::Unbounded => 0,
                        Bound::Included(s) => keys.partition_point(|k| k.as_slice() < s),
                        Bound::Excluded(s) => keys.partition_point(|k| k.as_slice() <= s),
                    };
                    return Ok(Range {
                        pool,
                        keys,
                        vals,
                        pos,
                        next,
                        hi: hi.map(|b| b.to_vec()),
                        done: false,
                    });
                }
            }
        }
    }

    /// Number of levels (1 = the root is a leaf).
    pub fn height<P: Pager>(&self, pool: &mut BufferPool<P>) -> io::Result<usize> {
        let mut id = self.root;
        let mut h = 1;
        while let Node::Internal { children, .. } = read_node(pool, id)? {
            id = children[0];
            h += 1;
        }
        Ok(h)
    }

    /// Walk the whole tree and verify every structural invariant. Slow; for
    /// tests and debugging.
    pub fn check<P: Pager>(&self, pool: &mut BufferPool<P>) -> Result<(), String> {
        let mut leaves = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut leaf_depth = None;
        self.check_rec(
            pool,
            self.root,
            None,
            None,
            0,
            &mut leaf_depth,
            &mut leaves,
            &mut seen,
        )?;
        for (i, (_, next)) in leaves.iter().enumerate() {
            let want = leaves.get(i + 1).map_or(NO_PAGE, |(id, _)| *id);
            if *next != want {
                return Err(format!(
                    "leaf chain broken: leaf {} points to {next}, expected {want}",
                    leaves[i].0
                ));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn check_rec<P: Pager>(
        &self,
        pool: &mut BufferPool<P>,
        id: PageId,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        depth: usize,
        leaf_depth: &mut Option<usize>,
        leaves: &mut Vec<(PageId, PageId)>,
        seen: &mut std::collections::HashSet<PageId>,
    ) -> Result<(), String> {
        if id == NO_PAGE || !seen.insert(id) {
            return Err(format!("page {id} reached twice or is the header"));
        }
        let node = read_node(pool, id).map_err(|e| format!("page {id}: {e}"))?;
        if node.body_size() > CAPACITY {
            return Err(format!("page {id} overflows"));
        }
        let keys = match &node {
            Node::Leaf { keys, .. } | Node::Internal { keys, .. } => keys,
        };
        if keys.windows(2).any(|w| w[0] >= w[1]) {
            return Err(format!("page {id}: keys not strictly increasing"));
        }
        for k in keys {
            if lo.is_some_and(|l| k.as_slice() < l) || hi.is_some_and(|h| k.as_slice() >= h) {
                return Err(format!("page {id}: key outside its parent's range"));
            }
        }
        let is_root = id == self.root;
        match &node {
            Node::Leaf { keys, next, .. } => {
                if !is_root && keys.is_empty() {
                    return Err(format!("non-root leaf {id} is empty"));
                }
                match *leaf_depth {
                    None => *leaf_depth = Some(depth),
                    Some(d) if d != depth => {
                        return Err(format!("leaf {id} at depth {depth}, others at {d}"))
                    }
                    _ => {}
                }
                leaves.push((id, *next));
            }
            Node::Internal { keys, children } => {
                if keys.is_empty() {
                    return Err(format!("internal node {id} has no keys"));
                }
                for (i, &c) in children.iter().enumerate() {
                    let clo = if i == 0 {
                        lo
                    } else {
                        Some(keys[i - 1].as_slice())
                    };
                    let chi = keys.get(i).map(|k| k.as_slice()).or(hi);
                    self.check_rec(pool, c, clo, chi, depth + 1, leaf_depth, leaves, seen)?;
                }
            }
        }
        Ok(())
    }
}

fn read_node<P: Pager>(pool: &mut BufferPool<P>, id: PageId) -> io::Result<Node> {
    pool.read_page(id, Node::decode)?
}

fn write_node<P: Pager>(pool: &mut BufferPool<P>, id: PageId, node: &Node) -> io::Result<()> {
    pool.write_page(id, |p| node.encode(p))
}

/// Write `node` to page `id`, splitting it first if it is too big.
fn store<P: Pager>(pool: &mut BufferPool<P>, id: PageId, node: Node) -> io::Result<Status> {
    let size = node.body_size();
    if size <= CAPACITY {
        write_node(pool, id, &node)?;
        return Ok(if size < MIN_FILL {
            Status::Underflow
        } else {
            Status::Fine
        });
    }
    let right_id = meta::alloc_page(pool)?;
    let (left, sep, right) = split_node(node, right_id);
    write_node(pool, id, &left)?;
    write_node(pool, right_id, &right)?;
    Ok(Status::Split(sep, right_id))
}

/// Split a node into balanced halves. `right_id` is where the right half
/// will live (needed to link leaves).
fn split_node(node: Node, right_id: PageId) -> (Node, Vec<u8>, Node) {
    match node {
        Node::Leaf {
            mut keys,
            mut vals,
            next,
        } => {
            let sizes: Vec<usize> = keys
                .iter()
                .zip(&vals)
                .map(|(k, v)| leaf_entry_size(k, v))
                .collect();
            let at = balanced_split(&sizes);
            let rkeys = keys.split_off(at);
            let rvals = vals.split_off(at);
            let sep = rkeys[0].clone();
            (
                Node::Leaf {
                    keys,
                    vals,
                    next: right_id,
                },
                sep,
                Node::Leaf {
                    keys: rkeys,
                    vals: rvals,
                    next,
                },
            )
        }
        Node::Internal {
            mut keys,
            mut children,
        } => {
            let m = internal_split_point(&keys);
            let mut rkeys = keys.split_off(m);
            let sep = rkeys.remove(0);
            let rchildren = children.split_off(m + 1);
            (
                Node::Internal { keys, children },
                sep,
                Node::Internal {
                    keys: rkeys,
                    children: rchildren,
                },
            )
        }
    }
}

/// Child `i` of an internal node is under-full. Merge it with a neighbour
/// if both fit in one page; otherwise share entries evenly between them.
/// Returns true if the parent (`keys`, `children`) changed.
fn fix_child<P: Pager>(
    pool: &mut BufferPool<P>,
    keys: &mut Vec<Vec<u8>>,
    children: &mut Vec<PageId>,
    i: usize,
) -> io::Result<bool> {
    if children.len() < 2 {
        return Ok(false); // no sibling; our own parent will deal with us
    }
    let (li, ri) = if i > 0 { (i - 1, i) } else { (i, i + 1) };
    let (lid, rid) = (children[li], children[ri]);
    let left = read_node(pool, lid)?;
    let right = read_node(pool, rid)?;

    // Concatenate the two siblings into one (possibly oversized) node.
    let merged = match (left, right) {
        (
            Node::Leaf {
                keys: mut lk,
                vals: mut lv,
                ..
            },
            Node::Leaf {
                keys: rk,
                vals: rv,
                next,
            },
        ) => {
            lk.extend(rk);
            lv.extend(rv);
            Node::Leaf {
                keys: lk,
                vals: lv,
                next,
            }
        }
        (
            Node::Internal {
                keys: mut lk,
                children: mut lc,
            },
            Node::Internal {
                keys: rk,
                children: rc,
            },
        ) => {
            lk.push(keys[li].clone()); // separator comes down
            lk.extend(rk);
            lc.extend(rc);
            Node::Internal {
                keys: lk,
                children: lc,
            }
        }
        _ => return Err(corrupt("siblings are at different levels")),
    };

    if merged.body_size() <= CAPACITY {
        // Merge: everything goes into the left page, the right page is freed.
        write_node(pool, lid, &merged)?;
        meta::free_page(pool, rid)?;
        keys.remove(li);
        children.remove(ri);
    } else {
        // Redistribute: split the combined node evenly, keep both pages.
        let (l, sep, r) = split_node(merged, rid);
        write_node(pool, lid, &l)?;
        write_node(pool, rid, &r)?;
        keys[li] = sep;
    }
    Ok(true)
}

/// Iterator returned by [`BTree::range`]. Loads one leaf at a time.
pub struct Range<'a, P: Pager> {
    pool: &'a mut BufferPool<P>,
    keys: Vec<Vec<u8>>,
    vals: Vec<Vec<u8>>,
    pos: usize,
    next: PageId,
    hi: Bound<Vec<u8>>,
    done: bool,
}

impl<P: Pager> Iterator for Range<'_, P> {
    type Item = io::Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        while !self.done {
            if self.pos < self.keys.len() {
                let k = &self.keys[self.pos];
                let past_end = match &self.hi {
                    Bound::Unbounded => false,
                    Bound::Included(h) => k > h,
                    Bound::Excluded(h) => k >= h,
                };
                if past_end {
                    self.done = true;
                    return None;
                }
                let k = std::mem::take(&mut self.keys[self.pos]);
                let v = std::mem::take(&mut self.vals[self.pos]);
                self.pos += 1;
                return Some(Ok((k, v)));
            }
            if self.next == NO_PAGE {
                self.done = true;
                return None;
            }
            match read_node(self.pool, self.next) {
                Ok(Node::Leaf { keys, vals, next }) => {
                    self.keys = keys;
                    self.vals = vals;
                    self.next = next;
                    self.pos = 0;
                }
                Ok(Node::Internal { .. }) => {
                    self.done = true;
                    return Some(Err(corrupt("leaf chain points at an internal node")));
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let leaf = Node::Leaf {
            keys: vec![b"a".to_vec(), b"bc".to_vec()],
            vals: vec![b"".to_vec(), b"xyz".to_vec()],
            next: 9,
        };
        let inner = Node::Internal {
            keys: vec![b"m".to_vec()],
            children: vec![3, 4],
        };
        let mut p = [0u8; PAGE_SIZE];
        for n in [leaf, inner] {
            n.encode(&mut p);
            assert_eq!(Node::decode(&p).unwrap(), n);
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        let mut p = [0u8; PAGE_SIZE];
        assert!(Node::decode(&p).is_err());
        p[0] = LEAF;
        p[1..3].copy_from_slice(&u16::MAX.to_le_bytes());
        p[HEADER..HEADER + 2].copy_from_slice(&4000u16.to_le_bytes());
        p[HEADER + 2..HEADER + 4].copy_from_slice(&4000u16.to_le_bytes());
        assert!(Node::decode(&p).is_err());
    }

    #[test]
    fn balanced_split_points() {
        assert_eq!(balanced_split(&[1, 1]), 1);
        assert_eq!(balanced_split(&[10, 1, 1, 1]), 1);
        assert_eq!(balanced_split(&[1, 1, 1, 10]), 3);
        assert_eq!(balanced_split(&[5, 5, 5, 5]), 2);
    }
}
