//! tidyr CLI: thin wrapper over tidyr-core for testing and CI only.
//!
//! Usage:
//!   tidyr scan <folder> [--mode by-type|by-date] [--json]
//!   tidyr apply <plan.json> [--confirm-large-batch]
//!   tidyr undo <session-id>
//!   tidyr sessions
//!   tidyr quarantine list | restore <id> | purge [--retention-days N]

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};

use tidyr_core::backend::FsBackend;
use tidyr_core::classify::FileCategory;
use tidyr_core::scan::{CancelFlag, ScanProgress};
use tidyr_core::{apply, catalog, journal, keeper, plan, quarantine, rules, safety};

fn app_data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("TIDYR_APP_DATA") {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        base.unwrap_or_else(|| PathBuf::from(".")).join("Tidyr")
    }
    #[cfg(not(windows))]
    {
        let base = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from);
        match base {
            Some(b) => b.join("tidyr"),
            None => std::env::var_os("HOME")
                .map(|h| PathBuf::from(h).join(".local/share/tidyr"))
                .unwrap_or_else(|| PathBuf::from(".tidyr")),
        }
    }
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  tidyr scan <folder> [--mode by-type|by-date] [--json]");
    eprintln!("      [--large-mb N] [--old-days N] [--review-category CAT]...");
    eprintln!("      [--review-sort size|mtime|name] [--review-page N]");
    eprintln!("  tidyr apply <plan.json> [--confirm-large-batch]");
    eprintln!("  tidyr undo <session-id>");
    eprintln!("  tidyr sessions");
    eprintln!("  tidyr quarantine list | restore <id> | purge [--retention-days N]");
    eprintln!();
    eprintln!("Review flags only produce disabled suggestions; nothing is enabled");
    eprintln!("or touched until a review action is turned on explicitly.");
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        print_usage();
        std::process::exit(2);
    }
    match args[1].as_str() {
        "scan" => cmd_scan(&args[2..]),
        "apply" => cmd_apply(&args[2..]),
        "undo" => cmd_undo(&args[2..]),
        "sessions" => cmd_sessions(),
        "quarantine" => cmd_quarantine(&args[2..]),
        _ => {
            print_usage();
            std::process::exit(2);
        }
    }
}

fn cmd_scan(args: &[String]) -> anyhow::Result<()> {
    let mut folder: Option<PathBuf> = None;
    let mut mode = rules::OrganizeMode::ByType;
    let mut json_out = false;
    let mut review = rules::LargeOldReviewConfig::default();
    let mut review_sort = catalog::SuggestionSort::default();
    let mut review_pages: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--mode" => {
                i += 1;
                let m = args.get(i).map(|s| s.as_str()).unwrap_or("");
                mode = match m {
                    "by-date" => rules::OrganizeMode::ByDate,
                    "by-type" => rules::OrganizeMode::ByType,
                    _ => return Err(anyhow!("unknown mode: {m}")),
                };
            }
            "--json" => json_out = true,
            "--large-mb" => {
                i += 1;
                let mb: u64 = args
                    .get(i)
                    .ok_or_else(|| anyhow!("missing value"))?
                    .parse()
                    .context("--large-mb must be a whole number of MiB")?;
                review.large_files = true;
                review.large_bytes = mb.saturating_mul(1024 * 1024);
            }
            "--old-days" => {
                i += 1;
                review.old_files = true;
                review.old_days = args
                    .get(i)
                    .ok_or_else(|| anyhow!("missing value"))?
                    .parse()
                    .context("--old-days must be a whole number of days")?;
            }
            "--review-category" => {
                i += 1;
                let name = args.get(i).ok_or_else(|| anyhow!("missing value"))?.clone();
                let category = match name.as_str() {
                    "dokumen" => FileCategory::Dokumen,
                    "gambar" => FileCategory::Gambar,
                    "video" => FileCategory::Video,
                    "audio" => FileCategory::Audio,
                    "arsip" => FileCategory::Arsip,
                    "installer" => FileCategory::Installer,
                    "lainnya" => FileCategory::Lainnya,
                    other => return Err(anyhow!("unknown review category: {other}")),
                };
                if !review.categories.contains(&category) {
                    review.categories.push(category);
                }
            }
            "--review-sort" => {
                i += 1;
                review_sort = match args.get(i).map(|s| s.as_str()).unwrap_or("") {
                    "mtime" => catalog::SuggestionSort::MtimeAsc,
                    "name" => catalog::SuggestionSort::NameAsc,
                    "size" => catalog::SuggestionSort::SizeDesc,
                    other => return Err(anyhow!("unknown review sort: {other}")),
                };
            }
            "--review-page" => {
                i += 1;
                review_pages = Some(
                    args.get(i)
                        .ok_or_else(|| anyhow!("missing value"))?
                        .parse()
                        .context("--review-page must be a positive whole number")?,
                );
            }
            other => {
                if folder.is_none() {
                    folder = Some(PathBuf::from(other));
                } else {
                    return Err(anyhow!("unexpected argument: {other}"));
                }
            }
        }
        i += 1;
    }
    let folder = folder.ok_or_else(|| anyhow!("missing folder"))?;
    let app_data = app_data_dir();
    let root =
        safety::check_scan_root(&folder, &app_data).map_err(|e| anyhow!("folder ditolak: {e}"))?;

    let progress = ScanProgress::default();
    let cancel = CancelFlag::new();
    let policy = FsBackend.device_profile().resource_policy();
    policy.ensure_scan_admitted()?;
    let catalog_path = app_data.join("cache.db");
    let mut store = catalog::PlanStore::open(&catalog_path).context("membuka cache")?;
    store.set_resource_policy(policy);
    let source = tidyr_core::source::SourceId::from(root.clone());
    let scanned = store.scan(
        &FsBackend,
        tidyr_core::backend::ListingRoot::Directory(&source),
        std::slice::from_ref(&app_data),
        &progress,
        &cancel,
    )?;
    store.dedupe(&FsBackend, &cancel, &|_, _| {})?;
    store.build_plan_reviewed(
        &root,
        mode,
        &rules::RulesConfig::default(),
        &keeper::KeeperConfig::default(),
        &review,
        chrono_now(),
        &cancel,
    )?;
    let summary = store.summary()?;
    let plan_path = app_data.join("last-plan.json");
    FsBackend::write(
        &plan_path,
        serde_json::to_string_pretty(&store.manifest(&catalog_path)?)?,
    )?;
    if json_out {
        let suggestions = page_suggestions(&store, review_sort, review_pages)?;
        println!(
            "{}",
            serde_json::json!({
                "summary": summary,
                "suggestions": suggestions,
            })
        );
    } else {
        println!("{}", summary.sentence_id());
        println!("Rencana disimpan di {}", plan_path.display());
        println!(
            "Tidak bisa dibaca: {}, symlink: {}, file kosong: {}",
            scanned.unreadable, scanned.symlinks, scanned.empty
        );
        if summary.suggestions > 0 {
            println!(
                "Tinjauan besar/lama: {} saran (tidak dipilih otomatis). \
                 Gunakan --json --review-sort size|mtime|name untuk melihat.",
                summary.suggestions
            );
        }
    }
    Ok(())
}

/// Read up to `pages` suggestion pages (all rows when `pages` is `None`).
/// Paging itself is SQLite keyset paging; nothing is sorted in memory.
fn page_suggestions(
    store: &catalog::PlanStore,
    sort: catalog::SuggestionSort,
    pages: Option<usize>,
) -> anyhow::Result<Vec<catalog::SuggestionRow>> {
    let mut rows = Vec::new();
    let mut cursor = None;
    let mut page = 0usize;
    loop {
        if let Some(limit) = pages {
            if page >= limit {
                break;
            }
        }
        let result = store.suggestions_page(sort, cursor.as_ref(), catalog::PAGE_SIZE)?;
        rows.extend(result.items);
        page += 1;
        match result.next {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    Ok(rows)
}

fn cmd_apply(args: &[String]) -> anyhow::Result<()> {
    let plan_path = args.first().ok_or_else(|| anyhow!("missing plan.json"))?;
    let mut confirmed_large_batch = false;
    for arg in &args[1..] {
        match arg.as_str() {
            "--confirm-large-batch" => confirmed_large_batch = true,
            other => return Err(anyhow!("unexpected argument: {other}")),
        }
    }
    let data = FsBackend::read_to_string(plan_path)?;
    let app_data = app_data_dir();
    let value: serde_json::Value = serde_json::from_str(&data)?;
    let store;
    let legacy;
    let reviewed = if value.get("catalog_path").is_some() {
        let manifest: catalog::PlanManifest = serde_json::from_value(value)?;
        store = Some(catalog::PlanStore::open(&manifest.catalog_path)?);
        store
            .as_ref()
            .ok_or_else(|| anyhow!("catalog unavailable"))?
            .validate_manifest(&manifest)?;
        legacy = None;
        store
            .as_ref()
            .ok_or_else(|| anyhow!("catalog unavailable"))?
            .root()?
    } else {
        legacy = Some(serde_json::from_value::<plan::Plan>(value)?);
        store = None;
        legacy
            .as_ref()
            .ok_or_else(|| anyhow!("plan unavailable"))?
            .root
            .clone()
    };
    safety::check_scan_root(&reviewed, &app_data).map_err(|e| anyhow!("folder ditolak: {e}"))?;
    let journal_conn = journal::open(&app_data.join("journal.db"))?;
    let q = quarantine::Quarantine::open(&app_data)?;
    let ctx = apply::ApplyContext {
        journal_conn: &journal_conn,
        quarantine: &q,
        app_data_dir: &app_data,
        large_batch_approved: confirmed_large_batch,
    };
    let res = if let Some(store) = &store {
        apply::apply_store(
            store,
            &ctx,
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )?
    } else {
        apply::apply_plan(
            legacy.as_ref().ok_or_else(|| anyhow!("plan unavailable"))?,
            &ctx,
            &apply::ApplyProgress::default(),
            &CancelFlag::new(),
        )?
    };
    println!(
        "Selesai: {} dipindah, {} dikarantina (sesi {})",
        res.files_moved, res.files_quarantined, res.session_id
    );
    for o in &res.outcomes {
        if o.status != apply::ActionStatus::Done {
            println!("- {} ({}): {}", o.path, o.note, o.action_id);
        }
    }
    if let Some(store) = &store {
        let mut next = res.outcome_next;
        while let Some(after) = next {
            let page = store.outcomes_page(&res.session_id, after, catalog::PAGE_SIZE)?;
            for o in page.items {
                if o.status != apply::ActionStatus::Done {
                    println!("- {} ({}): {}", o.path, o.note, o.action_id);
                }
            }
            next = page.next;
        }
    }
    Ok(())
}

fn cmd_undo(args: &[String]) -> anyhow::Result<()> {
    let session = args.first().ok_or_else(|| anyhow!("missing session-id"))?;
    let app_data = app_data_dir();
    let journal_conn = journal::open(&app_data.join("journal.db"))?;
    let q = quarantine::Quarantine::open(&app_data)?;
    let store = catalog::PlanStore::open(&app_data.join("cache.db"))?;
    let outcome = apply::undo_session_store(&journal_conn, &q, session, &store)?;
    let total: usize = journal_conn.query_row(
        "SELECT count(*) FROM entries WHERE session_id=?1",
        [session],
        |r| r.get(0),
    )?;
    println!(
        "Urungkan sesi {session}: {} aksi dipulihkan",
        total.saturating_sub(outcome.failed_count)
    );
    for o in outcome.outcomes {
        if o.status != apply::ActionStatus::Done {
            println!("- {} : {}", o.path, o.note);
        }
    }
    let mut next = outcome.next;
    while let Some(after) = next {
        let page = store.undo_outcomes_page(session, after, catalog::PAGE_SIZE)?;
        for o in page.items {
            if o.status != apply::ActionStatus::Done {
                println!("- {} : {}", o.path, o.note);
            }
        }
        next = page.next;
    }
    Ok(())
}

fn cmd_sessions() -> anyhow::Result<()> {
    let app_data = app_data_dir();
    let journal_conn = journal::open(&app_data.join("journal.db"))?;
    for s in journal::list_sessions(&journal_conn)? {
        println!(
            "{} | {:?} | {} dipindah, {} dikarantina | {}",
            s.id, s.status, s.files_moved, s.files_quarantined, s.label
        );
    }
    Ok(())
}

fn cmd_quarantine(args: &[String]) -> anyhow::Result<()> {
    let app_data = app_data_dir();
    let q = quarantine::Quarantine::open(&app_data)?;
    match args.first().map(|s| s.as_str()) {
        Some("list") => {
            for r in q.list()? {
                println!("{} | {} | {} B", r.id, r.original_path.display(), r.size);
            }
            Ok(())
        }
        Some("restore") => {
            let id: i64 = args.get(1).ok_or_else(|| anyhow!("missing id"))?.parse()?;
            let o = q.restore(id)?;
            println!("Dipulihkan ke {}", o.path().display());
            Ok(())
        }
        Some("purge") => {
            let mut days = 30i64;
            if let Some(pos) = args.iter().position(|a| a == "--retention-days") {
                days = args
                    .get(pos + 1)
                    .ok_or_else(|| anyhow!("missing value"))?
                    .parse()?;
            }
            quarantine::validate_retention_days(days)?;
            let report = q.purge_expired(days, quarantine::now_secs())?;
            println!(
                "{} file ({} B) dihapus permanen setelah retensi",
                report.count, report.bytes
            );
            Ok(())
        }
        _ => Err(anyhow!(
            "usage: tidyr quarantine list | restore <id> | purge"
        )),
    }
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[allow(dead_code)]
fn _unused_path(_p: &Path) {}
