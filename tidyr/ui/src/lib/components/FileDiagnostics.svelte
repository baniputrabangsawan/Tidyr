<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api } from "../api";
  import type { DiagnosticsSummary, DiagnosticsPage } from "../api";
  import { t } from "../i18n";

  export let summary: DiagnosticsSummary;
  export let page: DiagnosticsPage = { items: [], next: null, total: 0 };
  let after = 0;
  let previous: number[] = [];
  let loading = summary.findings > 0 && page.items.length === 0;
  let error = "";
  let cancelled = false;
  let request = 0;

  function visibleText(value: string): string {
    return value.replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
      (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);
  }

  async function load(cursor = after, history = previous) {
    const token = ++request;
    loading = true;
    cancelled = false;
    error = "";
    try {
      const result = await api.diagnosticsPage(cursor);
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
  onMount(() => { if (summary.findings > 0 && page.items.length === 0) void load(); });
  onDestroy(() => { request++; });
</script>

<details class="card file-diagnostics" open>
  <summary>{$t.diagnostics.title} ({summary.findings})</summary>
  <p class="muted">{$t.diagnostics.reviewOnly}</p>
  <p class="muted">{$t.diagnostics.limitations}</p>
  <p>{$t.diagnostics.checked}: {summary.checked} · {$t.diagnostics.skipped}: {summary.skipped} · {$t.diagnostics.findings}: {summary.findings}</p>
  {#if summary.truncated}<p role="status">{$t.diagnostics.truncated}</p>{/if}
  {#if loading}
    <p role="status">{$t.diagnostics.loading}</p>
    <button on:click={cancel}>{$t.diagnostics.cancel}</button>
  {:else if error}
    <p class="error" role="alert">{$t.diagnostics.error}: {error}</p>
    <button on:click={() => load()}>{$t.diagnostics.retry}</button>
  {:else if cancelled}
    <p role="status">{$t.diagnostics.cancelled}</p>
    <button on:click={() => load()}>{$t.diagnostics.retry}</button>
  {:else if page.items.length === 0}
    <p class="muted" role="status">{$t.diagnostics.empty}</p>
  {:else}
    <ul>
      {#each page.items as finding (finding.id)}
        <li>
          <code>{visibleText(finding.path)}</code>
          <p>{$t.diagnostics.kinds[finding.kind]}</p>
          {#if finding.expected}<p>{$t.diagnostics.expected}: <code>{visibleText(finding.expected)}</code></p>{/if}
          {#if finding.detected}<p>{$t.diagnostics.detected}: <code>{visibleText(finding.detected)}</code></p>{/if}
        </li>
      {/each}
    </ul>
    <div class="row">
      <button disabled={previous.length === 0} on:click={() => load(previous.at(-1) ?? 0, previous.slice(0, -1))}>{$t.diagnostics.previous}</button>
      <button disabled={page.next === null} on:click={() => page.next !== null && load(page.next, [...previous, after])}>{$t.diagnostics.next}</button>
    </div>
  {/if}
</details>

<style>
  summary { cursor: pointer; font-weight: 600; }
  ul { list-style: none; padding: 0; }
  li { padding: 12px 0; border-bottom: 1px solid var(--border); }
  code { white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
