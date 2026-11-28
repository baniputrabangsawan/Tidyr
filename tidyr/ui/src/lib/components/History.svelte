<script lang="ts">
  import { onMount } from "svelte";
  import { api } from "../api";
  import type { SessionInfo, QuarantineRecord } from "../api";
  import { id } from "../i18n/id";

  let sessions: SessionInfo[] = [];
  let crashed: SessionInfo[] = [];
  let quarantined: QuarantineRecord[] = [];
  let error = "";
  let notice = "";

  // Same fixed-row virtual window as PlanView: makes the whole quarantine list
  // reachable at constant DOM cost. The old code hard-capped rendering at 100,
  // so entry 101+ could not even be seen, let alone restored.
  const ROW_HEIGHT = 40;
  const VIEWPORT_HEIGHT = 420;
  const BUFFER = 5;
  let scrollTop = 0;

  $: visibleCount = Math.ceil(VIEWPORT_HEIGHT / ROW_HEIGHT) + BUFFER * 2;
  $: startIndex = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - BUFFER);
  $: endIndex = Math.min(quarantined.length, startIndex + visibleCount);
  $: topSpacer = startIndex * ROW_HEIGHT;
  $: bottomSpacer = Math.max(0, (quarantined.length - endIndex) * ROW_HEIGHT);
  $: renderedQuarantine = quarantined.slice(startIndex, endIndex);

  onMount(async () => {
    try {
      sessions = await api.listSessions();
      crashed = await api.interruptedSessions();
      quarantined = await api.listQuarantined();
    } catch (e) {
      error = String(e);
    }
  });

  async function undo(sid: string) {
    error = "";
    notice = "";
    try {
      const result = await api.undoSession(sid);
      sessions = await api.listSessions();
      crashed = await api.interruptedSessions();
      quarantined = await api.listQuarantined();
      notice = result.failed_count === 0 ? id.history.undone
        : `${id.history.undonePartial}: ${result.failed_count} ${id.history.undoPartialCount}`;
    } catch (e) {
      error = String(e);
    }
  }

  async function restore(qid: number) {
    error = "";
    notice = "";
    try {
      const dest = await api.restoreQuarantined(qid);
      quarantined = await api.listQuarantined();
      notice = `${id.history.restoredTo} ${dest}`;
    } catch (e) {
      error = String(e);
    }
  }
</script>

{#if crashed.length > 0}
  <div class="card" role="alert">
    <h2>{id.history.crashTitle}</h2>
    <p>{id.history.crashBody}</p>
    {#each crashed as c}
      <div class="row">
        <span>{c.label}</span>
        <button class="primary" on:click={() => undo(c.id)}>{id.history.crashRollback}</button>
      </div>
    {/each}
  </div>
{/if}

<div class="card">
  <h2>{id.history.title}</h2>
  {#if sessions.length === 0}
    <p class="muted">{id.history.empty}</p>
  {:else}
    <table class="list">
      <tbody>
        {#each sessions as s}
          <tr>
            <td>
              {s.label}
              <div class="muted">
                {s.started_at} · {s.files_moved} {id.history.moved}, {s.files_quarantined} {id.history.quarantined}
              </div>
            </td>
            <td>
              {#if s.status === "undone"}
                <span class="badge">{id.history.undone}</span>
              {:else}
                <button class="ghost" on:click={() => undo(s.id)}>{id.history.undo}</button>
              {/if}
            </td>
          </tr>
        {/each}
      </tbody>
    </table>
  {/if}
</div>

<div class="card">
  <h2>{id.history.quarantinedFiles} ({quarantined.length})</h2>
  {#if quarantined.length === 0}
    <p class="muted">{id.history.empty}</p>
  {:else}
    <div
      class="virtual-quarantine-viewport"
      style="max-height: {VIEWPORT_HEIGHT}px; overflow-y: auto;"
      on:scroll={(e) => (scrollTop = e.currentTarget.scrollTop)}
    >
      <table class="list">
        <tbody>
          {#if topSpacer > 0}
            <tr style="height: {topSpacer}px;"><td style="padding:0; border:none;"></td></tr>
          {/if}
          {#each renderedQuarantine as q (q.id)}
            <tr style="height: {ROW_HEIGHT}px;">
              <td>{q.original_path}{#if q.kind === "empty_directory"} <span class="badge">{id.history.emptyDirectory}</span>{/if}</td>
              <td>
                <button class="ghost" on:click={() => restore(q.id)}>{id.history.restore}</button>
              </td>
            </tr>
          {/each}
          {#if bottomSpacer > 0}
            <tr style="height: {bottomSpacer}px;"><td style="padding:0; border:none;"></td></tr>
          {/if}
        </tbody>
      </table>
    </div>
    {#if quarantined.length > visibleCount}
      <p class="muted" style="margin-top: 6px;">
        {id.history.showingRows} {renderedQuarantine.length} {id.history.ofRows} {quarantined.length}
      </p>
    {/if}
  {/if}
</div>

{#if notice}<p class="card" role="status">{notice}</p>{/if}
{#if error}<p class="error" role="alert">{error}</p>{/if}
