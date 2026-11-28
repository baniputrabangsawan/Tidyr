<script lang="ts">
  // Review inbox (F16/F17): proposals produced by watching or a schedule.
  //
  // This screen can only *load* a proposal into the normal plan flow. It never
  // applies one, and it never offers a keep/remove choice: every entry is a
  // move into a folder, so the existing plan review, batch confirmation and
  // journal are the only way anything happens.
  import { onMount } from "svelte";
  import { api, formatBytes } from "../api";
  import type { InboxPlan } from "../api";
  import { t } from "../i18n";
  import { plan, screen } from "../store";

  let plans: InboxPlan[] = [];
  let error = "";
  let loading = false;

  async function load() {
    loading = true;
    error = "";
    try {
      plans = await api.inboxList(20);
    } catch (e) {
      error = String(e);
    } finally {
      loading = false;
    }
  }

  onMount(load);

  async function review(entry: InboxPlan) {
    error = "";
    try {
      const reviewed = await api.inboxReview(entry.id);
      // Hand the reviewed plan to the normal PlanView screen. Nothing is
      // applied here; the user still has to confirm.
      plan.set(reviewed);
      screen.set("plan");
    } catch (e) {
      error = String(e);
    }
  }

  async function dismiss(id: string) {
    error = "";
    try {
      await api.inboxDismiss(id);
      plans = plans.filter((entry) => entry.id !== id);
    } catch (e) {
      error = String(e);
    }
  }

  function total(entry: InboxPlan): number {
    return entry.entries.reduce((sum, item) => sum + item.size, 0);
  }
</script>

<section>
  <h2>{$t.watch.inbox}</h2>
  <p class="muted">{$t.watch.offNote}</p>

  {#if error}
    <p class="error">{error}</p>
  {/if}

  {#if loading}
    <p class="muted">…</p>
  {:else if plans.length === 0}
    <p class="muted">{$t.watch.inboxEmpty}</p>
  {:else}
    <ul class="inbox">
      {#each plans as entry (entry.id)}
        <li>
          <div class="row">
            <strong>{entry.root}</strong>
            <span class="muted">
              {entry.entries.length} {$t.watch.files} · {formatBytes(total(entry))}
            </span>
          </div>
          <div class="row">
            <button class="primary" on:click={() => review(entry)}>
              {$t.watch.review}
            </button>
            <button class="ghost" on:click={() => dismiss(entry.id)}>
              {$t.watch.dismiss}
            </button>
          </div>
        </li>
      {/each}
    </ul>
  {/if}
</section>

<style>
  .inbox {
    list-style: none;
    padding: 0;
    margin: 16px 0;
    display: grid;
    gap: 12px;
  }

  .inbox li {
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 12px;
  }

  .row {
    display: flex;
    gap: 8px;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
  }

  .error {
    color: var(--danger);
  }
</style>
