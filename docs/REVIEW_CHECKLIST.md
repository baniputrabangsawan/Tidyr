# Review checklist — F1–F15 and execution-path hardening

Branch: `feature/phase-1-2`, pushed as a backup. **Not merged, not pushed to `main`.**
Baseline: `origin/main` (37 commits behind the branch).

Everything below is measured on this host, Linux x86_64. Nothing here is inherited
from a CI run: where a gate could not run on this machine, it says so.

---

## 1. What each feature does

Each row is one commit. "Reuse" names the existing contract the feature extends
instead of a new subsystem.

| Feature | Commit | Behaviour | Reuse |
|---|---|---|---|
| Safety foundation | `136fd2a` | Reviewed snapshots, crash recovery, keeper protection, retention 1..=3650, protected destinations, restore integrity | existing `journal`, `safety`, `quarantine` |
| `FileBackend` | `d20055e` | One trait for desktop filesystem and Android storage | replaces ad-hoc `std::fs` calls |
| SQLite catalog | `b9e095e` | Bounded scan/plan/review/undo, `DeviceProfile`/`ResourcePolicy`, size gate, Criterion bench | `rusqlite`, existing hashers |
| F1 | `3ce0713` | Empty files and cascading empty folders go to quarantine, never delete | `QuarantineKind::EmptyDirectory` |
| F2 | `4db96dd` | Large/old file review, suggest-only, always `enabled: false` | `Category::Tinjauan` |
| F3 | `d3e7548` | Persisted folder and glob exclusions | `ExclusionRule`, `glob_matches` |
| F4 | `0b6c426` | Scan several folders into one plan with cross-folder dedupe | `Plan.roots` as mutation bound |
| F5 | `355a3e0` | Weighted / oldest / newest / shortest-path / preferred-folder keeper strategies | `keeper::select` |
| F6 | `dc5b6a6` | Per-category storage totals straight from scan rows | `scan_entries.category` |
| F7 | `4eca3b8` | Reactive i18n, language switch re-renders without reload | Svelte store |
| Advisory gate | `cc934ea` | `cargo-audit` on a documented exception list | `scripts/check_audit.py` |
| F8 | `6cc0707` | Ordered declarative rules emitting `Move`/`Rename` | `RuleCondition`/`RuleAction` |
| F9 | `d75e0f0` | Editable, duplicable rule presets | `PresetLibrary`, 4 built-ins |
| F10 | `fc19227` | Bulk rename with preview and journaled undo | existing rename journal path |
| F11 | `89bc8b4` | Strictly allowlisted junk → quarantine | `JunkPolicy` |
| F12 | `5a23470` | Plan and history reports as CSV/JSON, no paths in the log | `ExportFormat` |
| F13 | `758de4d` | WhatsApp organization as a rule preset | shared rule engine |
| F14 | `758de4d` | Screenshot/camera-photo grouping | shared rule engine |
| F15 | `758de4d` | Optional byte-by-byte duplicate verification | `VerifyPolicy` |

## 2. Execution-path hardening (this round)

One purpose: every mutation is either reversible or refused, and never silently
skipped.

| Change | Why |
|---|---|
| `rules::path_contains_segments` is now the single path matcher, and `mobile::is_whatsapp_path` delegates to it | The F13 preset silently never matched on Android, because the tree sits at `Android/media/com.whatsapp/WhatsApp/Media`, not at the path prefix. Prefix-only matching is the bug class. |
| `validate_surviving_keeper` takes the action category | A solo recorded copy means "unique file" for junk. For every group-based category the executor must still prove a survivor, so a forged or stale duplicate plan fails closed instead of emptying the group. |
| Quarantine adopts the hash it computed when the reviewed snapshot had none | `prepare_file` already verifies size and mtime and hashes the bytes. Refusing because the plan carried no hash blocked junk, rules and suggestions entirely. A recorded hash must still match exactly. |

### Regression tests (each names the bug it prevents)

`crates/tidyr-core/tests/hardening.rs`:

| Test | Bug it prevents |
|---|---|
| `android_whatsapp_tree_is_matched_mid_path` | prefix-only matching |
| `every_whatsapp_rule_actually_fires_on_the_android_layout` | a preset that parses but produces no actions |
| `quarantine_works_when_the_snapshot_has_no_recorded_hash` | hash-dependent refusal of junk |
| `a_unique_file_is_quarantined_without_a_duplicate_group` | keeper guard treating one file as an empty group |
| `every_duplicate_still_keeps_one_file_when_all_are_selected` | the invariant itself: selecting every copy is refused |
| `prop_every_action_variant_round_trips` | apply → undo must be the identity for `Move`, `Rename`, `Quarantine`, `QuarantineEmptyDir`, and must refuse the legacy `DeleteEmptyDir` |
| `plan_store_apply_and_undo_round_trips` | the reviewed-catalog path, not just an in-memory plan |
| `a_crash_mid_apply_rolls_back_through_the_journal` | a session left `in_progress` with a half-recorded action must recover from the database alone |
| `a_partial_apply_is_never_reported_as_fully_done` | a cancelled run must never claim work |

The property test asserts a **changed tree**, not a status string: it inventories
the tree by relative path and content hash before and after, so "undo said Done"
cannot pass while a file sits in the wrong place.

### Path-matching and hash-dependent audit

Every `starts_with` on a path and every hash-dependent check in
`tidyr-core/src` was read. Findings:

- **One real bug** (fixed): `mobile::is_whatsapp_path` compared string prefixes.
- The remaining `starts_with` calls are `Path::starts_with`, which is
  component-wise and therefore already segment-safe (`backend.rs:590`,
  `catalog.rs:2770`, `catalog.rs:2799`, `plan.rs:489`, `plan.rs:503`,
  `plan.rs:519`, `plan.rs:527`, `plan.rs:805`, `scan.rs:204`,
  `safety.rs:187`, `keeper.rs:108`, `rules.rs:392`, `rules.rs:1227`).
  No change needed; they cannot reproduce the bug.
- `catalog.rs:386`, `catalog.rs:445`, `catalog.rs:476`, `catalog.rs:507`
  compare canonicalized roots to decide ownership. Correct as-is.
- Hash-dependent checks after the fix: `apply.rs` (recorded hash must match),
  `backend.rs:642` (copy verification), `quarantine.rs` (verify on restore).
  All require a hash only when one was recorded; none refuse a file merely for
  lacking one.

## 3. Gate results — latest run on this branch

| Gate | Command | Result |
|---|---|---|
| Format | `cargo fmt --all -- --check` | pass |
| Lints | `cargo clippy -p tidyr-core -p tidyr-cli --all-targets --offline -- -D warnings` | pass, 0 warnings |
| Rust tests | `cargo test -p tidyr-core -p tidyr-cli --offline` | **23 test targets ok, 0 failed** (incl. 9 new hardening tests) |
| Script tests | `python3 -m unittest discover -s scripts -p 'test_check_*.py'` | 7 pass |
| Advisories | `PATH=/tmp/tidyr-audit-tools/bin:$PATH python3 scripts/check_audit.py` | `{"blocking": 0, "excused": 9, "stale": 0}` |
| UI types | `npm run check` | 0 errors, 2 pre-existing tsconfig warnings |
| UI tests | `node --test tests/*.test.mjs` | 9 pass |
| UI build | `npm run build` | pass |
| Release APK | `npm run tauri -- android build --target aarch64 --apk --ci` | built |

The 9 excused advisories are documented in `tidyr/.cargo/audit-exceptions.json`
with the reason and the dependency that pulls each in. `rusqlite` 0.32 → 0.37 was
tried and reverted: it did not clear the advisory.

## 4. Size: before vs after

| Artifact | Before features | Now | Delta |
|---|---|---|---|
| Release APK (arm64, universal) | 8,445,729 B (at F1) | **8,464,641 B** | **+18,912 B (+0.22%)** |
| `libtidyr_lib.so` inside it | — | 6,188,488 B | 73% of the APK |
| `classes.dex` | — | 1,419,700 B | 17% |
| Budget (`scripts/check_size.py --max-bytes 12582912`) | 12 MiB | 8.07 MiB | **3.9 MiB headroom** |

All eighteen features together cost under 19 KB of installer. The native library
dominates, so feature code that lives in SQL and the planner is nearly free at
this granularity.

`cargo-bloat` on the CLI is not a useful signal for the app: it measures a binary
that is not shipped. The APK number above is the one that matters.

## 5. New modules, and confirmation of no duplicated subsystem

Added under `tidyr/crates/tidyr-core/src/`:

| Module | Role | Duplicates? |
|---|---|---|
| `backend.rs` | `FileBackend` trait, `FsBackend`, listing, move primitives | no — it is the single filesystem abstraction |
| `catalog.rs` | SQLite scan/plan/review/undo store | no — replaces the previous in-memory-only planner for large trees |
| `device.rs` | Device profile and resource policy | no |
| `mobile_catalog.rs` | Android media catalog | no |
| `saf_catalog.rs` | SAF document tree catalog | no |

Plus `tidyr/scripts/{check_audit,check_size}.py` (+ tests) and
`tidyr/ui/src/lib/i18n/{en,index}.ts`.

Verified by counting definitions, not by reading commit messages:

- **Hasher:** exactly one (`quarantine.rs:500 blake3_file`).
- **Dedupe:** exactly one (`catalog.rs:1143`).
- **Keeper validation:** exactly one (`apply.rs validate_surviving_keeper`).
- **Plan builders:** `plan.rs` is the only general planner. `catalog.rs`
  wraps it for bounded pages. `mobile.rs` and `saf.rs` build plans for content
  URIs that have no filesystem path, which the general planner cannot express —
  they are not alternate implementations of the desktop planner.
- **Journals:** two durable stores exist, for two different substrates.
  Desktop uses `journal.rs` + `quarantine.rs` (`apply`/`undo`/`restore`).
  Android SAF uses `saf.rs`'s own `saf_plans`/`saf_operations` tables with an
  explicit `OperationState` machine and its own `saf_undo`. This is deliberate:
  a SAF move has no path to journal, only URIs and a provider that can fail
  after the move succeeded. Folding them together would weaken both.

## 6. Known limitations — read before approving

1. **No on-device Android verification this round.** The emulator on this host is
   killed by the environment seconds after boot. The APK builds and the SAF and
   mobile catalog suites pass as unit tests, but nothing here proves behaviour on
   a real device.
2. **`PackageInstaller` and `TrashMedia` use platform intents, not the file
   journal.** Their undo is the OS prompt; the app cannot reverse them. The code
   says so, and they are `unreachable!()` in the desktop executor.
3. **Similar-image detection, ZIP archival, duplicate folders, hardlink
   accounting, symlink diagnostics (F18–F22) are not started.**
4. **No watcher, no scheduler.** The product still makes no background-daemon
   promise, and nothing on this branch contradicts that.

## 7. What was explicitly not done

- No force-push, no merge to `main`, no deploy.
- No `MANAGE_EXTERNAL_STORAGE`, `MANAGE_MEDIA` or `ACCESS_MEDIA_LOCATION`.
  Trash uses `createTrashRequest` only, never `createDeleteRequest`.
- No `AGENTS.md`, no `.github/` workflow changes, no dependabot, no `SECURITY.md`.
- No existing test was weakened. Two assertions were made *more* specific
  (`acceptance.rs` now prints the failing mode; `catalog.rs` expectations were
  left untouched), and four failing fixtures were corrected rather than relaxed:
  a worker closure captured a `mut` counter, a crash fixture omitted the
  `created_dirs` the executor journals, a quarantine fixture claimed the
  duplicate category without a group, and an empty-directory fixture invented an
  identity instead of taking the planner's.

---

# Phase 3 (desktop only): F16 watching and F17 schedules

Approved scope: **desktop only**, opt-in, off by default, plans only, running
only while the app runs. Android WorkManager is deferred.

## Reuse audit — nothing was rebuilt

Before writing code I audited what already existed. Findings:

| Asked to reuse | Reality | Decision |
|---|---|---|
| `Detector` trait | **Does not exist.** The README named it only as a future extension point. | Not invented. The watch module produces `plan::Action`s directly, which is what the README said a `Detector` would do. |
| `Plan` | Exists. | Reused: a proposal converts to a `Plan` with `Action::Move` only. |
| `journal` / `undo` | Exists. | Reused unchanged: an approved proposal runs `apply_plan` -> `undo_session`. |
| `Settings` | Exists in `desktop.rs`. | Extended with `watch` and `schedule`, both `serde(default)` so old files stay valid. |
| i18n | Exists, reactive (F7). | Extended `id`/`en` with `watch`, `schedule`, `nav.inbox`, `settings.addFolder/remove`. |
| Destination rules | `rules::destination_for` already decides folders. | Delegated to it, so a watched file lands exactly where a scan would put it. |
| Plan inbox | **Did not exist.** | Added `watch::InboxStore` on the same SQLite stack (not a new engine). |
| Tray | **Does not exist** in this app. | Not added. "Only while the app runs" is enforced by process lifetime instead. |

Verified no duplicate subsystem was introduced: `blake3_file`, `dedupe`,
`validate_surviving_keeper`, `apply_plan`, `undo_session` and
`validate_retention_days` each still have exactly one definition.

## Bugs my own tests caught while building this

1. **`destination_for` returned a folder, used as a file path.** Caught by the
   journal round-trip test asserting a PDF lands in `Dokumen/a.pdf`.
2. **A file that *stops* changing emits no further event**, so a finished
   download would never be proposed — the feature would silently do nothing in
   its main use case. Fixed with a one-shot wake at the earliest settle
   deadline, which keeps the loop event-driven (no polling, no CPU when idle).
3. **Shutdown deadlock.** The worker thread blocks in `recv`; joining before
   closing the channel hangs forever. Fixed by closing the channel first, and
   pinned by `dropping_a_worker_does_not_hang`.
4. **Inbox at cap refused to replace an existing proposal**, though replacing
   grows nothing. Fixed: only a *new* id is subject to the cap.
5. **`WatchConfig::is_active`** is the single gate, so a shell that forgets the
   master switch still watches nothing.
6. **My first schedule implementation hand-rolled a scan** and would have
   diverged from `scan_folder_cmd` (`scan_many` + exclusions + device
   admission). Rewritten to reuse the canonical path.

## Safety invariants and their tests

| Invariant | Test |
|---|---|
| Inert unless enabled | `watch::watching_does_nothing_until_it_is_enabled` |
| Never moves a half-download | `watch::a_partial_download_is_never_proposed` |
| Size must settle first | `watch::a_file_is_proposed_only_after_its_size_settles` |
| Never loops on Beres's own folders | `watch::beres_own_folders_never_feed_the_watcher` |
| Never applied without review | `watch::a_proposal_is_never_applied_without_review` |
| Approved proposal is journaled and undo is exact | `watch::an_approved_proposal_round_trips_through_the_journal` |
| Moves only, never quarantine | `watch::a_proposal_is_never_applied_without_review`, `watch::a_scheduled_plan_is_a_proposal_of_moves_only` |
| Bounded inbox and per-pass cap | `watch::limits_stop_a_burst_from_growing_without_bound` |
| "Pause all" stops and clears | `watch::pause_stops_watching_and_clears_the_inbox` |
| Duplicate roots rejected | `watch::a_duplicated_watch_root_is_rejected` |
| In-place files not proposed | `watch::a_file_already_in_place_is_not_proposed` |
| Real OS event reaches the inbox | `watch::a_real_event_lands_a_proposal_in_the_inbox` |
| Shutdown cannot hang | `watch::dropping_a_worker_does_not_hang` |
| Schedule timing and off-by-default | `watch::a_schedule_runs_only_when_due_and_only_when_enabled` |

18 tests in `crates/tidyr-core/tests/watch.rs`.

## Measured delta

| Item | Before F16/F17 | After | Delta |
|---|---|---|---|
| Release APK (arm64) | 8,464,641 B | **8,471,681 B** | **+7,040 B (+0.08%)** |
| Budget | 12 MiB | 8.08 MiB | 3.92 MiB headroom |
| Rust test targets | 23 | **24** | +1 (`watch`) |
| New dependency | — | `notify` 9.0.0 (`inotify`, `kqueue`, `xxhash-rust`) | +9 excused advisories unchanged: `{blocking: 0, excused: 9, stale: 0}` |

## Benchmark (`cargo bench -p tidyr-core --bench watch`)

| Case | Time | Meaning |
|---|---|---|
| `pass_200_settled` | **631 µs** | 200 ready files, one pass |
| `pass_empty` | **3.2 µs** | no events: the loop is blocked, this is only the call |
| `pass_inbox_full` | **3.5 µs** | full inbox returns before any per-file work |

Idle cost is a blocked channel receive plus one timer wake per pending file.
Nothing is polled and nothing is scanned on a timer.

## Desktop build: now proven, and what it found

`src-tauri` **cannot** be built on this host (no dbus/WebKitGTK/GTK dev packages,
no sudo). It was therefore checked in a Debian container with the official Tauri
prerequisites: `cargo check`, `cargo clippy -D warnings`, `cargo build` (a 300 MB
debug binary was linked), and then **the binary was run under Xvfb with watching
enabled** to test the feature for real.

The shell did **not** compile on the first attempt. Three real defects, all
pre-existing and all invisible to every green gate above:

| Defect | Effect |
|---|---|
| `apply_bulk_rename` called `rename_candidates`, **which never existed** | **F10 bulk rename has never compiled.** Every "all gates pass" claim up to now was about `tidyr-core` + `tidyr-cli` only. |
| Two `FsBackend::write(...)?` returns in my schedule command | didn't compile (`io::Error` -> `String`) |
| `settings.review` moved then reused | build error |

The missing helper is now one function shared by preview and apply, so the two
cannot drift.

### Running the real app found three more bugs

Live run, not a unit test: Xvfb + the built binary + a settings file with
watching on + one file dropped into the watched folder.

1. **One file produced 4143 events.** A recursive watch on the app's own data
   directory emitted directory, attribute and cache events. With a plain fix
   (cap the buffer as it fills) every slot was a *directory*, so the real file
   was dropped and nothing was ever proposed.
2. **A file that is proposed was never forgotten.** Its settle deadline stayed
   in the past, so the loop re-examined it immediately: 5 duplicate proposals per
   second, a busy loop. Fixed by forgetting a file once it is proposed.
3. **A meanwhile-correct filter starved real files** when startup churn filled
   the examine budget. Only regular files now enter the buffer, and the budget is
   generous (`stat` is ~1 us) while the *result* stays capped by
   `max_files_per_pass`.

Each has a regression test: `a_burst_is_filtered_and_bounded_while_buffering`
and `a_deadline_recheck_keeps_the_settle_window`.

### Final measurement of the running app

| Check | Result |
|---|---|
| Idle CPU, watching on, nothing happening (5 s) | **0–1 ticks** (0.00–0.01 s) — the loop is parked in `recv` |
| Drop one settled file | **exactly 1 proposal** |
| Source file after the pass | **intact** |
| Moved without approval | **no** |
| Proposal survives app shutdown | **yes** |

### How to reproduce

```
cd tidyr && ./scripts/check_desktop.sh          # check + clippy + link
cd tidyr && ./scripts/check_desktop.sh --live   # also run the app under Xvfb
```

The script owns its image tag (`tidyr-desktop-check:v2`) so a stale hand-built
image cannot silently change the result.

## What is still NOT proven

- The desktop app was exercised headlessly. It has **not** been run on a real
  desktop session with a tray, and there is still no tray icon.
- No on-device Android verification (WorkManager deferred by request).
- `cargo clippy -D warnings` on `src-tauri` needs two allowances for pre-existing
  lints that only a *newer* clippy flags (`scan.rs` redundant guard,
  `Ok(outcome??)`), both from earlier commits, not from this work.


# F18: optional desktop similar-photo review

- Off by default, including older settings. A dedicated settings save preserves
  unrelated settings; the normal settings save preserves the photo-review opt-in.
- Explicit normal desktop scans only. Existing catalog entries/content streams,
  Settings and Indonesian/English dictionaries are reused. There is no new
  scanner, action kind, keeper, journal, apply route or Android worker.
- JPEG/PNG/WebP produce bounded, paged 64-bit dHash pairs in separate SQLite
  tables. They cannot be selected or applied and do not affect exact duplicate
  groups or reclaimable-byte claims.
- Unsupported, corrupt, changed, oversized and low-information inputs are
  skipped. Partial coverage is visible. Limits and codec-memory caveats are
  documented in `tidyr/docs/SAFETY.md`; 96 MiB is a decoded-buffer admission
  budget, not a process-memory guarantee.

## Focused verification

| Command / surface | Observed result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo test -p tidyr-core --offline --test similarity` | 1 default-off regression passed |
| `cargo test -p tidyr-core --offline --features similar-images --test similarity` | 13 regressions passed |
| `cargo test -p tidyr-core --offline --features similar-images --lib similarity::` | 2 golden-hash/admission tests passed |
| `cargo clippy -p tidyr-core --offline --features similar-images --lib --test similarity --bench similarity -- -D warnings` | Passed |
| `ui: npm run check` | 0 errors; 2 existing tsconfig warnings |
| `ui: node --test tests/similarity-view.test.mjs tests/i18n.test.mjs` | 7 passed |
| `ui: npm run build` | Passed |
| `./scripts/check_desktop.sh` | Real Linux desktop shell checked, linted and linked in Debian container; existing lint allowances unchanged |
| `python3 scripts/check_audit.py` with cargo-audit 0.23.0 | `blocking: 0, excused: 9, stale: 0` |
| `cargo tree -p tidyr -e normal --offline` | Production image PNG/WebP + streaming JPEG; no zune JPEG decoder |
| Isolated browser preview | Default unchecked; opt-in survives reload and normal settings save; ID/EN labels; enabled scan shows read-only empty panel without fabricated pairs; next disabled scan hides it |

The image regressions cover cross-format patterned images, dissimilar/flat
images, exact duplicates and identity aliases, stale input and scan invalidation,
cancellation during reads, bounds, pair paging, candidate caps and the 6/7-bit
threshold. Backend instrumentation rejects any detector mutation.

## Focused measurements

| Measurement | Before | After | Delta / interpretation |
|---|---|---|---|
| Linux stripped release core probe | 1,396,976 B | 1,909,240 B | +512,264 B (~500 KiB); not an installer measurement |
| 24 generated 90x80 JPEG/PNG/WebP images, debug microbenchmark | Not available | 92.154–93.785 ms | Decode + index + review, 10 samples |

The probe uses the same pinned baseline dependency lock: before calls catalog
summary; after additionally reaches enabled detection. Its release profile uses
size optimization, LTO and stripping. The optional codec is excluded from the
Android/default core feature set. No Windows installer or updated Android APK
size was measured for F18.

Browser evidence is the web preview, not real-photo Tauri IPC. The desktop shell
was genuinely compiled/linked; the detector was exercised through the real
filesystem-backed catalog tests, not fabricated browser photo matches.

# F19: optional desktop file diagnostics

Default-off `Settings.diagnostics` enables only the next explicit normal desktop
scan. Broken/unresolved symlinks, filename portability/control-character warnings
and recognized header/extension mismatches appear in a separate read-only panel.
There is no automatic fix, rename, quarantine, new action, or Android worker.
Existing organization actions remain independent, even for the same file.

Reuse: existing catalog file rows and symlink observations, `FileBackend` and
content readers, Settings and ID/EN dictionaries. No new dependency or parallel
scanner, classifier policy, keeper, journal or executor. The only backend addition
is a read-only `read_link` primitive; unsupported adapters return Unsupported.

## Bounds and interpretation

- At most 20,000 observations, 2,048 findings, 128 findings per page and 64 header
  bytes per regular file. Links allow at most 40 hops; component walks are
  limited to 4,096 steps.
- Missing/not-a-directory targets are broken; permission errors, loops/limits,
  excluded/out-of-scope targets and stale observations are unresolved/skipped.
  Target contents are never opened by link diagnostics.
- Filenames warn about control/bidi characters, Windows device basenames and
  forbidden characters, trailing dots/spaces and names over 255 UTF-16 units.
  Control/bidi characters are visibly escaped in review text.
- Recognized headers: JPEG, PNG, GIF, WebP, PDF, ZIP, GZIP, 7z, RAR, MZ, ELF, OLE,
  TIFF, WAV, AVI, FLAC, Ogg and ID3. Container aliases, including Office/APK ZIP
  files, are accepted as families. No ISO BMFF detection was added.
- Unknown/short headers do not establish corruption, validity or malware safety.
  Existing normal-scan exclusions/hidden-file policy still apply.

## Focused verification

| Command / surface | Observed result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo test -p tidyr-core --offline --test diagnostics --test backend_contract --test catalog` | 29 passed: 14 diagnostics + 15 backend/catalog regressions |
| `cargo test -p tidyr-core --offline --lib diagnostics::` | 2 passed |
| `cargo test -p tidyr-core --offline --lib scan::tests` | 6 passed |
| `cargo test -p tidyr-core --offline --features similar-images --test similarity` | 13 passed |
| `cargo clippy -p tidyr-core --offline --lib --test diagnostics --test backend_contract --test catalog --bench diagnostics -- -D warnings` | Passed |
| `ui: npm run check` | 0 errors; 2 existing tsconfig warnings |
| `ui: node --test tests/diagnostics-view.test.mjs tests/similarity-view.test.mjs tests/i18n.test.mjs` | 10 passed |
| `ui: npm run build` | Passed |
| `./scripts/check_desktop.sh` | Desktop checked, linted and linked in Debian; existing lint allowances unchanged |
| `python3 scripts/check_audit.py` with cargo-audit 0.23.0 | `blocking: 0, excused: 9, stale: 0` |
| Isolated browser preview | Default unchecked; dedicated opt-in survives reload and normal settings save; localized ID/EN panel has no mutation controls; next disabled scan removes it |

Regressions cover real relative/absolute/missing/valid symlinks, permission and
unsupported operations, scope/ancestor escapes, excluded targets and exclusion
aliases, loop/hop limits, filename cases, signature aliases/mismatches/unknown
inputs, bounded reads, stale identity, cancellation/storage rollback, paging and
scan invalidation. Actions, selection, groups and reviewed manifest stay intact.

## Focused measurements

| Measurement | Before | After | Interpretation |
|---|---|---|---|
| Linux stripped release core probe | 1,397,104 B | 1,497,808 B | +100,704 B (~98 KiB), not an installer delta |
| 24 generated 128-byte files, debug microbenchmark | Not available | 1.846–1.921 ms | Header review with 12 mismatches; 10 samples, no symlink workload |

Both release probes use the same dependency lock and size/LTO/strip settings.
The baseline reaches catalog summary; the new probe additionally reaches enabled
diagnostics. No Windows installer or new Android APK size was measured.

Native Windows symlink behavior was not run; drive-prefix normalization was
implemented lexically. Metadata rechecks are not atomic and cannot detect every
same-inode/same-size edit within one timestamp interval. UI evidence is the web
preview, not real-file Tauri IPC; the real filesystem-backed core and actual
desktop compilation/link were verified separately.

# F20: optional desktop duplicate-folder review

Default-off `Settings.folder_duplicates` affects the next explicit normal desktop
scan only. Settings saves preserve the other review flags. The separate review
pages groups and their members independently; no selection, keeper, move, delete,
quarantine, auto-apply, watcher/scheduler integration or Android worker is added.

## Reuse and completeness

- `folder_duplicates.rs` aggregates the existing catalog bottom-up. It reuses
  existing file hashes and `dedupe::hash_stream`; there is no second traversal
  or file-content hasher. Length-delimited manifests include relative names,
  entry types, file lengths/hashes and child-directory digests.
- Empty files/directories count. Top-level folder names, permissions and
  timestamps are not equality semantics. Case and Unicode names compare exactly.
- Existing scan rows now retain direct-listing completeness, parent ownership
  and directory metadata. Hidden/excluded children, symlinks, unsupported entries,
  predicate rejection and listing errors invalidate the containing tree.
  Unknown completeness in old catalogs fails closed.
- The existing F19 scope/metadata guards moved into `safety.rs` for shared use;
  diagnostics behavior is retained. Directory snapshots use high-resolution
  modification timestamps and Unix change timestamps from already-read metadata.
  A regression catches a new child appearing during file reads.
- Detection performs no backend I/O when off, and creates no feature tables.
  Ordinary scans retain the additional metadata bookkeeping even when off.
- Results cannot alter ordinary actions, selection, duplicate groups or reviewed
  manifests. Logical bytes describe one member tree, never physical savings.

## Bounds

At most 20,000 file rows, 10,000 directory rows, relative depth 128, 256 MiB of
additional file reads, 2,048 groups and 128 records per API page. Existing
deduplication reads are outside the additional-read budget. The UI requests
8 groups and 20 members at a time. Over-limit or incomplete work is reported;
invalid children cannot disappear and make a partial tree look complete.
Cancellation/storage failure discards old and partial review output; results
are tied to the existing scan identity.

## Focused verification

| Command / surface | Observed result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo test -p tidyr-core --offline --test folder_duplicates --test diagnostics --test catalog --test backend_contract --test exclusions --test multi_root --test empty_cleanup` | 69 passed, including 22 F20 regressions |
| `cargo test -p tidyr-core --offline --lib safety::tests` | 12 passed |
| `cargo test -p tidyr-core --offline --lib scan::tests` | 6 passed |
| `cargo test -p tidyr-core --offline --features similar-images --test similarity` | 13 passed |
| `cargo clippy -p tidyr-core --offline --lib --test folder_duplicates --test diagnostics --test catalog --test backend_contract --test exclusions --test multi_root --test empty_cleanup --bench folder_duplicates -- -D warnings` | Passed |
| `ui: npm run check` | 0 errors, 2 existing tsconfig warnings |
| `ui: node --test tests/folder-duplicates-view.test.mjs tests/diagnostics-view.test.mjs tests/similarity-view.test.mjs tests/i18n.test.mjs` | 15 passed |
| `ui: npm run build` | Passed |
| `./scripts/check_desktop.sh` | Actual desktop check, clippy and link passed in Debian; existing lint allowances unchanged |
| Isolated browser preview | Default unchecked, explicit opt-in survives reload and normal settings save; localized review has zero mutation controls; next disabled scan removes it; no page errors |
| Current `python3 scripts/check_audit.py` with verified cargo-audit 0.23.0 | Failed: 3 newly reported advisories in existing `serde_json 1.0.152`: RUSTSEC-2026-0650, RUSTSEC-2026-0659, RUSTSEC-2026-0649 |

No dependency or exception was added for F20. The current advisory failure is
not overridden by earlier F18/F19 green reports.

Regressions cover exact structure/content differences, empty children, case and
Unicode distinctions, insertion order, multiple roots, hardlinks and cached
hashes, excluded/hidden/unsupported/unreadable subtrees, replaced symlink and
directory ancestors, same-second child changes, bounded reads/depth/node/group
caps, cancellation/storage rollback, SQL wildcard filenames, non-UTF-8 rejection,
stable paging and stale scan invalidation. Instrumented backends refuse traversal
and mutation by the detector.

## Focused measurements

| Measurement | Before | After | Interpretation |
|---|---|---|---|
| Linux stripped release core probe | 1,397,104 B | 1,584,560 B | +187,456 B (183.06 KiB), not installer growth |
| 24 small generated trees, debug microbenchmark | No pre-F20 implementation | 28.147–34.248 ms | 10 samples; bottom-up catalog review only, not whole-scan latency |

Size probes use pinned F19 source `da7f6155dc` and the same dependency lock,
size optimization, LTO and stripping; the after probe additionally reaches
enabled F20. No Windows installer or Android APK was measured.
An earlier benchmark taken during desktop compilation measured 60.352–69.299 ms;
the final figure above was collected after compilation finished. Neither result
establishes a whole-scanner performance delta against F19.

Native Windows filesystem behavior and real-file Tauri IPC remain unverified;
browser evidence uses the honest empty-result preview, while filesystem-backed
core tests exercise actual matches. Metadata rechecks are not atomic snapshots.
At this checkpoint a pre-existing keeper Unicode-boundary panic and three
`serde_json` advisories were unresolved. The following hardening update addresses
both before F21. F21/F22 remain untouched.

# Post-F20 hardening: JSON advisories and Unicode keeper

- Direct JSON dependencies in core, CLI and Tauri require `serde_json >=1.0.157`;
  the workspace lockfile is updated from 1.0.152 to exactly 1.0.157 without
  unrelated package updates. Existing advisory exceptions are unchanged.
- Patched upstream advisories:
  [RUSTSEC-2026-0650](https://rustsec.org/advisories/RUSTSEC-2026-0650.html)
  (nested Value stack overflow),
  [RUSTSEC-2026-0659](https://rustsec.org/advisories/RUSTSEC-2026-0659.html)
  (non-ASCII boolean map-key error undefined behavior), and
  [RUSTSEC-2026-0649](https://rustsec.org/advisories/RUSTSEC-2026-0649.html)
  (RawValue map-deserialization validation bypass).
  The highest minimum patched version across all three is 1.0.157.
- Keeper suffix detection strips ASCII digits using UTF-8-safe string operations,
  rather than assuming the preceding character occupies one byte. Existing
  separator/bracket rules and ASCII scoring are preserved; no allocation or
  Unicode normalization is added.
- Regression coverage in `keeper.rs` checks accented Latin, decomposed combining
  marks, CJK and emoji stems, digits adjacent to multibyte characters, bracketed
  and separated suffixes, full-width digits and Unicode trailing whitespace.
  It asserts both suffix classification and the original's scoring advantage.
- `tests/catalog.rs::unicode_keeper_survives_catalog_planning_and_apply` scans
  real tempdir duplicate pairs and verifies that planning selects the unnumbered
  Unicode original, quarantines only the numbered copy, and preserves its bytes.

Verification after the final code changes:

| Check | Observed result |
|---|---|
| `cargo fmt --all -- --check` | Passed |
| `cargo test -p tidyr-core --locked --offline --lib keeper::tests` | 7 passed |
| `cargo test -p tidyr-core --locked --offline --lib plan::tests` | 8 passed |
| `cargo test -p tidyr-core --locked --offline --test keeper_strategies --test catalog --test folder_duplicates --test hardening` | 50 passed |
| `cargo test -p tidyr-core --locked --offline --test acceptance keeper` | 1 passed |
| `cargo test -p tidyr-cli --locked --offline` | CLI compiled; no CLI unit tests exist |
| `cargo clippy -p tidyr-core -p tidyr-cli --locked --offline --lib --bins --test keeper_strategies --test catalog --test folder_duplicates --test hardening -- -D warnings` | Passed |
| Unmodified `python3 scripts/check_audit.py` | `{"blocking":0,"excused":9,"stale":0}` |
| `cargo tree --locked --offline -i serde_json` | Runtime and build consumers resolve to patched 1.0.157 |
| `./scripts/check_desktop.sh` | Desktop check, clippy and actual binary link passed; existing script lint allowances unchanged |

All 66 focused Rust cases passed, including existing apply/undo and keeper
survivor protection. The nine previously documented advisory exceptions remain;
zero blocking advisories does not mean the dependency graph has no advisories.
No new UI behavior or F21 work was introduced. Native Windows and Android runtime
verification was not repeated for these changes.

# F21: optional desktop ZIP archival

Approved by explicit request: the existing `zip` 4.6.1 advisory exceptions
belong to the updater, not to a new archival engine, so F21 adds a separate
patched `zip` 9.9.0 optional dependency (`default-features = false`,
Deflate-only `deflate-flate2-zlib-rs` feature). Runtime default off; the
desktop shell enables the `zip-archive` core feature, Android does not.

## Reuse and execution path

- `archive.rs` proposes one unchecked `Action::Archive` per eligible catalog
  file after ordinary planning: `apply_archive_policy` runs once per explicit
  desktop scan, only for existing catalog entries. Duplicate-group members
  (including keepers), ZIP outputs, `Arsip ZIP/` descendants, unknown mtimes
  and empty files are excluded.
- `codec.rs` streams Deflate with `ZipWriter::new_stream` and verifies with
  `ZipArchive::validate_header_consistency()` (the RUSTSEC-2026-0548 fix is
  opt-in) plus a bounded decompressed hash/size comparison against the source.
- `apply.rs` executes through the existing journal/quarantine executor:
  destination ownership is stamped before writing, the original enters the
  existing quarantine only after full decompressed verification, and undo
  restores the original and retires the generated ZIP into quarantine.
  Archive actions count toward large-batch confirmation.
- The streaming hasher became a shared `dedupe::hash_reader` so ZIP entry
  hashing reuses the sole BLAKE3 loop; no second hasher and no full-file
  buffering were added.

## Focused verification

| Check | Result |
|---|---|
| `cargo test --features zip-archive --test archive_planning` | 8 passed |
| `cargo test --features zip-archive --test archive_execution` | 5 passed |
| `cargo test --features zip-archive --lib archive::codec::tests` | 2 passed |
| Full suite, default features (`tidyr-core` + `tidyr-cli`) | 29 targets, 0 failures |
| Full suite, `--features zip-archive` | 29 targets, 0 failures |
| `cargo clippy --features zip-archive --all-targets -- -D warnings` | clean |
| UI `tests/archive-view.test.mjs` + regressions | 20 passed |
| `./scripts/check_desktop.sh` | check, clippy and actual link passed |
| `python3 scripts/check_audit.py` (unmodified) | `{"blocking":0,"excused":9,"stale":0}` |
| Browser preview | default off, 1–3650 validation, persistence, empty-tab review, no mutation controls |

A deliberate test proved the overwrite boundary: a partial, unowned ZIP next
to the destination is never overwritten or adopted; the retry lands on the
suffixed name and the stale bytes survive. Undo after the original is purged
fails without fabricating data.

## Focused measurements

| Case | Value |
|---|---|
| `cargo bench --bench archive` (single 150 KB file, apply + undo round trip) | **5.8–7.1 ms** |
| Release probe (same lock before/after, size/LTO/strip) | 1,812,408 -> 2,097,656 B = **+285,248 B (~278.6 KiB)** |

The probe delta includes the `zip`/`flate2`/`zlib-rs` codec; it is not a
Windows installer or Android APK measurement. Compression is not a
space-saving promise: originals stay in quarantine and can grow under ZIP.
F22 remains untouched.
