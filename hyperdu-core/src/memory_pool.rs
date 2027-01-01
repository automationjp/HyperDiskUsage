use std::cell::RefCell;

thread_local! {
    static TL_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

const NORMAL_LIMIT: usize = 4 << 20;

/// A worker's scratch space for one directory read.
pub struct BufferGuard {
    buf: Vec<u8>,
    requested: usize,
}

impl BufferGuard {
    /// Expose the requested read size even when reusing a larger allocation.
    /// The contents are scratch data from earlier calls on the same thread.
    pub fn borrow(min_capacity: usize) -> Self {
        let mut buf = TL_BUF.with(RefCell::take);
        // A directory is followed by many more with the same read size. Keep
        // a large allocation for those, but release it when the worker returns
        // to normal reads or switches to a much smaller large buffer. Waiting
        // until this point avoids shrinking and regrowing on every directory.
        if buf.capacity() > NORMAL_LIMIT
            && (min_capacity <= NORMAL_LIMIT || min_capacity < buf.capacity() / 2)
        {
            buf = Vec::new();
        }
        if buf.len() < min_capacity {
            // Avoid geometric growth past the limit when the new read still
            // fits in the normal range. Reserve is relative to length.
            buf.reserve_exact(min_capacity - buf.len());
            buf.resize(min_capacity, 0);
        }
        Self {
            buf,
            requested: min_capacity,
        }
    }

    #[inline]
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.buf[..self.requested]
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.requested
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.requested == 0
    }
}

impl Drop for BufferGuard {
    fn drop(&mut self) {
        TL_BUF.with(|cell| cell.replace(std::mem::take(&mut self.buf)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smaller_requests_do_not_inherit_a_previous_read_size() {
        let mut large = BufferGuard::borrow(128 << 10);
        let start = large.as_mut_slice().as_ptr();
        drop(large);
        let mut small = BufferGuard::borrow(4 << 10);
        assert_eq!(small.as_mut_slice().as_ptr(), start);
        assert_eq!(small.len(), 4 << 10);
        assert_eq!(small.as_mut_slice().len(), small.len());
        drop(small);
        let mut zero = BufferGuard::borrow(0);
        assert!(zero.is_empty());
        assert!(zero.as_mut_slice().is_empty());
        drop(zero);
        let mut again = BufferGuard::borrow(128 << 10);
        assert_eq!(again.as_mut_slice().as_ptr(), start);
    }

    #[test]
    fn large_reads_reuse_one_allocation_until_the_worker_downsizes() {
        let size = NORMAL_LIMIT + 1;
        let mut first = BufferGuard::borrow(size);
        let start = first.as_mut_slice().as_ptr();
        first.as_mut_slice()[size - 1] = 7;
        drop(first);
        for _ in 0..3 {
            let mut next = BufferGuard::borrow(size);
            assert_eq!(next.as_mut_slice().as_ptr(), start);
            assert_eq!(next.as_mut_slice()[size - 1], 7);
        }

        let normal = BufferGuard::borrow(128 << 10);
        assert_eq!(normal.len(), 128 << 10);
        assert!(normal.buf.capacity() <= NORMAL_LIMIT);
        drop(normal);
        TL_BUF.with(|cell| assert!(cell.borrow().capacity() <= NORMAL_LIMIT));
    }

    #[test]
    fn nested_guards_never_alias_active_bytes() {
        let mut outer = BufferGuard::borrow(64);
        outer.as_mut_slice().fill(3);
        let mut inner = BufferGuard::borrow(32);
        inner.as_mut_slice().fill(9);
        assert_eq!(outer.as_mut_slice(), &[3; 64]);
    }
}
