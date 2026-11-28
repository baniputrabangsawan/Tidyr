//! F3: folder prefixes and glob patterns exclude files from the real scan.
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::rules::{glob_matches, ExclusionRule, Exclusions};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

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

    fn write(&self, name: &str, bytes: &[u8]) {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(path, bytes).unwrap();
    }

    fn scan(&self, exclusions: &Exclusions) -> tidyr_core::catalog::ScanCounts {
        let source = SourceId::from(self.root.clone());
        self.store
            .scan_with_exclusions(
                &FsBackend,
                ListingRoot::Directory(&source),
                exclusions,
                &ScanProgress::default(),
                &CancelFlag::new(),
                &|_| true,
            )
            .unwrap()
    }

    fn scanned_paths(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self.store.entries_page(after, 128).unwrap();
            let empty = page.items.is_empty();
            for member in &page.items {
                out.push(member.file.path.to_string_lossy().into_owned());
            }
            match page.next {
                Some(next) if !empty => after = next,
                _ => break,
            }
        }
        out.sort();
        out
    }
}

#[test]
fn glob_matching_handles_segments_and_wildcards() {
    // `*` never crosses a segment boundary.
    assert!(glob_matches("*.tmp", "note.tmp"));
    assert!(!glob_matches("*.tmp", "sub/note.tmp"));
    // `**` spans segments.
    assert!(glob_matches("Photos/**", "Photos/2024/a.jpg"));
    assert!(glob_matches("**/*.tmp", "a/b/c/x.tmp"));
    // `?` matches exactly one character.
    assert!(glob_matches("img-?.png", "img-7.png"));
    assert!(!glob_matches("img-?.png", "img-77.png"));
    // Literals are exact.
    assert!(!glob_matches("Dokumen/*.pdf", "Dokumen/a.txt"));
}

#[test]
fn dangerous_or_empty_patterns_are_rejected() {
    for pattern in ["", "   ", "*", "**", "../outside", "a/../b"] {
        let rule = ExclusionRule::Glob {
            pattern: pattern.to_string(),
        };
        assert!(rule.validate().is_err(), "{pattern:?} must be rejected");
    }
    assert!(ExclusionRule::Folder {
        path: PathBuf::new()
    }
    .validate()
    .is_err());
    assert!(ExclusionRule::Glob {
        pattern: "*.tmp".into()
    }
    .validate()
    .is_ok());
}

fn glob(pattern: &str) -> ExclusionRule {
    ExclusionRule::Glob {
        pattern: pattern.to_string(),
    }
}

#[test]
fn a_glob_excludes_matching_files_but_keeps_the_rest() {
    let fixture = Fixture::new();
    fixture.write("keep.txt", b"keep");
    fixture.write("cache.tmp", b"junk");
    fixture.write("sub/also.tmp", b"junk");
    fixture.write("sub/deep/keep2.txt", b"keep");
    let exclusions = Exclusions {
        rules: vec![glob("*.tmp")],
    };
    fixture.scan(&exclusions);

    let paths = fixture.scanned_paths();
    assert!(
        paths.iter().all(|path| !path.ends_with(".tmp")),
        "a bare glob matches the file name at any depth: {paths:?}"
    );
    assert_eq!(paths.len(), 2, "unrelated files stay: {paths:?}");
}

#[test]
fn a_folder_prefix_and_a_glob_compose() {
    let fixture = Fixture::new();
    fixture.write("keep.txt", b"keep");
    fixture.write("Photos/2024/a.jpg", b"photo");
    fixture.write("Photos/2025/b.jpg", b"photo");
    fixture.write("Docs/x.pdf", b"pdf");
    let excluded_folder = fixture.root.join("Docs");
    let exclusions = Exclusions {
        rules: vec![
            ExclusionRule::Folder {
                path: excluded_folder.clone(),
            },
            glob("Photos/2024/**"),
        ],
    };
    fixture.scan(&exclusions);

    let paths = fixture.scanned_paths();
    assert!(paths.iter().any(|path| path.ends_with("keep.txt")));
    assert!(
        paths.iter().any(|path| path.ends_with("Photos/2025/b.jpg")),
        "the sibling year is not excluded: {paths:?}"
    );
    assert!(
        paths.iter().all(|path| !path.contains("Photos/2024")),
        "the glob subtree is excluded: {paths:?}"
    );
    assert!(
        paths.iter().all(|path| !path.ends_with("x.pdf")),
        "the folder prefix still excludes its subtree"
    );
}

#[test]
fn exclusions_are_deterministic_across_repeated_scans() {
    let fixture = Fixture::new();
    for i in 0..20 {
        fixture.write(&format!("keep{i}.txt"), b"keep");
        fixture.write(&format!("junk{i}.tmp"), b"junk");
    }
    let exclusions = Exclusions {
        rules: vec![glob("*.tmp")],
    };
    let first = fixture.scan(&exclusions);
    let first_paths = fixture.scanned_paths();
    let second = fixture.scan(&exclusions);
    assert_eq!(first.files, second.files);
    assert_eq!(first_paths, fixture.scanned_paths());
    assert_eq!(first.files, 20);
}

#[test]
fn excluded_entries_never_reach_the_plan() {
    let fixture = Fixture::new();
    fixture.write("keep.txt", b"keep");
    fixture.write("hidden-elsewhere/secret.tmp", b"junk");
    let exclusions = Exclusions {
        rules: vec![glob("**/*.tmp")],
    };
    fixture.scan(&exclusions);
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    let root: &Path = &fixture.root;
    fixture
        .store
        .build_plan(
            root,
            tidyr_core::rules::OrganizeMode::ByType,
            &tidyr_core::rules::RulesConfig::default(),
            &tidyr_core::keeper::KeeperConfig::default(),
            1_795_000_000,
            &CancelFlag::new(),
        )
        .unwrap();

    let mut after = 0;
    loop {
        let page = fixture.store.page_filtered(after, 128, None).unwrap();
        for action in &page.plan.actions {
            let target = action
                .action
                .target_path()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            assert!(
                !target.ends_with(".tmp"),
                "an excluded file produced an action: {target}"
            );
        }
        match page.next {
            Some(next) => after = next,
            None => break,
        }
    }
}
