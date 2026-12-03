//! Similarity is a separate, bounded review, never an action selection.
//! image/jpeg is enabled only as a dev dependency to generate JPEG fixtures;
//! production JPEG decoding uses the separately bounded streaming decoder.
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use tidyr_core::backend::{
    BackendCapabilities, BackendDestination, BackendEntry, FileBackend, FsBackend, ListingRoot,
    MutationSource, QuarantineReceipt, QuarantineTarget,
};
use tidyr_core::catalog::PlanStore;
use tidyr_core::keeper::KeeperConfig;
use tidyr_core::rules::{OrganizeMode, RulesConfig};
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::similarity::SimilarityConfig;
use tidyr_core::source::{ContentReader, ReadSeek, SourceId};

type Intentions = (Vec<(String, bool)>, Vec<(String, i64)>);

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: PlanStore,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("files");
        std::fs::create_dir(&root).unwrap();
        let store = PlanStore::open(&dir.path().join("cache.db")).unwrap();
        Self {
            _dir: dir,
            root,
            store,
        }
    }

    fn scan(&self) {
        let source = SourceId::from(self.root.clone());
        let cancel = CancelFlag::new();
        self.store
            .scan(
                &FsBackend,
                ListingRoot::Directory(&source),
                &[],
                &ScanProgress::default(),
                &cancel,
            )
            .unwrap();
        self.store.dedupe(&FsBackend, &cancel, &|_, _| {}).unwrap();
        self.store
            .build_plan(
                &self.root,
                OrganizeMode::ByType,
                &RulesConfig::default(),
                &KeeperConfig::default(),
                1_795_737_600,
                &cancel,
            )
            .unwrap();
    }

    #[cfg(feature = "similar-images")]
    fn detect(&self) -> tidyr_core::similarity::SimilaritySummary {
        self.store
            .detect_similar_images(
                &FsBackend,
                &SimilarityConfig { enabled: true },
                &CancelFlag::new(),
            )
            .unwrap()
    }

    fn intentions(&self) -> Intentions {
        let conn = self.store.connection();
        let actions = conn
            .prepare("SELECT action,enabled FROM scan_actions ORDER BY seq")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let groups = conn
            .prepare("SELECT id,keeper FROM scan_groups ORDER BY cursor")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        (actions, groups)
    }
}

// Instrument just the backend seam; no filesystem walk or mutation is permitted
// while detecting. Delegated mutators panic so tests catch accidental actions.
#[derive(Default)]
struct ObservedBackend {
    opens: Arc<AtomicUsize>,
    bytes: Arc<AtomicUsize>,
    change_identity_after_open: bool,
    cancel_on_open: Option<(usize, CancelFlag)>,
}

struct ObservedStream {
    inner: Box<dyn ReadSeek + Send>,
    bytes: Arc<AtomicUsize>,
    cancel: Option<CancelFlag>,
}

impl Read for ObservedStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buffer)?;
        self.bytes.fetch_add(count, Ordering::Relaxed);
        if let Some(cancel) = self.cancel.take() {
            cancel.cancel();
        }
        Ok(count)
    }
}

impl Seek for ObservedStream {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.inner.seek(position)
    }
}

impl ContentReader for ObservedBackend {
    fn open_read(&self, _: &SourceId) -> io::Result<Box<dyn Read + Send>> {
        panic!("similarity must not buffer a nonseekable original")
    }
    fn open_seekable(&self, source: &SourceId) -> io::Result<Option<Box<dyn ReadSeek + Send>>> {
        let count = self.opens.fetch_add(1, Ordering::Relaxed) + 1;
        let cancel = self
            .cancel_on_open
            .as_ref()
            .filter(|(nth, _)| *nth == count)
            .map(|(_, flag)| flag.clone());
        Ok(FsBackend.open_seekable(source)?.map(|inner| {
            Box::new(ObservedStream {
                inner,
                bytes: self.bytes.clone(),
                cancel,
            }) as Box<dyn ReadSeek + Send>
        }))
    }
}

impl FileBackend for ObservedBackend {
    type Entries<'a> = std::iter::Empty<io::Result<BackendEntry>>;
    fn list<'a>(&'a self, _: ListingRoot<'a>, _: &'a CancelFlag) -> io::Result<Self::Entries<'a>> {
        panic!("must reuse catalog")
    }
    fn metadata(&self, source: &SourceId) -> io::Result<BackendEntry> {
        let mut entry = FsBackend.metadata(source)?;
        if self.change_identity_after_open && self.opens.load(Ordering::Relaxed) > 0 {
            entry.file.file_id = Some("replaced-after-open".into());
        }
        Ok(entry)
    }
    fn capabilities(&self, _: &BackendEntry) -> BackendCapabilities {
        panic!("review only")
    }
    fn create_dir(&self, _: &BackendDestination) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn create_file(&self, _: &BackendDestination) -> io::Result<(SourceId, Box<dyn Write + Send>)> {
        panic!("review only")
    }
    fn rename(&self, _: MutationSource<'_>, _: &str, _: &CancelFlag) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn move_entry(
        &self,
        _: MutationSource<'_>,
        _: &BackendDestination,
        _: &CancelFlag,
    ) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn copy(&self, _: &SourceId, _: &BackendDestination, _: &CancelFlag) -> io::Result<SourceId> {
        panic!("review only")
    }
    fn quarantine(
        &self,
        _: &[MutationSource<'_>],
        _: QuarantineTarget<'_>,
        _: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        panic!("review only")
    }
    fn restore(
        &self,
        _: &[MutationSource<'_>],
        _: QuarantineTarget<'_>,
        _: &CancelFlag,
    ) -> io::Result<QuarantineReceipt> {
        panic!("review only")
    }
    fn purge(&self, _: &SourceId, _: &SourceId, _: &CancelFlag) -> io::Result<()> {
        panic!("review only")
    }
}

#[test]
fn off_reads_nothing_creates_no_schema_and_preserves_selections() {
    let fixture = Fixture::new();
    std::fs::write(fixture.root.join("original.png"), b"same content").unwrap();
    std::fs::write(fixture.root.join("copy.png"), b"same content").unwrap();
    fixture.scan();
    fixture.store.set_all_enabled(None, false).unwrap();
    let before = fixture.intentions();
    let backend = ObservedBackend::default();
    let summary = fixture
        .store
        .detect_similar_images(&backend, &SimilarityConfig::default(), &CancelFlag::new())
        .unwrap();
    assert!(!summary.enabled);
    assert_eq!(summary.processed + summary.skipped + summary.pairs, 0);
    assert_eq!(backend.opens.load(Ordering::Relaxed), 0);
    assert_eq!(backend.bytes.load(Ordering::Relaxed), 0);
    assert_eq!(fixture.intentions(), before);
    let tables: usize = fixture
        .store
        .connection()
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name LIKE 'similarity_%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 0);
    let legacy: SimilarityConfig = serde_json::from_str("{}").unwrap();
    assert!(!legacy.enabled);
}

#[cfg(feature = "similar-images")]
mod enabled {
    use super::*;
    use image::{DynamicImage, GrayImage, ImageFormat, Luma, Rgb, RgbImage};

    // Mottled two-dimensional content, not just a gradient/hash constant.
    fn pattern() -> RgbImage {
        RgbImage::from_fn(90, 80, |x, y| {
            let value = (128.0
                + 48.0 * (f64::from(x) / 9.0).sin()
                + 39.0 * (f64::from(y) / 13.0 + f64::from(x) / 21.0).cos())
                as u8;
            Rgb([value, value, value])
        })
    }

    fn write_pattern(fixture: &Fixture, name: &str) {
        let image = DynamicImage::ImageRgb8(pattern());
        let path = fixture.root.join(name);
        if name.ends_with(".jpg") {
            let file = std::fs::File::create(path).unwrap();
            image::codecs::jpeg::JpegEncoder::new_with_quality(file, 95)
                .encode_image(&image)
                .unwrap();
        } else {
            image.save(path).unwrap();
        }
    }

    #[test]
    fn jpeg_png_and_webp_nonidentical_bytes_form_review_pairs_only() {
        let fixture = Fixture::new();
        for name in ["photo.jpg", "photo.png", "photo.webp"] {
            write_pattern(&fixture, name);
        }
        assert_ne!(
            std::fs::read(fixture.root.join("photo.png")).unwrap(),
            std::fs::read(fixture.root.join("photo.webp")).unwrap()
        );
        fixture.scan();
        fixture.store.set_all_enabled(None, false).unwrap();
        let before = fixture.intentions();
        let manifest = fixture
            .store
            .manifest(&fixture._dir.path().join("cache.db"))
            .unwrap();
        let summary = fixture.detect();
        assert_eq!(summary.processed, 3);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.pairs, 3);
        assert!(!summary.truncated);
        assert_eq!(fixture.intentions(), before);
        fixture.store.validate_manifest(&manifest).unwrap();
        let pairs = fixture.store.similar_images_page(0, 128).unwrap();
        assert_eq!(pairs.total, 3);
        assert!(pairs.items.iter().all(|pair| pair.distance <= 6));
        let before_count = before.0.len();
        fixture.store.set_all_enabled(None, true).unwrap();
        let enabled = fixture.intentions();
        assert_eq!(enabled.0.len(), before_count);
        assert!(enabled.0.iter().all(|(_, selected)| *selected));
        fixture.detect();
        assert_eq!(fixture.intentions(), enabled);
        assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 3);
    }

    #[test]
    fn dissimilar_and_flat_images_do_not_form_pairs() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "normal.png");
        let mut inverted = pattern();
        for pixel in inverted.pixels_mut() {
            for channel in &mut pixel.0 {
                *channel = 255 - *channel;
            }
        }
        inverted.save(fixture.root.join("different.png")).unwrap();
        GrayImage::from_pixel(90, 80, Luma([127]))
            .save(fixture.root.join("flat.png"))
            .unwrap();
        fixture.scan();
        let summary = fixture.detect();
        assert_eq!(summary.processed, 2);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.pairs, 0);
    }

    #[test]
    fn known_exact_duplicates_are_not_relabelled_similar() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "original.png");
        std::fs::copy(
            fixture.root.join("original.png"),
            fixture.root.join("copy.png"),
        )
        .unwrap();
        fixture.scan();
        let before = fixture.intentions();
        assert_eq!(before.1.len(), 1);
        assert_eq!(fixture.detect().pairs, 0);
        assert_eq!(fixture.intentions(), before);
    }

    #[cfg(unix)]
    #[test]
    fn identity_aliases_are_excluded_even_without_known_hashes() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "original.png");
        std::fs::hard_link(
            fixture.root.join("original.png"),
            fixture.root.join("alias.png"),
        )
        .unwrap();
        fixture.scan();
        fixture
            .store
            .connection()
            .execute("UPDATE scan_entries SET full_hash=NULL", [])
            .unwrap();
        assert_eq!(fixture.detect().pairs, 0);
    }

    #[test]
    fn corrupt_unsupported_and_changed_sources_are_honestly_skipped() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "changed.png");
        std::fs::write(fixture.root.join("corrupt.png"), b"not an image").unwrap();
        std::fs::write(fixture.root.join("unsupported.gif"), b"GIF89a").unwrap();
        std::fs::write(fixture.root.join("disguised.png"), b"GIF89a").unwrap();
        fixture.scan();
        std::fs::OpenOptions::new()
            .append(true)
            .open(fixture.root.join("changed.png"))
            .unwrap()
            .write_all(b"changed")
            .unwrap();
        let backend = ObservedBackend::default();
        let summary = fixture
            .store
            .detect_similar_images(
                &backend,
                &SimilarityConfig { enabled: true },
                &CancelFlag::new(),
            )
            .unwrap();
        assert_eq!(summary.processed, 0);
        assert_eq!(summary.skipped, 4);
        assert_eq!(summary.pairs, 0);
        assert_eq!(backend.opens.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn identity_changed_during_decode_is_skipped() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "replaced.png");
        fixture.scan();
        let backend = ObservedBackend {
            change_identity_after_open: true,
            ..Default::default()
        };
        let summary = fixture
            .store
            .detect_similar_images(
                &backend,
                &SimilarityConfig { enabled: true },
                &CancelFlag::new(),
            )
            .unwrap();
        assert!(backend.bytes.load(Ordering::Relaxed) > 0);
        assert_eq!(
            (summary.processed, summary.skipped, summary.pairs),
            (0, 1, 0)
        );
    }

    // Change only a valid PNG's IHDR; no giant image allocation is needed.
    fn png_dimensions(mut bytes: Vec<u8>, width: u32, height: u32) -> Vec<u8> {
        bytes[16..20].copy_from_slice(&width.to_be_bytes());
        bytes[20..24].copy_from_slice(&height.to_be_bytes());
        let mut crc = u32::MAX;
        for &byte in &bytes[12..29] {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
            }
        }
        bytes[29..33].copy_from_slice(&(!crc).to_be_bytes());
        bytes
    }

    #[test]
    fn dimensions_pixels_and_encoded_size_are_bounded_before_decode() {
        let fixture = Fixture::new();
        let mut encoded = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(pattern())
            .write_to(&mut encoded, ImageFormat::Png)
            .unwrap();
        std::fs::write(
            fixture.root.join("too-wide.png"),
            png_dimensions(encoded.get_ref().clone(), 8193, 1),
        )
        .unwrap();
        std::fs::write(
            fixture.root.join("too-many-pixels.png"),
            png_dimensions(encoded.into_inner(), 4000, 4000),
        )
        .unwrap();
        let large = std::fs::File::create(fixture.root.join("too-many-bytes.png")).unwrap();
        large.set_len(32 * 1024 * 1024 + 1).unwrap();
        fixture.scan();
        let backend = ObservedBackend::default();
        let summary = fixture
            .store
            .detect_similar_images(
                &backend,
                &SimilarityConfig { enabled: true },
                &CancelFlag::new(),
            )
            .unwrap();
        assert_eq!(
            (summary.processed, summary.skipped, summary.pairs),
            (0, 3, 0)
        );
        assert_eq!(backend.opens.load(Ordering::Relaxed), 2);
        assert!(backend.bytes.load(Ordering::Relaxed) <= 32 * 1024);
    }

    #[test]
    fn cancellation_during_reads_rolls_back_partial_and_old_results() {
        let fixture = Fixture::new();
        for name in ["photo.jpg", "photo.png", "photo.webp"] {
            write_pattern(&fixture, name);
        }
        fixture.scan();
        assert_eq!(fixture.detect().pairs, 3);
        let before = fixture.intentions();
        let cancel = CancelFlag::new();
        let backend = ObservedBackend {
            cancel_on_open: Some((3, cancel.clone())),
            ..Default::default()
        };
        let error = fixture
            .store
            .detect_similar_images(&backend, &SimilarityConfig { enabled: true }, &cancel)
            .unwrap_err();
        assert!(
            matches!(&error, tidyr_core::Error::Io(error) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert!(backend.bytes.load(Ordering::Relaxed) > 0);
        assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 0);
        assert_eq!(fixture.intentions(), before);
        assert_eq!(fixture.detect().pairs, 3);
        let already_cancelled = CancelFlag::new();
        already_cancelled.cancel();
        assert!(fixture
            .store
            .detect_similar_images(
                &FsBackend,
                &SimilarityConfig { enabled: true },
                &already_cancelled
            )
            .is_err());
        assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 0);
    }

    #[test]
    fn pair_cap_is_visible_and_paging_never_duplicates_or_exceeds_a_page() {
        let fixture = Fixture::new();
        let mut encoded = std::io::Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(pattern())
            .write_to(&mut encoded, ImageFormat::Png)
            .unwrap();
        for index in 0_u8..66 {
            let mut bytes = encoded.get_ref().clone();
            bytes.push(index); // Different original bytes, unchanged visual image.
            std::fs::write(fixture.root.join(format!("photo-{index:03}.png")), bytes).unwrap();
        }
        fixture.scan();
        let summary = fixture.detect();
        assert_eq!(summary.pairs, 2048);
        assert!(summary.truncated);
        let mut ids = std::collections::HashSet::new();
        let mut after = 0;
        loop {
            let page = fixture
                .store
                .similar_images_page(after, usize::MAX)
                .unwrap();
            assert_eq!(page.total, 2048);
            assert!(page.items.len() <= 128);
            for pair in page.items {
                assert!(ids.insert(pair.id));
            }
            match page.next {
                Some(next) => {
                    assert!(next > after);
                    after = next;
                }
                None => break,
            }
        }
        assert_eq!(ids.len(), 2048);
        assert!(fixture
            .store
            .similar_images_page(after, 128)
            .unwrap()
            .next
            .is_none());
    }

    #[test]
    fn shared_band_candidate_cap_is_visible_without_an_all_pairs_walk() {
        let fixture = Fixture::new();
        for index in 0_u64..258 {
            let mut hash = index.wrapping_add(0x9e37_79b9_7f4a_7c15);
            hash = (hash ^ (hash >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            hash = (hash ^ (hash >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            hash = (hash ^ (hash >> 31)) & !255;
            let mut image = GrayImage::new(9, 8);
            for y in 0..8 {
                let mut value = 128_i16;
                image.put_pixel(0, y, Luma([value as u8]));
                for x in 0..8 {
                    value += if hash & (1 << (y * 8 + x)) == 0 {
                        12
                    } else {
                        -12
                    };
                    image.put_pixel(x + 1, y, Luma([value as u8]));
                }
            }
            image
                .save(fixture.root.join(format!("band-{index:03}.png")))
                .unwrap();
        }
        fixture.scan();
        let summary = fixture.detect();
        assert!(summary.truncated);
        assert_eq!(summary.processed, 258);
        assert_eq!(summary.pairs, 0);
    }

    #[test]
    fn six_bit_neighbours_match_across_bands_but_seven_bits_do_not() {
        let fixture = Fixture::new();
        for (name, changed_rows) in [("base.png", 0), ("six.png", 6), ("seven.png", 7)] {
            let image = GrayImage::from_fn(9, 8, |x, y| {
                let position = if y < changed_rows && x < 2 { 1 - x } else { x };
                Luma([(10 + position * 28) as u8])
            });
            image.save(fixture.root.join(name)).unwrap();
        }
        fixture.scan();
        assert_eq!(fixture.detect().pairs, 2);
        let page = fixture.store.similar_images_page(0, 128).unwrap();
        assert!(page.items.iter().any(|pair| pair.distance == 6));
        assert!(page.items.iter().any(|pair| pair.distance == 1));
        assert!(!page.items.iter().any(|pair| {
            let names = [
                pair.left.path.file_name().unwrap(),
                pair.right.path.file_name().unwrap(),
            ];
            names.contains(&std::ffi::OsStr::new("base.png"))
                && names.contains(&std::ffi::OsStr::new("seven.png"))
        }));
    }

    #[test]
    fn disabling_clears_review_and_new_scan_never_reuses_old_pairs() {
        let fixture = Fixture::new();
        write_pattern(&fixture, "photo.png");
        write_pattern(&fixture, "photo.webp");
        fixture.scan();
        assert_eq!(fixture.detect().pairs, 1);
        let old_cursor = fixture.store.similar_images_page(0, 1).unwrap().items[0].id;
        fixture
            .store
            .detect_similar_images(
                &ObservedBackend::default(),
                &SimilarityConfig::default(),
                &CancelFlag::new(),
            )
            .unwrap();
        assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 0);
        assert_eq!(fixture.detect().pairs, 1);
        let new_cursor = fixture.store.similar_images_page(0, 1).unwrap().items[0].id;
        assert!(new_cursor > old_cursor);
        fixture.scan();
        assert_eq!(fixture.store.similar_images_page(0, 128).unwrap().total, 0);
        assert!(fixture
            .store
            .similar_images_page(old_cursor, 128)
            .unwrap()
            .items
            .is_empty());
        assert_eq!(fixture.detect().pairs, 1);
        assert!(fixture.store.similar_images_page(0, 1).unwrap().items[0].id > new_cursor);
        let last = fixture.store.similar_images_page(0, 0).unwrap();
        assert_eq!(last.items.len(), 1);
        assert!(last.next.is_none());
    }
}
