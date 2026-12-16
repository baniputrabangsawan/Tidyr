# Tidyr — rapikan folder, atasi file kembar, tanpa takut kehilangan file

Tidyr is a safe, friendly, 100% local desktop app (Windows first; macOS/Linux
compile best-effort) that helps non-technical users clean messy folders like
Downloads, Desktop, Pictures, and WhatsApp media. All user-facing text is in
**Indonesian**. An English dictionary is available in `tidyr/ui/src/lib/i18n/en.ts`;
language selection is not yet wired into the interface.
Code, comments, and docs are in English.

> Screenshots: _placeholder — add `docs/screenshot-*.png` after first release._

## How it works (plan-first)

1. **Pilih Folder** — common folders (Unduhan, Desktop, WhatsApp media, Gambar)
   are auto-detected at startup with a shallow file count/size and shown as
   one-click cards. The last used folder is preselected. A picker and
   drag-and-drop remain for custom folders.
2. **Analisis Mendalam** — background scan + BLAKE3 hashing with a live
   "X file diperiksa" counter and ETA, and a working cancel. Nothing is modified.
3. **Tinjau Rencana** — summary card, a **before/after preview** showing per-folder
   file counts (`7 → 2`) that recomputes as you toggle actions, plus
   duplicate-group cards where the keeper carries a green **Dipertahankan**
   badge with its reason and the other copies are dimmed as quarantine
   candidates; click to move the badge. Large batches (>50 quarantines or
   >1 GB) need explicit confirmation.
4. **Terapkan & Urungkan** — journaled apply with real progress, then a success
   banner and one-click **Urungkan**; individual quarantined files can be
   restored from Riwayat too.

The four steps are shown as a persistent stepper so the current position is
always visible. Visual tokens (colour, radii, layered shadows, Plus Jakarta
Sans) mirror the landing-page demo.

Design references (Mobbin, per project workflow): cleaner summary-card +
category-row patterns as in WhatsApp/Telegram storage screens, and the
scan → duplicates-review flow shape.
 WhatsApp storage usage · Telegram storage usage · "Duplicates"/"Scan for duplicates" flows (Mesh, iOS).

## Safety guarantees

- **Nothing is permanently deleted**, except quarantine purge after retention
  (default 30 days, configurable, with a startup notice).
- **Every duplicate group keeps at least one file** — enforced in core.
- **No overwrites**: auto-suffix (`name (2).ext`), `create_new` copies.
- **Write-ahead journal**: every action recorded before execution; kill the app
  mid-apply and restart offers rollback; cancelling leaves undoable state.
- **Changed-since-scan detection**: files are re-checked (size + mtime) before
  every move/quarantine; changed files are skipped + reported.
- **Protected paths** refused with a clear message (`C:\Windows`,
  `C:\Program Files`, drive roots, `/`, `/etc`, home root, app data dir…).
- **Private**: no account, no ads, no telemetry. The only network call is the
  optional update check (see below). Logs contain counts, not file paths.

See [`tidyr/docs/SAFETY.md`](tidyr/docs/SAFETY.md) for the invariant → test mapping.

### Similar-photo review (desktop, optional)

Enable **Similar photos** in Settings, then run a normal folder scan. It is off
by default. JPEG, PNG and WebP photos are compared locally using a 64-bit dHash;
the plan screen lists visually similar pairs separately from exact BLAKE3
duplicates. A short Hamming distance is a heuristic, not proof of equality.
This list has no action checkboxes and cannot move, quarantine or delete photos,
including through "select all" or Apply. Existing exact-duplicate and organization
actions remain separate.

Unsupported, damaged, changed or over-limit images are skipped and counted.
If a processing limit is reached, the review explicitly reports partial results.
No model downloads, network requests, background photo scans or Android worker
are added.

The detector accepts at most 12 megapixels, 8,192 pixels per side and 32 MiB of
encoded input per image, with a 96 MiB decoded-buffer admission budget. Codec
working memory is additional; this is not a 96 MiB process-memory guarantee.
Flat, low-information images and unsupported JPEG pixel formats are skipped.
Matching stops with a partial-results notice at 20,000 scan entries, 50,000
candidate comparisons, 256 candidates for one image or 2,048 pairs. Results use
Hamming distance at most 6/64; crops, rotations and different compositions can
be missed. No transitive "duplicate group" is inferred from similar pairs.

### File diagnostics (desktop, optional)

Enable **File diagnostics** in Settings before a normal folder scan. It is off
by default. The separate review lists broken or unresolved symlinks, filename
portability/control-character warnings, and recognized file headers that differ
from the extension. Findings never become rename, repair, quarantine or delete
actions; ordinary plan actions remain independent.

Diagnostics reuse the scan catalog, inspect at most 64 header bytes per file,
and do not decode files or inspect symlink-target contents. Unknown signatures
are not evidence of corruption or safety; container headers do not identify
their exact embedded format. Targets outside reviewed folders, excluded targets,
and unresolved links are not falsely labelled broken. The review reports skipped
or partial coverage, with at most 20,000 entries and 2,048 findings. No malware
scan, automatic repair, background diagnostic scan or Android worker is added.
Normal scan exclusions and hidden-file rules still apply. Windows-specific
symlink behavior has not been exercised on a native Windows system.

### Duplicate folders (desktop, optional)

Enable **Duplicate folders** in Settings before a normal folder scan. It is off
by default. The review groups folders whose relative child names, entry types,
subdirectory structure and file sizes/full BLAKE3 hashes match. A folder's own
name is ignored; empty files and empty subdirectories still count as contents.
Names are compared exactly, without case folding or Unicode normalization.

Only complete observed trees qualify. Hidden/excluded children, symlinks,
unsupported entries, unreadable or changed contents invalidate the containing
tree rather than disappearing from its comparison. Existing file hashes are
reused; any additional hashing uses the same streaming BLAKE3 implementation.
Folder matches never become plan actions, choose a keeper, or claim reclaimable
space. Displayed bytes are logical bytes per folder, including hardlinked files.
Ordinary independent plan actions can still affect those files.

No background detection, automatic cleanup, or Android worker is added. Results
are bounded and paged; skipped or partial coverage is visible. This is a
scan-time observation, not an atomic filesystem snapshot or permission to delete.

### Archive old files to ZIP (desktop, optional)

**ZIP archival** is off by default. Enable it in Settings and choose a minimum
age in days (365 by default, based on last modification time), then start a
normal desktop scan. Each eligible file gets a separate Deflate ZIP proposal
under `Arsip ZIP/`, preserving its relative path. Proposals are unchecked:
review and select them before pressing Apply. Watchers and schedules never
prepare or apply ZIP archival.

The archive must finish and its decompressed contents must match the source
before the original enters the existing quarantine. No file is overwritten.
Duplicate-group members, unknown timestamps, empty files, existing ZIPs, and
files already in `Arsip ZIP/` are not archival candidates.

Undo uses the existing journal: it restores the original and moves the generated
ZIP into quarantine rather than permanently deleting it. Undo depends on the
original remaining in quarantine within the configured retention period (30 days
by default). Compression may not reduce size, and retaining the original means
additional disk space is needed until retention purge. Editing the ZIP can
prevent a complete undo; conflicting files are never overwritten.

Core ZIP support is behind the default-off `zip-archive` Cargo feature. The
desktop shell includes it, but the runtime setting remains off; Android/lite
core builds do not enable it. Only Deflate is enabled; there is no general ZIP
extraction, encryption, or automatic archiving.

## Download / Unduh

Get the latest official pre-built binaries and installers from [GitHub Releases](https://github.com/baniputrabangsawan/Tidyr/releases/latest).

| Platform | Package Format | Installation | Uninstallation | Auto-Update Support |
|---|---|---|---|---|
| **Windows** | `.exe` (NSIS) | Run `tidyr-setup.exe` (installs to `%LOCALAPPDATA%\Programs\Tidyr`, no admin needed) | Windows Settings → Apps → Installed apps → Search "Tidyr" → Uninstall (or run `Uninstall.exe`) | **Yes** (Built-in updater with cryptographic signature verification) |
| **Windows** | `.msi` | Run `tidyr_x64.msi` | Windows Settings → Apps → Installed apps → Search "Tidyr" → Uninstall | Manual / GPO managed |
| **Linux** | `.deb` (Debian / Ubuntu / Mint) | `sudo dpkg -i tidyr_*_amd64.deb` or `sudo apt install ./tidyr_*_amd64.deb` | `sudo apt remove tidyr` | **No** (Standard system package management; update by installing newer `.deb`) |
| **Linux** | `.AppImage` | `chmod +x tidyr_*.AppImage` and run directly | Delete the `.AppImage` binary file | In-place update supported when launched |

### Windows SmartScreen Note
Because community open-source releases are not signed with a paid commercial EV code-signing certificate, Windows SmartScreen may present an alert: *"Windows protected your PC"*.
1. Click **"More info"**.
2. Click **"Run anyway"**.

### Where User Data Lives
Tidyr stores state, rollback journals, file hash caches, and quarantined duplicates locally:
- **Windows**: `%LOCALAPPDATA%\id.tidyr.app` (`C:\Users\<User>\AppData\Local\id.tidyr.app`)
- **Linux**: `~/.local/share/id.tidyr.app`
- **macOS**: `~/Library/Application Support/id.tidyr.app`

Contents:
- `journal.db` — Write-ahead SQLite WAL transaction journal for 1-click rollback
- `quarantine/` & `quarantine.db` — Isolated holding area for duplicates (auto-purged after retention period, default 30 days)
- `cache.db` — BLAKE3 hash cache for instant re-scanning
- `settings.json` — User preferences and excluded folders

### How Updates Work
- **Windows**: Tidyr automatically checks for updates once every 24 hours on startup (if enabled in Settings, or on demand via "Periksa pembaruan"). Updates are downloaded and applied in-place after signature verification.
- **Linux (`.deb`)**: Package updates are not handled automatically inside the app. Download the updated `.deb` from the releases page and install it with `sudo dpkg -i tidyr_*_amd64.deb`.

## Architecture

```text
tidyr/
├── crates/tidyr-core/   # ALL logic, zero UI/Tauri deps (safety→scan→classify→
│                        # dedupe/keeper→plan→journal/quarantine→apply)
├── crates/tidyr-cli/    # thin CLI for testing/CI only (`tidyr scan|apply|undo|…`)
├── src-tauri/           # thin Tauri commands (glue only, no business logic)
├── ui/                  # Svelte + Vite + TypeScript, plain CSS, Indonesian i18n
└── .github/workflows/   # ci.yml (test/clippy/fmt/build) + release.yml (tag v*)
```

## Build & run

Prerequisites: Rust stable, Node 22+, and (Linux only) webkitGTK system libs —
see `ci.yml`. Windows/macOS need no extra system deps.

```sh
# Desktop app (dev)
cd tidyr && cargo tauri dev

# Desktop app (release installer; Windows NSIS per-user, no admin needed)
cd tidyr && cargo tauri build

# Core + CLI only (no system webview deps needed)
cd tidyr
cargo test -p tidyr-core -p tidyr-cli
cargo clippy -p tidyr-core -p tidyr-cli --all-targets -- -D warnings
cargo fmt -p tidyr-core -p tidyr-cli -- --check

# UI only
cd tidyr/ui && npm ci && npm run check && npm run build

# CLI smoke test (uses TIDYR_APP_DATA to avoid touching real data)
export TIDYR_APP_DATA=/tmp/tidyr-smoke
cd tidyr && cargo run -p tidyr-cli -- scan ~/Downloads --json
```

Note: `src-tauri` is a workspace member but needs OS webviews to compile, so
local gates use `-p tidyr-core -p tidyr-cli`; CI checks `-p tidyr` on all OSes.

### Reviewed plans and recovery

Plans retain the scan-reviewed file metadata and known duplicate hashes.
Applying a saved CLI plan does not replace that snapshot with a new scan.
Legacy plans without the required metadata must be rescanned and reviewed.

Large plans require explicit approval in core, not only in the interface:
more than 50 quarantines or more than 1 GiB across all selected actions.
For CLI use, approve deliberately with:

```sh
tidyr apply /path/to/reviewed-plan.json --confirm-large-batch
```

Exact inverse destinations and content identities are recorded before
mutation. Interrupted work is reconciled from verified locations rather than
blindly replayed. Unverifiable legacy records, changed files, and ambiguous
partial copies remain unresolved in History instead of being reported as
successfully restored. Keep original backups until recovery has been verified.
SQLite WAL uses `synchronous=NORMAL`: this recovery contract covers application
process death, not sudden power loss or storage failure.

The expansion inventory and prerequisite decisions are recorded in
[`docs/FEATURE_AUDIT.md`](docs/FEATURE_AUDIT.md).

### Resource and artifact gates

The scan catalog, hash buckets, and reviewed actions live in the existing WAL
SQLite cache; review pages do not transfer the complete tree to the webview.
Filesystem and Android provider identities remain distinct.

`DeviceProfile` derives bounded worker/batch/buffer limits from available memory,
CPU count, and low-RAM status. Unavailable desktop memory telemetry selects
conservative limits, not a fabricated hardware estimate. Android scans pause
below 15% battery unless charging; recovery remains available.

The agreed arm64 lite **release APK** ceiling is 12 MiB, enforced in CI:

```sh
python3 tidyr/scripts/check_size.py RELEASE.apk --max-bytes 12582912 --arm64-only
```

Debug APKs and AAB uploads are separate metrics. The Windows NSIS 10 MiB target
remains provisional until an actual Windows artifact is measured.
Development microbenchmark: `cargo bench -p tidyr-core --bench catalog`.
It uses a disposable 110-file fixture, not a claimed low-end-device benchmark.



## Dependencies (justified)

`rayon` (bounded parallel hashing), `blake3` (hashing),
`kamadak-exif` (EXIF dating), `chrono` (dates), `rusqlite/bundled` (cache +
journal), `serde/serde_json`, `thiserror`, `anyhow`, `tracing`,
`tracing-subscriber`, `filetime` (preserve timestamps on cross-volume moves),
`tempfile`, `proptest`, and `criterion` (dev only). Frontend: `svelte`, `vite`, `typescript`,
`svelte-check`, `@tauri-apps/api`, `plugin-dialog`, `plugin-updater` — no UI
frameworks, no CSS frameworks.

## Updater key setup (maintainer)

1. Generate a keypair: `cargo tauri signer generate -w ~/.tauri/tidyr.key`
   (or `tauri signer generate`). The `.pubkey` output goes into
   `tidyr/src-tauri/tauri.conf.json` → `plugins.updater.pubkey`.
2. Store the private key in GitHub Secrets as `TAURI_SIGNING_PRIVATE_KEY`
   (and password as `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`). Never commit it.
3. Push tag `v*` → `release.yml` builds the Windows NSIS installer, signs
   updater artifacts, and publishes a GitHub Release with `latest.json`.
4. The GitHub repository is configured as `baniputrabangsawan/Tidyr`.

The app checks at most once per 24h on startup, only if enabled in Settings;
a manual "Periksa pembaruan" button is in Settings. The only data sent is the
standard HTTPS request for `latest.json`. An invalid signature is rejected.

## Windows code signing (later)

Not required now. Unsigned builds show a SmartScreen warning; users click
"More info → Run anyway". To sign later: buy an EV/OV cert, add the PFX to
GitHub Secrets, and sign in `release.yml` with `signtool` before the Tauri
action uploads artifacts.

## Known limitations

- OCR, treemap, cloud, and AI features remain out of scope. WhatsApp organization
  and photo grouping use the shared rule engine. Similar-photo review is the
  separate, optional read-only detector described above, not an equality claim
  or a new execution path.
- Hardlink detection uses inode ids (Unix); on Windows hardlinked copies are
  treated as normal duplicates (still safe: keeper invariant holds).
- macOS/Linux builds are best-effort (`continue-on-error` in release.yml).
- `trash` crate is intentionally NOT used — quarantine is app-managed.
 - **No background process runs unless you turn watching on.** Folder watching
  (F16) and scheduled review (F17) are opt-in and off by default. When enabled,
  they run only while Tidyr itself is running: closing the app ends them. They
  only *prepare* a plan in the review inbox; nothing is applied without your
  approval. Files still being written or downloaded are never touched, and
  Tidyr's own folders (quarantine, journal, inbox) are always ignored.
- Installer size target: Windows NSIS under ~10 MB (release profile uses
  `opt-level="s"`, LTO, `strip`; no UPX). Actual size reported here after the
  first signed release: _TBD_.

## Tests

```sh
cd tidyr
cargo test -p tidyr-core            # 46 unit + 6 acceptance + 1 property suite
```

Acceptance: 5,000-file/500-duplicate fixture — plan summary matches ground
truth; apply→undo restores the exact tree (path + hash). Property:
`prop_apply_undo_is_identity` (20 random trees). Integration tests only use
tempdirs — never real user folders.

## Lisensi / License

Distributed under the MIT License. See [`LICENSE`](LICENSE) for the full copyright notice:
```text
Copyright (c) 2026 Bani Putra Bangsawan
```
Third-party dependency licenses and notices are listed in [`THIRD-PARTY-LICENSES.md`](THIRD-PARTY-LICENSES.md).
