//! Metadata for exact accounting. musl uses the descriptor-relative fstatat
//! path directly, and glibc uses it when statx cannot supply every field.
use std::{ffi::CStr, io};

#[cfg(not(target_env = "musl"))]
const REQUIRED: u32 = libc::STATX_TYPE
    | libc::STATX_MODE
    | libc::STATX_SIZE
    | libc::STATX_BLOCKS
    | libc::STATX_INO
    | libc::STATX_NLINK;

pub(super) struct Metadata {
    pub logical: u64,
    pub blocks: u64,
    pub dev: u64,
    pub ino: u64,
    pub nlink: u32,
    mode: u32,
}

impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFREG
    }
}

/// Construct once per directory or batch. The fast path keeps non-syncing
/// statx, but it must still verify every field it consumes. Even a DT_REG
/// hint can be stale by the time its name reaches another worker.
pub(super) struct Query {
    pub strict: bool,
    flags: libc::c_int,
    #[cfg(not(target_env = "musl"))]
    mask: u32,
    #[cfg(not(target_env = "musl"))]
    scratch: libc::statx,
}

impl Query {
    pub fn new(opt: &crate::Options) -> Self {
        let strict = matches!(
            opt.compat_mode,
            crate::CompatMode::GnuStrict | crate::CompatMode::PosixStrict
        );
        let flags = flags(opt.follow_links);
        #[cfg(target_env = "musl")]
        {
            Self { strict, flags }
        }
        #[cfg(not(target_env = "musl"))]
        {
            let mut mask = libc::STATX_TYPE | libc::STATX_SIZE;
            let mut flags = flags;
            if strict {
                mask = REQUIRED;
            } else {
                flags |= libc::AT_STATX_DONT_SYNC;
                if opt.compute_physical {
                    mask |= libc::STATX_BLOCKS;
                }
                if !opt.count_hardlinks {
                    mask |= libc::STATX_INO | libc::STATX_NLINK;
                }
            }
            Self {
                strict,
                mask,
                flags,
                // SAFETY: statx consists of integer fields. Initialize once per
                // private query, including fields a filesystem may omit.
                scratch: unsafe { std::mem::zeroed() },
            }
        }
    }

    #[cfg(target_env = "musl")]
    #[inline]
    pub fn metadata(&mut self, fd: libc::c_int, name: &CStr) -> io::Result<Metadata> {
        fallback(fd, name, self.flags)
    }

    #[cfg(not(target_env = "musl"))]
    #[inline]
    pub fn metadata(&mut self, fd: libc::c_int, name: &CStr) -> io::Result<Metadata> {
        // SAFETY: name lives through the call and the output is exclusively
        // borrowed. Never consult the previous reply after a failed syscall.
        let rc =
            unsafe { libc::statx(fd, name.as_ptr(), self.flags, self.mask, &mut self.scratch) };
        statx_or_fstatat(
            fd,
            name,
            self.flags,
            self.mask,
            (rc == 0).then_some(&self.scratch),
        )
    }
}

fn flags(follow_links: bool) -> libc::c_int {
    libc::AT_NO_AUTOMOUNT
        | if follow_links {
            0
        } else {
            libc::AT_SYMLINK_NOFOLLOW
        }
}

#[cfg(not(target_env = "musl"))]
#[inline]
fn statx_or_fstatat(
    fd: libc::c_int,
    name: &CStr,
    flags: libc::c_int,
    required: u32,
    result: Option<&libc::statx>,
) -> io::Result<Metadata> {
    if let Some(stx) = result {
        if stx.stx_mask & required == required {
            return Ok(Metadata {
                logical: stx.stx_size,
                blocks: stx.stx_blocks,
                dev: ((stx.stx_dev_major as u64) << 32) | stx.stx_dev_minor as u64,
                ino: stx.stx_ino,
                nlink: stx.stx_nlink,
                mode: stx.stx_mode as u32,
            });
        }
    }
    fallback(fd, name, flags & !libc::AT_STATX_DONT_SYNC)
}

#[cfg_attr(not(target_env = "musl"), cold)]
fn fallback(fd: libc::c_int, name: &CStr, flags: libc::c_int) -> io::Result<Metadata> {
    // The fallback must preserve follow policy, inode identity and allocated
    // blocks. Using logical length here would overcount sparse files.
    // SAFETY: libc::stat is a C integer-only output structure; zero is valid.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: CStr supplies a live NUL-terminated name, and st is writable.
    if unsafe { libc::fstatat(fd, name.as_ptr(), &mut st, flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Metadata {
        logical: st.st_size.max(0) as u64,
        blocks: st.st_blocks.max(0) as u64,
        dev: crate::platform::linux_helpers::packed_dev(st.st_dev),
        ino: st.st_ino,
        nlink: st.st_nlink.min(u32::MAX as _) as u32,
        mode: st.st_mode,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(not(target_env = "musl"))]
    use std::{ffi::CString, os::unix::fs::symlink};

    use super::*;

    #[test]
    fn reused_query_never_reports_a_previous_entry_on_failure() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("first"), b"first").unwrap();
        fs::hard_link(dir.path().join("first"), dir.path().join("alias")).unwrap();
        fs::write(dir.path().join("next"), b"x").unwrap();
        let handle = fs::File::open(dir.path()).unwrap();
        let fd = handle.as_raw_fd();
        for mode in [
            crate::Options::default().compat_mode,
            crate::CompatMode::GnuStrict,
        ] {
            let mut q = Query::new(&crate::Options {
                compat_mode: mode,
                count_hardlinks: false,
                ..Default::default()
            });
            let first = q.metadata(fd, c"first").unwrap();
            assert_eq!((first.logical, first.nlink), (5, 2));
            assert!(
                matches!(q.metadata(fd, c"missing"), Err(e) if e.kind() == io::ErrorKind::NotFound)
            );
            let next = q.metadata(fd, c"next").unwrap();
            assert_eq!((next.logical, next.nlink), (1, 1));
            assert_ne!(first.ino, next.ino);
        }
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn normal_query_falls_back_only_for_fields_used_by_this_scan() {
        use std::os::fd::AsRawFd;
        let dir = tempfile::tempdir().unwrap();
        let fd = fs::File::open(dir.path()).unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"data").unwrap();
        let opt = crate::Options {
            count_hardlinks: true,
            compute_physical: false,
            ..crate::Options::default()
        };
        let logical = Query::new(&opt);
        assert_eq!(logical.mask, libc::STATX_TYPE | libc::STATX_SIZE);
        assert_ne!(logical.flags & libc::AT_STATX_DONT_SYNC, 0);
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        stx.stx_mode = libc::S_IFREG as u16;
        stx.stx_mask = logical.mask;
        stx.stx_size = 123;
        let read = |q: &Query, result| {
            statx_or_fstatat(fd.as_raw_fd(), c"file", q.flags, q.mask, result).unwrap()
        };
        assert_eq!(read(&logical, Some(&stx)).logical, 123);
        assert_eq!(read(&logical, None).logical, 4);
        for (compute_physical, count_hardlinks) in [(true, true), (false, false)] {
            let q = Query::new(&crate::Options {
                compute_physical,
                count_hardlinks,
                ..opt.clone()
            });
            assert_eq!(read(&q, Some(&stx)).logical, 4);
        }
        let strict = Query::new(&crate::Options {
            compat_mode: crate::CompatMode::GnuStrict,
            ..opt
        });
        assert_eq!(strict.mask, REQUIRED);
        assert_eq!(strict.flags & libc::AT_STATX_DONT_SYNC, 0);
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn complete_statx_preserves_zero_blocks_without_fallback() {
        let mut stx: libc::statx = unsafe { std::mem::zeroed() };
        stx.stx_mask = REQUIRED;
        stx.stx_mode = libc::S_IFREG as u16;
        stx.stx_size = 8 * 1024 * 1024;
        stx.stx_ino = 23;
        stx.stx_nlink = 2;
        stx.stx_dev_major = 8;
        stx.stx_dev_minor = 1;
        let name = CString::new("unused").unwrap();
        let md = statx_or_fstatat(-1, &name, flags(false), REQUIRED, Some(&stx)).unwrap();
        assert_eq!(
            (md.logical, md.blocks, md.ino, md.nlink),
            (8 * 1024 * 1024, 0, 23, 2)
        );
        assert_eq!(md.dev, (8 << 32) | 1);
        assert!(!md.is_dir());
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn failed_or_incomplete_statx_falls_back_with_sparse_identity_and_link_policy() {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        let fixture = tempfile::tempdir().unwrap();
        let file = fixture.path().join("sparse");
        fs::File::create(&file)
            .unwrap()
            .set_len(8 * 1024 * 1024)
            .unwrap();
        fs::hard_link(&file, fixture.path().join("hardlink")).unwrap();
        let link = fixture.path().join("link");
        symlink("sparse", &link).unwrap();
        for path in [&file, &link] {
            let name = CString::new(path.as_os_str().as_bytes()).unwrap();
            for follow in [false, true] {
                let expected = if follow {
                    fs::metadata(path)
                } else {
                    fs::symlink_metadata(path)
                }
                .unwrap();
                // Every required missing field must independently force fallback.
                for missing in [
                    libc::STATX_TYPE,
                    libc::STATX_MODE,
                    libc::STATX_SIZE,
                    libc::STATX_BLOCKS,
                    libc::STATX_INO,
                    libc::STATX_NLINK,
                    0,
                ] {
                    let mut stx: libc::statx = unsafe { std::mem::zeroed() };
                    stx.stx_mask = REQUIRED & !missing;
                    let result = (missing != 0).then_some(&stx);
                    let md =
                        statx_or_fstatat(libc::AT_FDCWD, &name, flags(follow), REQUIRED, result)
                            .unwrap();
                    assert_eq!(
                        (md.logical, md.blocks, md.ino, md.nlink),
                        (
                            expected.len(),
                            expected.blocks(),
                            expected.ino(),
                            expected.nlink() as u32
                        )
                    );
                    assert_eq!(
                        md.dev,
                        crate::platform::linux_helpers::packed_dev(expected.dev())
                    );
                    assert_eq!(md.mode, expected.mode());
                }
            }
        }
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn fallback_failure_preserves_errno_and_dangling_link_policy() {
        use std::os::unix::ffi::OsStrExt;
        let fixture = tempfile::tempdir().unwrap();
        let link = fixture.path().join("dangling");
        symlink("absent", &link).unwrap();
        let name = CString::new(link.as_os_str().as_bytes()).unwrap();
        let md = statx_or_fstatat(libc::AT_FDCWD, &name, flags(false), REQUIRED, None).unwrap();
        assert_eq!(md.mode & libc::S_IFMT, libc::S_IFLNK);
        assert_eq!(md.logical, 6);
        let error = statx_or_fstatat(libc::AT_FDCWD, &name, flags(true), REQUIRED, None)
            .err()
            .unwrap();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    }
}
