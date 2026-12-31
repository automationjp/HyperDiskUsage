use std::{
    ffi::{CStr, CString, OsStr},
    io,
    os::unix::ffi::OsStrExt,
    sync::atomic::Ordering,
};

use crate::{
    common_ops::{
        check_hardlink_duplicate, check_visited_directory, hardlink_candidate, update_file_stats,
    },
    error_handling::{last_os_error_systemcall, record_error, ScanError},
    DirContext, Options, ScanContext, StatMap,
};

struct DirStream(*mut libc::DIR);

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: successful fdopendir transferred ownership of the fd to
        // this unique stream. Close it even when a callback unwinds.
        unsafe { libc::closedir(self.0) };
    }
}

fn stat_at(fd: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<libc::stat> {
    // SAFETY: libc::stat is a C data structure and name is a live C string.
    let mut st = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

struct FileMetadata {
    logical: u64,
    blocks: u64,
    dev: u64,
    ino: u64,
    nlink: u32,
}

impl FileMetadata {
    fn sizes(self, opt: &Options) -> Option<(u64, u64)> {
        if self.logical < opt.min_file_size
            || (hardlink_candidate(opt, self.nlink)
                && check_hardlink_duplicate(opt, self.dev, self.ino))
        {
            return None;
        }
        let physical = if opt.compute_physical {
            // A valid sparse file may have zero allocated blocks.
            self.blocks.saturating_mul(512)
        } else {
            self.logical
        };
        Some((self.logical, physical))
    }
}

fn file_metadata(fd: libc::c_int, name: &CStr, follow: bool) -> io::Result<FileMetadata> {
    let flags = if follow { 0 } else { libc::AT_SYMLINK_NOFOLLOW };
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        const MASK: u32 = libc::STATX_SIZE
            | libc::STATX_BLOCKS
            | libc::STATX_INO
            | libc::STATX_NLINK
            | libc::STATX_MODE;
        // SAFETY: stx is writable, the descriptor is open, and name remains
        // borrowed from the same live readdir record for the entire call.
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        if unsafe { libc::statx(fd, name.as_ptr(), flags, MASK, &mut stx) } == 0
            && stx.stx_mask & MASK == MASK
        {
            return Ok(FileMetadata {
                logical: stx.stx_size,
                blocks: stx.stx_blocks,
                dev: (u64::from(stx.stx_dev_major) << 32) | u64::from(stx.stx_dev_minor),
                ino: stx.stx_ino,
                nlink: stx.stx_nlink,
            });
        }
    }
    // A missing statx field or syscall must not turn a hardlink into a
    // second file or a sparse file into its full logical allocation.
    stat_at(fd, name, flags).map(metadata_from_stat)
}

#[allow(clippy::unnecessary_cast)] // dev_t and ino_t widths differ across Unix targets.
fn metadata_from_stat(st: libc::stat) -> FileMetadata {
    #[cfg(target_os = "linux")]
    let dev = ((libc::major(st.st_dev) as u64) << 32) | libc::minor(st.st_dev) as u64;
    #[cfg(not(target_os = "linux"))]
    let dev = st.st_dev as u64;
    FileMetadata {
        logical: st.st_size.max(0) as u64,
        blocks: st.st_blocks.max(0) as u64,
        dev,
        ino: st.st_ino as u64,
        nlink: (st.st_nlink as u64).min(u64::from(u32::MAX)) as u32,
    }
}

#[allow(clippy::unnecessary_cast)] // dev_t and ino_t widths differ across Unix targets.
pub fn process_dir(ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
    let dir = dctx.dir;
    let depth = dctx.depth;
    let resume = dctx.resume;
    let opt = ctx.options;

    let c_path = CString::new(dir.as_os_str().as_bytes()).ok();
    let Some(c_path) = c_path else { return };
    let mut flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
    if !opt.follow_links {
        flags |= libc::O_NOFOLLOW;
    }
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        record_error(opt, &last_os_error_systemcall(dir, "open"));
        return;
    }
    let d = unsafe { libc::fdopendir(fd) };
    if d.is_null() {
        let error = last_os_error_systemcall(dir, "fdopendir");
        unsafe { libc::close(fd) };
        record_error(opt, &error);
        return;
    }
    let _stream = DirStream(d);
    let dirfd = unsafe { libc::dirfd(d) };
    // Check the directory that was actually opened. This covers the root
    // and lets all children, including followed links, share one identity
    // check. Resumed jobs already claimed this directory on their first pass.
    if opt.one_file_system || (crate::follows_links(opt) && resume.is_none()) {
        // SAFETY: st_cur is writable and the stream keeps dirfd open.
        let mut st_cur: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(dirfd, &mut st_cur) } != 0 {
            record_error(opt, &last_os_error_systemcall(dir, "fstat"));
            return;
        }
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        let dev = super::linux_helpers::packed_dev(st_cur.st_dev);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        let dev = st_cur.st_dev as u64;
        if (opt.one_file_system && opt.root_fs_id != 0 && opt.root_fs_id != dev)
            || (resume.is_none() && check_visited_directory(opt, dev, st_cur.st_ino as u64))
        {
            return;
        }
    }
    if let Some(cookie) = resume {
        unsafe { libc::seekdir(d, cookie as libc::c_long) }
    }

    let approximate = !opt.compute_physical && opt.approximate_sizes && opt.min_file_size == 0;

    // Pre-fetch the stats entry for current directory to avoid repeated lookups
    let stat_cur = map.entry(dir.to_path_buf()).or_default();

    let mut yield_every = opt.dir_yield_every.load(Ordering::Relaxed);
    let mut processed: usize = 0;
    while !opt.cancel.load(Ordering::Relaxed) {
        #[cfg(any(feature = "prof-tracy", feature = "prof-puffin"))]
        profiling::scope!("readdir_loop");
        let ent = unsafe { libc::readdir(d) };
        if ent.is_null() {
            break;
        }
        // SAFETY: readdir returns a NUL-terminated name valid until the next
        // read on this stream. Do not borrow the entire variable-sized dirent
        // or store any pointer into it in a job or progress callback.
        let name = unsafe { CStr::from_ptr(std::ptr::addr_of!((*ent).d_name).cast()) };
        let bytes = name.to_bytes();
        if bytes.is_empty() || bytes == b"." || bytes == b".." || crate::name_matches(bytes, opt) {
            continue;
        }
        let make_path = || dir.join(OsStr::from_bytes(bytes));
        let path = opt.needs_path_filter.then(make_path);
        if path
            .as_deref()
            .is_some_and(|p| crate::path_excluded(p, opt))
        {
            continue;
        }
        let child = || path.unwrap_or_else(make_path);

        // SAFETY: ent is still the live record from this readdir call.
        let dtype = unsafe { (*ent).d_type };
        if dtype == libc::DT_LNK && !opt.follow_links {
            continue;
        }
        // A followed link or an unknown d_type can itself denote a
        // directory. Reuse the same metadata if it turns out to be a file.
        let resolved = if dtype == libc::DT_UNKNOWN || dtype == libc::DT_LNK {
            let flags = if opt.follow_links {
                0
            } else {
                libc::AT_SYMLINK_NOFOLLOW
            };
            match stat_at(dirfd, name, flags) {
                Ok(st) if !opt.follow_links && st.st_mode & libc::S_IFMT == libc::S_IFLNK => {
                    continue
                }
                Ok(st) => Some(st),
                Err(source) => {
                    record_error(
                        opt,
                        &ScanError::IoError {
                            path: child(),
                            source,
                        },
                    );
                    continue;
                }
            }
        } else {
            None
        };
        if dtype == libc::DT_DIR
            || resolved
                .as_ref()
                .is_some_and(|st| st.st_mode & libc::S_IFMT == libc::S_IFDIR)
        {
            if opt.prune_depth == 0 || depth < opt.prune_depth {
                ctx.enqueue_dir(child(), depth + 1);
            }
        } else {
            // Only the explicit estimate may skip the metadata read. Taking
            // the DT_REG arm unconditionally used to drop every exact file.
            let sizes = if dtype == libc::DT_REG && approximate {
                Some((4096, 4096))
            } else if let Some(st) = resolved {
                metadata_from_stat(st).sizes(opt)
            } else {
                match file_metadata(dirfd, name, opt.follow_links) {
                    Ok(meta) => meta.sizes(opt),
                    Err(source) => {
                        record_error(
                            opt,
                            &ScanError::IoError {
                                path: child(),
                                source,
                            },
                        );
                        continue;
                    }
                }
            };
            if let Some((logical, physical)) = sizes {
                update_file_stats(stat_cur, logical, physical);
                // Keep per-file progress semantics, but materialize a full
                // sample path only on a tick that actually requests one.
                ctx.report_progress_batch(opt, 1, physical, || (child(), logical, physical));
            }
        }
        processed += 1;
        if processed % 4096 == 0 {
            yield_every = opt.dir_yield_every.load(Ordering::Relaxed);
        }
        if yield_every > 0 && processed % yield_every == 0 && !opt.cancel.load(Ordering::Relaxed) {
            let cookie = unsafe { libc::telldir(d) };
            if cookie != -1 {
                ctx.enqueue_resume(dir.to_path_buf(), depth, cookie as u64);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        os::{
            fd::AsRawFd,
            unix::fs::{symlink, MetadataExt},
        },
        path::Path,
        sync::{Arc, Mutex},
    };

    use super::*;
    use crate::{scan_directory_with, FileSystemScanner, ProgressCounters};

    // Exercise this backend even on Linux x86_64, where normal scans dispatch
    // to getdents64 and would miss regressions in the readdir implementation.
    struct Fallback;

    impl FileSystemScanner for Fallback {
        fn process_dir(&self, ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
            super::process_dir(ctx, dctx, map);
        }
    }

    fn scan(root: &Path, opt: &Options) -> StatMap {
        let map = scan_directory_with(root, opt, Arc::new(Fallback)).unwrap();
        assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
        map
    }

    #[test]
    fn exact_regular_sparse_and_hardlink_totals_match_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("original");
        fs::write(&file, b"abc").unwrap();
        fs::hard_link(&file, root.join("alias")).unwrap();
        let sub = root.join("sub");
        fs::create_dir(&sub).unwrap();
        let sparse = sub.join("sparse");
        let len = 8 * 1024 * 1024;
        fs::File::create(&sparse).unwrap().set_len(len).unwrap();
        let file_bytes = fs::metadata(&file).unwrap().blocks() * 512;
        let sparse_bytes = fs::metadata(&sparse).unwrap().blocks() * 512;
        for (compute_physical, count_hardlinks) in [(true, false), (false, false), (true, true)] {
            let counters = Arc::new(ProgressCounters::default());
            let opt = Options {
                threads: 2,
                compute_physical,
                count_hardlinks,
                one_file_system: true,
                follow_links: true,
                progress_counters: Some(counters.clone()),
                ..Options::default()
            };
            let map = scan(root, &opt);
            let copies = if count_hardlinks { 2 } else { 1 };
            let total = map[root];
            assert_eq!(total.files, copies + 1);
            assert_eq!(total.logical, len + copies * 3);
            assert_eq!(map[&sub].files, 1);
            assert_eq!(map[&sub].logical, len);
            let expected = if compute_physical {
                sparse_bytes + copies * file_bytes
            } else {
                total.logical
            };
            assert_eq!(total.physical, expected);
            assert_eq!(counters.bytes.load(Ordering::Relaxed), expected);
        }
    }

    #[test]
    fn minimum_size_requires_exact_sizes_and_reports_the_original_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let selected = root.join(OsStr::from_bytes(b"raw-\xff"));
        fs::write(&selected, b"chosen").unwrap();
        fs::write(root.join("small"), b"1").unwrap();
        fs::write(root.join("excluded"), b"excluded").unwrap();
        symlink(&selected, root.join("not-followed")).unwrap();
        let samples = Arc::new(Mutex::new(Vec::new()));
        let sink = samples.clone();
        let opt = Options {
            threads: 1,
            min_file_size: 2,
            compute_physical: false,
            approximate_sizes: true,
            exclude_contains: vec!["/excluded".into()],
            progress_every: 1,
            progress_sample_callback: Some(Arc::new(move |sample| {
                sink.lock().unwrap().push((
                    sample.path.to_path_buf(),
                    sample.logical,
                    sample.physical,
                ));
            })),
            ..Options::default()
        };
        opt.dir_yield_every.store(1, Ordering::Relaxed);
        let total = scan(root, &opt)[root];
        assert_eq!((total.files, total.logical, total.physical), (1, 6, 6));
        assert_eq!(*samples.lock().unwrap(), vec![(selected, 6, 6)]);
    }

    #[test]
    fn followed_directory_is_scanned_once_even_with_a_cycle_and_resumes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        let other = temp.path().join("other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(root.join("local"), b"root").unwrap();
        fs::write(other.join("data"), b"linked").unwrap();
        symlink(&other, root.join("alias")).unwrap();
        symlink(&root, other.join("back")).unwrap();
        for follow_links in [false, true] {
            let opt = Options {
                follow_links,
                threads: 2,
                one_file_system: true,
                ..Options::default()
            };
            opt.dir_yield_every.store(1, Ordering::Relaxed);
            let map = scan(&root, &opt);
            assert_eq!(map.len(), if follow_links { 2 } else { 1 });
            assert_eq!(map[&root].logical, if follow_links { 10 } else { 4 });
            if follow_links {
                assert_eq!(map[&root.join("alias")].files, 1);
            }
        }
    }

    #[test]
    fn fallback_identity_and_follow_policy_match_the_native_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("target"), b"contents").unwrap();
        fs::hard_link(root.join("target"), root.join("hardlink")).unwrap();
        symlink("target", root.join("link")).unwrap();
        let stream = fs::File::open(root).unwrap();
        let fd = stream.as_raw_fd();
        for (follow, flags, len, links) in
            [(true, 0, 8, 2), (false, libc::AT_SYMLINK_NOFOLLOW, 6, 1)]
        {
            let native = file_metadata(fd, c"link", follow).unwrap();
            let fallback = metadata_from_stat(stat_at(fd, c"link", flags).unwrap());
            assert_eq!((native.logical, native.nlink), (len, links));
            assert_eq!((native.dev, native.ino), (fallback.dev, fallback.ino));
            assert_eq!(
                (native.logical, native.blocks, native.nlink),
                (fallback.logical, fallback.blocks, fallback.nlink)
            );
        }
    }
}
