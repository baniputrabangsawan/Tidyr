//! F9: presets are editable copies of the shared rule set, never a second engine.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::Category;
use tidyr_core::rules::{
    builtin_presets, OrganizeMode, PresetLibrary, RulePreset, RuleSet, RulesConfig,
};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::source::SourceId;

const NOW: i64 = 1_795_000_000;

#[test]
fn every_builtin_preset_is_valid_and_distinct() {
    let presets = builtin_presets();
    assert_eq!(presets.len(), 4, "Downloads, Photos, Study, Work");
    let mut ids = std::collections::HashSet::new();
    for preset in &presets {
        preset.validate().unwrap();
        assert!(preset.built_in, "{} ships as a built-in", preset.id);
        assert!(!preset.rules.is_empty(), "{} has rules", preset.id);
        assert!(ids.insert(preset.id.clone()), "ids are unique");
        // Every built-in rule must be a reversible action.
        preset.rule_set().validate().unwrap();
    }
}

#[test]
fn builtins_are_fresh_each_call_so_editing_one_cannot_leak() {
    let mut first = builtin_presets();
    first[0].rules.clear();
    first[0].name = "diubah".to_string();
    let second = builtin_presets();
    assert!(
        !second[0].rules.is_empty(),
        "a caller's edit must not affect the next call"
    );
    assert_ne!(second[0].name, "diubah");
}

#[test]
fn duplicating_produces_an_independent_editable_copy() {
    let original = builtin_presets().remove(0);
    let copy = original.duplicate("unduhan-saya", "Unduhan saya").unwrap();

    assert!(!copy.built_in, "a copy is user-owned");
    assert_eq!(copy.id, "unduhan-saya");
    assert_eq!(copy.rules.len(), original.rules.len());
    assert!(
        copy.rules
            .iter()
            .all(|rule| rule.id.starts_with("unduhan-saya-")),
        "rule ids are namespaced so two presets never share one: {:?}",
        copy.rules.iter().map(|r| &r.id).collect::<Vec<_>>()
    );
    assert_ne!(copy.rules[0].id, original.rules[0].id);

    copy.validate().unwrap();
}

#[test]
fn a_copy_can_be_edited_and_saved_without_touching_the_builtin() {
    let mut library = PresetLibrary::default();
    let copy = builtin_presets()
        .remove(2)
        .duplicate("kuliah-saya", "Kuliah saya")
        .unwrap();
    library.save(copy.clone()).unwrap();
    assert_eq!(library.presets.len(), 1);

    // Edit: change the destination, then save over the same id.
    let mut edited = library.presets[0].clone();
    edited.name = "Kuliah 2026".to_string();
    library.save(edited.clone()).unwrap();
    assert_eq!(library.presets.len(), 1, "save replaces, never duplicates");
    assert_eq!(library.presets[0].name, "Kuliah 2026");

    // The shipped preset still exists unchanged.
    let shipped = builtin_presets()
        .into_iter()
        .find(|p| p.id == "kuliah")
        .unwrap();
    assert_eq!(shipped.name, "Kuliah");
    assert_eq!(library.presets[0].rules.len(), shipped.rules.len());
}

#[test]
fn the_library_refuses_builtin_ids_and_builtin_flags() {
    let mut library = PresetLibrary::default();

    let mut shadow = builtin_presets().remove(0);
    shadow.built_in = false;
    let error = library.save(shadow).unwrap_err();
    assert!(
        error.to_string().contains("reserved"),
        "a shipped id cannot be shadowed: {error}"
    );

    let mut flagged = builtin_presets()
        .remove(1)
        .duplicate("foto-saya", "Foto saya")
        .unwrap();
    flagged.built_in = true;
    assert!(
        library.save(flagged).is_err(),
        "a library stores only user presets"
    );

    assert!(library.presets.is_empty(), "nothing was stored");
}

#[test]
fn removal_reports_whether_something_was_removed() {
    let mut library = PresetLibrary::default();
    library
        .save(builtin_presets().remove(0).duplicate("a", "A").unwrap())
        .unwrap();
    assert!(library.remove("a"));
    assert!(!library.remove("a"), "second removal is a no-op");
    assert!(
        !library.remove("unduhan"),
        "built-ins are not in the library"
    );
}

#[test]
fn all_lists_builtins_then_user_presets() {
    let mut library = PresetLibrary::default();
    library
        .save(
            builtin_presets()
                .remove(0)
                .duplicate("mine", "Milik saya")
                .unwrap(),
        )
        .unwrap();
    let all = library.all();
    assert_eq!(all.len(), builtin_presets().len() + 1);
    assert!(all[..4].iter().all(|p| p.built_in), "built-ins come first");
    assert_eq!(all.last().unwrap().id, "mine");
}

#[test]
fn an_invalid_preset_is_rejected_before_it_can_reach_a_plan() {
    let mut library = PresetLibrary::default();
    let mut bad = builtin_presets()
        .remove(0)
        .duplicate("rusak", "Rusak")
        .unwrap();
    // A destination that escapes the scan root must be refused.
    bad.rules[0].action = tidyr_core::rules::RuleAction::Move {
        dest: "../keluar".to_string(),
    };
    assert!(bad.validate().is_err());
    assert!(library.save(bad).is_err());
    assert!(library.presets.is_empty());
}

#[test]
fn a_saved_preset_actually_moves_files_through_the_shared_executor() {
    let dir = tempfile::tempdir().unwrap();
    let root: PathBuf = dir.path().join("files");
    FsBackend::create_dir_all(&root).unwrap();
    FsBackend::write(root.join("setup.exe"), b"installer bytes").unwrap();
    FsBackend::write(root.join("notes.txt"), b"unrelated").unwrap();

    let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
    let source = SourceId::from(root.clone());
    store
        .scan(
            &FsBackend,
            ListingRoot::Directory(&source),
            &[],
            &ScanProgress::default(),
            &CancelFlag::new(),
        )
        .unwrap();
    store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();

    // Use the shipped Downloads preset as the rule set.
    let preset: RulePreset = builtin_presets()
        .into_iter()
        .find(|p| p.id == "unduhan")
        .unwrap();
    store
        .build_plan_with_rules(
            &root,
            OrganizeMode::ByType,
            &RulesConfig::default(),
            &KeeperConfig::default(),
            &tidyr_core::rules::LargeOldReviewConfig::default(),
            &preset.rule_set(),
            NOW,
            &CancelFlag::new(),
        )
        .unwrap();

    let page = store.page_filtered(0, 128, Some(Category::Rules)).unwrap();
    let moves: Vec<String> = page
        .plan
        .actions
        .iter()
        .filter_map(|a| match &a.action {
            tidyr_core::plan::Action::Move { to, .. } => Some(to.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    assert!(
        moves.iter().any(|to| to.contains("Installer lama")),
        "the preset's installer rule produced a move: {moves:?}"
    );
    let _ = RuleSet::default();
    let _: TempDir = dir;
}
