//! A yield discards all the dirents following its resume cookie. Keep a
//! short time slice from reading most of the same directory on every resume.
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};

/// Estimate two 32-byte records per entry left in this slice. Even very
/// short slices get at least one page (unless configured smaller). A live
/// change to the yield interval can move the next boundary past the first
/// multiple, just as it does in the enumerator.
#[inline]
pub(super) fn read_size(full: usize, every: usize, processed: usize) -> usize {
    if every == 0 || full <= 4096 {
        return full;
    }
    let remaining = every - processed % every;
    remaining.saturating_mul(64).clamp(4096, full)
}

/// Estimate bytes needed to reach the boundary with the most recent
/// sample. Switch to a full read when all entries were skipped. No entry
/// count or resume cookie depends on this hint.
#[inline]
pub(super) fn adapt_size(
    full: usize,
    every: usize,
    processed: usize,
    previous: Option<(usize, usize)>,
) -> usize {
    let base = read_size(full, every, processed);
    if base == full {
        return full;
    }
    let Some((before, bytes)) = previous else {
        return base;
    };
    let accepted = processed - before;
    if accepted == 0 {
        return full;
    }
    let remaining = every - processed % every;
    (bytes.saturating_mul(remaining) / accepted).clamp(base, full)
}

/// EINVAL can mean the first pending record did not fit in the shortened
/// buffer. No record has been returned, so retry once at the original size
/// on the same open descriptor. Other errors retain the original errno.
#[inline]
pub(super) fn read(
    full: usize,
    mut size: usize,
    cancel: &AtomicBool,
    mut syscall: impl FnMut(usize) -> io::Result<isize>,
) -> io::Result<isize> {
    loop {
        match syscall(size) {
            Err(err) if err.raw_os_error() == Some(libc::EINVAL) && size < full => {
                size = full;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
        if cancel.load(Ordering::Relaxed) {
            return Ok(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_reads_follow_the_next_live_yield_boundary_and_never_grow() {
        const BUFFER: usize = 128 * 1024;
        assert_eq!(read_size(BUFFER, 0, 0), BUFFER);
        assert_eq!(read_size(BUFFER, usize::MAX, 42), BUFFER);
        assert_eq!(read_size(128, 1, 0), 128);
        assert_eq!(read_size(BUFFER, 32, 0), 4096);
        assert_eq!(read_size(BUFFER, 5000, 4096), 904 * 64);
        // Interval changed while scanning: next multiple of 1,000 is 5,000.
        assert_eq!(read_size(BUFFER, 1000, 4096), 904 * 64);
    }

    #[test]
    fn adapt_to_sparse_and_empty_results_without_exceeding_the_buffer() {
        let full = 128 * 1024;
        assert_eq!(adapt_size(full, 32, 0, None), 4096);
        assert_eq!(adapt_size(full, 32, 0, Some((0, 4096))), full);
        assert_eq!(adapt_size(full, 32, 4, Some((0, 4096))), 28 * 1024);
        assert_eq!(adapt_size(full, 32, 31, Some((4, 28 * 1024))), 4096);
        assert_eq!(adapt_size(full, 32, 1, Some((0, full))), full);
        assert_eq!(adapt_size(full, 0, 4, Some((0, 4096))), full);
        assert_eq!(adapt_size(512, 1, 0, None), 512);
    }

    #[test]
    fn oversized_record_retries_at_original_size_and_returns_only_successful_read() {
        let mut calls = Vec::new();
        let n = read(131072, 4096, &AtomicBool::new(false), |size| {
            calls.push(size);
            match calls.len() {
                1 => Err(io::Error::from_raw_os_error(libc::EINTR)),
                2 => Err(io::Error::from_raw_os_error(libc::EINVAL)),
                3 => Ok(8192),
                _ => panic!("must stop after a positive short read"),
            }
        });
        assert_eq!(n.unwrap(), 8192);
        assert_eq!(calls, [4096, 4096, 131072]);
    }

    #[test]
    fn cancellation_stops_retry_and_persistent_errors_are_returned_once() {
        for errno in [libc::EINTR, libc::EINVAL] {
            let cancelled = AtomicBool::new(false);
            let mut count = 0;
            let n = read(131072, 4096, &cancelled, |_| {
                count += 1;
                assert_eq!(count, 1);
                cancelled.store(true, Ordering::Relaxed);
                Err(io::Error::from_raw_os_error(errno))
            });
            assert_eq!(n.unwrap(), 0);
        }
        for (size, errno, expected) in [
            (4096, libc::EINVAL, 2),
            (131072, libc::EINVAL, 1),
            (4096, libc::EIO, 1),
        ] {
            let mut count = 0;
            let result = read(131072, size, &AtomicBool::new(false), |_| {
                count += 1;
                assert!(count <= expected);
                Err(io::Error::from_raw_os_error(errno))
            });
            assert_eq!(result.unwrap_err().raw_os_error(), Some(errno));
            assert_eq!(count, expected);
        }
    }
}
