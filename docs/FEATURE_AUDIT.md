# Feature Audit — Tidyr Expansion

**Status:** audit complete; prerequisite safety/backend implementation approved and in progress.

## Scope and interpretation

The supplied specification calls the application “Beres” and the workspace `/beres`. This repository is **Tidyr**, with workspace `tidyr/`, packages `tidyr-core` / `tidyr-cli`, and application ID `id.tidyr.app`. Extend these existing packages; do not create a parallel workspace or rename the product implicitly.

Reviewed inputs: [README](../README.md), [project explanation](../PROJECT_EXPLANATION.md), [safety contract](../tidyr/docs/SAFETY.md), core and CLI sources, desktop/Android shells, storage plugin, frontend, manifests, and CI/release workflows. Source references below are repository-relative and reflect this audit snapshot.

- **EXISTS:** the complete requested behavior is implemented, not merely a similarly named type or a documentation claim.
- **PARTIAL:** an existing implementation or meaningful portion must be extended in place.
- **MISSING:** the requested capability is absent; its implementation must still reuse existing infrastructure.
- Status is against the complete feature specification, including its applicable desktop/mobile and user-facing requirements. Implementation presence is not runtime verification.

No complete F1–F22 requirement qualifies as EXISTS unchanged. Numerous underlying capabilities **do** exist and must not be rebuilt; see the reuse inventory.

## F1–F22 inventory

| ID | Requested feature | Status | Existing evidence and required extension |
|---|---|---|---|
| F1 | Empty files and cascading empty folders, quarantined | **EXISTS** | Zero-byte files and cascading empty folders are quarantined, never deleted: `catalog::build_empty_files`/`build_empty_directories`, `Action::QuarantineEmptyDir`, `Quarantine::prepare_directory`, atomic no-replace empty-dir move on Linux/Windows, and identity+child-count dependency proof rechecked on restore and purge. `DeleteEmptyDir` is history-only and refuses forward execution. Android SAF mirrors this with `quarantine_empty_file`/`quarantine_empty_directory` plus explicit `empty_directory` proof. Regressions: `tests/empty_cleanup.rs` (4), `tests/saf_empty_cleanup.rs` (7). |
| F2 | Configurable, sortable large/old-file suggestions | **EXISTS** | `rules::LargeOldReviewConfig` (bounded 1 MiB..1 TiB, 1..36500 days, optional category scope) is persisted in desktop `Settings.review`; `catalog::build_review_suggestions` emits always-disabled `Category::Tinjauan` move suggestions into the review folder, bounded and paged. `PlanStore::suggestions_page` sorts by SQLite (size desc / mtime asc / name asc) with a keyset cursor and a page total. CLI: `--large-mb`, `--old-days`, `--review-category`. Defaults are OFF and produce byte-identical plans to before. Regressions: `tests/large_old_review.rs` (11). |
| F3 | Persisted folder and glob exclusions | **EXISTS** | `rules::Exclusions`/`ExclusionRule::{Folder,Glob}` with a dependency-free glob matcher (`*` per segment, `**` across, `?` single char). Patterns are validated (no empty, `*`, `**`, or `..` escape) and matched lexically on the canonical path plus its root-relative form, so folder prefixes still work exactly as before. Persisted as `Settings.excluded_globs` (`serde(default)`, old files valid); desktop builds the set per scan and the app data dir is always excluded. Regressions: `tests/exclusions.rs` (6). |
| F4 | Multi-folder scan and cross-folder duplicates | **EXISTS** | `catalog::scan_many` traverses several folders into one catalog, refusing nested or duplicate roots and recording every root in `scan_state.roots` (`Plan.roots`, `PlanStore::roots`/`owns`). Dedupe is unchanged and now spans folders, so one group can contain copies from two roots with a single keeper. Organization and review resolve each file's own root, so nothing is moved across roots. Desktop `scan_folder_cmd` takes an optional `paths` list, validating every folder independently; Home accepts multiple dropped folders. Regressions: `tests/multi_root.rs` (6). |
| F5 | Oldest/newest/shortest/preferred-folder keeper strategies | **EXISTS** | `keeper::KeeperStrategy::{Weighted,Oldest,Newest,ShortestPath,PreferredFolder}` on the existing `KeeperConfig` (additive `serde(default)`; `weighted` stays the default so unconfigured runs rank exactly as before). `recommend` calls the strategy, `reason_with_strategy` explains the choice actually made, and `PreferredFolder` without a folder is rejected instead of ranking arbitrarily. Persisted as `Settings.keeper`; Settings has a strategy selector. Regressions: `tests/keeper_strategies.rs` (8). |
| F6 | Per-category byte totals/cards from scan results | **EXISTS** | The classifier result is persisted per row at scan time (`scan_entries.category`, indexed), so `PlanStore::category_usage` is a single `GROUP BY` ordered by size: no second disk pass and no in-memory tree. `reclaimable_bytes` stays separate so a card never mixes "on disk" with "would be freed". Desktop command `category_usage`; `PlanView` renders one card per non-empty category. Rows written by older builds are skipped rather than guessed. Regressions: `tests/category_usage.rs` (5). |
| F7 | English dictionary and language setting | **EXISTS** | `ui/src/lib/i18n/index.ts` is a reactive store over `id.ts`/`en.ts`: every component reads `$t`, so a switch re-renders the running screen. Settings has a language selector that persists to `localStorage`, `App.svelte` restores it before first render, and unknown values fall back to Indonesian. `en.ts` mirrors every Indonesian key and value shape. Hardcoded prose in core/native reasons remains Indonesian by design (structured codes), which is documented rather than claimed translated. Regressions: `ui/tests/i18n.test.mjs` (5), verified in a real browser. |
| F8 | Declarative JSON/TOML rules, first-match-wins | **EXISTS** (move/rename) | `rules::{RuleCondition,RuleAction,UserRule,RuleSet}`: serde JSON, `deny_unknown_fields`, ordered first-match-wins, validated all-or-nothing (empty condition, inverted byte range, escaping destination, a template that drops `{name}`, and duplicate ids are refused). Conditions: name glob, name contains, extension, min/max bytes, min age, source folder, classification category. Actions are the existing `Move`/`Rename` only, so the executor and inverse are already proven; `Category::Rules` keeps them separable. Persisted in `Settings.rules` and applied before review/organization, never claiming a quarantined file. `copy` is deliberately NOT implemented: it has no durable inverse yet (see the open decision). Regressions: `tests/user_rules.rs` (8). |
| F9 | Editable/duplicable Downloads/Photos/Study/Work presets | **EXISTS** | `rules::{RulePreset,PresetLibrary}` on top of the F8 `RuleSet`: four built-ins (Unduhan, Foto, Kuliah, Kerja) are constructed fresh per call so a caller cannot mutate a shipped default; `duplicate` produces a user-owned copy with namespaced rule ids; `PresetLibrary::save/remove/all` store only user copies and refuse a reserved built-in id or a `built_in` flag. Activating a preset just installs its rules into the same engine, so no second planner exists. Shell commands: `list_presets`, `save_preset`, `activate_preset`. Regressions: `tests/presets.rs` (9). |
| F10 | Bulk rename templates, live preview, creation date, undo | **EXISTS** | `rules::{validate_rename_template, preview_bulk_rename, rename_actions}` with `{name}`, `{ext}`, `{date}`. A template must keep `{name}` and may not contain a separator, so a batch can never scatter files or drop identity. The preview is a pure dry run that reports suffixed collisions, unchanged rows and unrenderable files; accepted rows become the existing `Rename` action under a distinct `Category::Rename`, riding the proven journal/undo path. The shell recomputes from the same candidate set so the applied batch cannot drift from the reviewed one. Regressions: `tests/bulk_rename.rs` (9). |
| F11 | Strictly allowlisted junk/temp quarantine | **EXISTS** | `rules::{JunkRule,JunkPolicy}` with three narrow rule kinds: aged installers, an explicit temp-extension allowlist (`tmp`, `temp`, `part`, `crdownload`, `download`) and a name marker. Off by default; validation rejects empty/odd extensions, negative ages and blank markers. Junk becomes the existing `Quarantine` action under `Category::Junk` with its own reason, so it is restorable for the retention period rather than deleted, and it never double-claims a file the plan already handles. Regressions: `tests/junk.rs` (7). |
| F12 | CSV/JSON plan and history exports; path-safe logs | **EXISTS** | `catalog::{ExportFormat,ExportPlanRow,ExportSessionRow,export_session_rows}`; `PlanStore::export_plan_rows` walks bounded pages and `render_plan_report`/`render_session_report` are pure formatting (JSON or RFC-4180-style CSV with doubled quotes). Paths appear **only** in the export the user requested, never in a log: a regression asserts no `.log` file is produced. Session rows count recorded outcomes and not-applied entries, and exports are byte-stable. Shell commands `export_plan_report`/`export_history_report` return text for the caller to save. Regressions: `tests/export_report.rs` (7). |
| F13 | WhatsApp type/month/sent organization | **EXISTS** | `rules::whatsapp_preset` splits WhatsApp media into Gambar/Video/Audio through the shared F8/F9 preset engine; `whatsapp_layout` classifies the path segments (`image`, `video`, `audio`, `voice`, plus `Sent`) purely lexically, so no rule claims a message was received. Matching uses segment runs anywhere in the path, which is required because Android locates the tree at `Android/media/com.whatsapp/WhatsApp/Media/...`. Regressions in `tests/grouping_rules.rs`. |
| F14 | Screenshot and camera grouping using patterns/EXIF | **EXISTS** | `rules::photo_grouping_preset` routes screenshot names to `Gambar/Screenshot` and camera-named images through the existing rename template, and every rule is scoped to `FileCategory::Gambar`. EXIF dating stays in the single `classify::photo_date` reader (EXIF with mtime fallback), reused as-is. Regressions in `tests/grouping_rules.rs`. |
| F15 | Optional byte verification before quarantine, default off | **EXISTS** | `rules::VerifyPolicy` (off by default) plus `PlanStore::verify_duplicate_groups`, which streams both files in 64 KiB blocks with cancellation and refuses the group with `duplicate-bytes-disagree` rather than planning it. It supplements BLAKE3 and never replaces it, so a false negative cannot invent a duplicate. Regressions in `tests/grouping_rules.rs` (9 total across F13-F15). |
| F16 | Debounced desktop watcher, approval plans, constrained automation, tray/login | MISSING | Desktop registers dialog/updater only (`tidyr/src-tauri/src/desktop.rs:577–604`). No watcher, tray/autostart settings, rule-level auto-apply policy, or safe-new-folder classifier exists. Reuse scan/plan/apply and never interpret watching as permission to quarantine automatically. |
| F17 | Weekly/monthly prepared scans; Android WorkManager | MISSING | No persistent schedule model, due-time computation, notification flow, or WorkManager worker exists. Android activity only initializes edge-to-edge (`tidyr/src-tauri/gen/android/app/src/main/java/id/tidyr/app/MainActivity.kt:6–10`). Desktop scheduling must explicitly require the app/tray to be running; Android workers must only prepare reviewable plans. |
| F18 | Optional 64-bit dHash similar-image review | **EXISTS (desktop)** | Default-off `Settings.similarity`, optional core `similar-images` feature, JPEG/PNG/WebP decoding through existing content streams, and bounded scan-catalog perceptual pairs. Results are paged separately from actions and BLAKE3 duplicate groups: no selection, quarantine or apply path. Desktop opt-in applies to the next explicit folder scan; no Android worker or background detection. Regressions: `tests/similarity.rs`. |
| F19 | Optional broken symlink, filename, magic-byte diagnostics | **EXISTS (desktop)** | Default-off `Settings.diagnostics` feeds a separate, bounded, paged review from existing scan file rows and symlink observations. `FileBackend::read_link` and component-wise metadata checks distinguish confirmed missing targets from unresolved/excluded/out-of-scope targets without opening target contents. Portable filename warnings and positively recognized 64-byte header/extension mismatches never create actions, change classification, or repair files. No new dependency, scanner, mutation route or Android worker. Regressions: `tests/diagnostics.rs`, `ui/tests/diagnostics-view.test.mjs`; native Windows runtime behavior remains unverified. |
| F20 | Optional duplicate folder content trees | **EXISTS (desktop)** | Default-off `Settings.folder_duplicates` adds a separate, paged, review-only panel. `tidyr/crates/tidyr-core/src/folder_duplicates.rs` aggregates complete scan-catalog trees bottom-up using relative names, entry kinds, sizes and full BLAKE3 hashes; the existing streaming hasher and metadata/scope guards are reused. Empty children count; incomplete, excluded, unreadable, changed or symlink-containing trees cannot match. No action, keeper or reclaimable-space claim. Regressions: `tests/folder_duplicates.rs`, `ui/tests/folder-duplicates-view.test.mjs`. |
| F21 | Optional ZIP/deflate archival with journaled undo | **IN PROGRESS (desktop)** | Audit confirmed no ZIP action/codec/inverse exists; installer “archival” is only a move. Extend existing Plan/PlanStore/apply/journal/quarantine with `Action::Archive`, never a second executor. User approved optional patched ZIP 9.9.0 with defaults disabled and Deflate only. Runtime default off; one unchecked ZIP proposal per old file, original retained in quarantine after content verification, generated ZIP quarantined on undo. No Android or automation integration. |
| F22 | Optional Windows file-ID hardlink accounting | MISSING | Unix uses device/inode (`tidyr/crates/tidyr-core/src/scan.rs:254–257`); non-Unix returns `None` (`scan.rs:259–262`). Reuse `FileEntry.file_id` and dedupe accounting; add Windows identity behind its own default-off feature. Mixed alias/copy groups also require accounting by distinct physical files (`dedupe.rs:283–293`). |

## Existing infrastructure to skip rebuilding

| Existing capability | Evidence | Reuse/merge decision |
|---|---|---|
| Source identity and streaming readers | `tidyr/crates/tidyr-core/src/source.rs:30–38,114–159`; Android `NativeReader` in `tidyr/src-tauri/src/android.rs:91–130` | Extend/adapt these contracts for FileBackend. No parallel path/URI type or second content reader. |
| Recursive scan, metadata, exclusions, cancellation | `tidyr/crates/tidyr-core/src/scan.rs` | Extend the scanner for F1–F4/F6/F19; do not independently walk files for each feature. |
| BLAKE3 staging, source-aware grouping, streaming comparison | `tidyr/crates/tidyr-core/src/dedupe.rs` | Shared by desktop, SAF, MediaStore, F4/F15/F20. Change partial sampling once, with cache-version invalidation. |
| Keeper decisions and validation | `tidyr/crates/tidyr-core/src/keeper.rs`; `plan.rs:176–213`; `mobile.rs:271–321` | Extend policies; do not replace working manual selection or create feature-specific keeper algorithms. |
| Classification, screenshot detection, EXIF dating | `tidyr/crates/tidyr-core/src/classify.rs` | Shared by summaries, rules, camera grouping, and presets. |
| Organization destinations and collision suffixing | `tidyr/crates/tidyr-core/src/rules.rs` | One rules implementation for F8/F9/F11/F13/F14 and template support shared with F10. |
| Plan/action, preview, journal, quarantine, undo | `tidyr/crates/tidyr-core/src/{plan,journal,quarantine,apply}.rs` | Extend these rather than introducing a new executor/journal. Preserve historical journal readability; reject malformed records safely. |
| Android plans and durable operations | `tidyr/crates/tidyr-core/src/mobile.rs`, `saf.rs` | MediaPlan and SafPlan already exist in addition to desktop Plan. Reconcile these existing contracts explicitly; a fourth plan family is not an acceptable shortcut. |
| Native storage bridge and grants | `tidyr/plugins/tauri-plugin-storage-android/android/src/main/java/id/tidyr/storage/{StoragePlugin,SafBridge,MediaBridge,NativeSupport}.kt` | SafBackend must delegate to this bridge. Preserve local-only providers, persistent grants, same-volume moves, consent and unsupported-operation errors. |
| Settings, review/history views, i18n dictionary | `tidyr/src-tauri/src/desktop.rs:520–571`; `tidyr/ui/src/lib/{store,api}.ts`, `lib/components/`, `lib/i18n/id.ts` | Extend current settings and components; preserve manual folder picking, themes and existing virtualized desktop lists. |

### Cross-feature consolidation

- F1/F11: one quarantine lifecycle, including directories, not two cleanup executors.
- F2/F6: scan-derived metadata views, not extra traversals.
- F3/F8: share bounded/validated glob semantics where appropriate; scanner exclusion remains distinct from first-match action rules.
- F8/F9/F13/F14: one rule representation with presets as editable data.
- F8/F10: one rename-template implementation and collision allocator.
- F4/F15/F18/F20: shared source identities, content streams, grouping/keeper protections; similarity remains semantically distinct from exact equality.
- F16/F17: both submit into the existing plan-review lifecycle; neither gets an independent mutation path.

These are the skipped/merged implementation decisions to carry into per-feature commit/PR notes. No feature implementation is claimed by this document.

## Safety conflicts: resolve before adding mutation features

These findings contradict the specification's assumption that all listed invariants are already guaranteed. They are static source findings, not newly executed failure reproductions.

### S1 — Mutation-before-completion crashes can escape rollback

`tidyr/crates/tidyr-core/src/apply.rs:207–246` records intent, performs the action, then stores the actual destination/completion. Some journal write errors are ignored. `undo_session` retains only completed entries (`apply.rs:373–374`). `quarantine_file` additionally moves the source before inserting its quarantine record (`quarantine.rs:97–115`). A process death in these windows can leave a moved file outside the rollback set or without its quarantine mapping.

Required foundation: persist the actual reserved destination and inverse before mutation, reconcile unfinished entries by verified identity, propagate journal failures, and test kills/failures at the real mutation boundaries. Merely setting `done=true` earlier would falsely report success and is not a fix.

### S2 — CLI replaces approved fingerprints with current metadata

`tidyr/crates/tidyr-cli/src/main.rs:135–160` loads a plan, then rescans and uses current size/mtime for apply. This is not a comparison against the reviewed scan snapshot. Additionally, `fingerprint_ok` accepts existence when a fingerprint is missing (`tidyr/crates/tidyr-core/src/apply.rs:283–288`). Persist the reviewed fingerprints as part of the plan contract and fail closed for missing file fingerprints.

### S3 — Keeper protection is not revalidated at desktop apply

Planning validates keeper indices, but desktop `apply_plan` does not revalidate a surviving matching keeper before quarantining nonkeepers (`tidyr/crates/tidyr-core/src/keeper.rs:178–190`; `apply.rs:111–159,318–343`). A keeper removed or changed after review must prevent quarantining the remaining matching sources. New rules and optional detectors must protect keepers across all categories, not just duplicate-generated actions.

### S4 — Retention accepts zero/negative values below the configured lifecycle

`tidyr/crates/tidyr-core/src/quarantine.rs:207–208` performs unchecked signed retention arithmetic. CLI parses arbitrary signed days (`tidyr/crates/tidyr-cli/src/main.rs:230–238`); the desktop command also forwards arbitrary values (`tidyr/src-tauri/src/desktop.rs:448–455`). Negative retention can select newly quarantined files for purge. Validate positive bounded values in core; preserve the separately approved SAF minimum of 30 days (`saf.rs:19`). Do not rely on a UI slider as the safety boundary.

### S5 — Missing destination ancestors can bypass symlink protection

`tidyr/crates/tidyr-core/src/safety.rs:37–48` falls back to lexical normalization when the complete destination does not exist. Existing symlink ancestors are then not resolved before `apply.rs:295` authorizes the destination and `quarantine.rs:293–296` creates its parent directories. Resolve the nearest existing ancestor and enforce boundaries again at mutation time; do not weaken existing protected-path behavior.

### S6 — Restore identity and journal decoding are too permissive

`tidyr/crates/tidyr-core/src/quarantine.rs:140–170` verifies restored/already-restored data by size even though the stored record contains a hash. `apply.rs:533–585` can fall back to path/name heuristics. `journal.rs:278–284` silently turns an unrecognized serialized action into empty-path DeleteEmptyDir. Future Copy/Archive records and recovery must reject unknown/corrupt data rather than invent an action or restore an unverified sibling.

### S7 — SAF cannot yet recover uncertain mutations after restart

`tidyr/src-tauri/src/android_saf.rs:527–545` only lists payloads; it does not reconcile uncertain native moves. Undo only accepts Moved (`android_saf.rs:445–447`). Android startup/refresh loads MediaStore history but not SAF history (`tidyr/ui/src/AndroidApp.svelte:47–50,84–85`). The existing Unknown state safely avoids replay, but is not a completed resume/rollback implementation.

### S8 — Current empty-directory behavior conflicts with F1

`DeleteEmptyDir` permanently removes empty directory objects and recreates names during undo (`tidyr/crates/tidyr-core/src/apply.rs:345–355,479–493`). The new requirement explicitly says quarantine, never delete. F1 must change planning/execution semantics while retaining support for existing historical journal entries. Core/native SAF currently reject directory moves, so directory quarantine is not achieved by simply changing the UI label.

### S9 — Large-batch confirmation is not a core execution guard

`tidyr/crates/tidyr-core/src/plan.rs:553–561` measures only quarantine bytes, not all affected move/rename bytes. `apply_plan` accepts no confirmation token (`apply.rs:111–159`), and CLI applies directly (`tidyr/crates/tidyr-cli/src/main.rs:161–166`). The specification requires confirmation for >50 quarantines **or** >1 GB. Define and enforce the shared approval boundary across callers rather than adding more UI-only prompts.

## Other concrete defects affecting the expansion

- **Keeper index rendering:** `tidyr/ui/src/lib/components/PlanView.svelte:152–156,317–327` appends a keeper from beyond a truncated group but treats the rendered position as its original index. Preserve original indices so the badge/button addresses the correct member.
- **SAF organization is disconnected:** UI binds `safMode` but calls `saf.scan(..., false)` (`tidyr/ui/src/AndroidApp.svelte:113,199`). The coordinator unconditionally requires a quarantine-session folder even for organization-only plans (`tidyr/src-tauri/src/android_saf.rs:340–352`).
- **SAF navigation/history:** an existing `safPlan` masks unrelated views, while plan navigation checks only the MediaStore plan (`tidyr/ui/src/AndroidApp.svelte:159,212`). Several SAF states lack labels in `lib/i18n/id.ts:76–90`.
- **Source type duplication:** `tidyr/ui/src/lib/platform/android.ts:4–7,69` models SourceId as MediaStore-only even for SAF documents. Reuse the exhaustive union already in `tidyr/ui/src/lib/api.ts:8–11`.
- **Picked documents are not a complete workflow:** Android file selections do not establish `safTree`, so scan returns without processing them (`tidyr/ui/src/AndroidApp.svelte:99–110`). Do not count the file picker alone as document cleanup support.

## Mobile/backend requirements

| Requirement | Present | Missing or constrained |
|---|---|---|
| FileBackend with FsBackend/SafBackend | SourceId, ContentReader, FileReader, NativeReader and native SAF operations | No complete listing/metadata/mutation trait exists. Extend existing seams in one coordinated caller migration; do not introduce a competing URI/path abstraction. Backend primitives must not bypass journal authority. |
| Persisted SAF access, no broad storage permission | Native persisted read/write checks, local provider filtering, same-volume moves (`SafBridge.kt:24–127,242–273`) | Persist/reload selected grants in the app workflow; implement explicit capabilities for unavailable copy/rename/directory operations. Do not claim every provider supports every trait method. |
| MediaStore consent | Journal-before-consent, trash/restore, provider-state reconciliation (`android.rs:460–568`; `StoragePlugin.kt:132–170`) | Preserve this distinct consent model; do not replace it with generic SAF mutations or request broader permissions. |
| Process-death recovery | MediaStore history reconciliation exists (`android.rs:522–568`) | SAF uncertainty and desktop pending-entry gaps S1/S7 remain. |
| Default arm64/AAB | Current release APK contains arm64; Android configuration is API 33/36 | `tauri.android.conf.json` does not establish an arm64-only default build command. Only a debug AAB was found locally; a release AAB and split/default policy remain unverified. |
| Touch/back/share | Existing Android buttons and native result callbacks | No application-specific back navigation or SEND/SEND_MULTIPLE ingestion in MainActivity/launcher manifest. Temporary share grants are rejected by today's persisted-read contract; ingestion must handle consent/persistence honestly. |
| DeviceProfile and battery policy | Fixed two-thread Rust pool (`android.rs:28–31`); bounded native workers/requests in NativeSupport.kt | No available-RAM/low-RAM/core profile or battery-aware admission. Mobile concurrency must stay at most two and be reduced when appropriate. |

## Performance and memory baseline

The existing implementation streams **file contents**, not the entire metadata lifecycle.

| Requirement | Source observation | Required change |
|---|---|---|
| Bounded metadata pipeline | `ScanResult` retains all files/directories/errors; dedupe creates whole-input maps and plans clone group entries (`scan.rs:85–95`; `dedupe.rs:145–309`; `plan.rs:250–253`) | Bounded traversal/queues plus SQLite-backed indexing and paged plan/review data. Adding a bounded channel while collecting every result into a Vec does not satisfy this requirement. |
| 16 KiB head/tail plus size | Current constants are 64 KiB and 1 MiB threshold; the partial digest does not include size directly (`dedupe.rs:22–25,420–470`) | Change shared sampling once and invalidate partial-cache format. Keep full BLAKE3 and streaming read/cancellation behavior. Nonseekable providers may require consuming intervening bytes; report that cost honestly. |
| Incremental cache, prepared statements, batches | WAL exists, but cache writes use individual statements/autocommits (`cache.rs:16–45,49–89`) | Reuse the database with statement caching/bounded transaction batches. Android callers currently pass no hash cache (`android.rs:315`; `android_saf.rs:283`). |
| Avoid repeated reads | SAF hashes every document before running the dedupe pipeline again (`android_saf.rs:252,281–283`) | Deduplicate first; obtain a full content snapshot for other selected mutating candidates only when needed. |
| Device-aware pool | Android fixed two-thread pool; desktop uses Rayon pipeline without a DeviceProfile pool | Shared core profile/configuration, platform-supplied facts, bounded buffers and cancellation per chunk. |
| Time-based progress limit | Scanner emits every 200 files (`scan.rs:237–240`), apply each action, Android each dedupe callback | Time-based throttling no faster than 10 events/second, with final/terminal delivery. File-count throttling alone does not enforce a rate. |
| Virtualization/lazy loading | Desktop plan/history windows already exist; Android grows `slice(0,limit)` lists | Retain desktop virtualization; add bounded mobile review/history windows, lazy thumbnails/routes as needed. |

No scan latency or peak-RSS benchmark was run during this audit. No performance delta or “no regression” claim is established.

## Dependency, build, and size audit

### Observed local artifact sizes

Measured with `stat`, without rebuilding:

| Artifact | Bytes | Interpretation |
|---|---:|---|
| Existing arm64 release unsigned APK | 8,270,313 | Packaging-size snapshot, not a reproducible build result for a pinned audit revision |
| Existing debug APK | 165,994,812 | Debug symbols/tooling; not the production size budget |

Paths: `tidyr/src-tauri/gen/android/app/build/outputs/apk/universal/{release/app-universal-release-unsigned.apk,debug/app-universal-debug.apk}`.

No Windows NSIS installer or release AAB was found in the inspected local output locations. Do not report an installer/AAB size baseline or size delta without producing/measuring it.

**Agreed Android budget:** arm64 lite release APK ceiling **12 MiB**. The user approved this limit after measuring 8,279,025 bytes. Windows NSIS lite target **10 MiB** remains provisional until the first local/CI Windows installer measurement. Optional-feature builds must report separate deltas and cannot silently consume the lite budget. Debug APKs, AAB upload sizes, and installed sizes are different metrics. Budget enforcement must name the artifact/configuration and fail when its agreed ceiling is exceeded.

### Configuration and dependency evidence

- `tidyr/Cargo.toml:17–22` already uses `opt-level="s"`, LTO, one codegen unit, stripping, and **panic="abort"**. Abort is existing policy, not a newly justified optimization. S1/S7 must be repaired before claiming abort/crash safety. Do not substitute unwinding as a journal fix.
- Direct dependency declarations frequently leave default features enabled (`tidyr/crates/tidyr-core/Cargo.toml:11–24`, shell Cargo.toml). Audit required features per target before disabling defaults; blindly removing Tauri runtime features would break the desktop surface.
- Ran `cargo tree -d --offline --locked` in `tidyr/`. Duplicate-version families include base64, bitflags, thiserror, and TOML tooling across transitive dependency chains. They are not proof that all versions can be safely unified; do not force incompatible transitive versions or update the lockfile indiscriminately.
- `cargo-bloat`, `cargo-udeps`, `cargo-audit`, and `cargo-deny` were not found on PATH. No installation or new network calls were made. Their results are **not available**, not passing.
- Ask before adding heavy or >100 KB dependencies. Expected approval candidates include image decoding, watcher/notification integrations, ZIP support, Criterion, and Android WorkManager. Their actual size effects have not been measured. Reuse JSON support; no heavy YAML dependency is needed.

## Verification and CI gaps

Existing CI (`.github/workflows/ci.yml`) runs fmt, core/CLI clippy/tests, frontend check/build, and platform shell compilation. Release workflow (`.github/workflows/release.yml`) packages desktop targets. No edits to either workflow were made in this audit.

Missing: audit/deny gate, size-budget enforcement, release Android AAB/ABI gates, optional-feature matrix, and measured performance/RSS regression gates.

Existing tests to extend, not replace:

- `tidyr/crates/tidyr-core/tests/acceptance.rs:49–84,129–223`: 5,000-file / 500-duplicate fixture and apply/undo.
- `acceptance.rs:226–282`: directory tree restoration.
- `acceptance.rs:284–396`: recovery tests. The second test mutates, then records and marks done; it does not exercise death between mutation and completion.
- `acceptance.rs:399–545`: cancellation and randomized apply/undo identity.
- `acceptance.rs:547–633`: ignored 100k fixture timing/RSS printer. It is not Criterion, a 50k generator, or a regression threshold gate.
- Existing `saf.rs`, `mobile.rs`, `scan.rs`, `dedupe.rs`, `keeper.rs`, `quarantine.rs`, and cache/journal tests provide reusable safety coverage, not proof of missing features.

Required feature verification: deterministic unit cases, tempdir-only mutation integration, apply/undo properties for every new action, and invariant-to-test updates in `tidyr/docs/SAFETY.md`. Add the requested parameterized 50k/5k fixture without changing the existing 5,000-file test command. Use small representative inputs for iterative measurements; run the full requested fixture only as a final scoped gate. UI changes require actual browser/native-surface proof, not merely typechecking.

### Commands and evidence from this audit

- Read-only source/document inspection and parallel core/CLI + shell/UI reviews.
- `lsp status`: configured Rust analyzer is unavailable (`Unknown binary 'rust-analyzer'`). No symbol-rename/refactor actions attempted.
- `cargo tree -d --offline --locked`: completed; duplicate dependency versions observed.
- `command -v cargo-bloat cargo-udeps cargo-audit cargo-deny`: none found.
- `stat`: APK sizes above.
- `df -h .`: approximately 4.9 GB free at inspection; no caches or user files deleted.
- No application tests, builds, formatting, linting, device mutations, dependency installs, commits, pushes, or deployments performed for this audit. Previous-session test results are not represented as new proof.

## Implementation checkpoint and order

The requested “Phase 1, no architecture change” conflicts with the cross-cutting instruction that **all new features use FileBackend and all existing callers are refactored in one commit**. The bounded-memory requirement also cannot be met by preserving the existing whole-input Vec contract unchanged.

**Approved decision:** the user selected `foundation_first`: a prerequisite foundation stage before F1, without relaxing safety invariants or automatically approving heavy dependencies.

1. Repair and regression-test S1–S9 in the existing safety/journal paths; preserve historical records and fail closed on uncertainty.
2. Define FileBackend capabilities around existing SourceId/ContentReader and migrate existing callers once, including real native SAF adapters. Keep decisions in core and native I/O in the plugin. Do not add fake unsupported fallbacks or a fourth execution engine.
3. Establish the bounded metadata/cache/profile contract and baseline artifacts/measurement harness, reusing existing SQLite and cancellation.
4. Then implement F1–F7, F8–F15, F16–F17, F18–F22 in order. Each feature gets its own selective local commit, focused verification, id/en strings, README/safety updates, and skipped/merged notes. Request dependency approvals when needed. No push/deploy.

This document is the mandatory first deliverable, **not completion of the feature phases**. The source findings above describe the pre-implementation baseline; each repaired finding must gain focused regression evidence before being reported as resolved.

## Safety foundation verification checkpoint

Implemented prerequisite repairs for S1–S7 and S9 in the existing desktop,
CLI, and Android paths. S8 remains the explicit F1 quarantine cutover after
the backend migration; F1–F22 are not reported complete by this checkpoint.

| Verification actually executed | Result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy -p tidyr-core -p tidyr-cli --all-targets --offline -- -D warnings` | Passed |
| `cargo test -p tidyr-core -p tidyr-cli --offline` | 132 passed; 1 existing ignored benchmark; 4.63 seconds |
| `npm run check` | 0 errors; 2 pre-existing tsconfig warnings |
| `node --test tests/keeper-view.test.mjs` | 2 passed: compiled keeper-card identity and dictionary-key parity |
| `npm run build` | Passed |
| Isolated CLI scan → apply → undo | Exact file paths and bytes restored in a disposable fixture |
| Managed browser preview | Actual onboarding, plan review, and keeper-button interaction; no browser errors observed |
| arm64 Android debug build | APK produced; installed and launched on API 35 |
| Android recovery UI | History opened through actual UI controls without an application error; unavailable media stayed unknown/not-applied |
| arm64 Android release build | Unsigned APK produced: 8,279,025 bytes |

The release artifact is 8,712 bytes larger than the artifact measured at audit
start. This is an artifact-to-artifact comparison, not attribution of every
byte to one patch. Windows installer size remains unmeasured.

The current incremental debug APK is 317,714,764 bytes, including an
uncompressed 151,719,456-byte native library and archive overhead. It is not
the release footprint or a production-budget result.

A regression caused by introducing per-entry SQLite FULL synchronization was
removed by preserving the original WAL NORMAL process-death threat model.
The bounded 110-file micro improved from 393/370 ms apply/undo to 52.5/33.8 ms;
these figures do not claim performance on a 2 GB physical device. Neither
power-loss recovery nor native SAF move/undo consent was newly proven by the
history-screen smoke check.

English messages now mirror the Indonesian dictionary, including SAF recovery
states; language switching and full removal of hardcoded prose remain F7.

### Dependency approval

The user explicitly approved these dependency families when their feature
phases arrive: `notify`, AndroidX WorkManager, `image` (JPEG/PNG/WebP only,
default features disabled), ZIP/deflate, and development-only Criterion.
Optional detectors remain disabled by default. This does not authorize cloud,
telemetry, broad storage access, or new application network calls. Package
downloads, if needed, remain a separate tooling/network decision.

The user subsequently approved build/test package downloads from crates.io,
npm, Google Maven/Maven Central, and the RustSec advisory database. This is
tooling-only permission, not permission for new application network behavior.


### Dependency security gate result

The advisory gate is now **green with a fixed, documented exception list**,
not waived warnings.

Fixed by a targeted `cargo update` (only the affected crates, no blanket
upgrade): `rustls 0.23.45 -> 0.23.46`, `rustls-webpki 0.103.15 -> 0.103.16`,
`url 2.5.8 -> 2.5.9`, which cleared 6 advisories (4 rustls, 1 rustls-webpki,
1 url). All 17 Rust test targets, clippy, fmt and the Android debug build were
re-verified afterwards.

Nine advisories remain and each is listed in `tidyr/.cargo/audit-exceptions.json`
with the crate, the exact advisory id, and why it is not Tidyr's code path:
six `zip` entries plus `cookie` (Tauri runtime internals), `webpki-root-certs`
(updater TLS roots), and `libsqlite3-sys` (bundled SQLite CVE with no patched
version in this line; Tidyr only runs SQL over local files it wrote).

`tidyr/scripts/check_audit.py` fails on any advisory that is **not** listed, so
a new vulnerability cannot hide behind existing exceptions. It also reports
stale exceptions that no longer apply. Four self-tests cover that behaviour,
including a guard that shipped crates (`tidyr-core`, `rusqlite`, `blake3`,
`walkdir`, `serde`) can never be excused. CI runs the gate and its self-tests.

This is an explicit, reviewable decision — not a claim that the remaining
advisories are harmless.


### Bounded processing foundation checkpoint

Production desktop/CLI, MediaStore, and SAF scans now use the shared
SQLite-backed catalog with bounded metadata/hash batches, stable cursor review
pages, persisted reviewed snapshots, and paged mutation/recovery results.
Partial hashing is size + first/last 16 KiB with a versioned cache format.
Device limits and scan-only low-battery cancellation do not block recovery.
Unused core `anyhow`, `tracing`, and `tracing-subscriber` dependencies were
removed after `cargo udeps` identified them; the repeated focused dependency
check then reported no unused dependencies.

Executed proof:

- Core/CLI tests: 168 passing across unit, acceptance, backend, catalog,
  resource, mobile catalog, and SAF catalog targets; one existing ignored
  benchmark. SAF folder creation was corrected to require a frozen indexed
  review in the same granted tree.
- Core/CLI all-target clippy `-D warnings` and format check passed.
- UI check: zero errors, two inherited tsconfig warnings; four compiled
  component regressions passed without opening websocket listeners.
- UI production build and real browser review/keeper rendering passed.
  Browser preview uses explicitly labeled simulated data, not native storage.
- Disposable CLI scan → reviewed manifest → apply → undo restored exact
  original paths and SHA-256 contents.
- Android arm64 debug and release APK builds passed. Measured release artifact:
  **8,416,753 bytes**, +137,728 bytes from the earlier 8,279,025-byte checkpoint;
  the explicit 12 MiB arm64-only gate passed. This artifact was measured before
  the subsequent unused-core-dependency removal; no size delta is claimed for
  that manifest-only cleanup.
- Criterion 110-file warm catalog scan/dedupe/plan interval:
  **19.313–22.130 ms** (estimate 20.932 ms), measured on this host. This is
  neither a 50k-file result nor a physical low-end-device guarantee.
- `cargo-bloat` CLI release attribution ran; LTO/stripping left 43% of `.text`
  unattributed, so per-crate estimates are not exact Android size deltas.
- Release-size gate regressions: three passed. CI YAML parsed successfully.

Native runtime limit: the updated APK installed and launched, but the emulator
again exited before the accessibility-tree/screenshot capture completed.
Current native paging/low-battery UI is therefore compiled and core-tested,
not claimed to have passed on-device end-to-end verification.
Feature phases F1–F22 remain separate from this foundation checkpoint.

### F1 on-device verification status

Real emulator (API 35) evidence for F1 SAF path:
`ACTION_OPEN_DOCUMENT_TREE` picker opened, `Documents/TidyrF1` selected,
`USE THIS FOLDER` then the system consent dialog
"Allow Tidyr to access files in TidyrF1?" -> `ALLOW` granted and persisted.
The subsequent scan/apply interaction could not be completed: the emulator
process is terminated by the environment right after boot
(`stop: Not implemented`, "Wait for emulator to shutdown gracefully") on
every attempt, including a supervised service and a single-call run.

Therefore F1's Android mutation path is covered only by the 7 core
`tests/saf_empty_cleanup.rs` regressions (directory proof is not a hash,
provider identity reconciliation without replay, hidden/unreadable/unselected
descendants block ancestors, bounded pages and stable selection ids). It is
not claimed as on-device verified.
