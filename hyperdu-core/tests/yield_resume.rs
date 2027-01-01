//! `dir_yield_every` splits a large directory into resume jobs. Those jobs
//! re-enter the same directory, which used to collide with the follow-links
//! bookkeeping and silently drop everything past the first chunk.

use std::{fs, sync::atomic::Ordering};

use hyperdu_core::{scan_directory, Options};

/// Enough entries that the yield thresholds below split the directory several
/// times. Kept small enough to stay fast on CI.
const ENTRIES: usize = 300;

fn dir_with_files(n: usize) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..n {
        fs::File::create(dir.path().join(format!("f{i:05}"))).unwrap();
    }
    dir
}

fn count_files(root: &std::path::Path, follow_links: bool, yield_every: usize) -> u64 {
    let opt = Options {
        follow_links,
        compute_physical: false,
        ..Default::default()
    };
    opt.dir_yield_every.store(yield_every, Ordering::Relaxed);
    let map = scan_directory(root, &opt).unwrap();
    map.get(root).map(|s| s.files).unwrap_or(0)
}

/// Splitting must not change the answer. The visited-directory set claims a
/// directory as it tests it, so a resume job that re-ran the test found the
/// claim its own first pass had made, concluded it had already been here, and
/// returned -- losing every entry after the first chunk. `--follow-links
/// --dir-yield-every 5000` on a 20k-file directory reported 5000 files.
#[test]
fn yield_split_counts_every_file_with_follow_links() {
    let dir = dir_with_files(ENTRIES);
    let root = dir.path();

    let baseline = count_files(root, false, 0);
    assert_eq!(baseline as usize, ENTRIES, "baseline must see every file");

    for yield_every in [0, 32, 100, ENTRIES - 1, ENTRIES, ENTRIES * 2] {
        let got = count_files(root, true, yield_every);
        assert_eq!(
            got as usize, ENTRIES,
            "follow_links with dir_yield_every={yield_every} saw {got} of {ENTRIES} files"
        );
    }
}

/// The same split without follow-links never regressed, but it is the control:
/// if this breaks, the cause is the splitting itself rather than the
/// interaction under test.
#[test]
fn yield_split_counts_every_file_without_follow_links() {
    let dir = dir_with_files(ENTRIES);
    let root = dir.path();

    for yield_every in [0, 32, 100, ENTRIES * 2] {
        let got = count_files(root, false, yield_every);
        assert_eq!(
            got as usize, ENTRIES,
            "dir_yield_every={yield_every} saw {got} of {ENTRIES} files"
        );
    }
}

/// A real revisit still has to be caught: following a symlink into a directory
/// already scanned must count it once, which is what the visited set is for.
/// Guards against "fixing" the resume case by disabling the check outright.
#[cfg(unix)]
#[test]
fn follow_links_still_dedupes_a_real_revisit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let real = root.join("real");
    fs::create_dir(&real).unwrap();
    for i in 0..ENTRIES {
        fs::File::create(real.join(format!("f{i:05}"))).unwrap();
    }
    std::os::unix::fs::symlink(&real, root.join("link")).unwrap();

    let opt = Options {
        follow_links: true,
        compute_physical: false,
        ..Default::default()
    };
    opt.dir_yield_every.store(32, Ordering::Relaxed);
    let map = scan_directory(&root, &opt).unwrap();
    let total = map.get(&root).map(|s| s.files).unwrap_or(0);
    assert_eq!(
        total as usize, ENTRIES,
        "the symlinked directory must be counted once, not twice"
    );
}

/// Small read windows must preserve resume cookies even when long names
/// span many kernel reads. Check every byte and progress value, not only
/// the file count.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn short_read_windows_preserve_mixed_name_totals_and_progress() {
    use std::sync::Arc;

    use hyperdu_core::{CompatMode, ProgressCounters};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut logical = 0;
    for i in 0..1025u64 {
        let name = format!("x{i:04}{}", "q".repeat(if i % 2 == 0 { 250 } else { 0 }));
        fs::write(path.join(name), vec![0u8; (i % 31) as usize]).unwrap();
        logical += i % 31;
    }
    for compat_mode in [CompatMode::HyperDU, CompatMode::GnuStrict] {
        let mut baseline = None;
        for every in [0, 7, 32, 101, 513] {
            let counters = Arc::new(ProgressCounters::default());
            let opt = Options {
                threads: 4,
                follow_links: true,
                compat_mode,
                progress_counters: Some(counters.clone()),
                ..Options::default()
            };
            opt.dir_yield_every.store(every, Ordering::Relaxed);
            let total = scan_directory(path, &opt).unwrap()[path];
            assert_eq!((total.files, total.logical), (1025, logical));
            assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
            let actual = (total.physical, counters.bytes.load(Ordering::Relaxed));
            assert_eq!(actual, *baseline.get_or_insert(actual));
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn filtered_slices_preserve_sparse_and_dense_results() {
    let dir = dir_with_files(2048);
    for (pattern, files) in [("absent", 2048), ("f00", 1048), ("/f0", 0), ("/f000", 1948)] {
        let mut expected = None;
        for every in [0, 7, 32, 101] {
            let opt = Options {
                threads: 2,
                exclude_contains: vec![pattern.to_owned()],
                getdents_buf_bytes: 128 * 1024,
                ..Options::default()
            };
            opt.dir_yield_every.store(every, Ordering::Relaxed);
            let result = scan_directory(dir.path(), &opt).unwrap();
            let stat = result[dir.path()];
            assert_eq!(stat.files, files);
            let counts = (stat.logical, stat.physical, stat.files);
            assert_eq!(counts, *expected.get_or_insert(counts));
            assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
        }
    }
}

/// A second name for a sparse inode can arrive after a resume. Charge its
/// actual blocks once by default, twice when counting links, and add the
/// directory itself just once under either strict policy.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn resumed_hardlinks_preserve_allocated_sizes_and_strict_directory_cost() {
    use std::os::unix::fs::MetadataExt;

    use hyperdu_core::CompatMode;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file = root.join("sparse");
    fs::File::create(&file)
        .unwrap()
        .set_len(8 * 1024 * 1024)
        .unwrap();
    fs::hard_link(&file, root.join("alias")).unwrap();
    let metadata = fs::metadata(&file).unwrap();
    let directory_bytes = fs::metadata(root).unwrap().blocks() * 512;
    for (compat_mode, overhead) in [
        (CompatMode::HyperDU, 0),
        (CompatMode::GnuStrict, directory_bytes),
        (CompatMode::PosixStrict, directory_bytes),
    ] {
        for (count_hardlinks, copies) in [(false, 1), (true, 2)] {
            let opt = Options {
                threads: 2,
                compat_mode,
                count_hardlinks,
                ..Default::default()
            };
            opt.dir_yield_every.store(1, Ordering::Relaxed);
            let total = scan_directory(root, &opt).unwrap()[root];
            assert_eq!(total.files, copies);
            assert_eq!(total.logical, copies * metadata.len());
            assert_eq!(total.physical, overhead + copies * metadata.blocks() * 512);
            assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
        }
    }
}
