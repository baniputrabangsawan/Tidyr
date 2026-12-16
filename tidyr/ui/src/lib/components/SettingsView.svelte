<script lang="ts">
  import { onMount } from "svelte";
  import { api, formatBytes } from "../api";
  import type { QuarantineInfo } from "../api";
  import { language, rememberLanguage, t } from "../i18n";
  import { settings } from "../store";

  let error = "";
  let saved = false;
  let quarantineInfo: QuarantineInfo | null = null;
  let newExcluded = "";
  let similarityEnabled = false;
  let similarityReady = false;
  let similaritySaving = false;
  let similaritySaved = false;
  let similarityError = "";
  let diagnosticsEnabled = false;
  let diagnosticsReady = false;
  let diagnosticsSaving = false;
  let diagnosticsSaved = false;
  let diagnosticsError = "";
  let folderDuplicatesEnabled = false;
  let folderDuplicatesReady = false;
  let folderDuplicatesSaving = false;
  let folderDuplicatesSaved = false;
  let folderDuplicatesError = "";
  let archiveEnabled = false;
  let archiveMinAge: number | undefined = 365;
  let archiveReady = false;
  let archiveSaving = false;
  let archiveSaved = false;
  let archiveError = "";
  let archiveAgeInvalid = false;

  onMount(async () => {
    try {
      const config = await api.getArchiveSettings();
      archiveEnabled = config.enabled;
      archiveMinAge = config.min_age_days;
      settings.update((value) => value ? { ...value, archive: config } : value);
      archiveReady = true;
    } catch (e) { archiveError = `${$t.archive.loadError}: ${String(e)}`; }
  });

  async function saveArchive() {
    archiveSaved = false;
    archiveError = "";
    archiveAgeInvalid = archiveMinAge === undefined || !Number.isInteger(archiveMinAge)
      || archiveMinAge < 1 || archiveMinAge > 3650;
    if (archiveAgeInvalid) {
      archiveError = $t.archive.invalidAge;
      return;
    }
    archiveSaving = true;
    try {
      const config = { enabled: archiveEnabled, min_age_days: archiveMinAge! };
      await api.saveArchiveSettings(config);
      settings.update((value) => value ? { ...value, archive: config } : value);
      archiveSaved = true;
    } catch (e) { archiveError = `${$t.archive.saveError}: ${String(e)}`; }
    finally { archiveSaving = false; }
  }

  onMount(async () => {
    try {
      const config = await api.getFolderDuplicatesSettings();
      folderDuplicatesEnabled = config.enabled;
      settings.update((value) => value ? { ...value, folder_duplicates: config } : value);
      folderDuplicatesReady = true;
    } catch (e) { folderDuplicatesError = String(e); }
  });

  async function saveFolderDuplicates() {
    folderDuplicatesSaving = true;
    folderDuplicatesSaved = false;
    folderDuplicatesError = "";
    try {
      const config = { enabled: folderDuplicatesEnabled };
      await api.saveFolderDuplicatesSettings(config);
      settings.update((value) => value ? { ...value, folder_duplicates: config } : value);
      folderDuplicatesSaved = true;
    } catch (e) { folderDuplicatesError = String(e); }
    finally { folderDuplicatesSaving = false; }
  }

  onMount(async () => {
    try {
      const config = await api.getDiagnosticsSettings();
      diagnosticsEnabled = config.enabled;
      settings.update((value) => value ? { ...value, diagnostics: config } : value);
      diagnosticsReady = true;
    } catch (e) { diagnosticsError = String(e); }
  });

  async function saveDiagnostics() {
    diagnosticsSaving = true;
    diagnosticsSaved = false;
    diagnosticsError = "";
    try {
      const config = { enabled: diagnosticsEnabled };
      await api.saveDiagnosticsSettings(config);
      settings.update((value) => value ? { ...value, diagnostics: config } : value);
      diagnosticsSaved = true;
    } catch (e) { diagnosticsError = String(e); }
    finally { diagnosticsSaving = false; }
  }


  onMount(async () => {
    try {
      const config = await api.getSimilaritySettings();
      similarityEnabled = config.enabled;
      settings.update((value) => value ? { ...value, similarity: config } : value);
      similarityReady = true;
    } catch (e) { similarityError = String(e); }
  });

  async function saveSimilarity() {
    similaritySaving = true;
    similaritySaved = false;
    similarityError = "";
    try {
      const config = { enabled: similarityEnabled };
      await api.saveSimilaritySettings(config);
      settings.update((value) => value ? { ...value, similarity: config } : value);
      similaritySaved = true;
    } catch (e) { similarityError = String(e); }
    finally { similaritySaving = false; }
  }

  // Normalize legacy optional sections before their bound inputs render.
  $: if ($settings) {
    watchOf();
    scheduleOf();
  }

  onMount(async () => {
    try {
      quarantineInfo = await api.getQuarantineInfo();
    } catch {
      /* ignore if not yet available */
    }
  });

  async function openQuarantine() {
    try {
      await api.openQuarantineFolder();
    } catch (e) {
      error = String(e);
    }
  }

  async function addExcluded() {
    error = "";
    const trimmed = newExcluded.trim();
    if (!trimmed) return;
    if (!$settings) return;
    if ($settings.excluded_folders.includes(trimmed)) return;
    try {
      const validPath = await api.validateFolder(trimmed);
      $settings.excluded_folders = [...$settings.excluded_folders, validPath];
      newExcluded = "";
      saved = false;
    } catch (e) {
      error = String(e);
    }
  }

  function removeExcluded(idx: number) {
    if (!$settings) return;
    $settings.excluded_folders = $settings.excluded_folders.filter((_, i) => i !== idx);
    saved = false;
  }

  // F5: keeper strategy. Choosing "preferred folder" without a folder is
  // refused by the core, so the note below tells the user why saving may fail.
  const keeperStrategies = ["weighted", "oldest", "newest", "shortest_path", "preferred_folder"] as const;
  function setKeeperStrategy(value: string) {
    if (!$settings) return;
    $settings.keeper = { ...$settings.keeper, strategy: value as (typeof keeperStrategies)[number] };
    saved = false;
  }

  async function choosePreferredFolder() {
    if (!$settings) return;
    error = "";
    try {
      const picked = await api.pickFolder();
      if (picked) {
        $settings.keeper = { ...$settings.keeper, preferred_folder: picked };
        saved = false;
      }
    } catch (e) {
      error = String(e);
    }
  }

  async function save() {
    error = "";
    saved = false;
    if (!$settings) return;
    try {
      await api.saveSettings($settings);
      // Restart the watcher from the saved state. This is the only place the
      // thread starts; it never starts on its own at launch.
      await api.applyWatchSettings($settings);
      saved = true;
    } catch (e) {
      error = String(e);
    }
  }

  /** Defaults so an older settings file still yields a usable section. */
  function watchOf() {
    if (!$settings) return null;
    if (!$settings.watch) {
      $settings.watch = {
        enabled: false,
        roots: [],
        settle_secs: 10,
        max_pending_plans: 5,
        max_files_per_pass: 50,
        paused: false,
      };
    }
    return $settings.watch;
  }

  function scheduleOf() {
    if (!$settings) return null;
    if (!$settings.schedule) {
      $settings.schedule = {
        enabled: false,
        cadence: "weekly",
        root: null,
        last_run_secs: null,
        day: 0,
        hour: 9,
      };
    }
    return $settings.schedule;
  }

  async function addWatchRoot() {
    error = "";
    const watch = watchOf();
    if (!watch) return;
    try {
      const picked = await api.pickFolder();
      if (!picked) return;
      if (watch.roots.some((root) => root.path === picked)) return;
      const validPath = await api.validateFolder(picked);
      // Adding a root does not enable watching: the master switch stays off.
      watch.roots = [...watch.roots, { path: validPath, auto_move: false }];
      saved = false;
    } catch (e) {
      error = String(e);
    }
  }

  function removeWatchRoot(path: string) {
    const watch = watchOf();
    if (!watch) return;
    watch.roots = watch.roots.filter((root) => root.path !== path);
    saved = false;
  }


  async function checkUpdate() {
    error = "";
    saved = false;
    try {
      const { check } = await import("@tauri-apps/plugin-updater");
      const update = await check();
      if (update) {
        error = `${$t.settings.updateAvailable}: v${update.version}`;
      } else {
        saved = true;
      }
    } catch {
      // With placeholder pubkey/endpoint or offline, gracefully inform user without crashing
      error = $t.settings.updaterPlaceholderNotice;
    }
  }
</script>

{#if $settings}
  <div class="card">
    <h2>{$t.settings.title}</h2>

    <div class="card">
      <h3>{$t.archive.title}</h3>
      <label>
        <input type="checkbox" bind:checked={archiveEnabled}
          disabled={!archiveReady || archiveSaving}
          aria-describedby="archive-settings-hint"
          on:change={() => { archiveSaved = false; }} />
        {$t.archive.optIn}
      </label>
      <p id="archive-settings-hint" class="muted">{$t.archive.settingsHint}</p>
      <label for="archive-min-age">{$t.archive.minAge}</label>
      <input id="archive-min-age" type="number" min="1" max="3650" step="1"
        bind:value={archiveMinAge} disabled={!archiveReady || archiveSaving}
        aria-invalid={archiveAgeInvalid}
        aria-describedby={archiveAgeInvalid ? "archive-settings-error" : undefined}
        on:input={() => { archiveSaved = false; archiveAgeInvalid = false; archiveError = ""; }} />
      <p class="muted">{$t.archive.formatHint}</p>
      <p class="muted">{$t.archive.safetyHint}</p>
      <p class="muted">{$t.archive.spaceHint}</p>
      <button on:click={saveArchive} disabled={!archiveReady || archiveSaving}>{$t.archive.save}</button>
      {#if archiveSaved}<p role="status">{$t.archive.saved}</p>{/if}
      {#if archiveError}<p id="archive-settings-error" class="error" role="alert">{archiveError}</p>{/if}
    </div>

    <div class="card">
      <h3>{$t.folderDuplicates.title}</h3>
      <label>
        <input type="checkbox" bind:checked={folderDuplicatesEnabled}
          disabled={!folderDuplicatesReady || folderDuplicatesSaving}
          aria-describedby="folder-duplicates-settings-hint"
          on:change={() => { folderDuplicatesSaved = false; }} />
        {$t.folderDuplicates.optIn}
      </label>
      <p id="folder-duplicates-settings-hint" class="muted">{$t.folderDuplicates.settingsHint}</p>
      <p class="muted">{$t.folderDuplicates.reviewOnly}</p>
      <button on:click={saveFolderDuplicates} disabled={!folderDuplicatesReady || folderDuplicatesSaving}>{$t.folderDuplicates.save}</button>
      {#if folderDuplicatesSaved}<p role="status">{$t.folderDuplicates.saved}</p>{/if}
      {#if folderDuplicatesError}<p class="error" role="alert">{$t.folderDuplicates.error}: {folderDuplicatesError}</p>{/if}
    </div>

    <div class="card">
      <h3>{$t.similarity.title}</h3>
      <label>
        <input type="checkbox" bind:checked={similarityEnabled}
          disabled={!similarityReady || similaritySaving}
          aria-describedby="similarity-settings-hint"
          on:change={() => { similaritySaved = false; }} />
        {$t.similarity.optIn}
      </label>
      <p id="similarity-settings-hint" class="muted">{$t.similarity.settingsHint}</p>
      <p class="muted">{$t.similarity.reviewOnly}</p>
      <button on:click={saveSimilarity} disabled={!similarityReady || similaritySaving}>{$t.similarity.save}</button>
      {#if similaritySaved}<p role="status">{$t.similarity.saved}</p>{/if}
      {#if similarityError}<p class="error" role="alert">{$t.similarity.error}: {similarityError}</p>{/if}
    </div>
    <div class="card">
      <h3>{$t.diagnostics.title}</h3>
      <label>
        <input type="checkbox" bind:checked={diagnosticsEnabled}
          disabled={!diagnosticsReady || diagnosticsSaving}
          aria-describedby="diagnostics-settings-hint"
          on:change={() => { diagnosticsSaved = false; }} />
        {$t.diagnostics.optIn}
      </label>
      <p id="diagnostics-settings-hint" class="muted">{$t.diagnostics.settingsHint}</p>
      <p class="muted">{$t.diagnostics.reviewOnly}</p>
      <button on:click={saveDiagnostics} disabled={!diagnosticsReady || diagnosticsSaving}>{$t.diagnostics.save}</button>
      {#if diagnosticsSaved}<p role="status">{$t.diagnostics.saved}</p>{/if}
      {#if diagnosticsError}<p class="error" role="alert">{$t.diagnostics.error}: {diagnosticsError}</p>{/if}
    </div>


    <div class="row" style="flex-direction: column; align-items: flex-start; gap: 4px; margin-bottom: 16px;">
      <strong>{$t.settings.quarantineDir}</strong>
      <code>{quarantineInfo?.path ?? $t.common.loading}</code>
      <span class="muted">{$t.settings.quarantineSize}: {formatBytes(quarantineInfo?.total_bytes ?? 0)} ({quarantineInfo?.count ?? 0} file)</span>
      <button class="ghost" style="margin-top: 6px;" on:click={openQuarantine}>{$t.settings.openFolder}</button>
    </div>

    <div class="row" style="margin-bottom: 16px;">
      <label>
        {$t.settings.retention}:
        <input type="number" min="1" max="365" bind:value={$settings.retention_days} />
      </label>
    </div>

    <div style="margin-bottom: 16px;">
      <strong>{$t.settings.excluded}</strong>
      <div class="row" style="margin-top: 6px; gap: 8px;">
        <input
          type="text"
          placeholder={$t.settings.excludedPlaceholder}
          bind:value={newExcluded}
          style="flex: 1;"
          on:keydown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              addExcluded();
            }
          }}
        />
        <button class="ghost" on:click={addExcluded}>{$t.settings.addExcluded}</button>
      </div>

      {#if ($settings.excluded_folders ?? []).length === 0}
        <p class="muted" style="margin-top: 6px; font-size: 0.9em;">{$t.settings.excludedEmpty}</p>
      {:else}
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each $settings.excluded_folders as folder, idx}
            <li style="margin-bottom: 4px;">
              <code>{folder}</code>
              <button
                class="ghost"
                style="padding: 2px 6px; margin-left: 8px; font-size: 0.85em;"
                on:click={() => removeExcluded(idx)}
              >
                {$t.settings.removeExcluded}
              </button>
            </li>
          {/each}
        </ul>
      {/if}
    </div>

    <div class="card">
      <h2>{$t.settings.keeperStrategy}</h2>
      <label for="keeper-strategy">{$t.settings.keeperStrategy}</label>
      <select
        id="keeper-strategy"
        value={$settings.keeper.strategy}
        on:change={(e) => setKeeperStrategy(e.currentTarget.value)}
      >
        {#each keeperStrategies as strategy}
          <option value={strategy}>{$t.settings.keeperStrategies[strategy]}</option>
        {/each}
      </select>
      {#if $settings.keeper.strategy === "preferred_folder"}
        <p class="muted" style="margin-top: 6px; font-size: 0.9em;">
          {$settings.keeper.preferred_folder ? $settings.keeper.preferred_folder : $t.settings.preferredFolderNote}
        </p>
        <div class="row">
          <button class="ghost" on:click={choosePreferredFolder}>{$t.settings.choosePreferredFolder}</button>
        </div>
      {/if}
    </div>

    <div class="card">
      <h2>{$t.watch.title}</h2>
      <p class="muted" style="margin-bottom: 12px; font-size: 0.9em;">{$t.watch.summary}</p>

      <div class="row" style="margin-bottom: 12px;">
        <label>
          <input type="checkbox" bind:checked={$settings.watch.enabled} on:change={save} />
          {$t.watch.enable}
        </label>
      </div>
      <p class="muted" style="font-size: 0.9em;">{$t.watch.offNote}</p>

      {#if $settings.watch.enabled}
        <div class="row" style="margin: 12px 0;">
          <button class="ghost" on:click={addWatchRoot}>{$t.settings.addFolder}</button>
          {#if $settings.watch.roots.length > 0}
            <button class="ghost" on:click={() => {
              if (!$settings) return;
              $settings.watch.paused = !$settings.watch.paused;
              if ($settings.watch.paused) api.inboxList(100).then((plans) => {
                for (const plan of plans) api.inboxDismiss(plan.id).catch(() => {});
              });
              save();
            }}>
              {$settings.watch.paused ? $t.watch.resume : $t.watch.pauseAll}
            </button>
          {/if}
        </div>

        {#if $settings.watch.paused}
          <p class="muted">{$t.watch.paused}</p>
        {/if}

        {#if $settings.watch.roots.length > 0}
          <ul class="watch-roots">
            {#each $settings.watch.roots as root (root.path)}
              <li>
                <span class="mono">{root.path}</span>
                <button class="ghost" on:click={() => removeWatchRoot(root.path)}>
                  {$t.settings.remove}
                </button>
              </li>
            {/each}
          </ul>
        {/if}

        <label for="watch-settle">{$t.watch.settle}</label>
        <input
          id="watch-settle"
          type="number"
          min="1"
          max="3600"
          bind:value={$settings.watch.settle_secs}
          on:change={save}
        />
        <p class="muted" style="font-size: 0.9em;">{$t.watch.settleHint}</p>

        <label for="watch-max-pending">{$t.watch.maxPending}</label>
        <input
          id="watch-max-pending"
          type="number"
          min="1"
          max="100"
          bind:value={$settings.watch.max_pending_plans}
          on:change={save}
        />

        <label for="watch-max-files">{$t.watch.maxFiles}</label>
        <input
          id="watch-max-files"
          type="number"
          min="1"
          max="1000"
          bind:value={$settings.watch.max_files_per_pass}
          on:change={save}
        />
      {/if}
    </div>

    <div class="card">
      <h2>{$t.schedule.title}</h2>
      <div class="row" style="margin-bottom: 12px;">
        <label>
          <input type="checkbox" bind:checked={$settings.schedule.enabled} on:change={save} />
          {$t.schedule.enable}
        </label>
      </div>
      <p class="muted" style="font-size: 0.9em;">{$t.schedule.note}</p>

      {#if $settings.schedule.enabled}
        <label for="schedule-cadence">{$t.schedule.cadence}</label>
        <select
          id="schedule-cadence"
          bind:value={$settings.schedule.cadence}
          on:change={save}
        >
          <option value="weekly">{$t.schedule.weekly}</option>
          <option value="monthly">{$t.schedule.monthly}</option>
        </select>

        <label for="schedule-day">{$t.schedule.day}</label>
        <input
          id="schedule-day"
          type="number"
          min="0"
          max={$settings.schedule.cadence === "weekly" ? 6 : 28}
          bind:value={$settings.schedule.day}
          on:change={save}
        />

        <label for="schedule-hour">{$t.schedule.hour}</label>
        <input
          id="schedule-hour"
          type="number"
          min="0"
          max="23"
          bind:value={$settings.schedule.hour}
          on:change={save}
        />
      {/if}
    </div>

    <div class="row" style="margin-bottom: 16px;">
      <label>
        <input type="checkbox" bind:checked={$settings.auto_update_check} />
        {$t.settings.autoUpdate}
      </label>
    </div>

    <div class="row" style="margin-bottom: 16px;">
      <label>
        {$t.settings.language}:
        <select
          value={$language}
          on:change={(e) => {
            const next = rememberLanguage(e.currentTarget.value);
            if ($settings) $settings.language = next;
          }}
        >
          <option value="id">Bahasa Indonesia</option>
          <option value="en">English</option>
        </select>
      </label>
    </div>

    <div class="row" style="margin-bottom: 16px;">
      <label>
        {$t.settings.theme}:
        <select bind:value={$settings.theme}>
          <option value="system">{$t.settings.themeSystem}</option>
          <option value="light">{$t.settings.themeLight}</option>
          <option value="dark">{$t.settings.themeDark}</option>
        </select>
      </label>
    </div>

    <p class="muted" style="margin-bottom: 16px;">{$t.settings.privacyNote}</p>

    <div class="row">
      <button class="primary" on:click={save}>{$t.settings.save}</button>
      <button class="ghost" on:click={checkUpdate}>{$t.settings.checkUpdate}</button>
    </div>

    {#if saved}<p role="status">{$t.settings.saved}</p>{/if}
    {#if error}<p class="error" role="alert">{error}</p>{/if}
  </div>
{/if}
