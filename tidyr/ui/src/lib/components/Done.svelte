<script lang="ts">
  import { api, formatBytes } from "../api";
  import { id } from "../i18n/id";
  import { screen, applyResult } from "../store";

  let error = "";
  let undone = false;
  // Entries the restore could not bring back (file deleted by the user, etc.).
  // The rest are restored regardless, so this is a partial-success report.
  let undoFailed: Array<{ path: string; note: string }> = [];

  // Actions that did not take effect. Surfaced explicitly: a silently skipped
  // file is exactly the kind of surprise this app promises never to produce.
  $: notApplied = ($applyResult?.outcomes ?? []).filter((o) => o.status !== "done");

  async function undo() {
    error = "";
    undoFailed = [];
    if (!$applyResult) return;
    try {
      const outcomes = await api.undoSession($applyResult.session_id);
      undoFailed = outcomes
        .filter((o) => o.status !== "done")
        .map((o) => ({ path: o.path, note: o.note }));
      // Only claim "undone" when nothing was left behind.
      undone = undoFailed.length === 0;
    } catch (e) {
      error = String(e);
    }
  }
</script>

{#if $applyResult}
  <!-- Success banner with the inline Undo shortcut -->
  <div class="banner-success" role="status">
    <span class="tick" aria-hidden="true">✓</span>
    <strong>{id.done.title}</strong>
    <span class="muted">
      {$applyResult.files_moved} {id.done.moved} ·
      {$applyResult.files_quarantined} {id.done.quarantined}
    </span>
    {#if !undone}
      <button
        class="ghost"
        style="margin-left: auto; min-height: 38px; padding: 6px 16px;"
        on:click={undo}
      >
        {id.done.undo}
      </button>
    {:else}
      <span class="badge" style="margin-left: auto;">{id.history.undone}</span>
    {/if}
  </div>

  <div class="card">
    <h2>{id.done.summaryTitle}</h2>
    <p class="muted" style="margin-top: -4px;">{id.done.summaryHint}</p>

    {#if notApplied.length > 0}
      <div class="card" role="alert" style="margin-top: 14px; background: var(--bg-sunk);">
        <h3>{notApplied.length} {id.done.notAppliedTitle}</h3>
        <p class="muted">{id.done.notAppliedBody}</p>
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each notApplied.slice(0, 50) as o}
            <li style="margin-bottom: 4px;">
              <span class="badge">{o.status === "failed" ? id.done.failed : id.done.skipped}</span>
              <code>{o.path}</code>
              {#if o.note}· <span class="muted">{o.note}</span>{/if}
            </li>
          {/each}
        </ul>
        {#if notApplied.length > 50}
          <p class="muted">+{notApplied.length - 50} {id.done.andMore}</p>
        {/if}
      </div>
    {/if}

    {#if $applyResult.cancelled}
      <p class="muted">{id.applying.cancelled}</p>
    {/if}
    {#if error}
      <p class="error" role="alert">{error}</p>
    {/if}

    {#if undoFailed.length > 0}
      <div class="card" role="alert" style="margin-top: 14px; background: var(--bg-sunk);">
        <h3>{undoFailed.length} {id.done.undoPartialTitle}</h3>
        <p class="muted">{id.done.undoPartialBody}</p>
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each undoFailed.slice(0, 50) as f}
            <li style="margin-bottom: 4px;">
              <code>{f.path}</code>
              {#if f.note}· <span class="muted">{f.note}</span>{/if}
            </li>
          {/each}
        </ul>
      </div>
    {/if}

    <!-- Hierarchy: finishing is primary; undo stays a clear outline action. -->
    <div class="row" style="margin-top: 18px;">
      <button class="primary" on:click={() => screen.set("home")}>{id.done.backHome}</button>
      {#if !undone}
        <button class="ghost" on:click={undo}>{id.done.undo}</button>
      {:else}
        <span class="badge">{id.history.undone}</span>
      {/if}
    </div>
  </div>
{:else}
  <div class="card"><p class="muted">{id.common.loading}</p></div>
{/if}
