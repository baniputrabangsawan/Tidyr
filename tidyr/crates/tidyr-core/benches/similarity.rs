use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use image::{Rgb, RgbImage};
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::similarity::SimilarityConfig;
use tidyr_core::source::SourceId;

fn similarity(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    std::fs::create_dir(&root).unwrap();
    for index in 0..24 {
        let image = RgbImage::from_fn(90, 80, |x, y| {
            let value = (128.0
                + 45.0 * ((x + index) as f64 / 9.0).sin()
                + 35.0 * (y as f64 / 13.0 + x as f64 / 21.0).cos()) as u8;
            Rgb([value, value, value])
        });
        let extension = ["jpg", "png", "webp"][index as usize % 3];
        image
            .save(root.join(format!("photo-{index:02}.{extension}")))
            .unwrap();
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
    let config = SimilarityConfig { enabled: true };
    let mut group = c.benchmark_group("similarity_24_generated_images");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.measurement_time(Duration::from_millis(200));
    group.bench_function("catalog_decode_index_review", |b| {
        b.iter(|| {
            black_box(
                store
                    .detect_similar_images(&FsBackend, &config, &cancel)
                    .unwrap(),
            )
        });
    });
    group.finish();
}

criterion_group!(benches, similarity);
criterion_main!(benches);
