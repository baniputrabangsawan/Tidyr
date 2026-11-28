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
      saved = true;
    } catch (e) {
      error = String(e);
    }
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
