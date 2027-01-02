#![allow(clippy::field_reassign_with_default)]
use std::{
    fs::{create_dir_all, File},
    io::Write,
    path::PathBuf,
};

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use hyperdu_core as core;

fn build_tree(root: &std::path::Path, dirs: usize, files_per_dir: usize, file_size: usize) {
    for d in 0..dirs {
        let dir = root.join(format!("d{d}"));
        let _ = create_dir_all(&dir);
        for f in 0..files_per_dir {
            let mut fh = File::create(dir.join(format!("f{f}.bin"))).unwrap();
            fh.write_all(&vec![0u8; file_size]).unwrap();
        }
    }
}

fn bench_scan(c: &mut Criterion) {
    let mut group = c.benchmark_group("scan_vs_parallel");
    group.sample_size(10);
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().to_path_buf();
    // Build N roots of similar size
    let make_roots = |n: usize| -> Vec<PathBuf> {
        (0..n)
            .map(|i| {
                let r = base.join(format!("root{i}"));
                create_dir_all(&r).unwrap();
                build_tree(&r, 16, 16, 1024);
                r
            })
            .collect()
    };
    let mut opt = core::Options::default();
    opt.compute_physical = false;
    opt.progress_every = 0;
    opt.threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    // Single-root baseline
    let roots1 = make_roots(1);
    group.throughput(Throughput::Elements(1));
    group.bench_function(BenchmarkId::new("single_root", 1), |b| {
        b.iter_batched(
            || roots1[0].clone(),
            |r| core::scan_directory(&r, &opt).unwrap(),
            BatchSize::SmallInput,
        )
    });

    // Parallel roots with rayon-par if enabled
    #[cfg(feature = "rayon-par")]
    {
        let roots4 = make_roots(4);
        group.bench_function(BenchmarkId::new("rayon_parallel_roots", 4), |b| {
            b.iter_batched(
                || roots4.clone(),
                |rs| core::parallel_scan(rs, &opt).unwrap(),
                BatchSize::SmallInput,
            )
        });
        group.bench_function(BenchmarkId::new("auto_parallel", 4), |b| {
            b.iter_batched(
                || roots4.clone(),
                |rs| core::auto_parallel_scan(rs, &opt).unwrap(),
                BatchSize::SmallInput,
            )
        });
        // 8 roots
        let roots8 = make_roots(8);
        group.bench_function(BenchmarkId::new("rayon_parallel_roots", 8), |b| {
            b.iter_batched(
                || roots8.clone(),
                |rs| core::parallel_scan(rs, &opt).unwrap(),
                BatchSize::SmallInput,
            )
        });
        group.bench_function(BenchmarkId::new("auto_parallel", 8), |b| {
            b.iter_batched(
                || roots8.clone(),
                |rs| core::auto_parallel_scan(rs, &opt).unwrap(),
                BatchSize::SmallInput,
            )
        });
    }
    // Internal rayon scheduler if enabled
    #[cfg(feature = "rayon-inner")]
    {
        group.bench_function(BenchmarkId::new("rayon_inner_single", 1), |b| {
            b.iter_batched(
                || roots1[0].clone(),
                |r| core::scan_directory_rayon(&r, &opt).unwrap(),
                BatchSize::SmallInput,
            )
        });
    }
    group.finish();
}

// Compare equivalent results on the same files. Set up fixtures outside
// Criterion's timed loop. Run a quick correctness pass with:
// cargo bench -p hyperdu-core --bench scan_bench -- --test
fn bench_scan_shapes(c: &mut Criterion) {
    use std::sync::atomic::Ordering;

    let tmp = tempfile::tempdir().unwrap();
    let flat = tmp.path().join("flat");
    create_dir_all(&flat).unwrap();
    for i in 0..8192 {
        File::create(flat.join(format!("item-{i:05}"))).unwrap();
    }
    let mut group = c.benchmark_group("flat_directory");
    group.sample_size(10);
    group.throughput(Throughput::Elements(8192));
    for threads in [1, 4] {
        for (label, every, filter, expected) in [
            ("unsplit", 0, None, 8192),
            ("resume_32", 32, None, 8192),
            ("resume_100", 100, None, 8192),
            ("full_path_no_match", 0, Some("/no-such-item"), 8192),
            ("path_resume_32", 32, Some("/no-such-item"), 8192),
            ("name_resume_100", 100, Some("absent"), 8192),
            // The zero-padded names start at 00000. 00000..00999 match.
            ("partial_resume_32", 32, Some("item-00"), 7192),
            ("all_excluded", 32, Some("item-0"), 0),
        ] {
            if every != 0 && !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
                continue;
            }
            let opt = core::Options {
                threads,
                getdents_buf_bytes: 128 * 1024,
                exclude_contains: filter.into_iter().map(str::to_owned).collect(),
                ..Default::default()
            };
            opt.dir_yield_every.store(every, Ordering::Relaxed);
            let scan = || {
                let map = core::scan_directory(&flat, &opt).unwrap();
                let root = map[&flat];
                assert_eq!((root.files, root.logical), (expected, 0));
                assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
                map
            };
            group.bench_function(BenchmarkId::new(label, threads), |b| b.iter(scan));
        }
    }
    group.finish();

    let root = tmp.path().join("children");
    build_tree(&root, 128, 1, 32);
    let mut group = c.benchmark_group("interactive_children");
    group.sample_size(10);
    group.throughput(Throughput::Elements(128));
    for threads in [1, 4, 8] {
        let opt = core::Options {
            threads,
            ..Default::default()
        };
        group.bench_function(BenchmarkId::from_parameter(threads), |b| {
            b.iter(|| {
                let mut totals = (0, 0, 0);
                core::scan_directory_mode(&root, &opt, core::ScanMode::Interactive, |event| {
                    if let core::ScanEvent::ChildCompleted { root, map } = event {
                        let stat = map[&root];
                        totals.0 += 1;
                        totals.1 += stat.files;
                        totals.2 += stat.logical;
                    }
                })
                .unwrap();
                assert_eq!(totals, (128, 128, 4096));
                assert_eq!(opt.error_count.load(Ordering::Relaxed), 0);
                totals
            });
        });
    }
    group.finish();
}

// Repeated rescans typically leave many rows unchanged. Keep that case
// separate from the cost of propagating new totals through the same tree.
fn bench_index_updates(c: &mut Criterion) {
    const ROWS: u64 = 32_768;
    let mut group = c.benchmark_group("index_updates");
    group.throughput(Throughput::Elements(ROWS));
    for (label, changed) in [("unchanged", false), ("all_changed", true)] {
        let mut index = core::index::Index::new();
        let root = (1, 0);
        for inode in 1..=ROWS {
            index.set_own((1, inode), 123, 1);
            index.link((1, inode), root);
        }
        let mut large = false;
        group.bench_function(label, |b| {
            b.iter(|| {
                // Toggle in both directions so all_changed never degenerates
                // into repeated writes of the same values after warm-up.
                large = changed && !large;
                let (bytes, files) = if large { (254, 2) } else { (123, 1) };
                for inode in 1..=ROWS {
                    index.set_own((1, inode), bytes, files);
                }
                let (size, count, _) = index.subtree_total(root).unwrap();
                assert_eq!((size, count), (ROWS * bytes, ROWS * files));
            });
        });
    }
    group.finish();
}

criterion_group!(benches, bench_scan, bench_scan_shapes, bench_index_updates);
criterion_main!(benches);
