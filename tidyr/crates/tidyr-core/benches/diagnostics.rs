use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::diagnostics::DiagnosticsConfig;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{Exclusions, OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

fn diagnostics(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    std::fs::create_dir(&root).unwrap();
    for index in 0..24 {
        let mut bytes = [index as u8; 128];
        bytes[..8].copy_from_slice(b"%PDF-1.7");
        let extension = if index % 2 == 0 { "pdf" } else { "txt" };
        std::fs::write(root.join(format!("file-{index:02}.{extension}")), bytes).unwrap();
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
    let config = DiagnosticsConfig { enabled: true };
    let exclusions = Exclusions::default();
    let mut group = c.benchmark_group("diagnostics_24_generated_headers");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.measurement_time(Duration::from_millis(200));
    group.bench_function("catalog_header_review", |b| {
        b.iter(|| {
            black_box(
                store
                    .diagnose(&FsBackend, &config, &exclusions, &cancel)
                    .unwrap(),
            )
        });
    });
    group.finish();
}

criterion_group!(benches, diagnostics);
criterion_main!(benches);
