# SAFETY.md — Tidyr safety invariants and their enforcing tests

All invariants are enforced in `tidyr-core` (never only in the UI), so the
Tauri shell and the CLI inherit them automatically.

## Invariants (from the spec §5.2)

### 1. Nothing is ever permanently deleted, except quarantine purge after retention

- Regular files, including zero-byte files, are moved into quarantine.
- New plans use `QuarantineEmptyDir`: an empty directory is atomically moved
  into quarantine rather than removed. Directory identity and reviewed direct
  children authorize cascading cleanup; the root is never a candidate.
- The source must still be an empty directory, including hidden children,
  immediately before the move. Changed identities, unreadable contents, and
  unsupported cross-volume directory moves fail closed.
- `DeleteEmptyDir` remains readable only for historical recovery; forward
  execution requires a new review instead of deleting a directory.
- Empty-directory restore and retention purge recheck identity and emptiness.
  Neither recursively removes contents added after quarantine.
- Enforced by:
  - `quarantine::tests::purge_by_retention_only_deletes_expired`
  - `quarantine::tests::quarantine_and_restore_roundtrip`
  - `apply::tests::apply_then_undo_restores_tree`
  - acceptance `acceptance_apply_then_undo_restores_tree` (5,000 files)
  - acceptance `acceptance_undo_restores_directories_not_just_files`
  - `plan::tests::already_empty_dirs_are_proposed_for_cleanup`
  - `tests/empty_cleanup.rs::empty_files_and_folders_are_quarantined_and_fully_restored`
  - `tests/empty_cleanup.rs::a_folder_filled_after_review_is_never_quarantined`
  - `tests/empty_cleanup.rs::hidden_contents_block_empty_folder_cleanup`
  - `tests/empty_cleanup.rs::legacy_forward_directory_delete_requires_review`
  - `tests/saf_empty_cleanup.rs::directory_proof_is_not_a_hash_and_is_required_for_move_restore_and_purge`
  - `tests/saf_empty_cleanup.rs::interrupted_directory_move_reconciles_exact_provider_identity_and_empty_proof_without_replay`

### 2. Every duplicate group retains at least one file

- `keeper::recommend` errors on empty groups; `validate_keepers` rejects any
  keeper set that keeps zero files; `Plan::set_keeper` re-validates.
- Quarantine actions are only ever created for non-keeper members.
- Enforced by:
  - `keeper::tests::empty_group_is_error`
  - `keeper::tests::validate_keepers_enforces_invariant`
  - `plan::tests::set_keeper_rebuilds_group_actions`
  - property test `prop_apply_undo_is_identity` (quarantine count == groups'
    non-keeper count)

### 3. No action may overwrite an existing file

- `move_file` uses atomic no-replace hard linking, with verified `create_new`
  copies where linking is unavailable. A destination collision is never
  permission to truncate an existing file.
- Organization moves auto-suffix (`name (2).ext`); restores suffix when the
  original path is occupied.
- Enforced by:
  - `quarantine::tests::move_never_overwrites`
  - `quarantine::tests::move_file_race_detected_when_destination_created`
  - `quarantine::tests::read_only_source_handled_cleanly`
  - `quarantine::tests::restore_with_suffix_when_occupied`
  - `rules::tests::conflict_suffixing`
### 4. All operations are journaled before execution and are reversible

- Exact destinations, verified inverse hashes, and directory ownership are
  persisted before mutation. Pending entries are reconciled from verified
  source/destination identities rather than dropped because `done` is false.
- Quarantine mappings precede moves; direct suffixed restores retain their
  chosen destination until the mapping is safely removed.
- Journal write errors propagate and unresolved sessions remain `InProgress`.
- Legacy move records without a provable content identity are readable but
  cannot authorize a guessed restore.
- Journal and quarantine databases retain WAL `synchronous=NORMAL`, matching
  the existing process-death recovery contract. This is not a guarantee
  against sudden power loss or storage hardware failure.
- Enforced by:
  - `journal::tests::write_ahead_and_recovery`
  - `journal::tests::entries_roundtrip_in_order`
  - `acceptance crash_recovery_offers_rollback`
  - `acceptance crash_recovery_mid_apply_and_rollback`
  - `acceptance acceptance_cancel_mid_apply_leaves_consistent_and_undo_restores`
  - `acceptance acceptance_apply_then_undo_restores_tree`
  - `tests/acceptance.rs::safety_pending_moves_reconcile_before_after_link_copy_and_partial_copy`
  - `tests/acceptance.rs::safety_apply_completion_failure_keeps_durable_inverse_and_recovers`
  - `tests/acceptance.rs::safety_journal_failures_propagate_before_apply_and_undo_mutations`
  - `quarantine::safety_regressions::safety_quarantine_mapping_is_durable_before_move_and_recovers_pending_states`
### 5. Dry-run is the default

- `scan` only reads; `plan::build_plan` is a pure function of scan results.
  The only writes during scan/plan are the hash cache.
- Enforced by construction + `plan::tests::build_plan_matches_ground_truth`.

### 6. No network access except the update check

- `tidyr-core` has no network dependencies (no http client in Cargo.toml).
  The update check lives in the Tauri shell via `tauri-plugin-updater`,
  at most once per 24h on startup and only when enabled in Settings.

## Protected paths (§5.1)

- `safety::check_scan_root` / `check_action_path` canonicalize first (kills
  `..` and symlink escapes), refuse filesystem roots, the profile root, OS
  locations, and the app's own data dir. The bare `/` prefix is handled by
  the root check, not by prefix-matching everything.
- Enforced by:
  - `safety::tests::refuses_system_dirs`
  - `safety::tests::refuses_dotdot_escape`
  - `safety::tests::refuses_symlink_escape`
  - `safety::tests::refuses_app_data_dir_itself`
  - `safety::tests::allows_normal_folder`
  - `safety::tests::macos_temp_and_system_paths_behavior`
  - `scan::tests::honors_excluded_folders`
  - `safety::tests` also exercises missing descendants beneath symlink
    ancestors and rejects unresolved or inaccessible authority.
## Other hardening

- No `unwrap()`/`expect()` in non-test code paths that touch user data
  (error paths return `Error` with Indonesian UI strings produced upstream).
- File content is never held fully in memory (streaming hash/copy).
- Logs carry counts and error kinds, not full file paths.

## Android SAF recovery authority

- Native storage errors and revoked grants are never interpreted as proof of
  absence. Only successful provider listings may report a vacant source or
  destination during reconciliation.
- Interrupted move, restore, and purge directions are retained in the existing
  operation payload. Recovery observes and verifies locations/content; it never
  replays a potentially completed native mutation.
- Both locations occupied, both missing after a move, or changed content remain
  `Unknown`. They never become a successful restore based on a matching name.
- A recovered move starts retention no earlier than its verified recovery time
  when its original completion time was not committed.
- Quarantine authority requires a freshly verified keeper that the reviewed
  plan does not select for quarantine in another category.
- Native mutation consent and folder grants remain separate: FileBackend work
  must not replace MediaStore consent with filesystem-like authority.
- Regression coverage in `saf::tests`:
  - `interrupted_move_is_recovered_without_replaying_or_shortening_retention`
  - `ambiguous_or_changed_provider_observations_never_authorize_restore`
  - `interrupted_restore_and_denied_move_recover_from_verified_locations`
  - `interrupted_purge_requires_a_preexisting_validated_purge_intent`
  - `missing_or_changed_keeper_blocks_quarantine_before_mutation_authority`

## Reviewed snapshots, retention, and approval

- The plan stores scan-time size/mtime and reuses already-known duplicate
  hashes. Unique-file inverse hashes are captured only at an approved
  mutation, not by eagerly hashing all scan results.
- CLI apply consumes that reviewed plan; it never substitutes a fresh scan.
- A missing required file snapshot fails closed. Keepers must still match
  their reviewed identity before any matching source is quarantined.
- Core purge validates retention within 1–3650 days before computing a cutoff;
  SAF retains its separate minimum of 30 days.
- More than 50 quarantine actions or more than 1 GiB across all selected
  actions requires explicit approval in core, including CLI and Android.
- Relevant regressions:
  - `safety_reviewed_snapshot_survives_serialization_and_rejects_changes_or_missing_identity`
  - `safety_plan_reuses_duplicate_hashes_and_captures_unique_inverse_only_at_apply`
  - `safety_keeper_must_survive_even_in_custom_cross_category_plans`
  - `safety_purge_rejects_out_of_bounds_and_overflow_without_deleting`
  - `safety_restore_checks_full_hash_not_size_at_original_or_store`
  - `safety_corrupt_action_category_or_inverse_json_errors_before_undo`
  - `safety_large_batch_requires_explicit_approval_and_counts_moves`

## Shared storage adapters

- `backend::FileBackend` is the single listing/metadata/mutation contract.
  `ContentReader::open_read` remains the shared streaming read contract used
  by hashing and verification; there is no legacy FileReader adapter.
- `FsBackend` owns filesystem content I/O. `SafBackend` owns Android provider
  I/O and FD ownership; URI identities are never interpreted as paths.
- Backend capabilities describe supported primitives, not approval. Core
  plans, write-ahead records, snapshots, keepers, and retention still authorize
  mutations before an adapter is called.
- Managed moves never overwrite. Android moves never fall back to copy/delete;
  copying is a separate operation with a newly created destination and verified
  bytes. MediaStore Trash/restore keeps real system consent and reconciliation.
- `tests/backend_contract.rs` covers real no-overwrite copy, move/restore,
  cancellation without creating an output, symlink identity, URI rejection,
  quarantine-root purge containment, and streaming short reads/writes.

## WhatsApp, photo grouping, and byte verification

- WhatsApp and photo presets are ordinary rule presets, so they pass through the
  same validation, journal, keeper check, and undo path as any other rule.
- WhatsApp classification reads path segments only; no rule or label claims a
  message was received.
- A folder condition matches a run of path segments anywhere below the root,
  which is what Android's `Android/media/.../WhatsApp/Media` layout requires.
- Byte verification is off by default, streams with cancellation, and refuses a
  disagreeing group instead of planning it; it supplements BLAKE3 and never
  replaces it.
- Enforced by `tests/grouping_rules.rs`: `whatsapp_layout_reads_only_path_segments`,
  `the_whatsapp_preset_splits_by_media_type`,
  `no_whatsapp_rule_claims_a_message_was_received`,
  `the_photo_preset_separates_screenshots_into_their_own_folder`,
  `the_photo_preset_only_targets_images`,
  `verification_is_off_by_default_and_compares_nothing`,
  `enabling_verification_confirms_real_duplicate_pairs`,
  `a_group_whose_bytes_disagree_is_refused_not_planned`,
  `verification_can_be_cancelled_mid_comparison`.

## Similar-photo review (F18, desktop only)

- The persisted opt-in defaults to false, including when older settings omit it.
  A disabled detector performs no image reads. Image decoding is an optional
  core Cargo feature, enabled for the desktop shell but not for Android.
- It consumes existing scan-catalog entries through `FileBackend` /
  `ContentReader`; it does not walk directories or create another exact hasher.
- JPEG/PNG/WebP decoding is sequential and resource-limited. Changed sources,
  malformed data and unsupported images are skipped rather than trusted.
  Cancellation discards incomplete review output.
- 64-bit dHash/Hamming matches are suggestions only. They are stored separately
  from `scan_actions` and exact duplicate groups, with no keeper, reclaimed-byte
  claim, selection flag, mutation command or automatic-application route.
  Enabling all actions and applying a normal plan cannot apply a similarity pair.
- Results are bounded and paged; reaching a result or candidate limit is reported
  as partial coverage, never silently presented as an exhaustive photo review.
- Regressions live in `tests/similarity.rs` (feature `similar-images`): opt-out
  does no reads, similarity never changes actions/groups, exact duplicates and
  aliases stay distinct from perceptual matches, decoding/cancellation limits,
  paging and stale-scan invalidation.
- Matching uses 9x8 luminance samples and 64 adjacent-pixel comparisons, with
  Hamming distance at most 6. Eight indexed byte bands limit candidate lookup;
  pairs are not transitively merged. A luminance range below 16 is treated as
  low-information and skipped, not proof of similarity.
- Per-image hard admission limits: 8,192 pixels/side, 12 megapixels, 32 MiB
  encoded input and 96 MiB for decoded output plus luminance. Available codec
  allocation limits are also configured, but are best-effort: WebP can allocate
  additional working memory, so 96 MiB is not a total decoder/process cap.
  JPEG uses `jpeg-decoder` directly to avoid `image`'s full-original JPEG
  buffering; CMYK/16-bit JPEG is skipped. Production `image` features are PNG/WebP
  only; JPEG encoding via `image` is a test-fixture dependency.
- Work/result limits: 20,000 catalog entries, 256 candidates per image, 50,000
  comparisons overall and 2,048 review pairs. Unsupported/skipped inputs and
  truncated coverage remain visible in the scan summary.


## File diagnostics (F19, desktop only)

- `Settings.diagnostics.enabled` defaults to false, including older settings.
  Enabling it only affects the next explicit normal desktop scan; it does not
  start work, run on watcher/schedule events, or authorize a mutation.
- Existing catalog file rows and recorded symlink observations feed the review.
  There is no second directory walk. Filesystem I/O remains in `FileBackend`;
  unsupported providers return an unknown/skipped observation, never fake success.
- Symlink checks inspect bounded metadata/link text inside reviewed roots and
  exclusions, not target contents. Only confirmed missing/not-a-directory targets
  are called broken. Permission errors, loops/chain limits, outside-scope targets
  and changed sources remain unresolved or skipped. No link is followed for
  scanning, planning cleanup, or executing a diagnostic fix.
  Resolution is bounded to 40 link hops and 4,096 steps per component walk.
  Windows drive-prefix normalization is lexical; native Windows behavior is
  not yet runtime-verified. Metadata rechecks are not atomic snapshots and
  cannot detect every same-inode/same-size edit within one timestamp interval.
- Filename findings are portability/control-character warnings, not automatic
  normalization or rename instructions. Names remain escaped text in the UI.
- Signature checks consume at most 64 header bytes per file and never decode or
  execute content. A recognized header/extension mismatch is a review heuristic:
  unknown/short headers do not prove corruption, and container families do not
  prove an exact Office/media subtype or absence of malicious content.
- Findings live separately from actions and duplicate groups, with no selection,
  mutation route or reclaimable-byte claim. Applying an ordinary plan does not
  apply a diagnostic finding, even if that plan independently moves the same file.
- At most 20,000 observations and 2,048 findings are processed per review; pages
  are capped at `PAGE_SIZE`. Cancellation discards partial/old diagnostic results;
  a new scan invalidates findings through the existing scan identity.
- Focused regressions: `tests/diagnostics.rs`; UI API persistence and detached
  read-only rendering: `ui/tests/diagnostics-view.test.mjs`.

## Duplicate folder review (F20, desktop only)

- `Settings.folder_duplicates.enabled` defaults to false, including older
  settings. Only an explicit normal desktop scan invokes detection; changing
  settings does not start work. No watcher/scheduler or Android worker invokes it.
- The existing scanner records direct-listing completeness and directory metadata
  from observations it already makes. Hidden/excluded/predicate-filtered children,
  symlinks, unsupported entries and listing errors make that directory incomplete.
  Older catalogs without completeness evidence require a new scan.
- The detector consumes catalog rows, not another directory traversal. Complete
  subtrees are folded bottom-up with typed, length-delimited, sorted child
  manifests. Relative names/types/structure and file sizes/full BLAKE3 hashes
  must match; empty files and empty directories are represented distinctly.
  Root basenames, timestamps and permissions are not equality criteria.
- Existing scanned full hashes are reused only when metadata still matches;
  missing hashes use the shared streaming hasher. New hashes/manifests/results
  stay in private review tables, never modifying action snapshots, selections,
  exact duplicate groups, keeper policy or the reviewed plan manifest.
- Stale, unreadable, incomplete, over-limit or unsupported children invalidate
  their ancestors. Source ancestor checks refuse symlink replacements before
  file reads. Cancellation/errors discard partial and old results.
- Folder matches have no apply/rename/quarantine/delete route, keeper or
  reclaimable-byte claim. Files/bytes describe one tree's logical contents,
  not physical savings; hardlink sharing and nested matches can overlap.
- Results and members are separately paged and bound to the current scan identity.
  A new scan or disabled setting cannot revive a previous review.
- Metadata rechecks and cached hashes are not atomic snapshots. Same-identity,
  same-size edits within the timestamp resolution may evade those checks.
  Native Windows behavior is not established by Linux tests.
- Regressions: `tests/folder_duplicates.rs` and
  `ui/tests/folder-duplicates-view.test.mjs`.

## Watching and schedules (F16/F17)

Optional, off by default, and never a background daemon: the OS watcher is
registered while Tidyr runs and is unregistered when it exits.

- **Watcher is inert unless enabled.** `WatchConfig::is_active` requires
  `enabled`, no `paused`, and at least one root. Enforced by
  `watch::watching_does_nothing_until_it_is_enabled`.
- **A proposal is not an application.** Watching and schedules write to an inbox
  that holds plans. Converting a proposal yields `Action::Move` entries only, so
  there is no code path from watching to quarantine or deletion. Enforced by
  `watch::a_proposal_is_never_applied_without_review` and
  `watch::a_scheduled_plan_is_a_proposal_of_moves_only`.
- **Half-written files are never moved.** An extension in
  `.crdownload/.part/.tmp/.download/.partial` is refused outright, and a file
  whose size changed on this sighting, or has not held the same size for
  `settle_secs`, is skipped. Enforced by `watch::a_partial_download_is_never_proposed`
  and `watch::a_file_is_proposed_only_after_its_size_settles`.
- **Tidyr cannot watch itself.** `OwnDirs` covers quarantine, `journal.db`,
  `cache.db`, `media-catalog.db`, `settings.json`, `inbox.db` and the app-data
  directory. Enforced by `watch::beres_own_folders_never_feed_the_watcher`.
- **Bounded.** `max_pending_plans` is enforced by the store (a full inbox is
  back-pressure, not an error) and `max_files_per_pass` caps one burst. "Pause
  all" stops the watcher and clears the inbox. Enforced by
  `watch::limits_stop_a_burst_from_growing_without_bound` and
  `watch::pause_stops_watching_and_clears_the_inbox`.
- **Undo still applies.** An approved proposal runs through the same
  `apply_plan`/`undo_session` path, so the journal and exact-restore guarantees
  are unchanged. Enforced by
  `watch::an_approved_proposal_round_trips_through_the_journal`.
- **No polling.** Events come from `notify`'s kernel watches; the pass only runs
  after a debounced batch. While nothing changes, the thread blocks on a channel
  receive and touches neither CPU nor disk.
- **Schedules never apply.** `ScheduleConfig::is_due` only decides timing; a
  scheduled run produces the same inbox proposal. Enforced by
  `watch::a_schedule_runs_only_when_due_and_only_when_enabled`.

## Exports and logging

- A report contains the user's own paths because that is what they asked to
  export; rendering is pure text and no export path reaches a log file.
- CSV quoting doubles inner quotes and quotes embedded separators, so one record
  stays one line for any consumer.
- Exports are byte-stable for the same input and refuse an unreviewed catalog.
- Enforced by `tests/export_report.rs`: `the_json_plan_report_round_trips_every_row`,
  `the_csv_report_quotes_commas_and_quotes`,
  `an_export_never_writes_to_a_log_or_console`,
  `the_history_report_counts_outcomes_and_failures`,
  `both_formats_are_deterministic_for_the_same_input`,
  `the_session_csv_matches_its_documented_header`,
  `exporting_an_unbuilt_catalog_is_refused`.

## Allowlisted junk

- Junk is a fixed allowlist, not a broad pattern: aged installers, a short
  temp-extension list, and a name marker. The policy is off by default.
- Junk is **quarantined**, never deleted, so it stays restorable for the
  retention period.
- Junk never claims a file the plan already handles; a path is planned once.
- The keeper invariant is now precise: it applies only to an actual
  same-content set with a recorded hash. A unique file (junk, suggestion, empty
  file) has no group to keep alive, and an unknown hash cannot prove a group.
- Enforced by `tests/junk.rs`: `the_policy_is_off_by_default`,
  `allowlisted_extensions_become_quarantine_actions`,
  `a_temp_file_outside_a_download_folder_is_still_allowlisted_by_extension`,
  `old_installers_need_the_configured_age`, `an_invalid_policy_is_rejected`,
  `junk_is_quarantined_and_restorable_within_retention`,
  `junk_never_claims_a_file_the_plan_already_handles`, plus the existing
  `acceptance::safety_keeper_must_survive_even_in_custom_cross_category_plans`.

## Bulk rename

- A preview is computed before anything is planned, and the applied batch is
  recomputed from the same candidate set, so what runs is what was reviewed.
- A template must keep `{name}`: a batch may not erase which file is which.
- Collisions are suffixed, never overwritten, and the batch tracks names it has
  already claimed so two rows cannot receive one destination.
- Renames use the existing journaled `Rename` action; undo restores exact paths
  and content.
- Enforced by `tests/bulk_rename.rs`: `an_invalid_template_is_refused_before_any_preview`,
  `the_preview_shows_the_new_names_and_touches_nothing`,
  `a_name_already_on_disk_is_suffixed_not_overwritten`,
  `identical_rendered_names_within_one_batch_are_suffixed`,
  `accepting_a_preview_produces_rename_actions_that_undo_exactly`,
  `an_unchanged_name_is_not_offered_as_an_action`,
  `cancellation_stops_the_preview`,
  `a_file_without_a_stem_is_reported_rather_than_dropped`,
  `the_action_category_is_distinct_from_rules_and_organization`.

## Rule presets

- A preset is a named bundle of the same rules; activating one installs those
  rules into the existing engine, so a preset can never bypass validation,
  journaling, or undo.
- Built-ins are rebuilt on every call and are never stored in the user library,
  so editing a shipped preset cannot change the default for anyone.
- Duplicating namespaces rule ids, so two presets can never share a rule id.
- Enforced by `tests/presets.rs`: `every_builtin_preset_is_valid_and_distinct`,
  `builtins_are_fresh_each_call_so_editing_one_cannot_leak`,
  `duplicating_produces_an_independent_editable_copy`,
  `a_copy_can_be_edited_and_saved_without_touching_the_builtin`,
  `the_library_refuses_builtin_ids_and_builtin_flags`,
  `removal_reports_whether_something_was_removed`,
  `all_lists_builtins_then_user_presets`,
  `an_invalid_preset_is_rejected_before_it_can_reach_a_plan`,
  `a_saved_preset_actually_moves_files_through_the_shared_executor`.

## Declarative user rules

- A rule produces only `Move` or `Rename`, i.e. actions whose durable inverse
  and undo path already exist. `copy` is not emitted until it has one.
- Rules are ordered and first-match-wins, so two rules never disagree about one
  file, and a disabled rule produces nothing.
- Validation is all-or-nothing: one bad rule refuses the whole set rather than
  silently shrinking the plan. Destinations may not escape the scan root.
- A file the plan already quarantines is never claimed by a rule.
- An unknown mtime is never "old enough" for an age condition.
- Enforced by `tests/user_rules.rs`: `a_name_glob_moves_matching_files_only`,
  `first_match_wins_and_later_rules_do_not_stack`, `disabled_rules_produce_nothing`,
  `size_age_folder_and_category_conditions_compose`,
  `a_rename_template_renders_name_extension_and_date`,
  `invalid_rules_are_rejected_whole`,
  `a_rule_action_applies_and_undos_like_any_other_move`,
  `a_rule_never_claims_a_file_the_plan_quarantines`.

## Language switching

- Strings come from one reactive store, so switching language re-renders the
  current screen instead of only affecting the next launch.
- A captured (`const`) label list is a defect: it silently froze the startup
  language in navigation and tab labels, which is now covered by a regression.
- Any missing or unsupported stored language falls back to Indonesian rather
  than rendering blank labels.
- Enforced by `ui/tests/i18n.test.mjs`: `language normalisation falls back to Indonesian for unknown values`,
  `switching language changes the actual strings a screen renders`,
  `English is complete for every key Indonesian defines`,
  `a rendered screen shows English text after switching`,
  `the navigation labels are derived from the active dictionary`.

## Storage summaries

- Category totals are derived by one aggregate over the existing scan rows, so
  adding the summary cannot trigger a second traversal or hold the file list in
  memory.
- A card describes what is on disk now; what a plan would free is reported
  separately, so disabling an action never changes the storage numbers.
- A row without a persisted category is skipped, never guessed.
- Enforced by `tests/category_usage.rs`: `totals_match_the_written_files_exactly`,
  `categories_are_ordered_by_size_and_empty_ones_are_omitted`,
  `the_summary_does_not_change_when_a_plan_disables_actions`,
  `subdirectories_are_included_without_a_second_traversal`,
  `an_empty_catalog_reports_no_categories`.

## Keeper strategies

- Every strategy still keeps exactly one file per duplicate group; the choice
  changes *which* file, never the invariant.
- `weighted` is the default, so an unconfigured run ranks files as before.
  `oldest`/`newest`/`shortest_path`/`preferred_folder` are explicit opt-ins.
- A `preferred_folder` strategy with no folder is an error, not an arbitrary
  ranking presented as the user's preference.
- Ties resolve to the earliest file, so reruns never flip the keeper.
- Enforced by `tests/keeper_strategies.rs`: `the_default_strategy_is_the_documented_weighted_policy`,
  `oldest_and_newest_pick_by_timestamp`, `shortest_path_prefers_the_shallow_file`,
  `preferred_folder_wins_when_the_user_names_it`,
  `preferred_folder_without_a_folder_is_an_error`,
  `every_strategy_keeps_exactly_one_file_and_never_quarantines_it`,
  `the_reason_names_the_active_strategy`,
  `a_rerun_with_the_same_strategy_does_not_flip_the_keeper`.

## Multi-folder scans

- Several folders scan into one catalog with the existing dedupe engine, so a
  duplicate group may span folders and still keeps exactly one file.
- Roots must be distinct and must not nest; an overlapping root would count one
  file twice and make the planner treat a single file as two.
- Every reviewed root is recorded; mutations stay bounded to those roots, and
  organization resolves each file's own root instead of the display root.
- Enforced by `tests/multi_root.rs`: `duplicates_across_folders_form_one_group_with_a_keeper`,
  `nested_or_duplicated_roots_are_refused`, `every_root_is_recorded_and_bounds_ownership`,
  `organizing_uses_each_files_own_root`,
  `duplicate_actions_never_span_two_roots_incorrectly`,
  `a_single_root_plan_reports_exactly_that_root`.

## Scanner exclusions

- Exclusions are lexical only: folder prefixes match the canonical path, and
  glob patterns match the path relative to the scan root. Nothing is followed
  or read to decide an exclusion, so a pattern cannot probe the filesystem.
- Patterns that would exclude everything (`*`, `**`, empty) or escape the root
  (`..`) are rejected instead of silently disabling the scan.
- Excluded entries never reach the catalog, so they can never appear in a plan.
- Enforced by `tests/exclusions.rs`: `glob_matching_handles_segments_and_wildcards`,
  `dangerous_or_empty_patterns_are_rejected`,
  `a_glob_excludes_matching_files_but_keeps_the_rest`,
  `a_folder_prefix_and_a_glob_compose`,
  `exclusions_are_deterministic_across_repeated_scans`,
  `excluded_entries_never_reach_the_plan`.

## Large/old review suggestions

- Suggestions are review prompts, never removals: every generated action is
  created `enabled = false`, and enabling one is a reversible move into the
  review folder, not a quarantine.
- Defaults are off, so enabling F2 cannot change an existing user's plan.
- One file carries one intention: a file the plan already quarantines is never
  also suggested, and organization skips files claimed by review.
- A missing mtime (`0`) is "unknown" and is never called old.
- Enforced by `tests/large_old_review.rs`: `default_policy_produces_no_suggestions_and_changes_no_behavior`,
  `thresholds_are_strict_and_category_scope_is_applied`,
  `a_suggestion_never_removes_or_overwrites_anything`,
  `enabled_suggestion_apply_and_undo_restores_identity`,
  `old_file_review_ignores_unknown_mtime_and_keeps_fresh_files`,
  `sorting_pages_are_stable_and_cover_every_row`.

## ZIP archival (F21, optional desktop feature)

- Core ZIP support requires the default-off `zip-archive` feature. Desktop
  settings default to disabled and a 365-day minimum modification age.
  Settings changes perform no scan or mutation. Only explicit normal scans
  prepare unchecked `Action::Archive` proposals for existing plan review.
- The existing catalog is the only scan source. Unknown modification times,
  empty files, all duplicate-group members (including keepers), ZIP outputs and
  `Arsip ZIP/` descendants are excluded. Explicit user-rule/junk/rename
  intentions are not silently replaced.
- Each source has one ZIP destination under its owning reviewed root, preserving
  its relative path. Existing files are never overwritten; actual suffixed
  destinations are recorded before mutation. Unsafe/protected paths and changed
  source snapshots are refused by the same executor that handles other actions.
- Writing uses bounded streaming Deflate only. Finalized archives are verified
  through bounded decompression, full source-size/hash comparison and ZIP
  local-header/central-directory consistency before an original may move.
  The application never extracts arbitrary archive paths.
- The original is moved into the existing retention-controlled quarantine,
  not deleted. Archive actions count toward large-quarantine confirmation and
  total affected bytes. Duplicate-survivor protection also covers custom archive
  actions; the automatic planner never archives a reviewed duplicate member.
- All mutation checkpoints belong to the existing write-ahead journal.
  Cancellation, failed ZIP writes and interrupted forward/inverse operations
  must leave the original untouched or recoverable, never report a partial
  ZIP as a completed archive. Unknown occupants are retained for review.
- Undo restores the original from its recorded quarantine mapping and retires
  the generated ZIP into quarantine too. No successful undo permanently deletes
  generated data. Original-path conflicts use existing suffix rules; edited
  outputs cannot be silently discarded.
- Undo is guaranteed only while the original still exists in quarantine within
  its retention period. Compression is not a space-saving promise: originals
  remain retained and incompressible files can make larger ZIPs. Temporary
  storage use includes both the original and generated archive.
- No watcher/schedule auto-archival, Android implementation, encryption or
  general extraction path is added.
- Regression mapping: `tests/archive_planning.rs` (selection, bounds, conflicts,
  confirmation and non-mutation), `tests/archive_execution.rs` (verified ZIP,
  original preservation, journal recovery and undo identity), and
  `ui/tests/archive-view.test.mjs` (default-off persistence and review disclosure).

## Bounded catalog review

- Catalog pages use stable row IDs; a displayed index is never a provider or
  keeper identity. Selection totals and failure counts cover the full plan,
  not only the current page.
- `tests/saf_catalog.rs` exercises an off-page retained keeper, stale review
  revisions, persisted selection, metadata-only suggestions, and uncertain
  mutation recovery without replay.
- `tests/device_profile.rs` exercises low-memory/single-core limits, battery
  admission and recovery, and exact hashes through reusable bounded buffers.
- Frontend `tests/catalog-view.test.mjs` covers off-page keeper identity and
  failures that occur beyond the first result page.
