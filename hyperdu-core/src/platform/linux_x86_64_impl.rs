use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    sync::atomic::Ordering,
};

#[cfg(not(target_env = "musl"))]
mod batch;
#[cfg(not(target_env = "musl"))]
mod strict;
mod yield_read;

use crate::{
    common_ops::{
        calculate_physical_size, check_visited_directory, should_fast_exclude, update_file_stats,
    },
    error_handling::{last_os_error_systemcall, record_error},
    memory_pool::BufferGuard,
    name_matches, DirContext, ScanContext, StatMap,
};

pub fn process_dir(ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
    let dir = dctx.dir;
    let depth = dctx.depth;
    let resume = dctx.resume;
    let opt = ctx.options;
    #[cfg(not(target_env = "musl"))]
    if let Some(batch) = dctx.batch {
        return batch::process_batch(ctx, dctx, batch, map);
    }
    #[cfg(not(target_env = "musl"))]
    let mut query = strict::Query::new(opt);
    #[cfg(not(target_env = "musl"))]
    let strict_accounting = query.strict;
    #[cfg(target_env = "musl")]
    let strict_accounting = false;
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    const SYS_GETDENTS64: libc::c_long = 217; // x86_64
    let c_path = match CString::new(dir.as_os_str().as_bytes()) {
        Ok(s) => s,
        Err(_) => return,
    };
    let fd = crate::platform::linux_helpers::open_dir_readonly(&c_path, opt.follow_links);
    if fd < 0 {
        record_error(opt, &last_os_error_systemcall(dir, "open"));
        return;
    }
    // SAFETY: open_dir_readonly just returned a new descriptor. Shared
    // batches own a separate duplicate. Close ours on all exits, including
    // unwinding from a progress callback while a batch is handled inline.
    let directory = unsafe { OwnedFd::from_raw_fd(fd) };
    let fd = directory.as_raw_fd();
    // Decide about this directory from its own descriptor rather than from a
    // `statx` the parent issued on its behalf. One `fstat` answers both
    // questions, the identity is the real one even when we arrived through a
    // symlink, and the scan root is covered like any other directory. When
    // Strict accounting also needs its allocated blocks; otherwise, when no
    // boundary or cycle check is needed, the syscall is skipped entirely.
    let mut directory_blocks = None;
    if strict_accounting || opt.one_file_system || crate::follows_links(opt) {
        let mut st_cur: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st_cur as *mut _) } == 0 {
            let dev = crate::platform::linux_helpers::packed_dev(st_cur.st_dev);
            // root_fs_id is zero only when the root itself could not be stat'd,
            // in which case there is no boundary to enforce.
            let leaves_root_fs =
                opt.one_file_system && opt.root_fs_id != 0 && dev != opt.root_fs_id;
            // `check_visited_directory` claims the directory as it tests it, so
            // it must not run for a resume job. A resume is this scan returning
            // to a directory it already claimed after `dir_yield_every` split
            // it; asking again finds that first claim, reports "seen", and
            // everything past the first chunk is dropped without a word. With
            // `--follow-links --dir-yield-every 5000` a 20k-file directory
            // reported 5000 files.
            let already_seen = resume.is_none() && check_visited_directory(opt, dev, st_cur.st_ino);
            if leaves_root_fs || already_seen {
                return;
            }
            if strict_accounting && resume.is_none() {
                directory_blocks = Some(st_cur.st_blocks.max(0) as u64);
            }
        } else {
            // All three policies need the identity or blocks. Continuing
            // without an identity could also defeat cycle detection.
            record_error(opt, &last_os_error_systemcall(dir, "fstat"));
            return;
        }
    }
    // Optional prefetch hints
    #[cfg(feature = "prefetch-advise")]
    unsafe {
        if opt.io_prefetch {
            let _ = libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_SEQUENTIAL);
            let ra: libc::size_t = 1 << 20; // 1MiB
            let _ = libc::readahead(fd, 0, ra);
        }
    }
    if let Some(off) = resume {
        if unsafe { libc::lseek(fd, off as libc::off_t, libc::SEEK_SET) } < 0 {
            record_error(opt, &last_os_error_systemcall(dir, "lseek"));
            return;
        }
    }

    let mut guard = BufferGuard::borrow(opt.getdents_buf_bytes);
    let buf = guard.as_mut_slice();
    let stat_cur = map.entry(dir.to_path_buf()).or_default();
    if let Some(blocks) = directory_blocks {
        // A resume contributes only its remaining entries. Directory metadata
        // belongs to the first accepted visit and is not a file/progress event.
        // GNU du excludes directories from apparent size but includes their
        // allocated blocks in disk usage.
        stat_cur.physical += calculate_physical_size(opt, 0, blocks);
    }
    // Progress is accounted once per directory. Touching the shared counter and
    // building a PathBuf for every file costs more than the scan itself once the
    // sizes come from a cheap `statx`.
    let mut counted = crate::platform::linux_helpers::FileCounter::new(opt);
    let mut filter_path =
        (!should_fast_exclude(opt)).then(|| crate::platform::linux_helpers::FilterPath::new(dir));
    let mut yield_every = opt.dir_yield_every.load(Ordering::Relaxed);
    let mut processed: usize = 0;
    let mut previous_read = None;
    // Regular files of a large directory go to other workers, see `batch`.
    #[cfg(not(target_env = "musl"))]
    let mut pending = batch::Pending::new();
    #[cfg(not(target_env = "musl"))]
    let share = opt.threads > 1 && opt.io_profile != crate::IoProfile::Gentle;
    let approx_files = !opt.compute_physical && opt.approximate_sizes && opt.min_file_size == 0;
    'read: while !opt.cancel.load(Ordering::Relaxed) {
        #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
        profiling::scope!("getdents64_loop");
        // A filter need not exclude anything. Start with a short read and
        // adapt to bytes per accepted entry on subsequent reads instead of
        // discarding a full buffer on each resume.
        let size = yield_read::adapt_size(buf.len(), yield_every, processed, previous_read);
        let result = yield_read::read(buf.len(), size, &opt.cancel, |len| {
            // SAFETY: both the shortened read and the full-size retry are
            // within buf. The directory stays open for the whole loop.
            let n = unsafe {
                libc::syscall(
                    SYS_GETDENTS64,
                    fd,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    len,
                )
            } as isize;
            if n < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(n)
            }
        });
        let nread = match result {
            Ok(n) => n,
            Err(source) => {
                record_error(
                    opt,
                    &crate::error_handling::ScanError::SystemCall {
                        path: dir.to_path_buf(),
                        call: "getdents64",
                        errno: source.raw_os_error().unwrap_or(libc::EIO),
                    },
                );
                break;
            }
        };
        if nread == 0 {
            break;
        }
        previous_read = Some((processed, nread as usize));
        let mut bpos: isize = 0;
        while bpos < nread {
            // Large buffers can contain thousands of entries. Also check within
            // each read, including when filters skip the entire buffer.
            if opt.cancel.load(Ordering::Relaxed) {
                break 'read;
            }
            let ptr = unsafe { buf.as_ptr().offset(bpos) };
            // Prefetch next dirent to L1 (optional)
            #[cfg(all(target_arch = "x86_64", feature = "simd-prefetch"))]
            unsafe {
                use core::arch::x86_64::_mm_prefetch;
                const _MM_HINT_T0: i32 = 3;
                let next = ptr.add(crate::platform::linux_helpers::dirent_reclen(ptr) as usize);
                _mm_prefetch(next as *const i8, _MM_HINT_T0);
            }
            let d_off = unsafe { crate::platform::linux_helpers::dirent_d_off(ptr) };
            let d_reclen = unsafe { crate::platform::linux_helpers::dirent_reclen(ptr) };
            let d_type = unsafe { crate::platform::linux_helpers::dirent_dtype(ptr) };
            let record = &buf[bpos as usize..(bpos + d_reclen) as usize];
            let Some(name) = crate::platform::linux_helpers::dirent_name(record) else {
                record_error(
                    opt,
                    &crate::error_handling::ScanError::IoError {
                        path: dir.to_path_buf(),
                        source: std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "invalid directory entry",
                        ),
                    },
                );
                break 'read;
            };
            let name_slice = name.to_bytes();
            if name_slice == b"." || name_slice == b".." {
                bpos += d_reclen;
                continue;
            }
            if name_matches(name_slice, opt) {
                bpos += d_reclen;
                continue;
            }

            let dtype = d_type;
            #[cfg(not(target_env = "musl"))]
            let defer = share
                && processed >= batch::LARGE_AFTER
                && dtype == libc::DT_REG
                && (strict_accounting || !approx_files);
            #[cfg(target_env = "musl")]
            let defer = false;
            let is_dir_hint = dtype == libc::DT_DIR;
            let is_lnk = dtype == libc::DT_LNK;

            if let Some(path) = &mut filter_path {
                if crate::path_excluded(path.child(name_slice), opt) {
                    bpos += d_reclen;
                    continue;
                }
            }
            if is_lnk && !opt.follow_links && !strict_accounting {
                bpos += d_reclen;
                continue;
            }

            if defer {
                #[cfg(not(target_env = "musl"))]
                pending.push(ctx, dctx, fd, stat_cur, name_slice);
            } else if is_dir_hint {
                // Identity, filesystem boundary and directory blocks are
                // checked on the opened child descriptor.
                if opt.prune_depth == 0 || depth < opt.prune_depth {
                    ctx.enqueue_dir(dir.join(std::ffi::OsStr::from_bytes(name_slice)), depth + 1);
                }
            } else if !strict_accounting && dtype == libc::DT_REG && approx_files {
                update_file_stats(stat_cur, 4096, 4096);
                counted.record(name_slice, 4096, 4096);
            } else {
                #[cfg(not(target_env = "musl"))]
                account_entry(ctx, dctx, fd, &mut query, name, stat_cur, &mut counted);
                #[cfg(target_env = "musl")]
                {
                    let child_path = dir.join(std::ffi::OsStr::from_bytes(name_slice));
                    if let Ok(md) = std::fs::symlink_metadata(&child_path) {
                        if md.file_type().is_dir() {
                            if opt.prune_depth == 0 || depth < opt.prune_depth {
                                ctx.enqueue_dir(child_path, depth + 1);
                            }
                        } else if md.file_type().is_file() {
                            let logical = md.len();
                            if logical >= opt.min_file_size {
                                update_file_stats(stat_cur, logical, logical);
                                counted.record(name_slice, logical, logical);
                            }
                        }
                    }
                }
            }

            bpos += d_reclen;
            processed += 1;
            // Refresh occasionally in case of live tuning
            if processed % 4096 == 0 {
                yield_every = opt.dir_yield_every.load(Ordering::Relaxed);
            }
            if yield_every > 0 && processed % yield_every == 0 {
                // Enqueue continuation from current offset and stop to let other threads proceed
                #[cfg(not(target_env = "musl"))]
                pending.flush(ctx, dctx, fd, stat_cur);
                counted.flush(ctx, opt, dir);
                if !opt.cancel.load(Ordering::Relaxed) {
                    ctx.enqueue_resume(dir.to_path_buf(), depth, d_off);
                }
                return;
            }
        }
    }
    #[cfg(not(target_env = "musl"))]
    pending.flush(ctx, dctx, fd, stat_cur);
    counted.flush(ctx, opt, dir);
}

/// Metadata policy shared by the enumerator, stolen batches and overflow
/// batches. In particular a failed lookup must mark the scan as incomplete
/// so index refresh cannot silently replace a complete snapshot.
#[cfg(not(target_env = "musl"))]
#[inline]
fn account_entry(
    ctx: &ScanContext,
    dctx: &DirContext,
    fd: libc::c_int,
    query: &mut strict::Query,
    name: &std::ffi::CStr,
    stat_cur: &mut crate::Stat,
    counted: &mut crate::platform::linux_helpers::FileCounter,
) {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    use crate::common_ops::{check_hardlink_duplicate, hardlink_candidate};

    #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
    profiling::scope!("statx_entry");
    let opt = ctx.options;
    let child = || dctx.dir.join(OsStr::from_bytes(name.to_bytes()));
    let md = match query.metadata(fd, name) {
        Ok(m) => m,
        Err(source) => {
            record_error(
                opt,
                &crate::error_handling::ScanError::IoError {
                    path: child(),
                    source,
                },
            );
            return;
        }
    };
    if md.is_dir() {
        if opt.prune_depth == 0 || dctx.depth < opt.prune_depth {
            ctx.enqueue_dir(child(), dctx.depth + 1);
        }
        return;
    }
    if (!query.strict && !md.is_file()) || md.logical < opt.min_file_size {
        return;
    }
    if hardlink_candidate(opt, md.nlink) && check_hardlink_duplicate(opt, md.dev, md.ino) {
        return;
    }
    let physical = calculate_physical_size(opt, md.logical, md.blocks);
    update_file_stats(stat_cur, md.logical, physical);
    counted.record(name.to_bytes(), md.logical, physical);
}
