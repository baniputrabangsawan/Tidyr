<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api, formatBytes } from "../api";
  import type { FolderDuplicatesSummary, FolderDuplicateGroupsPage, FolderDuplicateMembersPage } from "../api";
  import { t } from "../i18n";

  export let summary: FolderDuplicatesSummary;
  export let page: FolderDuplicateGroupsPage = { items: [], next: null, total: 0 };
  export let selectedGroupId: number | null = null;
  export let membersPage: FolderDuplicateMembersPage = { items: [], next: null, total: 0 };
  let after = 0;
  let previous: number[] = [];
  let loading = summary.groups > 0 && page.items.length === 0;
  let error = "";
  let cancelled = false;
  let request = 0;
  let target = { cursor: 0, history: [] as number[] };
  let memberAfter = 0;
  let memberPrevious: number[] = [];
  let membersLoading = selectedGroupId !== null && membersPage.items.length === 0;
  let memberError = "";
  let membersCancelled = false;
  let memberRequest = 0;
  let memberTarget = { cursor: 0, history: [] as number[] };
  $: selectedGroup = page.items.find((group) => group.id === selectedGroupId);

  function visibleText(value: string): string {
    return value.replace(/[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g,
      (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, "0")}`);
  }

  async function load(cursor = target.cursor, history = target.history) {
    const token = ++request;
    target = { cursor, history };
    loading = true;
    cancelled = false;
    error = "";
    selectedGroupId = null;
    memberRequest++;
    membersLoading = false;
    membersPage = { items: [], next: null, total: 0 };
    try {
      const result = await api.folderDuplicateGroupsPage(cursor, 8);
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

  async function loadMembers(cursor = memberTarget.cursor, history = memberTarget.history) {
    const groupId = selectedGroupId;
    if (groupId === null) return;
    const token = ++memberRequest;
    memberTarget = { cursor, history };
    membersLoading = true;
    membersCancelled = false;
    memberError = "";
    try {
      const result = await api.folderDuplicateMembersPage(groupId, cursor, 20);
      if (token !== memberRequest) return;
      membersPage = result;
      memberAfter = cursor;
      memberPrevious = history;
    } catch (e) {
      if (token === memberRequest) memberError = String(e);
    } finally {
      if (token === memberRequest) membersLoading = false;
    }
  }

  function showFolders(groupId: number) {
    selectedGroupId = groupId;
    membersPage = { items: [], next: null, total: 0 };
    memberAfter = 0;
    memberPrevious = [];
    void loadMembers(0, []);
  }

  function cancel() {
    request++;
    loading = false;
    cancelled = true;
  }

  function cancelMembers() {
    memberRequest++;
    membersLoading = false;
    membersCancelled = true;
  }

  onMount(() => {
    if (summary.groups > 0 && page.items.length === 0) void load();
    else if (selectedGroupId !== null && membersPage.items.length === 0) void loadMembers();
  });
  onDestroy(() => { request++; memberRequest++; });
</script>

<details class="card folder-duplicates" open>
  <summary>{$t.folderDuplicates.title} ({summary.groups})</summary>
  <p class="muted">{$t.folderDuplicates.reviewOnly}</p>
  <p class="muted">{$t.folderDuplicates.matching}</p>
  <p class="muted">{$t.folderDuplicates.limitations}</p>
  <p class="muted">{$t.folderDuplicates.logicalHint}</p>
  <p>{$t.folderDuplicates.checked}: {summary.checked} · {$t.folderDuplicates.skipped}: {summary.skipped} · {$t.folderDuplicates.groups}: {summary.groups}</p>
  {#if summary.truncated}<p role="status">{$t.folderDuplicates.truncated}</p>
  {:else if summary.skipped > 0}<p role="status">{$t.folderDuplicates.partial}</p>{/if}
  {#if loading}
    <p role="status">{$t.folderDuplicates.loading}</p>
    <button on:click={cancel}>{$t.folderDuplicates.cancel}</button>
  {:else if error}
    <p class="error" role="alert">{$t.folderDuplicates.error}: {visibleText(error)}</p>
    <button on:click={() => load()}>{$t.folderDuplicates.retry}</button>
  {:else if cancelled}
    <p role="status">{$t.folderDuplicates.cancelled}</p>
    <button on:click={() => load()}>{$t.folderDuplicates.retry}</button>
  {:else if page.items.length === 0}
    <p class="muted" role="status">{$t.folderDuplicates.empty}</p>
  {:else}
    <ul>
      {#each page.items as group (group.id)}
        <li>
          <p>{$t.folderDuplicates.folders}: {group.folders} · {$t.folderDuplicates.files}: {group.files} · {$t.folderDuplicates.bytes}: {formatBytes(group.bytes)}</p>
          <button aria-expanded={selectedGroupId === group.id}
            aria-controls={selectedGroupId === group.id ? `folder-group-${group.id}` : undefined}
            on:click={() => showFolders(group.id)}>{$t.folderDuplicates.showFolders}</button>
        </li>
      {/each}
    </ul>
    <div class="row">
      <button disabled={previous.length === 0} on:click={() => load(previous.at(-1) ?? 0, previous.slice(0, -1))}>{$t.folderDuplicates.previous}</button>
      <button disabled={page.next === null} on:click={() => page.next !== null && load(page.next, [...previous, after])}>{$t.folderDuplicates.next}</button>
    </div>
    {#if selectedGroup}
      <section id={`folder-group-${selectedGroup.id}`} aria-labelledby={`folder-group-title-${selectedGroup.id}`}>
        <h3 id={`folder-group-title-${selectedGroup.id}`}>{$t.folderDuplicates.memberTitle} ({selectedGroup.folders})</h3>
        {#if membersLoading}
          <p role="status">{$t.folderDuplicates.loadingMembers}</p>
          <button on:click={cancelMembers}>{$t.folderDuplicates.cancelMembers}</button>
        {:else if memberError}
          <p class="error" role="alert">{$t.folderDuplicates.error}: {visibleText(memberError)}</p>
          <button on:click={() => loadMembers()}>{$t.folderDuplicates.retry}</button>
        {:else if membersCancelled}
          <p role="status">{$t.folderDuplicates.cancelled}</p>
          <button on:click={() => loadMembers()}>{$t.folderDuplicates.retry}</button>
        {:else if membersPage.items.length === 0}
          <p role="status">{$t.folderDuplicates.emptyMembers}</p>
        {:else}
          <ul>
            {#each membersPage.items as member (member.id)}
              <li><code>{visibleText(member.path)}</code></li>
            {/each}
          </ul>
          <div class="row">
            <button disabled={memberPrevious.length === 0} on:click={() => loadMembers(memberPrevious.at(-1) ?? 0, memberPrevious.slice(0, -1))}>{$t.folderDuplicates.previousMembers}</button>
            <button disabled={membersPage.next === null} on:click={() => membersPage.next !== null && loadMembers(membersPage.next, [...memberPrevious, memberAfter])}>{$t.folderDuplicates.nextMembers}</button>
          </div>
        {/if}
      </section>
    {/if}
  {/if}
</details>

<style>
  summary { cursor: pointer; font-weight: 600; }
  ul { list-style: none; padding: 0; }
  li { padding: 12px 0; border-bottom: 1px solid var(--border); }
  code { white-space: pre-wrap; overflow-wrap: anywhere; }
</style>
