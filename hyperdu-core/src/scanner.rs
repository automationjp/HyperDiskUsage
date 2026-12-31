#[cfg(feature = "rayon-par")]
use std::sync::Arc;

use crate::{platform, DirContext, ScanContext, StatMap};

/// Abstraction over filesystem enumeration to improve testability.
/// The default implementation delegates to platform backends.
pub trait FileSystemScanner: Send + Sync {
    fn process_dir(&self, ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap);
}

/// Default scanner that calls into OS-specific backends.
#[derive(Default, Clone, Copy)]
pub struct PlatformScanner;

impl FileSystemScanner for PlatformScanner {
    #[inline]
    fn process_dir(&self, ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
        platform::process_dir_wrapped(ctx, dctx, map)
    }
}

#[inline]
pub fn platform_scanner() -> PlatformScanner {
    PlatformScanner
}

/// Experimental: scan multiple roots in parallel using rayon.
/// This runs independent `scan_directory_with` invocations and merges their maps.
/// Note: each scan may also spawn threads internally based on `Options.threads`.
/// Consider lowering `Options.threads` to avoid oversubscription.
#[cfg(feature = "rayon-par")]
pub fn parallel_scan(
    roots: Vec<std::path::PathBuf>,
    opt: &crate::Options,
) -> anyhow::Result<crate::StatMap> {
    use rayon::prelude::*;

    // Balance threads: distribute roughly evenly across rayon workers
    let mut opt_local = opt.clone();
    let n_rayon = rayon::current_num_threads().max(1);
    let n_roots = roots.len().max(1);
    if opt_local.threads > 1 {
        let denom = std::cmp::max(1, std::cmp::min(n_rayon, n_roots));
        let per = std::cmp::max(1, opt_local.threads / denom);
        opt_local.threads = per;
    }
    let scanner = Arc::new(platform_scanner());
    roots
        .into_par_iter()
        .map(|r| {
            if opt_local.prefer_inner_rayon {
                #[cfg(feature = "rayon-inner")]
                {
                    return crate::scan_directory_rayon(r, &opt_local);
                }
            }
            crate::scan_directory_with(r, &opt_local, scanner.clone())
        })
        .try_reduce(
            || ahash::AHashMap::default(),
            |mut acc, map| {
                // Reuse the first nonempty map in each reduction branch.
                crate::merge_into(&mut acc, map);
                Ok(acc)
            },
        )
}

/// Dynamic heuristic: choose between parallel_scan and sequential scan based on
/// number of roots and available CPUs. Distributes threads to avoid oversubscription.
#[cfg(feature = "rayon-par")]
pub fn auto_parallel_scan(
    roots: Vec<std::path::PathBuf>,
    opt: &crate::Options,
) -> anyhow::Result<crate::StatMap> {
    if roots.is_empty() {
        return Ok(ahash::AHashMap::default());
    }
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let n_roots = roots.len();
    use crate::HeuristicsMode::*;
    if matches!(opt.heuristics_mode, OuterOnly) {
        return parallel_scan(roots, opt);
    }
    if matches!(opt.heuristics_mode, InnerOnly) || n_roots == 1 {
        return scan_roots_sequentially(roots, opt);
    }
    if prefer_outer(&roots, cpus, opt.threads, estimate_root_width) {
        return parallel_scan(roots, opt);
    }
    // Narrow trees without enough roots and wide trees both use full inner
    // parallelism, but every requested root must still be scanned.
    scan_roots_sequentially(roots, opt)
}

#[cfg(feature = "rayon-par")]
fn scan_roots_sequentially(
    roots: Vec<std::path::PathBuf>,
    opt: &crate::Options,
) -> anyhow::Result<crate::StatMap> {
    let mut acc: ahash::AHashMap<std::path::PathBuf, crate::Stat> = ahash::AHashMap::default();
    for r in roots {
        #[cfg(feature = "rayon-inner")]
        let map = crate::scan_directory_rayon(&r, opt)?;
        #[cfg(not(feature = "rayon-inner"))]
        let map = crate::scan_directory(&r, opt)?;
        crate::merge_into(&mut acc, map);
    }
    Ok(acc)
}

#[cfg(feature = "rayon-par")]
const WIDTH_CAP: usize = 8192;

/// Preserve the original mean-width decision without reading a directory
/// when its width cannot affect the outcome.
#[cfg(feature = "rayon-par")]
fn prefer_outer(
    roots: &[std::path::PathBuf],
    cpus: usize,
    threads: usize,
    mut measure: impl FnMut(&std::path::Path, usize) -> usize,
) -> bool {
    if roots.len() < cpus / 2 && threads > 2 {
        return false;
    }
    let samples = &roots[..roots.len().min(4)];
    let mut remaining = 4096 * samples.len();
    for (i, root) in samples.iter().enumerate() {
        // Any larger count would give the same answer. Stop at the cut-off
        // even in the middle of probing a very wide root.
        let width = measure(root, remaining.min(WIDTH_CAP));
        if width >= remaining {
            return false;
        }
        remaining -= width;
        if remaining > (samples.len() - i - 1) * WIDTH_CAP {
            return true;
        }
    }
    false
}

#[cfg(feature = "rayon-par")]
fn estimate_root_width(root: &std::path::Path, limit: usize) -> usize {
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    let mut n = 0usize;
    if let Ok(mut rd) = std::fs::read_dir(root) {
        while let Some(Ok(_)) = rd.next() {
            n += 1;
            if t0.elapsed() >= Duration::from_millis(200) || n >= limit {
                break;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use std::{
        collections::HashSet,
        path::{Path, PathBuf},
    };

    use ahash::AHashMap as HashMap;

    use super::*;
    use crate::Options;

    #[derive(Clone, Debug, PartialEq, Eq)]
    #[allow(dead_code)]
    enum MockKind {
        Dir,
        File(u64),
        SymlinkDir(PathBuf),
        SymlinkFile(u64),
    }

    struct MockFileSystem {
        entries: HashMap<PathBuf, Vec<(String, MockKind)>>,
        visited: std::sync::Mutex<HashSet<PathBuf>>,
    }

    impl MockFileSystem {
        fn with_dir(mut self, dir: &Path, items: Vec<(String, MockKind)>) -> Self {
            self.entries.insert(dir.to_path_buf(), items);
            self
        }
    }

    impl Default for MockFileSystem {
        fn default() -> Self {
            Self {
                entries: HashMap::default(),
                visited: std::sync::Mutex::new(HashSet::new()),
            }
        }
    }

    impl FileSystemScanner for MockFileSystem {
        fn process_dir(&self, ctx: &ScanContext, dctx: &DirContext, map: &mut StatMap) {
            let opt = ctx.options;
            let dir = dctx.dir;
            let depth = dctx.depth;
            let stat_cur = map.entry(dir.to_path_buf()).or_default();
            let Some(items) = self.entries.get(dir) else {
                return;
            };
            for (name, kind) in items {
                // Build child path
                let child = dir.join(name);
                if crate::path_excluded(&child, opt) {
                    continue;
                }
                match kind {
                    MockKind::Dir => {
                        if opt.prune_depth == 0 || depth < opt.prune_depth {
                            // simple visited set to approximate loop detection
                            let mut v = self.visited.lock().unwrap();
                            if v.insert(child.clone()) {
                                ctx.enqueue_dir(child, depth + 1);
                            }
                        }
                    }
                    MockKind::File(sz) => {
                        if *sz >= opt.min_file_size {
                            stat_cur.logical += *sz;
                            stat_cur.physical += *sz;
                            stat_cur.files += 1;
                            ctx.report_progress(opt, Some((&child, *sz, *sz)));
                        }
                    }
                    MockKind::SymlinkDir(target) => {
                        if !opt.follow_links {
                            continue;
                        }
                        if opt.prune_depth == 0 || depth < opt.prune_depth {
                            let mut v = self.visited.lock().unwrap();
                            if v.insert(target.clone()) {
                                ctx.enqueue_dir(target.clone(), depth + 1);
                            }
                        }
                    }
                    MockKind::SymlinkFile(sz) => {
                        if !opt.follow_links {
                            continue;
                        }
                        if *sz >= opt.min_file_size {
                            stat_cur.logical += *sz;
                            stat_cur.physical += *sz;
                            stat_cur.files += 1;
                            ctx.report_progress(opt, Some((&child, *sz, *sz)));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn mock_scanner_basic_rollup() {
        use std::sync::{atomic::AtomicUsize, Arc};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        std::fs::create_dir_all(&root).unwrap();

        // Layout: r/{a:10, d/{b:20}}
        let mock = MockFileSystem::default()
            .with_dir(
                &root,
                vec![
                    ("a".into(), MockKind::File(10)),
                    ("d".into(), MockKind::Dir),
                ],
            )
            .with_dir(&root.join("d"), vec![("b".into(), MockKind::File(20))]);

        let mut opt = Options::default();
        opt.compute_physical = false; // simplify
                                      // ensure progress system present but quiet
        opt.progress_every = 0;
        opt.dir_yield_every = Arc::new(AtomicUsize::new(0));

        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 2);
        assert_eq!(s_root.logical, 30);
        assert_eq!(s_root.physical, 30);
    }

    #[test]
    fn filter_exclude_contains() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        std::fs::create_dir_all(&root).unwrap();
        let mock = MockFileSystem::default().with_dir(
            &root,
            vec![
                ("skip_a".into(), MockKind::File(10)),
                ("keep_b".into(), MockKind::File(20)),
            ],
        );
        let mut opt = Options::default();
        opt.exclude_contains = vec!["skip".into()];
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 1);
        assert_eq!(s_root.logical, 20);
    }

    #[test]
    fn filter_glob_excludes_subdir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        let d = root.join("d");
        std::fs::create_dir_all(&d).unwrap();
        let mock = MockFileSystem::default()
            .with_dir(
                &root,
                vec![
                    ("a".into(), MockKind::File(10)),
                    ("d".into(), MockKind::Dir),
                ],
            )
            .with_dir(&d, vec![("b".into(), MockKind::File(20))]);
        let mut opt = Options::default();
        opt.exclude_glob = vec!["**/d/**".into()];
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 1);
        assert_eq!(s_root.logical, 10);
    }

    #[test]
    fn filter_regex_excludes_tmp() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        std::fs::create_dir_all(&root).unwrap();
        let mock = MockFileSystem::default().with_dir(
            &root,
            vec![
                ("x.tmp".into(), MockKind::File(5)),
                ("x.log".into(), MockKind::File(7)),
            ],
        );
        let mut opt = Options::default();
        opt.exclude_regex = vec![".*\\.tmp$".into()];
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 1);
        assert_eq!(s_root.logical, 7);
    }

    #[test]
    fn prune_depth_limits_grandchildren() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        let d = root.join("d");
        let e = d.join("e");
        std::fs::create_dir_all(&e).unwrap();
        let mock = MockFileSystem::default()
            .with_dir(
                &root,
                vec![("a".into(), MockKind::File(1)), ("d".into(), MockKind::Dir)],
            )
            .with_dir(
                &d,
                vec![("b".into(), MockKind::File(2)), ("e".into(), MockKind::Dir)],
            )
            .with_dir(&e, vec![("c".into(), MockKind::File(4))]);
        let mut opt = Options::default();
        opt.prune_depth = 1; // allow scanning root (0) and its children (1), not grandchildren
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 2); // a + b
        assert_eq!(s_root.logical, 3);
    }

    #[test]
    fn min_file_size_filters_small_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        std::fs::create_dir_all(&root).unwrap();
        let mock = MockFileSystem::default().with_dir(
            &root,
            vec![
                ("small".into(), MockKind::File(10)),
                ("big".into(), MockKind::File(100)),
            ],
        );
        let mut opt = Options::default();
        opt.min_file_size = 50;
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 1);
        assert_eq!(s_root.logical, 100);
    }

    #[test]
    fn symlink_follow_false_skips() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        let d = root.join("d");
        std::fs::create_dir_all(&d).unwrap();
        let mock = MockFileSystem::default()
            .with_dir(&root, vec![("d".into(), MockKind::SymlinkDir(d.clone()))])
            .with_dir(&d, vec![("in_d".into(), MockKind::File(5))]);
        let mut opt = Options::default();
        opt.follow_links = false;
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 0);
        assert_eq!(s_root.logical, 0);
    }

    #[test]
    fn symlink_follow_true_counts_and_guards_cycles() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("r");
        let d = root.join("d");
        std::fs::create_dir_all(&d).unwrap();
        let mock = MockFileSystem::default()
            .with_dir(
                &root,
                vec![("d_link".into(), MockKind::SymlinkDir(d.clone()))],
            )
            .with_dir(
                &d,
                vec![
                    ("in_d".into(), MockKind::File(5)),
                    // cycle: symlink from d back to root
                    ("back".into(), MockKind::SymlinkDir(root.clone())),
                ],
            );
        let mut opt = Options::default();
        opt.follow_links = true;
        let map = crate::scan_directory_with(&root, &opt, std::sync::Arc::new(mock)).unwrap();
        let s_root = map.get(&root).copied().unwrap_or_default();
        assert_eq!(s_root.files, 1);
        assert_eq!(s_root.logical, 5);
    }

    #[cfg(feature = "rayon-par")]
    #[test]
    fn width_probe_skips_decided_roots_and_preserves_the_mean_threshold() {
        let roots = vec![PathBuf::from("root"); 5];
        assert!(!prefer_outer(&roots, 16, 4, |_, _| panic!(
            "unnecessary probe"
        )));

        let mut probes = 0;
        assert!(!prefer_outer(&roots, 4, 2, |_, cap| {
            probes += 1;
            cap
        }));
        assert_eq!(probes, 2);
        let mut probes = 0;
        assert!(prefer_outer(&roots, 4, 2, |_, _| {
            probes += 1;
            0
        }));
        assert_eq!(probes, 3);

        let samples = [0, 1, 4095, 4096, 4097, 8191, WIDTH_CAP];
        for n in 2usize..=5 {
            let k = n.min(4);
            for mut code in 0..samples.len().pow(k as u32) {
                let values: Vec<_> = (0..k)
                    .map(|_| {
                        let value = samples[code % samples.len()];
                        code /= samples.len();
                        value
                    })
                    .collect();
                let expected = values.iter().sum::<usize>() / k < 4096;
                let mut widths = values.iter();
                let actual = prefer_outer(&roots[..n], 16, 2, |_, cap| {
                    assert!((1..=WIDTH_CAP).contains(&cap));
                    (*widths.next().unwrap()).min(cap)
                });
                assert_eq!(actual, expected, "{values:?}");
            }
        }
    }

    #[cfg(feature = "rayon-par")]
    #[test]
    fn both_parallel_plans_sum_overlapping_roots() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().to_path_buf();
        let child = parent.join("child");
        std::fs::create_dir(&child).unwrap();
        std::fs::write(child.join("data"), b"xyz").unwrap();
        for mode in [
            crate::HeuristicsMode::InnerOnly,
            crate::HeuristicsMode::OuterOnly,
        ] {
            let opt = Options {
                heuristics_mode: mode,
                threads: 2,
                ..Options::default()
            };
            let map = auto_parallel_scan(vec![parent.clone(), child.clone()], &opt).unwrap();
            assert_eq!((map[&parent].files, map[&parent].logical), (1, 3));
            assert_eq!((map[&child].files, map[&child].logical), (2, 6));
        }
    }

    #[cfg(feature = "rayon-par")]
    #[test]
    fn inner_only_scans_every_requested_root() {
        let fixture = tempfile::tempdir().unwrap();
        let roots: Vec<_> = ["first", "second"]
            .iter()
            .map(|name| fixture.path().join(name))
            .collect();
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            std::fs::write(root.join("data"), b"payload").unwrap();
        }
        let opt = Options {
            heuristics_mode: crate::HeuristicsMode::InnerOnly,
            threads: 2,
            ..Options::default()
        };
        let result = auto_parallel_scan(roots.clone(), &opt).unwrap();
        for root in roots {
            assert_eq!(result.get(&root).map(|stat| stat.logical), Some(7));
        }
    }
}
