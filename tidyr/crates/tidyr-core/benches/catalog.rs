use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

fn catalog(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    std::fs::create_dir(&root).unwrap();
    // 100 originals and 10 copies: deliberately small enough for a quick gate.
    for index in 0_u64..100 {
        let mut bytes = [0_u8; 4096];
        bytes[..8].copy_from_slice(&index.to_le_bytes());
        std::fs::write(root.join(format!("{index:03}.txt")), bytes).unwrap();
        if index < 10 {
            std::fs::write(root.join(format!("{index:03}-copy.txt")), bytes).unwrap();
        }
    }
    let store = PlanStore::open(&fixture.path().join("cache.db")).unwrap();
    let source = SourceId::Path { path: root.clone() };
    let cancel = CancelFlag::new();
    let run = || {
        let counts = store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &cancel,
            )
            .unwrap();
        store.dedupe(&FsBackend, &cancel, &|_, _| {}).unwrap();
        store
            .build_plan(
                &root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_795_737_600,
                &cancel,
            )
            .unwrap();
        black_box((counts, store.summary().unwrap()));
    };
    run();
    let mut group = c.benchmark_group("bounded_catalog_110_files");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.measurement_time(Duration::from_secs(1));
    group.bench_function("warm_scan_dedupe_plan", |b| b.iter(run));
    group.finish();
}

criterion_group!(benches, catalog);
criterion_main!(benches);
