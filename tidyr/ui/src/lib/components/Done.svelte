<script lang="ts">
  import { api, formatBytes } from "../api";
  import { id } from "../i18n/id";
  import { screen, applyResult } from "../store";

  let error = "";
  let undone = false;
  // Entries the restore could not bring back (file deleted by the user, etc.).
  // The rest are restored regardless, so this is a partial-success report.
  let undoFailed: Array<{ path: string; note: string }> = [];
  let outcomeAfter = 0;
  let outcomePrevious: number[] = [];
  let paging = false;
  let undoFailureCount = 0;
  let undoNext: number | null = null;
  let undoAfter = 0;
  let undoPrevious: number[] = [];

  async function undoPage(next: boolean) {
    if (!$applyResult) return;
    paging = true;
    try {
      const after = next ? undoNext! : undoPrevious.at(-1) ?? 0;
      const page = await api.undoOutcomesPage($applyResult.session_id, after);
      undoPrevious = next ? [...undoPrevious, undoAfter] : undoPrevious.slice(0, -1);
      undoAfter = after;
      undoNext = page.next;
      undoFailed = page.items.filter((o) => o.status !== "done");
    } catch (e) { error = String(e); }
    finally { paging = false; }
  }

  async function outcomePage(next: boolean) {
    if (!$applyResult) return;
    paging = true;
    try {
      const after = next ? $applyResult.outcome_next! : outcomePrevious.at(-1) ?? 0;
      const page = await api.outcomesPage($applyResult.session_id, after);
      outcomePrevious = next ? [...outcomePrevious, outcomeAfter] : outcomePrevious.slice(0, -1);
      outcomeAfter = after;
      applyResult.update((result) => result ? { ...result, outcomes: page.items, outcome_next: page.next } : result);
    } catch (e) { error = String(e); }
    finally { paging = false; }
  }

  // Actions that did not take effect. Surfaced explicitly: a silently skipped
  // file is exactly the kind of surprise this app promises never to produce.
  $: notApplied = ($applyResult?.outcomes ?? []).filter((o) => o.status !== "done");

  async function undo() {
    error = "";
    undoFailed = [];
    if (!$applyResult) return;
    try {
      const result = await api.undoSession($applyResult.session_id);
      undoFailureCount = result.failed_count;
      undoNext = result.next;
      undoAfter = 0;
      undoPrevious = [];
      undoFailed = result.outcomes
        .filter((o) => o.status !== "done")
        .map((o) => ({ path: o.path, note: o.note }));
      // Only claim "undone" when nothing was left behind.
      undone = result.failed_count === 0;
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

    {#if ($applyResult.not_applied_count ?? notApplied.length) > 0}
      <p role="status">{id.done.notAppliedTitle}: {$applyResult.not_applied_count ?? notApplied.length}</p>
    {/if}
    {#if $applyResult.outcome_next != null || outcomePrevious.length > 0}
      <div class="row" aria-label={id.plan.actionPages}>
        <button class="ghost" disabled={paging || outcomePrevious.length === 0} on:click={() => outcomePage(false)}>{id.plan.previousPage}</button>
        <button class="ghost" disabled={paging || $applyResult.outcome_next == null} on:click={() => outcomePage(true)}>{id.plan.nextPage}</button>
      </div>
    {/if}
    {#if notApplied.length > 0}
      <div class="card" role="alert" style="margin-top: 14px; background: var(--bg-sunk);">
        <h3>{notApplied.length} {id.done.notAppliedTitle}</h3>
        <p class="muted">{id.done.notAppliedBody}</p>
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each notApplied as o}
            <li style="margin-bottom: 4px;">
              <span class="badge">{o.status === "failed" ? id.done.failed : id.done.skipped}</span>
              <code>{o.path}</code>
              {#if o.note}· <span class="muted">{o.note}</span>{/if}
            </li>
          {/each}
        </ul>
      </div>
    {/if}

    {#if $applyResult.cancelled}
      <p class="muted">{id.applying.cancelled}</p>
    {/if}
    {#if error}
      <p class="error" role="alert">{error}</p>
    {/if}

    {#if undoFailureCount > 0}
      <div class="card" role="alert" style="margin-top: 14px; background: var(--bg-sunk);">
        <h3>{undoFailureCount} {id.done.undoPartialTitle}</h3>
        <p class="muted">{id.done.undoPartialBody}</p>
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each undoFailed as f}
            <li style="margin-bottom: 4px;">
              <code>{f.path}</code>
              {#if f.note}· <span class="muted">{f.note}</span>{/if}
            </li>
          {/each}
        </ul>
        {#if undoNext !== null || undoPrevious.length > 0}
          <div class="row" aria-label={id.plan.actionPages}>
            <button class="ghost" disabled={paging || undoPrevious.length === 0} on:click={() => undoPage(false)}>{id.plan.previousPage}</button>
            <button class="ghost" disabled={paging || undoNext === null} on:click={() => undoPage(true)}>{id.plan.nextPage}</button>
          </div>
        {/if}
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
