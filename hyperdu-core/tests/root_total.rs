use std::{fs, sync::atomic::Ordering};

use hyperdu_core::{scan_directory, scan_directory_total, CompatMode, Options};

#[test]
fn root_total_matches_full_scan_across_policies() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let child = root.join("a/b");
    fs::create_dir_all(&child).unwrap();
    fs::write(root.join("direct"), b"root").unwrap();
    fs::write(child.join("file"), [1; 8193]).unwrap();
    fs::write(child.join("skip"), b"skip").unwrap();
    fs::hard_link(child.join("file"), child.join("alias")).unwrap();
    for compat_mode in [CompatMode::HyperDU, CompatMode::GnuStrict] {
        for (prune_depth, count_hardlinks) in [(0, false), (0, true), (1, true)] {
            let opt = Options {
                threads: 2,
                compat_mode,
                prune_depth,
                count_hardlinks,
                exclude_contains: vec!["skip".into()],
                ..Default::default()
            };
            let expected = scan_directory(root, &opt).unwrap()[root];
            let actual = scan_directory_total(root, &opt).unwrap().unwrap();
            assert_eq!(
                (actual.logical, actual.physical, actual.files),
                (expected.logical, expected.physical, expected.files)
            );
            assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
        }
    }
}

#[test]
fn absent_cancelled_and_empty_roots_are_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let opt = Options {
        threads: 2,
        ..Default::default()
    };
    assert!(scan_directory_total(dir.path().join("missing"), &opt).is_err());
    assert_eq!(
        scan_directory_total(dir.path(), &opt)
            .unwrap()
            .unwrap()
            .files,
        0
    );
    opt.cancel.store(true, Ordering::Relaxed);
    assert!(scan_directory_total(dir.path(), &opt).unwrap().is_none());
}
