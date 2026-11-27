<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { get } from "svelte/store";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { api, isTauri } from "../api";
  import { id } from "../i18n/id";
  import { screen, applyResult, largeBatchApproved } from "../store";

  let error = "";
  let done = 0;
  let total = 0;
  let skipped = 0;
  let cancelling = false;
  let unlisten: UnlistenFn | null = null;

  $: percent = total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0;

  onMount(async () => {
    error = "";
    if (isTauri()) {
      unlisten = await listen<{ done: number; total: number; skipped: number }>(
        "tidyr://apply-progress",
        (e) => {
          done = e.payload.done;
          total = e.payload.total;
          skipped = e.payload.skipped;
        },
      );
    }
    try {
      const approved = get(largeBatchApproved);
      largeBatchApproved.set(false);
      const res = await api.applyPlan(approved);
      applyResult.set(res);
      screen.set("done");
    } catch (e) {
      const message = String(e);
      error = message.includes("large-batch") ? id.plan.confirmBody : message;
    }
  });

  onDestroy(() => {
    unlisten?.();
  });

  async function cancel() {
    cancelling = true;
    try {
      await api.cancelApply();
    } catch (e) {
      error = String(e);
    }
  }
</script>

<div class="card" role="status" aria-live="polite">
  <h2>{id.applying.title}</h2>
  {#if error}
    <p class="error" role="alert">
      {error}
      <button
        class="ghost"
        on:click={async () => {
          try {
            await navigator.clipboard.writeText(error);
          } catch {
            /* clipboard unavailable */
          }
        }}
      >
        {id.common.copyDetails}
      </button>
    </p>
    <button class="ghost" on:click={() => screen.set("plan")}>{id.common.retry}</button>
  {:else}
    <div class="progress" aria-hidden="true">
      <div style="width: {percent}%"></div>
    </div>
    <p class="muted" style="margin-top: 8px;">
      {#if total > 0}
        {done} / {total} {id.applying.actionsDone}
        {#if skipped > 0}
          · {skipped} {id.applying.skipped}
        {/if}
      {:else}
        {id.applying.starting}
      {/if}
    </p>
    <div class="row" style="margin-top: 12px">
      <button class="ghost" on:click={cancel} disabled={cancelling}>
        {cancelling ? id.applying.cancelling : id.applying.cancel}
      </button>
    </div>
  {/if}
</div>
