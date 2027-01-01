//! Per-entry logic shared by the NT and Win32 enumeration backends.

use std::path::{Path, PathBuf};

use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::{CloseHandle, HANDLE},
        Storage::FileSystem::{
            CreateFileW, FileStandardInfo, GetCompressedFileSizeW, GetFileInformationByHandle,
            GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
            BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_STANDARD_INFO, OPEN_EXISTING,
        },
    },
};

use super::path::ChildPathBuilder;
use crate::{
    common_ops::{check_hardlink_duplicate, update_file_stats},
    path_excluded, wname_matches, Options, ScanContext, Stat,
};

pub(super) const FILE_ATTRIBUTE_DIRECTORY_BIT: u32 = 0x10;
pub(super) const FILE_ATTRIBUTE_REPARSE_POINT_BIT: u32 = 0x400;
pub(super) const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
pub(super) const IO_REPARSE_TAG_SYMLINK: u32 = 0xA000_000C;
pub(super) const FILE_READ_ATTRIBUTES: u32 = 0x80;

/// A directory entry as reported by either enumeration API.
pub(super) struct RawEntry<'n> {
    pub name: &'n [u16],
    pub attrs: u32,
    /// Reparse tag when `attrs` has the reparse-point bit (0 otherwise).
    pub reparse_tag: u32,
    pub logical: u64,
    /// Allocation size when the enumeration API provides it.
    pub alloc: Option<u64>,
    /// 64-bit file id when the enumeration API provides it.
    pub file_id: Option<u64>,
}

/// State for one directory being enumerated.
pub(super) struct DirState {
    pub paths: ChildPathBuilder,
    /// Files accounted so far (flushed to the shared counter once per directory).
    pub files: u64,
    /// Allocated bytes of those files.
    pub bytes: u64,
    /// Volume serial of the directory (set by the backend when `needs_identity`).
    pub volume: u64,
    pub dedupe: bool,
    /// The most recently accounted file, kept only when a progress sample
    /// callback is installed, so the flush can report a real file with the
    /// sizes already read rather than stat'ing it a second time.
    sample: Option<SampleSlot>,
}

impl DirState {
    #[cfg(test)]
    pub fn new(dir: &Path, opt: &Options) -> Self {
        Self::with_open_path(dir, opt, super::path::to_wide_for_open(dir))
    }

    pub fn with_open_path(dir: &Path, opt: &Options, open: Vec<u16>) -> Self {
        Self {
            // A parent that already shows a separator decides for itself; this
            // only settles the case where it shows none. du renders `/`, so the
            // compat modes do too, while HyperDU's own output stays native.
            paths: ChildPathBuilder::new(
                dir,
                if matches!(opt.compat_mode, crate::CompatMode::HyperDU) {
                    super::path::SEP
                } else {
                    super::path::SLASH
                },
                open,
            ),
            files: 0,
            bytes: 0,
            volume: if !crate::follows_links(opt) {
                opt.windows_root_volume.as_ref().map_or(0, |volume| {
                    volume.load(std::sync::atomic::Ordering::Acquire)
                })
            } else {
                0
            },
            dedupe: !opt.count_hardlinks && opt.inode_cache.is_some(),
            sample: opt
                .progress_sample_callback
                .as_ref()
                .map(|_| SampleSlot::default()),
        }
    }

    /// Whether the backend must resolve the directory's own identity
    /// (volume serial, plus file id when cycle detection is active).
    #[cfg(any(target_env = "msvc", test))]
    pub fn needs_identity(&self, opt: &Options) -> bool {
        crate::follows_links(opt) || (self.dedupe && self.volume == 0)
    }

    /// Hand the directory's file tally to the shared progress counter. The
    /// sample path is only built if a callback actually fires.
    pub fn flush_progress(&mut self, ctx: &ScanContext, dir: &Path) {
        let files = std::mem::take(&mut self.files);
        let bytes = std::mem::take(&mut self.bytes);
        let sample = self.sample.take();
        ctx.report_progress_batch(ctx.options, files, bytes, || match &sample {
            Some(s) if !s.name.is_empty() => (self.paths.path(&s.name), s.logical, s.physical),
            _ => (dir.to_path_buf(), 0, 0),
        });
        self.sample = sample.map(|mut s| {
            s.name.clear();
            s
        });
    }
}

/// The last file accounted in a directory, reported when progress fires.
#[derive(Default)]
struct SampleSlot {
    name: Vec<u16>,
    logical: u64,
    physical: u64,
}

#[inline(always)]
fn is_dot_or_dotdot(name: &[u16]) -> bool {
    const DOT: u16 = b'.' as u16;
    matches!(name, [DOT] | [DOT, DOT])
}

#[inline(always)]
fn is_link(attrs: u32, tag: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT_BIT != 0
        && (tag == IO_REPARSE_TAG_SYMLINK || tag == IO_REPARSE_TAG_MOUNT_POINT)
}

/// Process one entry: apply filters, enqueue directories, account files.
#[inline]
pub(super) fn handle_entry(
    ctx: &ScanContext,
    depth: u32,
    st: &mut DirState,
    stat_cur: &mut Stat,
    e: &RawEntry,
) {
    let opt = ctx.options;
    if is_dot_or_dotdot(e.name) {
        return;
    }
    let link = is_link(e.attrs, e.reparse_tag);
    if link && !opt.follow_links {
        return;
    }
    if wname_matches(e.name, opt) {
        return;
    }
    let mut child: Option<PathBuf> = None;
    if opt.needs_path_filter {
        let c = st.paths.path(e.name);
        if path_excluded(&c, opt) {
            return;
        }
        child = Some(c);
    }
    if e.attrs & FILE_ATTRIBUTE_DIRECTORY_BIT != 0 {
        handle_dir(ctx, depth, st, e, link, child);
    } else {
        handle_file(opt, st, stat_cur, e);
    }
}

fn handle_dir(
    ctx: &ScanContext,
    depth: u32,
    st: &mut DirState,
    e: &RawEntry,
    link: bool,
    child: Option<PathBuf>,
) {
    let opt = ctx.options;
    if opt.prune_depth != 0 && depth >= opt.prune_depth {
        return;
    }
    // Resolve followed links for the existing one-filesystem policy. Cycles
    // are caught when the target is opened for
    // enumeration and registers its own id (see `visited_before`).
    //
    // The comparison is against the scan root, not the parent: `-x` means "stay
    // on the filesystem of the starting point", so a link that lands back on the
    // root's volume is followed even from a directory that is itself elsewhere.
    if link && opt.one_file_system {
        let Some((vol, _)) = file_id_by_path(st.paths.wide_open(e.name)) else {
            return;
        };
        if vol != opt.root_fs_id {
            return;
        }
    }
    let child = child.unwrap_or_else(|| st.paths.path(e.name));
    disable_volume_reuse_for_reparse(opt, e.attrs);
    ctx.enqueue_dir(child, depth + 1);
}

// DFS and filesystem-defined reparse directories can cross volumes without
// being name surrogates. Invalidate before publishing their jobs; descendants
// must resolve their own volume, while already-open local directories stay valid.
fn disable_volume_reuse_for_reparse(opt: &Options, attrs: u32) {
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT_BIT != 0 {
        if let Some(volume) = &opt.windows_root_volume {
            volume.store(0, std::sync::atomic::Ordering::Release);
        }
    }
}

/// Record `(vol, id)` as visited; returns true if it was already there.
///
/// Only the map decides. A bloom "definitely new" answer cannot, because two
/// workers discovering the same directory at once can both receive it: the one
/// that loses the bloom race would still have to consult the map, so the map
/// has to be the single arbiter. Insert returns the previous value, which makes
/// claiming a directory one atomic step.
pub(super) fn visited_before(opt: &Options, vol: u64, id: u64) -> bool {
    let Some(set) = &opt.visited_dirs else {
        return false;
    };
    set.insert((vol, id), ()).is_some()
}

#[inline]
fn handle_file(opt: &Options, st: &mut DirState, stat_cur: &mut Stat, e: &RawEntry) {
    let logical = e.logical;
    if logical < opt.min_file_size {
        return;
    }
    if st.dedupe {
        let id = match e.file_id {
            Some(id) => Some((st.volume, id)),
            None => file_id_by_path(st.paths.wide_open(e.name)),
        };
        if let Some((vol, id)) = id {
            if check_hardlink_duplicate(opt, vol, id) {
                return;
            }
        }
    }
    let physical = if !opt.compute_physical {
        logical
    } else {
        match e.alloc {
            // Zero is a real answer: sparse files, cloud placeholders and empty
            // files occupy no clusters, and GNU du reports them as zero blocks.
            Some(a) => a,
            None => compressed_size_by_path(st.paths.wide_open(e.name)).unwrap_or(logical),
        }
    };
    update_file_stats(stat_cur, logical, physical);
    st.files += 1;
    st.bytes += physical;
    if let Some(sample) = st.sample.as_mut() {
        sample.name.clear();
        sample.name.extend_from_slice(e.name);
        sample.logical = logical;
        sample.physical = physical;
    }
}

/// `(volume serial, file index)` of the object at `wide_nul`, following links.
pub(super) fn file_id_by_path(wide_nul: &[u16]) -> Option<(u64, u64)> {
    let h = open_for_attributes(wide_nul)?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let r = unsafe { GetFileInformationByHandle(h, &mut info) };
    let _ = unsafe { CloseHandle(h) };
    r.ok()?;
    let id = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Some((info.dwVolumeSerialNumber as u64, id))
}

/// Whether the object at `wide_nul` is on NTFS. Asked of an open handle rather
/// than a drive letter so a volume mounted in a folder answers for itself.
pub(super) fn is_ntfs_by_path(wide_nul: &[u16]) -> bool {
    let Some(h) = open_for_attributes(wide_nul) else {
        return false;
    };
    let mut name = [0u16; 16];
    let r = unsafe { GetVolumeInformationByHandleW(h, None, None, None, None, Some(&mut name)) };
    let _ = unsafe { CloseHandle(h) };
    let ntfs = "NTFS\0".encode_utf16();
    r.is_ok() && ntfs.zip(name).all(|(want, got)| want == got)
}

/// `(volume serial, file index)` of an already-open object. No extra syscall
/// beyond the one `GetFileInformationByHandle` the caller needs anyway.
#[cfg(target_env = "msvc")]
pub(super) fn identity_of(h: HANDLE) -> Option<(u64, u64)> {
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    unsafe { GetFileInformationByHandle(h, &mut info) }.ok()?;
    let id = ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64);
    Some((info.dwVolumeSerialNumber as u64, id))
}

/// Record the directory's own identity in the visited set. Returns false when
/// it was already scanned through another path, i.e. a link cycle.
///
/// Call this only once the backend has committed to enumerating the directory:
/// claiming an id and then bailing out would make a fallback backend mistake
/// the directory for a cycle and skip it entirely.
pub(super) fn claim_visited(opt: &Options, id: Option<(u64, u64)>) -> bool {
    if !crate::follows_links(opt) {
        return true;
    }
    match id {
        Some((vol, ino)) => !visited_before(opt, vol, ino),
        None => true,
    }
}

fn open_for_attributes(wide_nul: &[u16]) -> Option<HANDLE> {
    unsafe {
        CreateFileW(
            PCWSTR(wide_nul.as_ptr()),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .ok()
}

/// Physical size via `GetCompressedFileSizeW` (Win32 fallback only).
/// Allocated size of one file, by path.
///
/// Not `GetCompressedFileSizeW`: that reports the *compressed* size, which for
/// an ordinary uncompressed file is the logical size with no cluster rounding.
/// Using it here made [`crate::file_stat`] report a 10240-byte file as 10240
/// bytes of disk on a volume with 64 KiB clusters, where the enumeration
/// backend reports 65536. `FILE_STANDARD_INFO.AllocationSize` is the same
/// number the backend reads out of `FILE_ID_FULL_DIR_INFORMATION`.
pub(super) fn allocation_size_by_path(wide_nul: &[u16]) -> Option<u64> {
    let h = open_for_attributes(wide_nul)?;
    let mut info = FILE_STANDARD_INFO::default();
    let r = unsafe {
        GetFileInformationByHandleEx(
            h,
            FileStandardInfo,
            std::ptr::addr_of_mut!(info).cast(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    let _ = unsafe { CloseHandle(h) };
    r.ok()?;
    Some(info.AllocationSize.max(0) as u64)
}

pub(super) fn compressed_size_by_path(wide_nul: &[u16]) -> Option<u64> {
    let mut high: u32 = 0;
    let low = unsafe { GetCompressedFileSizeW(PCWSTR(wide_nul.as_ptr()), Some(&mut high)) };
    if low == u32::MAX && std::io::Error::last_os_error().raw_os_error() != Some(0) {
        return None;
    }
    Some(((high as u64) << 32) | (low as u64))
}

/// Report a failed NT call. An NTSTATUS is not an errno and must not be passed
/// off as one, so it is reported as a formatted message instead.
#[cfg(target_env = "msvc")]
pub(super) fn report_nt_status(opt: &Options, dir: &Path, call: &str, status: i32) {
    crate::error_handling::report_error(
        opt,
        dir,
        &format!("{call} failed (NTSTATUS {:#010X})", status as u32),
    );
}

#[cfg(test)]
mod tests {
    use std::sync::{atomic::AtomicU64, Arc};

    use dashmap::DashMap;

    use super::*;

    fn dedupe_options() -> Options {
        Options {
            inode_cache: Some(Arc::new(DashMap::new())),
            ..Options::default()
        }
    }

    #[test]
    fn no_follow_reuses_known_root_volume_for_dedupe() {
        let mut opt = dedupe_options();
        opt.root_fs_id = 7;
        opt.windows_root_volume = Some(Arc::new(AtomicU64::new(7)));

        let state = DirState::new(Path::new("."), &opt);

        assert!(state.dedupe);
        assert_eq!(state.volume, 7);
        assert!(!state.needs_identity(&opt));
    }

    #[test]
    fn unknown_root_volume_keeps_dedupe_identity_lookup() {
        let opt = dedupe_options();

        let state = DirState::new(Path::new("."), &opt);

        assert_eq!(state.volume, 0);
        assert!(state.needs_identity(&opt));
    }

    #[test]
    fn followed_links_keep_per_directory_identity() {
        let mut opt = dedupe_options();
        opt.root_fs_id = 7;
        opt.windows_root_volume = Some(Arc::new(AtomicU64::new(7)));
        opt.follow_links = true;
        opt.visited_dirs = Some(Arc::new(DashMap::new()));

        let state = DirState::new(Path::new("."), &opt);

        assert_eq!(state.volume, 0);
        assert!(state.needs_identity(&opt));
    }

    #[test]
    fn count_hardlinks_bypasses_directory_identity_lookup() {
        let mut opt = Options {
            count_hardlinks: true,
            ..Options::default()
        };
        opt.one_file_system = true;
        opt.root_fs_id = 7;
        opt.windows_root_volume = Some(Arc::new(AtomicU64::new(7)));

        let state = DirState::new(Path::new("."), &opt);

        assert!(!state.dedupe);
        assert!(!state.needs_identity(&opt));
    }

    #[test]
    fn known_root_id_without_local_eligibility_keeps_identity_lookup() {
        let mut opt = dedupe_options();
        opt.root_fs_id = 7;
        let state = DirState::new(Path::new("."), &opt);
        assert_eq!(state.volume, 0);
        assert!(state.needs_identity(&opt));
    }

    #[test]
    fn a_reparse_directory_disables_reuse_for_later_descendants() {
        let mut opt = dedupe_options();
        opt.windows_root_volume = Some(Arc::new(AtomicU64::new(7)));
        let ancestor = DirState::new(Path::new("."), &opt);
        disable_volume_reuse_for_reparse(&opt, FILE_ATTRIBUTE_DIRECTORY_BIT);
        assert_eq!(DirState::new(Path::new("plain"), &opt).volume, 7);
        disable_volume_reuse_for_reparse(
            &opt,
            FILE_ATTRIBUTE_DIRECTORY_BIT | FILE_ATTRIBUTE_REPARSE_POINT_BIT,
        );
        let descendant = DirState::new(Path::new("dfs/child"), &opt);
        assert_eq!(ancestor.volume, 7);
        assert_eq!(descendant.volume, 0);
        assert!(descendant.needs_identity(&opt));
        disable_volume_reuse_for_reparse(&opt, FILE_ATTRIBUTE_DIRECTORY_BIT);
        assert_eq!(DirState::new(Path::new("later"), &opt).volume, 0);
    }

    #[test]
    fn volume_is_part_of_hardlink_dedupe_identity() {
        let opt = dedupe_options();

        assert!(!check_hardlink_duplicate(&opt, 11, 42));
        assert!(!check_hardlink_duplicate(&opt, 12, 42));
        assert!(check_hardlink_duplicate(&opt, 11, 42));
    }

    #[test]
    fn known_name_surrogate_reparse_tags_are_links() {
        assert!(is_link(
            FILE_ATTRIBUTE_REPARSE_POINT_BIT,
            IO_REPARSE_TAG_SYMLINK
        ));
        assert!(is_link(
            FILE_ATTRIBUTE_REPARSE_POINT_BIT,
            IO_REPARSE_TAG_MOUNT_POINT
        ));
    }

    #[test]
    fn other_reparse_tags_keep_existing_traversal_semantics() {
        // LX symlinks occur in real Windows checkouts. This optimization must
        // preserve their pre-existing accounting rather than dropping entries.
        for tag in [0xA000_0042, 0xA000_001D, 0x8000_000A] {
            assert!(!is_link(FILE_ATTRIBUTE_REPARSE_POINT_BIT, tag));
        }
    }

    #[test]
    fn cloud_and_wof_reparse_tags_are_not_links() {
        const IO_REPARSE_TAG_WOF: u32 = 0x8000_0017;
        const IO_REPARSE_TAG_CLOUD: u32 = 0x9000_001A;

        assert!(!is_link(
            FILE_ATTRIBUTE_REPARSE_POINT_BIT,
            IO_REPARSE_TAG_WOF
        ));
        assert!(!is_link(
            FILE_ATTRIBUTE_REPARSE_POINT_BIT,
            IO_REPARSE_TAG_CLOUD
        ));
    }

    #[test]
    fn name_surrogate_tag_without_reparse_attribute_is_not_a_link() {
        assert!(!is_link(0, IO_REPARSE_TAG_SYMLINK));
    }
}
