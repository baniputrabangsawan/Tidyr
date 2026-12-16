use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::folder_duplicates::FolderDuplicatesConfig;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

fn folder_duplicates(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("trees");
    for index in 0..24 {
        let tree = root.join(format!("tree-{index:02}"));
        std::fs::create_dir_all(tree.join("empty")).unwrap();
        std::fs::write(tree.join("content"), [index as u8 % 6; 128]).unwrap();
    }
    let store = PlanStore::open(&fixture.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    let cancel = CancelFlag::new();
    store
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
    let mut group = c.benchmark_group("folder_duplicates_24_small_trees");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.measurement_time(Duration::from_millis(200));
    group.bench_function("catalog_bottom_up_review", |b| {
        b.iter(|| {
            black_box(
                store
                    .detect_duplicate_folders(
                        &FsBackend,
                        &FolderDuplicatesConfig { enabled: true },
                        &cancel,
                    )
                    .unwrap(),
            )
        });
    });
    group.finish();
}
criterion_group!(benches, folder_duplicates);
criterion_main!(benches);
