//! F6: per-category storage totals come from the scan rows, not a second pass.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::{PlanStore, ScanCounts};
use tidyr_core::classify::FileCategory;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

const NOW: i64 = 1_795_000_000;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    store: PlanStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        FsBackend::create_dir_all(&root).unwrap();
        let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
        Self {
            _dir: dir,
            root,
            store,
        }
    }

    fn write(&self, name: &str, bytes: usize) -> PathBuf {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, vec![b'q'; bytes]).unwrap();
        path
    }

    fn scan(&self) -> ScanCounts {
        let source = SourceId::from(self.root.clone());
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap()
    }

    fn build(&self) {
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }
}

fn usage(fixture: &Fixture, category: FileCategory) -> (u64, u64) {
    fixture
        .store
        .category_usage()
        .unwrap()
        .into_iter()
        .find(|row| row.category == category)
        .map(|row| (row.files, row.bytes))
        .unwrap_or((0, 0))
}

#[test]
fn totals_match_the_written_files_exactly() {
    let fixture = Fixture::new();
    fixture.write("a.pdf", 1_000);
    fixture.write("b.docx", 2_000);
    fixture.write("photo.jpg", 5_000);
    fixture.write("clip.mp4", 7_000);
    fixture.write("song.mp3", 300);
    fixture.write("pack.zip", 900);
    fixture.write("setup.exe", 4_000);
    fixture.write("notes.weird", 11);
    fixture.scan();

    assert_eq!(usage(&fixture, FileCategory::Dokumen), (2, 3_000));
    assert_eq!(usage(&fixture, FileCategory::Gambar), (1, 5_000));
    assert_eq!(usage(&fixture, FileCategory::Video), (1, 7_000));
    assert_eq!(usage(&fixture, FileCategory::Audio), (1, 300));
    assert_eq!(usage(&fixture, FileCategory::Arsip), (1, 900));
    assert_eq!(usage(&fixture, FileCategory::Installer), (1, 4_000));
    assert_eq!(usage(&fixture, FileCategory::Lainnya), (1, 11));

    let total: u64 = fixture
        .store
        .category_usage()
        .unwrap()
        .iter()
        .map(|row| row.bytes)
        .sum();
    assert_eq!(
        total,
        1_000 + 2_000 + 5_000 + 7_000 + 300 + 900 + 4_000 + 11
    );
}

#[test]
fn categories_are_ordered_by_size_and_empty_ones_are_omitted() {
    let fixture = Fixture::new();
    fixture.write("small.txt", 10);
    fixture.write("big.mp4", 90_000);
    fixture.write("mid.jpg", 400);
    fixture.scan();

    let rows = fixture.store.category_usage().unwrap();
    assert_eq!(rows.len(), 3, "empty categories produce no card: {rows:?}");
    let sizes: Vec<u64> = rows.iter().map(|row| row.bytes).collect();
    let mut sorted = sizes.clone();
    sorted.sort_unstable_by(|a, b| b.cmp(a));
    assert_eq!(sizes, sorted, "largest category first");
    assert_eq!(rows[0].category, FileCategory::Video);
}

#[test]
fn the_summary_does_not_change_when_a_plan_disables_actions() {
    let fixture = Fixture::new();
    let payload = vec![b'z'; 5_000];
    FsBackend::write(fixture.root.join("dup-a.pdf"), &payload).unwrap();
    FsBackend::write(fixture.root.join("dup-b.pdf"), &payload).unwrap();
    fixture.scan();
    fixture.build();

    let before = fixture.store.category_usage().unwrap();
    let reclaimable = fixture.store.reclaimable_bytes().unwrap();
    assert_eq!(reclaimable, 5_000, "one copy is reclaimable");

    fixture
        .store
        .set_all_enabled(Some(tidyr_core::plan::Category::Duplikat), false)
        .unwrap();
    let after = fixture.store.category_usage().unwrap();
    assert_eq!(
        before, after,
        "storage totals describe the disk, not the current selection"
    );
    assert_eq!(
        fixture.store.reclaimable_bytes().unwrap(),
        0,
        "with nothing selected, nothing is reclaimable"
    );
}

#[test]
fn subdirectories_are_included_without_a_second_traversal() {
    let fixture = Fixture::new();
    fixture.write("top.pdf", 100);
    fixture.write("nested/deep/inner.pdf", 250);
    fixture.write("nested/photo.png", 400);
    fixture.scan();

    assert_eq!(usage(&fixture, FileCategory::Dokumen), (2, 350));
    assert_eq!(usage(&fixture, FileCategory::Gambar), (1, 400));
}

#[test]
fn an_empty_catalog_reports_no_categories() {
    let fixture = Fixture::new();
    fixture.scan();
    assert!(fixture.store.category_usage().unwrap().is_empty());
}
