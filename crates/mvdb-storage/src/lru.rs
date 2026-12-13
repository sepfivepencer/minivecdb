//! LRU replacer: decides which buffer-pool frame to evict.
//!
//! It tracks frame ids only, never page bytes. "Touch" a frame each time it
//! is used; `pop_lru` returns the frame that was used longest ago.
//!
//! Implementation: an intrusive doubly linked list stored in two `Vec`s,
//! indexed by frame id. Frame ids are small dense integers, so a `Vec` is a
//! perfect "pointer table" and every operation is O(1) with no allocation
//! after `new`.

/// Index of a slot in the buffer pool (`0..capacity`).
pub type FrameId = usize;

const NIL: usize = usize::MAX;

/// Least-recently-used replacement policy over frame ids `0..capacity`.
#[derive(Debug)]
pub struct Lru {
    prev: Vec<usize>,
    next: Vec<usize>,
    in_list: Vec<bool>,
    /// Least recently used end.
    head: usize,
    /// Most recently used end.
    tail: usize,
    len: usize,
}

impl Lru {
    /// A replacer for frame ids `0..capacity`, initially tracking nothing.
    pub fn new(capacity: usize) -> Self {
        Self {
            prev: vec![NIL; capacity],
            next: vec![NIL; capacity],
            in_list: vec![false; capacity],
            head: NIL,
            tail: NIL,
            len: 0,
        }
    }

    fn unlink(&mut self, f: FrameId) {
        let (p, n) = (self.prev[f], self.next[f]);
        if p == NIL {
            self.head = n;
        } else {
            self.next[p] = n;
        }
        if n == NIL {
            self.tail = p;
        } else {
            self.prev[n] = p;
        }
        self.prev[f] = NIL;
        self.next[f] = NIL;
        self.in_list[f] = false;
        self.len -= 1;
    }

    fn push_back(&mut self, f: FrameId) {
        self.prev[f] = self.tail;
        self.next[f] = NIL;
        if self.tail == NIL {
            self.head = f;
        } else {
            self.next[self.tail] = f;
        }
        self.tail = f;
        self.in_list[f] = true;
        self.len += 1;
    }

    /// Mark `frame` as the most recently used. Starts tracking it if it was
    /// not tracked yet. Panics if `frame >= capacity`.
    pub fn touch(&mut self, frame: FrameId) {
        if self.in_list[frame] {
            if self.tail == frame {
                return;
            }
            self.unlink(frame);
        }
        self.push_back(frame);
    }

    /// Remove and return the least recently used frame, or `None` if empty.
    pub fn pop_lru(&mut self) -> Option<FrameId> {
        if self.head == NIL {
            return None;
        }
        let f = self.head;
        self.unlink(f);
        Some(f)
    }

    /// Stop tracking `frame`. Does nothing if it is not tracked.
    pub fn remove(&mut self, frame: FrameId) {
        if self.in_list.get(frame).copied().unwrap_or(false) {
            self.unlink(frame);
        }
    }

    /// Number of tracked frames.
    pub fn len(&self) -> usize {
        self.len
    }

    /// True if no frame is tracked.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn empty_pops_none() {
        let mut lru = Lru::new(4);
        assert!(lru.is_empty());
        assert_eq!(lru.pop_lru(), None);
    }

    #[test]
    fn pops_in_order_of_first_touch() {
        let mut lru = Lru::new(4);
        for f in [2, 0, 3] {
            lru.touch(f);
        }
        assert_eq!(lru.len(), 3);
        assert_eq!(lru.pop_lru(), Some(2));
        assert_eq!(lru.pop_lru(), Some(0));
        assert_eq!(lru.pop_lru(), Some(3));
        assert_eq!(lru.pop_lru(), None);
    }

    #[test]
    fn touch_again_moves_to_back() {
        let mut lru = Lru::new(4);
        lru.touch(0);
        lru.touch(1);
        lru.touch(2);
        lru.touch(0); // 0 is now the most recent
        assert_eq!(lru.len(), 3, "touching twice must not duplicate");
        assert_eq!(lru.pop_lru(), Some(1));
        assert_eq!(lru.pop_lru(), Some(2));
        assert_eq!(lru.pop_lru(), Some(0));
    }

    #[test]
    fn remove_forgets_frame() {
        let mut lru = Lru::new(4);
        lru.touch(0);
        lru.touch(1);
        lru.touch(2);
        lru.remove(1);
        lru.remove(3); // not tracked: no-op
        assert_eq!(lru.len(), 2);
        assert_eq!(lru.pop_lru(), Some(0));
        assert_eq!(lru.pop_lru(), Some(2));
        assert_eq!(lru.pop_lru(), None);
    }

    #[test]
    fn reuse_after_pop() {
        let mut lru = Lru::new(2);
        lru.touch(0);
        lru.touch(1);
        assert_eq!(lru.pop_lru(), Some(0));
        lru.touch(0);
        assert_eq!(lru.pop_lru(), Some(1));
        assert_eq!(lru.pop_lru(), Some(0));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Touch(FrameId),
        Pop,
        Remove(FrameId),
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            3 => (0..8usize).prop_map(Op::Touch),
            1 => Just(Op::Pop),
            1 => (0..8usize).prop_map(Op::Remove),
        ]
    }

    proptest! {
        /// Fuzz: compare against a dead-simple Vec model.
        #[test]
        fn matches_vec_model(ops in prop::collection::vec(op(), 0..200)) {
            let mut lru = Lru::new(8);
            let mut model: Vec<FrameId> = Vec::new(); // front = least recent
            for op in ops {
                match op {
                    Op::Touch(f) => {
                        model.retain(|&x| x != f);
                        model.push(f);
                        lru.touch(f);
                    }
                    Op::Pop => {
                        let want = if model.is_empty() { None } else { Some(model.remove(0)) };
                        prop_assert_eq!(lru.pop_lru(), want);
                    }
                    Op::Remove(f) => {
                        model.retain(|&x| x != f);
                        lru.remove(f);
                    }
                }
                prop_assert_eq!(lru.len(), model.len());
            }
        }
    }
}
