//! Benchmark for the F16 decision path.
//!
//! The watcher's cost must be proportional to what changed, never to the size
//! of the tree: a pass over 200 already-settled files should be far cheaper than
//! a scan, and an empty pass should cost nothing measurable.
use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tidyr_core::watch::{self, Observed, OwnDirs, WatchConfig, WatchRoot};

fn observations(root: &std::path::Path, count: usize) -> Vec<Observed> {
    (0..count)
        .map(|index| Observed {
            path: root.join(format!("{index:04}.pdf")),
            size: 4096,
            is_file: true,
            stable_for: Duration::from_secs(60),
            previous_size: Some(4096),
        })
        .collect()
}

fn watch_pass(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    std::fs::create_dir_all(&root).unwrap();
    let app = fixture.path().join("app");
    let own = OwnDirs::new(&app);
    let config = WatchConfig {
        enabled: true,
        roots: vec![WatchRoot {
            path: root.clone(),
            auto_move: false,
        }],
        settle_secs: 5,
        ..Default::default()
    };

    let settled = observations(&root, 200);
    let mut group = c.benchmark_group("watch");
    group.sample_size(50);

    // The common case: a batch where every file is already settled and ready.
    group.bench_function("pass_200_settled", |b| {
        b.iter(|| {
            let plan = watch::build_pass(&config, &own, &settled, 0, 1_795_000_000).unwrap();
            black_box(plan);
        });
    });

    // The quiet case: no events at all must cost nothing.
    group.bench_function("pass_empty", |b| {
        b.iter(|| {
            let plan = watch::build_pass(&config, &own, &[], 0, 1_795_000_000).unwrap();
            black_box(plan);
        });
    });

    // A full inbox: the pass must stop before doing per-file work.
    group.bench_function("pass_inbox_full", |b| {
        b.iter(|| {
            let plan = watch::build_pass(&config, &own, &settled, 5, 1_795_000_000).unwrap();
            black_box(plan);
        });
    });

    group.finish();
}

criterion_group!(benches, watch_pass);
criterion_main!(benches);
