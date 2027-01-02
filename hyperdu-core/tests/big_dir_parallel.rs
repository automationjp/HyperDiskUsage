//! A directory past the large-directory threshold has its `statx` calls spread
//! over the workers. The totals must not depend on how many there are.
#![cfg(target_os = "linux")]

use hyperdu_core::{scan_directory, CompatMode, Options};

fn totals(root: &std::path::Path, threads: usize, mode: CompatMode) -> (u64, u64, u64) {
    let opt = Options {
        threads,
        compat_mode: mode,
        ..Options::default()
    };
    let map = scan_directory(root, &opt).unwrap();
    let s = map[root];
    (s.files, s.logical, s.physical)
}

#[test]
fn large_directory_totals_do_not_depend_on_worker_count() {
    let dir = tempfile::tempdir().unwrap();
    // Well past one batch (1024 files) and past the point a directory counts as large.
    let n = 9000usize;
    let mut logical = 0u64;
    for i in 0..n {
        let len = (i % 7) * 100;
        std::fs::write(dir.path().join(format!("f{i:05}")), vec![b'x'; len]).unwrap();
        logical += len as u64;
    }
    std::fs::hard_link(dir.path().join("f00001"), dir.path().join("link")).unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub").join("g"), b"zz").unwrap();
    logical += 2;

    for mode in [CompatMode::HyperDU, CompatMode::GnuStrict] {
        let one = totals(dir.path(), 1, mode);
        let many = totals(dir.path(), 8, mode);
        assert_eq!(one, many, "{mode:?}");
        // The hardlink is counted once, the 9000 files and sub/g once each.
        assert_eq!(one.0, n as u64 + 1, "{mode:?}");
        assert_eq!(one.1, logical, "{mode:?}");
    }
}

#[test]
#[cfg(target_arch = "x86_64")]
fn full_path_filters_apply_before_deferral_and_after_resume() {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, sync::atomic::Ordering};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("base");
    fs::create_dir_all(root.join("nested")).unwrap();
    // More surviving names than the first batch threshold.
    for n in 0..5000 {
        fs::File::create(root.join(format!("file-{n:04}"))).unwrap();
    }
    for name in ["skip-lengthy-name.tmp", "regex.bin", "nested/hide-me"] {
        fs::write(root.join(name), b"excluded").unwrap();
    }
    fs::write(root.join(OsStr::from_bytes(b"raw-\xff")), b"x").unwrap();
    fs::write(root.join("nested/short"), b"yz").unwrap();
    for (threads, split) in [(1, 0), (4, 0), (4, 4317)] {
        let opt = Options {
            threads,
            exclude_contains: vec!["/nested/hide".into()],
            exclude_regex: vec![r"/base/regex\.bin$".into()],
            exclude_glob: vec!["**/base/skip-*.tmp".into()],
            ..Options::default()
        };
        opt.dir_yield_every.store(split, Ordering::Relaxed);
        let map = scan_directory(&root, &opt).unwrap();
        assert_eq!((map[&root].files, map[&root].logical), (5002, 3));
        assert_eq!(map[&root.join("nested")].files, 1);
        assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
    }
}
