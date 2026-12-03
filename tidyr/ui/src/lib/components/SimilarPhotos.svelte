<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api } from "../api";
  import type { SimilaritySummary, SimilarityPage } from "../api";
  import { t } from "../i18n";

  export let summary: SimilaritySummary;
  let page: SimilarityPage = { items: [], next: null, total: 0 };
  let after = 0;
  let previous: number[] = [];
  let loading = false;
  let error = "";
  let cancelled = false;
  let request = 0;

  async function load(cursor = after, history = previous) {
    const token = ++request;
    loading = true;
    cancelled = false;
    error = "";
    try {
      const result = await api.similarImagesPage(cursor);
      if (token !== request) return;
      page = result;
      after = cursor;
      previous = history;
    } catch (e) {
      if (token === request) error = String(e);
    } finally {
      if (token === request) loading = false;
    }
  }

  function cancel() {
    request++;
    loading = false;
    cancelled = true;
  }

  onMount(() => { void load(); });
  onDestroy(() => { request++; });
</script>

<details class="card" open>
  <summary>{$t.similarity.title} ({summary.pairs})</summary>
  <p class="muted">{$t.similarity.reviewOnly}</p>
  <p>{$t.similarity.processed}: {summary.processed} · {$t.similarity.skipped}: {summary.skipped} · {$t.similarity.pairs}: {summary.pairs}</p>
  {#if summary.truncated}<p role="status">{$t.similarity.truncated}</p>{/if}
  <p class="muted">{$t.similarity.distanceHint}</p>
  {#if loading}
    <p role="status">{$t.similarity.loading}</p>
    <button on:click={cancel}>{$t.similarity.cancel}</button>
  {:else if error}
    <p class="error" role="alert">{$t.similarity.error}: {error}</p>
    <button on:click={() => load()}>{$t.similarity.retry}</button>
  {:else if cancelled}
    <p role="status">{$t.similarity.cancelled}</p>
    <button on:click={() => load()}>{$t.similarity.retry}</button>
  {:else if page.items.length === 0}
    <p class="muted" role="status">{$t.similarity.empty}</p>
  {:else}
    <ul class="similar-pairs">
      {#each page.items as pair (pair.id)}
        <li>
          <code>{pair.left.path}</code>
          <code>{pair.right.path}</code>
          <span>{$t.similarity.distance}: {pair.distance}/64</span>
        </li>
      {/each}
    </ul>
    <div class="row">
      <button disabled={previous.length === 0} on:click={() => load(previous.at(-1) ?? 0, previous.slice(0, -1))}>{$t.similarity.previous}</button>
      <button disabled={page.next === null} on:click={() => page.next !== null && load(page.next, [...previous, after])}>{$t.similarity.next}</button>
    </div>
  {/if}
</details>

<style>
  summary { cursor: pointer; font-weight: 600; }
  .similar-pairs { list-style: none; padding: 0; }
  li { padding: 12px 0; border-bottom: 1px solid var(--border); }
  code { display: block; white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
