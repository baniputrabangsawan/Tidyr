use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use tidyr_core::backend::{FileBackend, FsBackend};
use tidyr_core::plan::{Action, Category, FileSnapshot, Plan, PlanAction};
use tidyr_core::scan::CancelFlag;
use tidyr_core::source::SourceId;
use tidyr_core::{apply, journal, quarantine};

fn archive(c: &mut Criterion) {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("files");
    let app = fixture.path().join("app");
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("old-report.txt");
    std::fs::write(&source, vec![b'x'; 128 * 1024]).unwrap();
    let entry = FsBackend.metadata(&SourceId::from(source.clone())).unwrap();
    let mut plan = Plan {
        root: root.clone(),
        roots: vec![root.clone()],
        actions: vec![PlanAction {
            id: "archive-benchmark".into(),
            action: Action::Archive {
                from: source.clone(),
                to: root.join("Arsip ZIP/old-report.txt.zip"),
            },
            category: Category::Archive,
            reason: String::new(),
            bytes_affected: entry.file.size,
            enabled: true,
            group_id: None,
        }],
        ..Default::default()
    };
    plan.fingerprints.insert(
        source.clone(),
        FileSnapshot {
            size: entry.file.size,
            mtime: entry.file.mtime,
            hash: None,
        },
    );
    if let Some(identity) = entry.file.file_id {
        plan.file_ids.insert(source, identity);
    }
    std::fs::create_dir_all(&app).unwrap();
    let conn = journal::open(&app.join("journal.db")).unwrap();
    let quarantine = quarantine::Quarantine::open(&app).unwrap();
    let context = apply::ApplyContext {
        journal_conn: &conn,
        quarantine: &quarantine,
        app_data_dir: &app,
        large_batch_approved: false,
    };
    let cancel = CancelFlag::new();
    let mut group = c.benchmark_group("archive_one_128kib_text");
    group.sample_size(10);
    group.warm_up_time(Duration::from_millis(100));
    group.measurement_time(Duration::from_millis(200));
    group.bench_function("deflate_verify_quarantine_undo", |b| {
        b.iter(|| {
            let result =
                apply::apply_plan(&plan, &context, &apply::ApplyProgress::default(), &cancel)
                    .unwrap();
            assert_eq!(result.files_quarantined, 1, "{:?}", result.outcomes);
            let undone = apply::undo_session(&conn, &quarantine, &result.session_id).unwrap();
            assert!(
                undone
                    .iter()
                    .all(|item| item.status == apply::ActionStatus::Done),
                "{undone:?}"
            );
            black_box(result);
        });
    });
    group.finish();
}

criterion_group!(benches, archive);
criterion_main!(benches);
