//! F4: several folders scan into one catalog with shared duplicate detection.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::{Action, Category, Plan};
use tidyr_core::rules::{Exclusions, OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

const NOW: i64 = 1_795_000_000;

struct Fixture {
    _dir: TempDir,
    store: PlanStore,
    roots: Vec<PathBuf>,
}

impl Fixture {
    fn new(names: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let roots: Vec<PathBuf> = names
            .iter()
            .map(|name| {
                let path = dir.path().join(name);
                FsBackend::create_dir_all(&path).unwrap();
                path
            })
            .collect();
        let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
        Self {
            _dir: dir,
            store,
            roots,
        }
    }

    fn write(&self, root: usize, name: &str, bytes: &[u8]) {
        let path = self.roots[root].join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(path, bytes).unwrap();
    }

    fn sources(&self) -> Vec<SourceId> {
        self.roots.iter().cloned().map(SourceId::from).collect()
    }

    fn scan(&self, sources: &[SourceId]) {
        self.store
            .scan_many(
                &FsBackend,
                sources,
                &Exclusions::default(),
                &ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn plan(&self) -> Plan {
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan(
                &self.roots[0],
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
        let mut plan = self.store.page(0, 128).unwrap().plan;
        plan.roots = self.store.roots().unwrap();
        plan
    }
}

#[test]
fn duplicates_across_folders_form_one_group_with_a_keeper() {
    let fixture = Fixture::new(&["downloads", "pictures"]);
    let payload = b"identical bytes across unrelated folders".to_vec();
    fixture.write(0, "report.pdf", &payload);
    fixture.write(1, "report-copy.pdf", &payload);
    fixture.write(0, "unique.txt", b"only here");
    fixture.scan(&fixture.sources());

    let counts = fixture.store.counts().unwrap();
    assert_eq!(counts.files, 3, "both folders were traversed");

    // Group headers are available once the plan is ready, which also proves the
    // shared dedupe stage ran across both roots.
    fixture.plan();
    let groups = fixture.store.groups_page(0, 128).unwrap();
    assert_eq!(groups.items.len(), 1, "one cross-folder duplicate group");
    assert_eq!(groups.items[0].count, 2);
    let members = fixture
        .store
        .members_page(&groups.items[0].id, 0, 128)
        .unwrap();
    let parents: std::collections::HashSet<PathBuf> = members
        .items
        .iter()
        .filter_map(|member| member.file.path.parent().map(Path::to_path_buf))
        .collect();
    assert_eq!(
        parents.len(),
        2,
        "the group spans both folders: {:?}",
        members.items
    );
    assert!(
        members
            .items
            .iter()
            .any(|member| member.id == groups.items[0].keeper),
        "a keeper is chosen for the cross-folder group"
    );
}

use std::path::Path;

#[test]
fn every_root_is_recorded_and_bounds_ownership() {
    let fixture = Fixture::new(&["a", "b"]);
    fixture.write(0, "one.txt", b"first");
    fixture.write(1, "two.txt", b"second");
    fixture.scan(&fixture.sources());

    let roots = fixture.store.roots().unwrap();
    assert_eq!(roots.len(), 2);
    assert!(roots.iter().any(|root| root.ends_with("a")));
    assert!(roots.iter().any(|root| root.ends_with("b")));
    assert!(fixture
        .store
        .owns(&fixture.roots[0].join("one.txt"))
        .unwrap());
    assert!(fixture
        .store
        .owns(&fixture.roots[1].join("two.txt"))
        .unwrap());
    assert!(!fixture
        .store
        .owns(&fixture.roots[0].join("../outside.txt"))
        .unwrap());
}

#[test]
fn nested_or_duplicated_roots_are_refused() {
    let fixture = Fixture::new(&["outer"]);
    FsBackend::create_dir_all(fixture.roots[0].join("inner")).unwrap();
    let outer = SourceId::from(fixture.roots[0].clone());
    let inner = SourceId::from(fixture.roots[0].join("inner"));

    let nested = fixture.store.scan_many(
        &FsBackend,
        &[outer.clone(), inner],
        &Exclusions::default(),
        &ScanProgress::default(),
        &CancelFlag::new(),
    );
    assert!(nested.is_err(), "a nested root would double-count files");

    let twice = fixture.store.scan_many(
        &FsBackend,
        &[outer.clone(), outer],
        &Exclusions::default(),
        &ScanProgress::default(),
        &CancelFlag::new(),
    );
    assert!(
        twice.is_err(),
        "the same folder twice is not a multi-root scan"
    );

    let empty = fixture.store.scan_many(
        &FsBackend,
        &[],
        &Exclusions::default(),
        &ScanProgress::default(),
        &CancelFlag::new(),
    );
    assert!(empty.is_err(), "a scan needs at least one folder");
}

#[test]
fn a_single_root_plan_reports_exactly_that_root() {
    let fixture = Fixture::new(&["only"]);
    fixture.write(0, "x.txt", b"content");
    let source = SourceId::from(fixture.roots[0].clone());
    fixture
        .store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    let roots = fixture.store.roots().unwrap();
    assert_eq!(
        roots.len(),
        1,
        "legacy single-root catalogs still report one root"
    );
    assert!(fixture.store.owns(&fixture.roots[0].join("x.txt")).unwrap());
}

#[test]
fn organizing_uses_each_files_own_root() {
    let fixture = Fixture::new(&["docs", "media"]);
    fixture.write(0, "letter.pdf", b"document bytes");
    fixture.write(1, "clip.mp4", b"video bytes");
    fixture.scan(&fixture.sources());
    let plan = fixture.plan();

    let mut seen = 0;
    let mut after = 0;
    loop {
        let page = fixture.store.page_filtered(after, 128, None).unwrap();
        for action in &page.plan.actions {
            if let Action::Move { from, to } = &action.action {
                let owner = fixture
                    .roots
                    .iter()
                    .find(|root| from.starts_with(root))
                    .unwrap_or_else(|| panic!("{from:?} is outside every root"));
                assert!(
                    to.starts_with(owner),
                    "a file must be organized inside its own root: {from:?} -> {to:?}"
                );
                seen += 1;
            }
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(seen, 2, "one move per file: {:?}", plan.actions);
    assert_eq!(plan.roots.len(), 2);
}

#[test]
fn duplicate_actions_never_span_two_roots_incorrectly() {
    let fixture = Fixture::new(&["one", "two"]);
    let payload = b"same content in two roots".to_vec();
    fixture.write(0, "dup.txt", &payload);
    fixture.write(1, "dup.txt", &payload);
    fixture.scan(&fixture.sources());
    fixture.plan();

    let mut quarantined = 0;
    let mut after = 0;
    loop {
        let page = fixture
            .store
            .page_filtered(after, 128, Some(Category::Duplikat))
            .unwrap();
        for action in &page.plan.actions {
            if let Action::Quarantine { path, .. } = &action.action {
                assert!(
                    fixture.roots.iter().any(|root| path.starts_with(root)),
                    "a quarantine target stays inside a reviewed root: {path:?}"
                );
                quarantined += 1;
            }
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
    assert_eq!(quarantined, 1, "exactly one of the two copies is proposed");
}
