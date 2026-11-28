//! F5: explicit keeper strategies reuse the existing scoring and invariants.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::backend::FsBackend;
use tidyr_core::dedupe::find_duplicates;
use tidyr_core::keeper::{recommend, KeeperConfig, KeeperStrategy};
use tidyr_core::scan::FileEntry;

const NOW: i64 = 1_795_000_000;
const DAY: i64 = 86_400;

struct Fixture {
    _dir: TempDir,
    files: Vec<FileEntry>,
}

/// Two byte-identical files in different folders with controlled mtime/depth.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("messy").join("nested").join("deeper");
    let clean = dir.path().join("arsip");
    FsBackend::create_dir_all(&deep).unwrap();
    FsBackend::create_dir_all(&clean).unwrap();
    let old_path = deep.join("foto (1).jpg");
    let new_path = clean.join("foto.jpg");
    FsBackend::write(&old_path, b"identical photo bytes").unwrap();
    FsBackend::write(&new_path, b"identical photo bytes").unwrap();

    let old = FileEntry {
        path: old_path,
        size: 21,
        mtime: NOW - 400 * DAY,
        is_readonly: false,
        file_id: None,
    };
    let new = FileEntry {
        path: new_path,
        size: 21,
        mtime: NOW - 2 * DAY,
        is_readonly: false,
        file_id: None,
    };
    Fixture {
        _dir: dir,
        files: vec![old, new],
    }
}

fn choose(fixture: &Fixture, config: &KeeperConfig) -> usize {
    let groups = find_duplicates(&fixture.files, None);
    assert_eq!(groups.len(), 1, "the fixture is one duplicate group");
    recommend(&groups[0], config, NOW).unwrap().0
}

#[test]
fn the_default_strategy_is_the_documented_weighted_policy() {
    let fixture = fixture();
    // Weighted scoring adds `age_bonus_per_day` for every day of age and only
    // subtracts a fixed messy-name penalty, so a 400-day-old copy outranks a
    // 2-day-old clean file. This test pins that documented ordering so a
    // future weight change is a deliberate, visible decision.
    let groups = find_duplicates(&fixture.files, None);
    let config = KeeperConfig::default();
    let (keeper, _) = recommend(&groups[0], &config, NOW).unwrap();
    let expected = {
        let old = tidyr_core::keeper::score(&fixture.files[0], &config, NOW);
        let new = tidyr_core::keeper::score(&fixture.files[1], &config, NOW);
        if old >= new {
            0
        } else {
            1
        }
    };
    assert_eq!(
        keeper, expected,
        "weighted scoring decides, not the fixture"
    );
    assert_eq!(keeper, 0, "age dominates a fixed name penalty at 400 days");
}

#[test]
fn oldest_and_newest_pick_by_timestamp() {
    let fixture = fixture();
    let oldest = KeeperConfig {
        strategy: KeeperStrategy::Oldest,
        ..Default::default()
    };
    assert_eq!(choose(&fixture, &oldest), 0, "oldest file is kept");

    let newest = KeeperConfig {
        strategy: KeeperStrategy::Newest,
        ..Default::default()
    };
    assert_eq!(choose(&fixture, &newest), 1, "newest file is kept");
}

#[test]
fn shortest_path_prefers_the_shallow_file() {
    let fixture = fixture();
    let shortest = KeeperConfig {
        strategy: KeeperStrategy::ShortestPath,
        ..Default::default()
    };
    assert_eq!(choose(&fixture, &shortest), 1);
}

#[test]
fn preferred_folder_wins_when_the_user_names_it() {
    let fixture = fixture();
    let preferred = fixture.files[0]
        .path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let config = KeeperConfig {
        strategy: KeeperStrategy::PreferredFolder,
        preferred_folder: Some(preferred),
        ..Default::default()
    };
    assert_eq!(
        choose(&fixture, &config),
        0,
        "the file inside the chosen folder is kept"
    );
}

#[test]
fn preferred_folder_without_a_folder_is_an_error() {
    let fixture = fixture();
    let config = KeeperConfig {
        strategy: KeeperStrategy::PreferredFolder,
        preferred_folder: None,
        ..Default::default()
    };
    let groups = find_duplicates(&fixture.files, None);
    let result = recommend(&groups[0], &config, NOW);
    assert!(
        result.is_err(),
        "an unconfigured preferred folder must not silently rank arbitrarily"
    );
}

#[test]
fn every_strategy_keeps_exactly_one_file_and_never_quarantines_it() {
    let fixture = fixture();
    for strategy in [
        KeeperStrategy::Weighted,
        KeeperStrategy::Oldest,
        KeeperStrategy::Newest,
        KeeperStrategy::ShortestPath,
    ] {
        let config = KeeperConfig {
            strategy,
            ..Default::default()
        };
        let groups = find_duplicates(&fixture.files, None);
        let (keeper, reason) = recommend(&groups[0], &config, NOW).unwrap();
        assert!(keeper < groups[0].files.len());
        assert!(!reason.is_empty(), "every keeper carries a reason");
        tidyr_core::keeper::validate_keepers(&groups, &[keeper]).unwrap();
    }
}

#[test]
fn the_reason_names_the_active_strategy() {
    let fixture = fixture();
    let config = KeeperConfig {
        strategy: KeeperStrategy::Oldest,
        ..Default::default()
    };
    let groups = find_duplicates(&fixture.files, None);
    let (_, reason) = recommend(&groups[0], &config, NOW).unwrap();
    assert!(
        reason.to_lowercase().contains("paling lama"),
        "the badge must explain the chosen strategy, not the default: {reason}"
    );
}

#[test]
fn a_rerun_with_the_same_strategy_does_not_flip_the_keeper() {
    let fixture = fixture();
    let config = KeeperConfig {
        strategy: KeeperStrategy::Newest,
        ..Default::default()
    };
    let first = choose(&fixture, &config);
    for _ in 0..5 {
        assert_eq!(
            choose(&fixture, &config),
            first,
            "the choice is deterministic"
        );
    }
    let _ = PathBuf::new();
}
