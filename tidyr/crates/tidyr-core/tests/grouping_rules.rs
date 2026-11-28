//! F13/F14/F15: WhatsApp and photo grouping reuse the shared rule engine, and
//! optional byte verification never invents a duplicate.
use std::path::PathBuf;

use tempfile::TempDir;
use tidyr_core::backend::{FsBackend, ListingRoot};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::plan::Category;
use tidyr_core::rules::{
    photo_grouping_preset, whatsapp_layout, whatsapp_preset, LargeOldReviewConfig, OrganizeMode,
    RuleAction, RuleSet, RulesConfig, VerifyPolicy,
};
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

    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.root.join(name);
        if let Some(parent) = path.parent() {
            FsBackend::create_dir_all(parent).unwrap();
        }
        FsBackend::write(&path, bytes).unwrap();
        path
    }

    fn build(&self, rules: &RuleSet) {
        let source = SourceId::from(self.root.clone());
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &CancelFlag::new(),
            )
            .unwrap();
        self.store
            .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
            .unwrap();
        self.store
            .build_plan_with_rules(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                &LargeOldReviewConfig::default(),
                rules,
                NOW,
                &CancelFlag::new(),
            )
            .unwrap();
    }

    fn rule_destinations(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self
                .store
                .page_filtered(after, 128, Some(Category::Rules))
                .unwrap();
            for action in &page.plan.actions {
                if let tidyr_core::plan::Action::Move { to, .. } = &action.action {
                    out.push(to.to_string_lossy().into_owned());
                }
            }
            match page.next {
                Some(next) => after = next,
                None => break,
            }
        }
        out.sort();
        out
    }
}

// --- F13 -------------------------------------------------------------------

#[test]
fn whatsapp_layout_reads_only_path_segments() {
    assert_eq!(
        whatsapp_layout("Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Images/Sent"),
        Some(("image", true))
    );
    assert_eq!(
        whatsapp_layout("WhatsApp/Media/WhatsApp Video"),
        Some(("video", false))
    );
    assert_eq!(
        whatsapp_layout("WhatsApp/Media/WhatsApp Audio"),
        Some(("audio", false))
    );
    assert_eq!(
        whatsapp_layout("WhatsApp/Media/WhatsApp Voice Notes"),
        Some(("voice", false))
    );
    // Not a WhatsApp media tree.
    assert_eq!(whatsapp_layout("Downloads"), None);
    assert_eq!(whatsapp_layout("WhatsApp"), None);
}

#[test]
fn the_whatsapp_preset_splits_by_media_type() {
    let fixture = Fixture::new();
    let image = fixture.write(
        "Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Images/IMG-1.jpg",
        b"image bytes",
    );
    let video = fixture.write(
        "Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Video/VID-1.mp4",
        b"video bytes",
    );
    let audio = fixture.write(
        "Android/media/com.whatsapp/WhatsApp/Media/WhatsApp Audio/AUD-1.opus",
        b"audio bytes",
    );
    fixture.write("Dokumen/notes.pdf", b"unrelated");

    let preset = whatsapp_preset("wa", "WhatsApp");
    preset.validate().unwrap();
    fixture.build(&preset.rule_set());

    let destinations = fixture.rule_destinations();
    assert!(
        destinations.iter().any(|to| to.contains("WhatsApp/Gambar")),
        "images are grouped: {destinations:?}"
    );
    assert!(
        destinations.iter().any(|to| to.contains("WhatsApp/Video")),
        "video is grouped: {destinations:?}"
    );
    assert!(
        destinations.iter().any(|to| to.contains("WhatsApp/Audio")),
        "audio is grouped: {destinations:?}"
    );
    assert!(
        !destinations.iter().any(|to| to.contains("notes.pdf")),
        "a document outside WhatsApp is untouched"
    );
    // Everything still exists at plan time: a preset only proposes.
    for path in [image, video, audio] {
        assert!(path.is_file());
    }
}

#[test]
fn no_whatsapp_rule_claims_a_message_was_received() {
    let preset = whatsapp_preset("wa", "WhatsApp");
    for rule in &preset.rules {
        assert!(
            !rule.reason_text().to_lowercase().contains("diterima"),
            "must not claim receipt: {:?}",
            rule.reason_text()
        );
    }
}

// --- F14 -------------------------------------------------------------------

#[test]
fn the_photo_preset_separates_screenshots_into_their_own_folder() {
    let fixture = Fixture::new();
    fixture.write("Pictures/Screenshot_2024-05-01.png", b"shot");
    fixture.write("Pictures/IMG_20240501.jpg", b"camera");
    let preset = photo_grouping_preset("photo", "Foto");
    preset.validate().unwrap();
    fixture.build(&preset.rule_set());

    let destinations = fixture.rule_destinations();
    assert!(
        destinations
            .iter()
            .any(|to| to.contains("Gambar/Screenshot")),
        "screenshots are grouped: {destinations:?}"
    );
}

#[test]
fn the_photo_preset_only_targets_images() {
    let preset = photo_grouping_preset("photo", "Foto");
    for rule in &preset.rules {
        assert_eq!(
            rule.condition.category,
            Some(tidyr_core::classify::FileCategory::Gambar),
            "a photo rule must not touch documents: {rule:?}"
        );
        assert!(matches!(
            rule.action,
            RuleAction::Move { .. } | RuleAction::Rename { .. }
        ));
    }
}

// --- F15 -------------------------------------------------------------------

#[test]
fn verification_is_off_by_default_and_compares_nothing() {
    let fixture = Fixture::new();
    fixture.write("a.txt", b"same");
    fixture.write("b.txt", b"same");
    let source = SourceId::from(fixture.root.clone());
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
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();

    let policy = VerifyPolicy::default();
    assert!(!policy.is_enabled());
    let compared = fixture
        .store
        .verify_duplicate_groups(&FsBackend, &policy, &CancelFlag::new())
        .unwrap();
    assert_eq!(compared, 0, "off means no reads");
}

#[test]
fn enabling_verification_confirms_real_duplicate_pairs() {
    let fixture = Fixture::new();
    fixture.write("a.txt", b"identical content");
    fixture.write("b.txt", b"identical content");
    fixture.write("c.txt", b"identical content");
    fixture.write("unique.txt", b"different content");
    let source = SourceId::from(fixture.root.clone());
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
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();

    let policy = VerifyPolicy {
        compare_dedupe_candidates: true,
    };
    let compared = fixture
        .store
        .verify_duplicate_groups(&FsBackend, &policy, &CancelFlag::new())
        .unwrap();
    // One group of three members compares the first against the other two.
    assert_eq!(compared, 2, "each extra member is compared once");
}

#[test]
fn a_group_whose_bytes_disagree_is_refused_not_planned() {
    let fixture = Fixture::new();
    // A REAL group first: identical bytes, so dedupe produces a group.
    let a = fixture.write("a.txt", b"identical group bytes");
    let b = fixture.write("b.txt", b"identical group bytes");
    let source = SourceId::from(fixture.root.clone());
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
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();
    let groups: usize = fixture
        .store
        .connection()
        .query_row("SELECT count(*) FROM scan_groups", [], |r| r.get(0))
        .unwrap();
    assert_eq!(groups, 1, "the fixture really is one duplicate group");

    // Now corrupt the second file's CONTENT while keeping its recorded hash, so
    // the hash still says "duplicate" but the bytes disagree. This is the only
    // situation byte verification exists to catch.
    let same_size = std::fs::read(&b).unwrap().len();
    FsBackend::write(&b, vec![b'Z'; same_size]).unwrap();

    let policy = VerifyPolicy {
        compare_dedupe_candidates: true,
    };
    let result = fixture
        .store
        .verify_duplicate_groups(&FsBackend, &policy, &CancelFlag::new());
    assert!(
        result.is_err(),
        "disagreeing bytes must be refused: {result:?}"
    );
    assert!(
        result.unwrap_err().to_string().contains("disagree"),
        "the error names the reason"
    );
    // Refusal is not a mutation: both files keep their current bytes.
    assert_eq!(std::fs::read(&a).unwrap(), b"identical group bytes");
    assert_eq!(std::fs::read(&b).unwrap(), vec![b'Z'; same_size]);
}

#[test]
fn verification_can_be_cancelled_mid_comparison() {
    let fixture = Fixture::new();
    let big = vec![b'x'; 256 * 1024];
    fixture.write("a.bin", &big);
    fixture.write("b.bin", &big);
    let source = SourceId::from(fixture.root.clone());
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
    fixture
        .store
        .dedupe(&FsBackend, &CancelFlag::new(), &|_, _| {})
        .unwrap();

    let cancel = CancelFlag::new();
    cancel.cancel();
    let result = fixture.store.verify_duplicate_groups(
        &FsBackend,
        &VerifyPolicy {
            compare_dedupe_candidates: true,
        },
        &cancel,
    );
    assert!(result.is_err(), "a cancelled verification stops");
}
