<script lang="ts">
  import { api } from "../api";
  import { id } from "../i18n/id";
  import { screen, applyResult } from "../store";

  let error = "";
  let undone = false;

  // Actions that did not take effect. Surfaced explicitly: a silently skipped
  // file is exactly the kind of surprise this app promises never to produce.
  $: notApplied = ($applyResult?.outcomes ?? []).filter((o) => o.status !== "done");

  async function undo() {
    error = "";
    if (!$applyResult) return;
    try {
      await api.undoSession($applyResult.session_id);
      undone = true;
    } catch (e) {
      error = String(e);
    }
  }
</script>

{#if $applyResult}
  <div class="card">
    <h2>{id.done.title}</h2>
    <p>
      {$applyResult.files_moved} {id.done.moved}, {$applyResult.files_quarantined}
      {id.done.quarantined}.
    </p>
    {#if notApplied.length > 0}
      <div class="card" role="alert" style="margin-top: 12px;">
        <h3>{notApplied.length} {id.done.notAppliedTitle}</h3>
        <p class="muted">{id.done.notAppliedBody}</p>
        <ul style="margin-top: 8px; padding-left: 20px;">
          {#each notApplied.slice(0, 50) as o}
            <li>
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
    <div class="row">
      {#if !undone}
        <button class="primary" on:click={undo}>{id.done.undo}</button>
      {:else}
        <span class="badge">{id.history.undone}</span>
      {/if}
      <button class="ghost" on:click={() => screen.set("home")}>{id.done.backHome}</button>
    </div>
  </div>
{:else}
  <div class="card"><p class="muted">{id.common.loading}</p></div>
{/if}
