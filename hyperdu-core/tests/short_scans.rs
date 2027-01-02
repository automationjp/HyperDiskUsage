//! Regression tests for scans that finish during worker startup.
use std::{fs, sync::atomic::Ordering};

use hyperdu_core::{scan_directory, Options};

#[test]
fn quick_completion_keeps_the_root_and_all_child_work() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let opt = Options {
        threads: 16,
        ..Default::default()
    };
    let empty = scan_directory(root, &opt).unwrap();
    assert_eq!(empty[root].files, 0);

    let mut leaf = root.to_owned();
    for _ in 0..8 {
        leaf.push("sub");
        fs::create_dir(&leaf).unwrap();
        fs::write(leaf.join("file"), b"data").unwrap();
    }
    for every in [0, 1] {
        opt.dir_yield_every.store(every, Ordering::Relaxed);
        let result = scan_directory(root, &opt).unwrap();
        assert_eq!(result.len(), 9);
        assert_eq!((result[root].files, result[root].logical), (8, 32));
        assert_eq!(result[&leaf].files, 1);
        assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
    }
    opt.cancel.store(true, Ordering::Relaxed);
    assert!(scan_directory(root, &opt).unwrap().is_empty());
}
