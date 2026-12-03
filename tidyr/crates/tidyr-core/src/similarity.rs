//! Opt-in, review-only 64-bit dHash pairs over the existing scan catalog.
//! No row in scan_actions or scan_groups is inserted, selected, or modified.
//! Flat images (9x8 luminance range below 16) are skipped: their hashes carry
//! too little information to make a useful review suggestion.
//! JPEG uses the streaming jpeg-decoder directly: image's JPEG adapter buffers
//! the complete original before checking limits. PNG/WebP use image with no
//! default features; neither path buffers an original file in this module.

use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::backend::FileBackend;
use crate::catalog::{PlanStore, PAGE_SIZE};
use crate::scan::{CancelFlag, FileEntry};
use crate::Result;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SimilarityConfig {
    pub enabled: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimilaritySummary {
    pub enabled: bool,
    pub processed: usize,
    pub skipped: usize,
    pub pairs: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimilarityPair {
    pub id: i64,
    pub left: FileEntry,
    pub right: FileEntry,
    pub distance: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SimilarityPage {
    pub items: Vec<SimilarityPair>,
    pub next: Option<i64>,
    pub total: usize,
}

fn has_results(store: &PlanStore) -> Result<bool> {
    Ok(store.connection().query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='similarity_pairs')",
        [],
        |row| row.get(0),
    )?)
}

impl PlanStore {
    pub fn detect_similar_images<B: FileBackend>(
        &self,
        backend: &B,
        config: &SimilarityConfig,
        cancel: &CancelFlag,
    ) -> Result<SimilaritySummary> {
        // Off must not create a schema, open images, or retain an old review.
        if has_results(self)? {
            self.connection().execute_batch(
                "DELETE FROM similarity_pairs; DELETE FROM similarity_bands; DELETE FROM similarity_hashes;",
            )?;
        }
        if !config.enabled {
            return Ok(SimilaritySummary::default());
        }
        #[cfg(feature = "similar-images")]
        {
            detector::detect(self, backend, cancel)
        }
        #[cfg(not(feature = "similar-images"))]
        {
            let _ = (backend, cancel);
            Err(crate::Error::ActionFailed(
                "similar-images-feature-disabled".into(),
            ))
        }
    }

    pub fn similar_images_page(&self, after: i64, limit: usize) -> Result<SimilarityPage> {
        if !has_results(self)? {
            return Ok(SimilarityPage::default());
        }
        let conn = self.connection();
        // Binding both sides to the current plan prevents reused entry IDs in
        // another scan from making old pairs refer to unrelated files.
        let total = conn.query_row(
            "SELECT count(*) FROM similarity_pairs p JOIN scan_state s ON s.id=1 AND s.plan_id=p.plan_id",
            [],
            |row| row.get(0),
        )?;
        let mut statement = conn.prepare_cached(
            "SELECT p.id,l.file,r.file,p.distance FROM similarity_pairs p
             JOIN scan_state s ON s.id=1 AND s.plan_id=p.plan_id
             JOIN scan_entries l ON l.id=p.left_id JOIN scan_entries r ON r.id=p.right_id
             WHERE p.id>?1 ORDER BY p.id LIMIT ?2",
        )?;
        let rows = statement.query_map(params![after, limit.clamp(1, PAGE_SIZE)], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, u32>(3)?,
            ))
        })?;
        let mut items = Vec::new();
        for row in rows {
            let (id, left, right, distance) = row?;
            items.push(SimilarityPair {
                id,
                left: serde_json::from_str(&left)?,
                right: serde_json::from_str(&right)?,
                distance,
            });
        }
        let last = items.last().map_or(after, |pair| pair.id);
        let more: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM similarity_pairs p JOIN scan_state s ON s.id=1 AND s.plan_id=p.plan_id WHERE p.id>?1)",
            [last],
            |row| row.get(0),
        )?;
        Ok(SimilarityPage {
            items,
            next: more.then_some(last),
            total,
        })
    }
}

#[cfg(feature = "similar-images")]
mod detector {
    use std::collections::HashSet;
    use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};

    use image::{DynamicImage, GrayImage, ImageDecoder, ImageFormat, ImageReader};

    use super::*;
    use crate::backend::EntryKind;
    use crate::catalog::CatalogMember;
    use crate::source::{ReadSeek, SourceId};

    const MAX_FILES: usize = 20_000;
    const MAX_CANDIDATES_PER_IMAGE: usize = 256;
    const MAX_CANDIDATES: usize = 50_000;
    const MAX_PAIRS: usize = 2_048;
    const MAX_SIDE: u32 = 8_192;
    const MAX_PIXELS: u64 = 12_000_000;
    const MAX_ALLOC: u64 = 96 * 1024 * 1024;
    const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024;
    const MAX_DISTANCE: u32 = 6;

    fn check_cancel(cancel: &CancelFlag) -> Result<()> {
        if cancel.is_cancelled() {
            Err(io::Error::new(io::ErrorKind::Interrupted, "scan cancelled").into())
        } else {
            Ok(())
        }
    }

    pub(super) fn detect<B: FileBackend>(
        store: &PlanStore,
        backend: &B,
        cancel: &CancelFlag,
    ) -> Result<SimilaritySummary> {
        check_cancel(cancel)?;
        let conn = store.connection();
        let plan_id: String = conn.query_row(
            "SELECT plan_id FROM scan_state WHERE id=1 AND phase='ready'",
            [],
            |row| row.get(0),
        )?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS similarity_hashes (
               plan_id TEXT NOT NULL, entry_id INTEGER NOT NULL, hash INTEGER NOT NULL,
               PRIMARY KEY(plan_id,entry_id));
             CREATE TABLE IF NOT EXISTS similarity_bands (
               plan_id TEXT NOT NULL, band INTEGER NOT NULL, value INTEGER NOT NULL, entry_id INTEGER NOT NULL,
               PRIMARY KEY(plan_id,band,value,entry_id)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS similarity_pairs (
               id INTEGER PRIMARY KEY AUTOINCREMENT, plan_id TEXT NOT NULL,
               left_id INTEGER NOT NULL, right_id INTEGER NOT NULL, distance INTEGER NOT NULL,
               UNIQUE(plan_id,left_id,right_id));
             CREATE INDEX IF NOT EXISTS similarity_pair_plan ON similarity_pairs(plan_id,id);",
        )?;
        // Rollback on cancellation/error removes every partial pair. The old
        // results were cleared before this transaction, so they cannot return.
        let tx = conn.unchecked_transaction()?;
        let mut summary = SimilaritySummary {
            enabled: true,
            ..Default::default()
        };
        let mut after = 0;
        let mut candidates = 0;
        'pages: loop {
            check_cancel(cancel)?;
            let page = store.entries_page(after, PAGE_SIZE)?;
            for member in page.items {
                check_cancel(cancel)?;
                if summary.processed + summary.skipped == MAX_FILES {
                    summary.truncated = true;
                    break 'pages;
                }
                after = member.id;
                let hash = read_hash(backend, &member, cancel);
                check_cancel(cancel)?;
                let Some(hash) = hash else {
                    summary.skipped += 1;
                    continue;
                };
                summary.processed += 1;
                let mut seen = HashSet::new();
                // Eight one-byte bands: <=6 differing bits leaves at least
                // two identical bands. Index lookups replace an all-pairs walk.
                for (band, value) in hash.to_le_bytes().into_iter().enumerate() {
                    let mut statement = tx.prepare_cached(
                        "SELECT h.entry_id,h.hash,l.alias=r.alias,
                                coalesce(l.full_hash=r.full_hash,0) FROM similarity_bands b
                         JOIN similarity_hashes h ON h.plan_id=b.plan_id AND h.entry_id=b.entry_id
                         JOIN scan_entries l ON l.id=b.entry_id JOIN scan_entries r ON r.id=?4
                         WHERE b.plan_id=?1 AND b.band=?2 AND b.value=?3
                         ORDER BY b.entry_id LIMIT ?5",
                    )?;
                    let rows = statement.query_map(
                        params![
                            plan_id,
                            band,
                            value,
                            member.id,
                            MAX_CANDIDATES_PER_IMAGE + 1
                        ],
                        |row| {
                            Ok((
                                row.get::<_, i64>(0)?,
                                row.get::<_, i64>(1)? as u64,
                                row.get::<_, bool>(2)?,
                                row.get::<_, bool>(3)?,
                            ))
                        },
                    )?;
                    for row in rows {
                        check_cancel(cancel)?;
                        let (id, other_hash, alias, identical) = row?;
                        if !seen.insert(id) {
                            continue;
                        }
                        if seen.len() > MAX_CANDIDATES_PER_IMAGE || candidates == MAX_CANDIDATES {
                            summary.truncated = true;
                            break 'pages;
                        }
                        candidates += 1;
                        // Count even excluded rows against the work budget;
                        // a huge exact-duplicate bucket must not hide n² work.
                        if alias || identical {
                            continue;
                        }
                        let distance = (hash ^ other_hash).count_ones();
                        if distance <= MAX_DISTANCE {
                            tx.execute(
                                "INSERT INTO similarity_pairs(plan_id,left_id,right_id,distance) VALUES(?1,?2,?3,?4)",
                                params![plan_id, id, member.id, distance],
                            )?;
                            summary.pairs += 1;
                            if summary.pairs == MAX_PAIRS {
                                summary.truncated = true;
                                break 'pages;
                            }
                        }
                    }
                }
                tx.execute(
                    "INSERT INTO similarity_hashes(plan_id,entry_id,hash) VALUES(?1,?2,?3)",
                    params![plan_id, member.id, hash as i64],
                )?;
                for (band, value) in hash.to_le_bytes().into_iter().enumerate() {
                    tx.execute(
                        "INSERT INTO similarity_bands(plan_id,band,value,entry_id) VALUES(?1,?2,?3,?4)",
                        params![plan_id, band, value, member.id],
                    )?;
                }
            }
            if page.next.is_none() {
                break;
            }
        }
        check_cancel(cancel)?;
        tx.commit()?;
        Ok(summary)
    }

    // A bounded, seekable adapter checks cancellation between 16KiB reads,
    // and refuses reads/seeks outside the scanned source length.
    struct CheckedReader<'a> {
        inner: Box<dyn ReadSeek + Send>,
        cancel: &'a CancelFlag,
        size: u64,
        position: u64,
    }

    impl Read for CheckedReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.cancel.is_cancelled() {
                // Interrupted is retried automatically by read_exact/read_to_end.
                return Err(io::Error::other("similarity read cancelled"));
            }
            let len = buffer
                .len()
                .min(16 * 1024)
                .min((self.size - self.position) as usize);
            let read = self.inner.read(&mut buffer[..len])?;
            self.position += read as u64;
            Ok(read)
        }
    }

    impl Seek for CheckedReader<'_> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            if self.cancel.is_cancelled() {
                return Err(io::Error::other("similarity seek cancelled"));
            }
            let target = match position {
                SeekFrom::Start(offset) => i128::from(offset),
                SeekFrom::Current(offset) => i128::from(self.position) + i128::from(offset),
                SeekFrom::End(offset) => i128::from(self.size) + i128::from(offset),
            };
            if !(0..=i128::from(self.size)).contains(&target) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "similarity seek outside source",
                ));
            }
            self.position = self.inner.seek(SeekFrom::Start(target as u64))?;
            Ok(self.position)
        }
    }

    fn unchanged<B: FileBackend>(backend: &B, member: &CatalogMember) -> bool {
        backend.metadata(&member.source).is_ok_and(|current| {
            current.kind == EntryKind::File
                && current.file.size == member.file.size
                && current.file.mtime == member.file.mtime
                && current.file.file_id == member.file.file_id
        })
    }

    fn read_hash<B: FileBackend>(
        backend: &B,
        member: &CatalogMember,
        cancel: &CancelFlag,
    ) -> Option<u64> {
        if !matches!(member.source, SourceId::Path { .. })
            || member.file.size == 0
            || member.file.size > MAX_SOURCE_BYTES
        {
            return None;
        }
        let extension = member.file.path.extension()?.to_str()?;
        if !["jpg", "jpeg", "png", "webp"]
            .iter()
            .any(|allowed| extension.eq_ignore_ascii_case(allowed))
            || !unchanged(backend, member)
        {
            return None;
        }
        let stream = backend.open_seekable(&member.source).ok()??;
        let stream = CheckedReader {
            inner: stream,
            cancel,
            size: member.file.size,
            position: 0,
        };
        let mut stream = BufReader::with_capacity(16 * 1024, stream);
        // Sniff the existing buffer without seeking (which discards it).
        let format = image::guess_format(stream.fill_buf().ok()?).ok()?;
        let reader = ImageReader::with_format(stream, format);
        if !matches!(
            format,
            ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP
        ) {
            return None;
        }
        let image = decode(reader, format)?;
        if cancel.is_cancelled() || !unchanged(backend, member) {
            return None;
        }
        let luminance = image.into_luma8();
        if cancel.is_cancelled() {
            return None;
        }
        let small =
            image::imageops::resize(&luminance, 9, 8, image::imageops::FilterType::Triangle);
        dhash(&small)
    }

    fn dimensions_allowed(width: u32, height: u32, bytes: u64) -> bool {
        width > 0
            && height > 0
            && width <= MAX_SIDE
            && height <= MAX_SIDE
            && u64::from(width) * u64::from(height) <= MAX_PIXELS
            && bytes.saturating_add(u64::from(width) * u64::from(height)) <= MAX_ALLOC
    }

    fn decode<R: io::BufRead + Seek>(
        mut reader: ImageReader<R>,
        format: ImageFormat,
    ) -> Option<DynamicImage> {
        if format == ImageFormat::Jpeg {
            return decode_jpeg(reader.into_inner());
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        limits.max_alloc = Some(MAX_ALLOC);
        reader.limits(limits);
        let decoder = reader.into_decoder().ok()?;
        let (width, height) = decoder.dimensions();
        if !dimensions_allowed(width, height, decoder.total_bytes()) {
            return None;
        }
        DynamicImage::from_decoder(decoder).ok()
    }

    fn decode_jpeg<R: Read>(reader: R) -> Option<DynamicImage> {
        use jpeg_decoder::PixelFormat;
        let mut decoder = jpeg_decoder::Decoder::new(reader);
        decoder.set_max_decoding_buffer_size(MAX_ALLOC as usize);
        decoder.read_info().ok()?;
        let info = decoder.info()?;
        let (width, height) = (u32::from(info.width), u32::from(info.height));
        let bytes = u64::from(width) * u64::from(height) * info.pixel_format.pixel_bytes() as u64;
        if !dimensions_allowed(width, height, bytes) {
            return None;
        }
        // Do not invent CMYK colors or reinterpret 16-bit samples.
        match info.pixel_format {
            PixelFormat::L8 => GrayImage::from_raw(width, height, decoder.decode().ok()?)
                .map(DynamicImage::ImageLuma8),
            PixelFormat::RGB24 => image::RgbImage::from_raw(width, height, decoder.decode().ok()?)
                .map(DynamicImage::ImageRgb8),
            PixelFormat::L16 | PixelFormat::CMYK32 => None,
        }
    }

    fn dhash(small: &GrayImage) -> Option<u64> {
        let (mut low, mut high) = (u8::MAX, u8::MIN);
        let mut hash = 0;
        for y in 0..8 {
            for x in 0..9 {
                let value = small.get_pixel(x, y)[0];
                low = low.min(value);
                high = high.max(value);
                if x < 8 && value > small.get_pixel(x + 1, y)[0] {
                    hash |= 1 << (y * 8 + x);
                }
            }
        }
        (high - low >= 16).then_some(hash)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use image::Luma;

        #[test]
        fn golden_dhash_and_hamming() {
            let ascending = GrayImage::from_fn(9, 8, |x, _| Luma([(x * 24) as u8]));
            let descending = GrayImage::from_fn(9, 8, |x, _| Luma([255 - (x * 24) as u8]));
            let alternating =
                GrayImage::from_fn(9, 8, |x, _| Luma([if x % 2 == 0 { 255 } else { 0 }]));
            assert_eq!(dhash(&ascending), Some(0));
            assert_eq!(dhash(&descending), Some(u64::MAX));
            assert_eq!(dhash(&alternating), Some(0x5555_5555_5555_5555));
            assert_eq!(
                (dhash(&ascending).unwrap() ^ dhash(&descending).unwrap()).count_ones(),
                64
            );
            assert_eq!(
                (0x0123_4567_89ab_cdef_u64 ^ 0x0123_4567_89ab_cd28).count_ones(),
                5
            );
            assert_eq!(dhash(&GrayImage::from_pixel(9, 8, Luma([127]))), None);
        }

        #[test]
        fn decoder_dimensions_pixels_and_allocation_preflight() {
            assert!(dimensions_allowed(4000, 3000, 36_000_000));
            assert!(!dimensions_allowed(8193, 1, 8193));
            assert!(!dimensions_allowed(4000, 3001, 36_012_000));
            assert!(!dimensions_allowed(4000, 3000, 96_000_000));
            assert!(!dimensions_allowed(0, 1, 0));
        }
    }
}
