//! `FindFirstFileExW` backend: portable fallback (MinGW builds, or file
//! systems where `NtQueryDirectoryFile` is unusable).
//!
//! `WIN32_FIND_DATAW` carries name, attributes, reparse tag (`dwReserved0`)
//! and logical size. Physical size and file id are not included, so with
//! `compute_physical` or hardlink dedupe enabled this path performs one extra
//! path-based call per file.

use std::sync::atomic::Ordering;

use windows::{
    core::PCWSTR,
    Win32::{
        Foundation::ERROR_NO_MORE_FILES,
        Storage::FileSystem::{
            FindClose, FindExInfoBasic, FindExSearchNameMatch, FindFirstFileExW, FindNextFileW,
            FIND_FIRST_EX_LARGE_FETCH, WIN32_FIND_DATAW,
        },
    },
};

use super::{
    entry::{claim_visited, file_id_by_path, handle_entry, DirState, RawEntry},
    path::to_wide_for_open,
};
use crate::{
    error_handling::{last_os_error_systemcall, record_error},
    DirContext, ScanContext, StatMap,
};

const STAR: u16 = b'*' as u16;
const SEP: u16 = b'\\' as u16;
const COLON: u16 = b':' as u16;

/// Temporarily replace the terminating NUL by the search suffix, then
/// restore the exact open form (including drive roots and bare prefixes).
fn with_pattern<T>(wide: &mut Vec<u16>, find: impl FnOnce(&[u16]) -> T) -> T {
    debug_assert_eq!(wide.last(), Some(&0));
    wide.pop();
    let len = wide.len();
    // C: means the drive's current directory. C:\ would select its root.
    if !matches!(wide.last(), Some(&SEP) | Some(&COLON)) {
        wide.push(SEP);
    }
    wide.extend_from_slice(&[STAR, 0]);
    let result = find(wide);
    wide.truncate(len);
    wide.push(0);
    result
}

pub(super) fn process_dir(ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
    let opt = ctx.options;
    let dir = dctx.dir;
    let mut wide = to_wide_for_open(dir);
    let stat_cur = map.entry(dir.to_path_buf()).or_default();
    let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
    let handle = match with_pattern(&mut wide, |pattern| unsafe {
        FindFirstFileExW(
            PCWSTR(pattern.as_ptr()),
            FindExInfoBasic,
            &mut data as *mut _ as *mut _,
            FindExSearchNameMatch,
            None,
            FIND_FIRST_EX_LARGE_FETCH,
        )
    }) {
        Ok(h) => h,
        Err(_) => {
            record_error(opt, &last_os_error_systemcall(dir, "FindFirstFileExW"));
            return;
        }
    };
    // FindFirstFileExW never supplies a file ID. Deduplication obtains both
    // ID and volume from each file, so only cycle detection needs the
    // directory handle. Claim the identity after successful enumeration start.
    if crate::follows_links(opt) && !claim_visited(opt, file_id_by_path(&wide)) {
        let _ = unsafe { FindClose(handle) };
        return;
    }
    let mut st = DirState::with_open_path(dir, opt, wide);

    loop {
        if opt.cancel.load(Ordering::Relaxed) {
            break;
        }
        let name_len = data
            .cFileName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(data.cFileName.len());
        let e = RawEntry {
            name: &data.cFileName[..name_len],
            attrs: data.dwFileAttributes,
            reparse_tag: data.dwReserved0,
            logical: ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64),
            alloc: None,
            file_id: None,
        };
        handle_entry(ctx, dctx.depth, &mut st, stat_cur, &e);
        if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
            // Running out of entries is the normal exit; anything else truncated
            // this directory's totals and has to be reported, as the NT backend
            // reports its own mid-enumeration failures.
            if std::io::Error::last_os_error().raw_os_error() != Some(ERROR_NO_MORE_FILES.0 as i32)
            {
                record_error(opt, &last_os_error_systemcall(dir, "FindNextFileW"));
            }
            break;
        }
    }
    let _ = unsafe { FindClose(handle) };
    st.flush_progress(ctx, dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_pattern_preserves_drive_relative_root_and_unc_open_paths() {
        for (dir, pattern) in [
            ("C:", "C:*"),
            (r"C:\", r"C:\*"),
            (r"\\?\C:\", r"\\?\C:\*"),
            (r"\\?\C:\資料", r"\\?\C:\資料\*"),
            (r"\\?\UNC\srv\share\", r"\\?\UNC\srv\share\*"),
        ] {
            let original: Vec<u16> = dir.encode_utf16().chain([0]).collect();
            let mut wide = original.clone();
            wide.reserve(3);
            let ptr = wide.as_ptr();
            let result = with_pattern(&mut wide, |buf| {
                assert_eq!(buf.as_ptr(), ptr);
                assert!(buf.iter().copied().eq(pattern.encode_utf16().chain([0])));
                Err::<(), _>(42)
            });
            assert_eq!(result, Err(42));
            assert_eq!(wide, original);
            assert_eq!(wide.as_ptr(), ptr);
        }
    }

    #[test]
    fn search_pattern_keeps_non_unicode_units() {
        let mut wide = vec![0xd800, 0];
        with_pattern(&mut wide, |buf| assert_eq!(buf, [0xd800, SEP, STAR, 0]));
        assert_eq!(wide, [0xd800, 0]);
    }
}
