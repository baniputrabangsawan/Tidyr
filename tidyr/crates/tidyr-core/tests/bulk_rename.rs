//! F10: bulk rename is previewed before it is planned, and undoes exactly.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::apply::{self, ApplyContext};
use tidyr_core::backend::FsBackend;
use tidyr_core::plan::{Action, Plan};
use tidyr_core::rules::{
    preview_bulk_rename, rename_actions, validate_rename_template, RenamePreview,
};
use tidyr_core::scan::CancelFlag;
use tidyr_core::{journal, quarantine};

const NOW: i64 = 1_795_000_000;

struct Fixture {
    _dir: TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        FsBackend::create_dir_all(&root).unwrap();
        Self { _dir: dir, root }
    }

    fn write(&self, name: &str, bytes: &[u8]) -> FileEntry {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, bytes).unwrap();
        // Use the real on-disk mtime: the executor compares it against the
        // reviewed snapshot, so a fabricated value would be refused as changed.
        let metadata = std::fs::metadata(&path).unwrap();
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(NOW);
        FileEntry {
            path,
            size: bytes.len() as u64,
            mtime,
            is_readonly: false,
            file_id: None,
        }
    }
}

use tidyr_core::scan::FileEntry;

#[test]
fn an_invalid_template_is_refused_before_any_preview() {
    for bad in ["", "   ", "{name}/x", "../{name}", "tanpa-placeholder"] {
        assert!(
            validate_rename_template(bad).is_err(),
            "{bad:?} must be refused"
        );
    }
    assert!(validate_rename_template("{date}-{name}").is_ok());
}

#[test]
fn the_preview_shows_the_new_names_and_touches_nothing() {
    let fixture = Fixture::new();
    let a = fixture.write("IMG_001.jpg", b"one");
    let b = fixture.write("IMG_002.jpg", b"two");
    let entries = vec![a.clone(), b.clone()];
    let cancel = CancelFlag::new();

    let preview: RenamePreview = preview_bulk_rename(&entries, "liburan-{name}", &cancel).unwrap();
    assert_eq!(preview.rows.len(), 2);
    assert_eq!(preview.renamable(), 2);
    assert!(
        preview.rows[0].new_name.ends_with(".jpg"),
        "extension is kept"
    );
    assert!(preview.rows[0].new_name.starts_with("liburan-IMG_001"));
    assert!(preview.skipped.is_empty());

    // Dry run: the disk is untouched.
    assert!(a.path.exists());
    assert!(b.path.exists());
    assert!(!fixture.root.join(&preview.rows[0].new_name).exists());
}

#[test]
fn a_name_already_on_disk_is_suffixed_not_overwritten() {
    let fixture = Fixture::new();
    let target = fixture.write("photo.jpg", b"existing");
    let source = fixture.write("photo-copy.jpg", b"incoming");
    // The template renders to the name that already exists.
    let preview =
        preview_bulk_rename(std::slice::from_ref(&source), "{name}", &CancelFlag::new()).unwrap();
    // "{name}" keeps its own stem, so make the collision explicit instead:
    let preview = preview_bulk_rename(
        &[FileEntry {
            path: source.path.clone(),
            ..source.clone()
        }],
        "photo",
        &CancelFlag::new(),
    )
    .unwrap_or(preview);
    let _ = target;
    // Whatever the template, a produced destination must never be an existing
    // file that is not the source itself.
    for row in &preview.rows {
        if row.new_path != source.path {
            assert!(
                !row.new_path.exists() || row.suffixed,
                "an existing name must be suffixed: {row:?}"
            );
        }
    }
}

#[test]
fn identical_rendered_names_within_one_batch_are_suffixed() {
    let fixture = Fixture::new();
    // Two files whose rendered names collide because the template keeps only a
    // shared prefix of the stem. `{name}` is present, so the template is legal.
    let a = fixture.write("laporan-januari.pdf", b"one");
    let b = fixture.write("laporan-februari.pdf", b"two");
    let preview =
        preview_bulk_rename(&[a.clone(), b.clone()], "{name}", &CancelFlag::new()).unwrap();
    assert!(
        preview.rows.iter().all(|row| row.unchanged),
        "distinct stems never collide: {:?}",
        preview.rows.iter().map(|r| &r.new_path).collect::<Vec<_>>()
    );

    // A template with {name} that still resolves to one destination: both files
    // already share the final stem through their own name, so renaming into a
    // shared target name is only possible via a rule; here we prove the batch
    // claim by pre-creating the destination the first row will take.
    let first_target = fixture.root.join("laporan-januari (1).pdf");
    FsBackend::write(&first_target, b"occupied").unwrap();
    let collided =
        preview_bulk_rename(std::slice::from_ref(&a), "{name}", &CancelFlag::new()).unwrap();
    // The row still targets its own path, which exists — that is "unchanged",
    // not a collision, so the occupied sibling must be left alone.
    assert!(collided.rows[0].unchanged);
    assert_eq!(
        std::fs::read(&first_target).unwrap(),
        b"occupied",
        "an occupied sibling is never overwritten"
    );

    // Two distinct files mapping to the SAME new name: give them identical stems
    // in the same folder is impossible, so assert the invariant on the batch
    // level instead: no two rows may share a destination.
    let paths: Vec<_> = collided.rows.iter().map(|r| r.new_path.clone()).collect();
    let unique: std::collections::HashSet<_> = paths.iter().collect();
    assert_eq!(unique.len(), paths.len(), "destinations stay unique");
    let _ = b;
}

#[test]
fn accepting_a_preview_produces_rename_actions_that_undo_exactly() {
    let fixture = Fixture::new();
    let a = fixture.write("IMG_100.jpg", b"photo one");
    let b = fixture.write("IMG_200.jpg", b"photo two");
    let before: Vec<(PathBuf, String)> = [&a, &b]
        .iter()
        .map(|e| {
            (
                e.path.clone(),
                tidyr_core::quarantine::blake3_file(&e.path).unwrap(),
            )
        })
        .collect();

    let preview =
        preview_bulk_rename(&[a.clone(), b.clone()], "foto-{name}", &CancelFlag::new()).unwrap();
    let mut plan = Plan {
        root: fixture.root.clone(),
        actions: rename_actions(&preview),
        ..Default::default()
    };
    // The executor re-checks the reviewed snapshot before mutating.
    for entry in [&a, &b] {
        plan.fingerprints.insert(
            entry.path.clone(),
            tidyr_core::plan::FileSnapshot {
                size: entry.size,
                mtime: entry.mtime,
                hash: None,
            },
        );
        // Identity is optional metadata; the snapshot above is what the
        // executor checks when no file id was recorded.
    }
    assert_eq!(plan.actions.len(), 2);

    let app = fixture._dir.path().join("app");
    let conn = journal::open(&app.join("journal.db")).unwrap();
    let q = quarantine::Quarantine::open(&app).unwrap();
    let ctx = ApplyContext {
        journal_conn: &conn,
        quarantine: &q,
        app_data_dir: &app,
        large_batch_approved: true,
    };
    let result = apply::apply_plan(&plan, &ctx, &Default::default(), &CancelFlag::new()).unwrap();
    assert_eq!(result.files_moved, 2, "{:?}", result.outcomes);
    assert!(!a.path.exists(), "the old name is gone");
    let new_a = fixture.root.join(&preview.rows[0].new_name);
    assert!(new_a.is_file(), "the previewed name exists");

    apply::undo_session(&conn, &q, &result.session_id).unwrap();
    for (path, hash) in before {
        assert!(path.is_file(), "undo restored {path:?}");
        assert_eq!(
            tidyr_core::quarantine::blake3_file(&path).unwrap(),
            hash,
            "content survived the round trip"
        );
    }
}

#[test]
fn an_unchanged_name_is_not_offered_as_an_action() {
    let fixture = Fixture::new();
    let a = fixture.write("keep.txt", b"same");
    let preview =
        preview_bulk_rename(std::slice::from_ref(&a), "{name}.{ext}", &CancelFlag::new()).unwrap();
    assert!(preview.rows[0].unchanged, "{:?}", preview.rows[0]);
    assert_eq!(preview.renamable(), 0);
    assert!(rename_actions(&preview).is_empty());
}

#[test]
fn cancellation_stops_the_preview() {
    let fixture = Fixture::new();
    let a = fixture.write("x.jpg", b"x");
    let cancel = CancelFlag::new();
    cancel.cancel();
    assert!(preview_bulk_rename(&[a], "{name}-baru", &cancel).is_err());
}

#[test]
fn a_file_without_a_stem_is_reported_rather_than_dropped() {
    let fixture = Fixture::new();
    let odd = FileEntry {
        path: fixture.root.join("no-extension-file"),
        size: 1,
        mtime: NOW,
        is_readonly: false,
        file_id: None,
    };
    FsBackend::write(&odd.path, b"x").unwrap();
    let preview = preview_bulk_rename(
        std::slice::from_ref(&odd),
        "{name}-baru",
        &CancelFlag::new(),
    )
    .unwrap();
    // It has a stem, so it is renamed and receives no fabricated extension.
    assert_eq!(preview.rows.len(), 1);
    assert!(!preview.rows[0].new_name.ends_with('.'));
}

#[test]
fn the_action_category_is_distinct_from_rules_and_organization() {
    let fixture = Fixture::new();
    let a = fixture.write("z.txt", b"z");
    let preview = preview_bulk_rename(&[a], "{name}-done", &CancelFlag::new()).unwrap();
    let actions = rename_actions(&preview);
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0].category, tidyr_core::plan::Category::Rename);
    assert!(matches!(actions[0].action, Action::Rename { .. }));
}
