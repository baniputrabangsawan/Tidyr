<script lang="ts">
  import { onMount } from "svelte";
  import { api, formatBytes } from "../api";
  import type { Category, PlanDupGroup, PreviewTree } from "../api";
  import { id } from "../i18n/id";
  import { screen, plan, largeBatchApproved } from "../store";

  let tab: Category | "semua" = "semua";
  let confirming = false;
  let error = "";

  // Before/after preview. Recomputed after every toggle so the numbers always
  // match what "Terapkan" would actually do.
  let preview: PreviewTree | null = null;
  let previewRows: Array<{ dir: string; before: number; after: number; changed: boolean }> = [];

  async function refreshPreview() {
    try {
      const tree = await api.previewTree();
      preview = tree;
      // Show changed directories first, then unchanged context, deepest path
      // last so parents read before children.
      previewRows = Object.entries(tree.dirs)
        .map(([dir, d]) => ({
          dir,
          before: d.files_before,
          after: d.files_after,
          changed: d.changed,
        }))
        .sort((a, b) => {
          if (a.changed !== b.changed) return a.changed ? -1 : 1;
          return a.dir.split("/").length - b.dir.split("/").length ||
            a.dir.localeCompare(b.dir);
        });
    } catch (e) {
      error = String(e);
    }
  }

  onMount(refreshPreview);

  /** Show the last two path segments: full paths are too long for one row. */
  function shortDir(dir: string): string {
    const parts = dir.split("/").filter(Boolean);
    return parts.length <= 2 ? dir : "…/" + parts.slice(-2).join("/");
  }

  // Cap rendered rows: a deep tree can have thousands of folders, and the
  // preview is a summary, not a browser.
  const PREVIEW_MAX_ROWS = 12;

  // Virtual windowing state for actions table
  const ACTION_ROW_HEIGHT = 56;
  const ACTION_VIEWPORT_HEIGHT = 450;
  const ACTION_BUFFER = 5;
  let actionsScrollTop = 0;

  // Virtual windowing state for duplicate groups.
  // Cards are variable height (one row per file), so the window is computed
  // from a measured average instead of a fixed constant. See groupOffsets.
  const GROUP_VIEWPORT_HEIGHT = 450;
  const GROUP_BUFFER = 3;
  let groupsScrollTop = 0;
  // Height of the card header, measured against the CSS below.
  const GROUP_HEAD_HEIGHT = 74;
  const GROUP_FILE_ROW_HEIGHT = 40;
  // Cards never show more than this many file rows; the rest are summarised,
  // which also keeps the virtual maths bounded for a 10k-file group.
  const MAX_ROWS_PER_GROUP = 6;

  const tabDefs: Array<{ id: Category | "semua"; label: string }> = [
    { id: "semua", label: id.plan.all },
    { id: "duplikat", label: id.plan.tabs.duplikat },
    { id: "rapikan", label: id.plan.tabs.rapikan },
    { id: "installer", label: id.plan.tabs.installer },
    { id: "folder_kosong", label: id.plan.tabs.folder_kosong },
  ];

  $: visibleActions = ($plan?.actions ?? []).filter(
    (a) => tab === "semua" || a.category === tab,
  );

  // Actions virtual window calculation
  $: actionVisibleCount = Math.ceil(ACTION_VIEWPORT_HEIGHT / ACTION_ROW_HEIGHT) + ACTION_BUFFER * 2;
  $: actionStartIndex = Math.max(0, Math.floor(actionsScrollTop / ACTION_ROW_HEIGHT) - ACTION_BUFFER);
  $: actionEndIndex = Math.min(visibleActions.length, actionStartIndex + actionVisibleCount);
  $: actionTopSpacer = actionStartIndex * ACTION_ROW_HEIGHT;
  $: actionBottomSpacer = Math.max(0, (visibleActions.length - actionEndIndex) * ACTION_ROW_HEIGHT);
  $: renderedActions = visibleActions.slice(actionStartIndex, actionEndIndex);

  // Duplicate groups: variable-height cards. Build a prefix-sum of each card's
  // height so the virtual window can bisect instead of dividing by a constant.
  $: dupGroups = $plan?.dup_groups ?? [];

  function groupHeight(fileCount: number): number {
    const rows = Math.min(fileCount, MAX_ROWS_PER_GROUP);
    // + 1 row when files are truncated (the "and N more" summary line).
    const extra = fileCount > MAX_ROWS_PER_GROUP ? 1 : 0;
    return GROUP_HEAD_HEIGHT + (rows + extra) * GROUP_FILE_ROW_HEIGHT;
  }

  // offsets[i] = top position of card i; offsets[n] = total content height.
  $: groupOffsets = (() => {
    const out: number[] = [0];
    for (const g of dupGroups) out.push(out[out.length - 1] + groupHeight(g.files.length));
    return out;
  })();

  $: groupStartIndex = Math.max(0, firstVisibleIndex(groupOffsets, groupsScrollTop) - GROUP_BUFFER);
  $: groupEndIndex = Math.min(
    dupGroups.length,
    firstVisibleIndex(groupOffsets, groupsScrollTop + GROUP_VIEWPORT_HEIGHT) + GROUP_BUFFER,
  );
  $: groupTopSpacer = groupOffsets[groupStartIndex] ?? 0;
  $: groupBottomSpacer = Math.max(
    0,
    (groupOffsets[groupOffsets.length - 1] ?? 0) - (groupOffsets[groupEndIndex] ?? 0),
  );
  $: renderedGroups = dupGroups.slice(groupStartIndex, groupEndIndex);

  /** Index of the card containing scroll offset `y` (binary search). */
  function firstVisibleIndex(offsets: number[], y: number): number {
    let lo = 0;
    let hi = offsets.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (offsets[mid] <= y) lo = mid + 1;
      else hi = mid;
    }
    return Math.max(0, lo - 1);
  }

  function describeTarget(a: (typeof visibleActions)[number]): string {
    const act = a.action;
    switch (act.kind) {
      case "move":
      case "rename":
        return `${id.plan.from} ${act.from} → ${id.plan.to} ${act.to}`;
      case "quarantine":
      case "delete_empty_dir":
        return act.path;
      case "trash_media":
        return act.display;
    }
  }

  /**
   * The file rows a card renders. When a group is larger than the row cap the
   * keeper must still be visible (it carries the badge the whole screen is
   * about), so the keeper is forced into the window and the rest is truncated.
   */
  function visibleFilesOf(g: PlanDupGroup): number[] {
    const count = Math.min(g.files.length, MAX_ROWS_PER_GROUP);
    const indices = Array.from({ length: count }, (_, index) => index);
    if (g.keeper >= count && count > 0) indices[count - 1] = g.keeper;
    return indices;
  }

  function isGroupEnabled(groupId: string): boolean {
    if (!$plan) return false;
    const groupActions = $plan.actions.filter((a) => a.group_id === groupId);
    return groupActions.length > 0 && groupActions.every((a) => a.enabled);
  }

  async function toggleGroup(groupId: string, enabled: boolean) {
    if (!$plan) return;
    const groupActions = $plan.actions.filter((a) => a.group_id === groupId);
    for (const a of groupActions) {
      await toggle(a.id, enabled);
    }
  }

  async function toggle(actionId: string, enabled: boolean) {
    try {
      const summary = await api.setActionEnabled(actionId, enabled);
      plan.update((p) => (p ? { ...p, summary } : p));
      plan.update((p) => {
        if (!p) return p;
        const actions = p.actions.map((a) =>
          a.id === actionId ? { ...a, enabled } : a,
        );
        return { ...p, actions };
      });
      await refreshPreview();
    } catch (e) {
      error = String(e);
    }
  }

  async function toggleAll(enabled: boolean) {
    try {
      const summary = await api.setAllEnabled(
        tab === "semua" ? null : (tab as Category),
        enabled,
      );
      plan.update((p) => {
        if (!p) return p;
        const actions = p.actions.map((a) =>
          tab === "semua" || a.category === tab ? { ...a, enabled } : a,
        );
        return { ...p, actions, summary };
      });
      await refreshPreview();
    } catch (e) {
      error = String(e);
    }
  }

  async function chooseKeeper(groupId: string, idx: number) {
    try {
      const updated = await api.setKeeper(groupId, idx);
      plan.set(updated);
      await refreshPreview();
    } catch (e) {
      error = String(e);
    }
  }

  async function onApply() {
    error = "";
    try {
      const needs = await api.planNeedsConfirmation();
      if (needs && !confirming) {
        confirming = true;
        return;
      }
      largeBatchApproved.set(needs && confirming);
      confirming = false;
      screen.set("applying");
    } catch (e) {
      error = String(e);
    }
  }
</script>

{#if $plan}
  <div class="card">
    <p>
      {$plan.summary.files_found} {id.plan.summaryFiles}. {$plan.summary
        .duplicate_files} duplikat (hemat {formatBytes(
        $plan.summary.bytes_reclaimable,
      )}), {$plan.summary.photos_to_move} foto dipindah, {$plan.summary
        .installers_archived} installer diarsipkan.
    </p>
    <p class="muted">
      {$plan.summary.enabled_actions} / {$plan.summary.total_actions} {id.plan.activeActions}
    </p>
  </div>

  {#if previewRows.length > 0}
    <div class="card">
      <div class="row" style="justify-content: space-between; align-items: baseline; margin-bottom: 8px;">
        <h2>{id.plan.previewTitle}</h2>
        <span class="muted" style="font-size: 0.85rem;">
          {id.plan.previewBefore} → {id.plan.previewAfter}
        </span>
      </div>
      <p class="muted" style="margin-top: -4px;">{id.plan.previewHint}</p>

      <div class="preview-list">
        {#each previewRows.slice(0, PREVIEW_MAX_ROWS) as row (row.dir)}
          <div class="preview-row" class:changed={row.changed}>
            <span class="prev-dir" title={row.dir}>{shortDir(row.dir)}</span>
            <span class="prev-count before">{row.before}</span>
            <span class="prev-arrow" aria-hidden="true">→</span>
            <span class="prev-count after" class:zero={row.after === 0}>{row.after}</span>
            <span class="prev-tag">
              {#if row.changed}
                {row.after === 0 ? id.plan.previewEmptied : id.plan.previewChanged}
              {:else}
                {id.plan.previewUnchanged}
              {/if}
            </span>
          </div>
        {/each}
      </div>
      {#if previewRows.length > PREVIEW_MAX_ROWS}
        <p class="muted" style="margin: 6px 0 0; font-size: 0.84rem;">
          +{previewRows.length - PREVIEW_MAX_ROWS} {id.plan.previewMore}
        </p>
      {/if}
    </div>
  {/if}

  {#if dupGroups.length > 0 && (tab === "semua" || tab === "duplikat")}
    <div class="card">
      <div class="row" style="justify-content: space-between; align-items: center; margin-bottom: 8px;">
        <h2>{id.plan.tabs.duplikat} ({dupGroups.length})</h2>
        <span class="muted">
          {id.plan.showing} {renderedGroups.length} {id.plan.of} {dupGroups.length} {id.plan.groupsTotal}
        </span>
      </div>

      <div
        class="virtual-groups-viewport"
        style="max-height: 450px; overflow-y: auto;"
        on:scroll={(e) => (groupsScrollTop = e.currentTarget.scrollTop)}
      >
        <div style="height: {groupTopSpacer}px;"></div>

        {#each renderedGroups as g (g.id)}
          <div class="dup-card">
            <div class="dup-head">
              <span class="dup-reason">
                <input
                  type="checkbox"
                  checked={isGroupEnabled(g.id)}
                  aria-label="{id.plan.toggleGroup}: {g.id}"
                  on:change={(e) => toggleGroup(g.id, e.currentTarget.checked)}
                  style="margin-right: 8px;"
                />
                {g.reason}
              </span>
              <span class="dup-savings">{id.plan.saves} {formatBytes(g.reclaimable_bytes)}</span>
            </div>

            <div class="dup-files">
              {#each visibleFilesOf(g) as i (g.files[i].path)}
                {@const f = g.files[i]}
                <div class="dup-file" class:kept={i === g.keeper} class:candidate={i !== g.keeper}>
                  <span class="fpath">{f.path}</span>
                  <span class="fsize">{formatBytes(f.size)}</span>
                  {#if i === g.keeper}
                    <span class="badge">{id.plan.keeper}</span>
                  {:else}
                    <button
                      class="ghost"
                      style="min-height: 32px; padding: 4px 12px; font-size: 0.82rem;"
                      on:click={() => chooseKeeper(g.id, i)}
                    >
                      {id.plan.setKeeper}
                    </button>
                  {/if}
                </div>
              {/each}
              {#if g.files.length > MAX_ROWS_PER_GROUP}
                <p class="muted" style="margin: 2px 0 0; font-size: 0.84rem;">
                  +{g.files.length - MAX_ROWS_PER_GROUP} {id.plan.moreFiles}
                </p>
              {/if}
            </div>
          </div>
        {/each}

        <div style="height: {groupBottomSpacer}px;"></div>
      </div>
    </div>
  {/if}

  <nav class="tabs" aria-label="Kategori">
    {#each tabDefs as t}
      <button
        aria-current={tab === t.id ? "page" : undefined}
        on:click={() => {
          tab = t.id;
          actionsScrollTop = 0;
        }}
      >
        {t.label}
      </button>
    {/each}
  </nav>

  <div class="card">
    <div class="row" style="justify-content: space-between; align-items: center; margin-bottom: 12px;">
      <div class="row" style="gap: 8px;">
        <button class="ghost" on:click={() => toggleAll(true)}>{id.plan.selectAll}</button>
        <button class="ghost" on:click={() => toggleAll(false)}>{id.plan.deselectAll}</button>
      </div>
      {#if visibleActions.length > 0}
        <span class="muted">
          {id.plan.showing} {renderedActions.length} {id.plan.of} {visibleActions.length} {id.plan.actionsTotal}
        </span>
      {/if}
    </div>

    {#if visibleActions.length === 0}
      <p class="muted">{id.plan.empty}</p>
    {:else}
      <div
        class="virtual-actions-viewport"
        style="max-height: 450px; overflow-y: auto;"
        on:scroll={(e) => (actionsScrollTop = e.currentTarget.scrollTop)}
      >
        <table class="list">
          <tbody>
            {#if actionTopSpacer > 0}
              <tr style="height: {actionTopSpacer}px;"><td colspan="2" style="padding:0; border:none;"></td></tr>
            {/if}

            {#each renderedActions as a (a.id)}
              <tr style="height: {ACTION_ROW_HEIGHT}px;">
                <td style="width: 40px; vertical-align: middle;">
                  <input
                    type="checkbox"
                    checked={a.enabled}
                    aria-label={a.id}
                    on:change={(e) => toggle(a.id, e.currentTarget.checked)}
                  />
                </td>
                <td style="vertical-align: middle;">
                  <div>{describeTarget(a)}</div>
                  <div class="muted" style="font-size: 0.85em;">{a.reason}</div>
                </td>
              </tr>
            {/each}

            {#if actionBottomSpacer > 0}
              <tr style="height: {actionBottomSpacer}px;"><td colspan="2" style="padding:0; border:none;"></td></tr>
            {/if}
          </tbody>
        </table>
      </div>
    {/if}
  </div>

  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}

  {#if confirming}
    <div class="card" role="alertdialog" aria-label={id.plan.confirmTitle}>
      <h2>{id.plan.confirmTitle}</h2>
      <p>{id.plan.confirmBody}</p>
      <div class="row">
        <button class="primary" on:click={onApply}>{id.plan.confirmYes}</button>
        <button class="ghost" on:click={() => (confirming = false)}>{id.plan.confirmNo}</button>
      </div>
    </div>
  {:else}
    <button class="primary" on:click={onApply}>{id.plan.apply}</button>
  {/if}
{:else}
  <div class="card"><p class="muted">{id.plan.empty}</p></div>
{/if}
