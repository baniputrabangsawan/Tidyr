<script lang="ts">
  // Android view of the active dictionary; `$t` is the whole store.
  $: a = $t.android;
  import { onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { android, saf } from "./lib/platform/android";
  import type { Access, CleanupRules, MediaPlan, Operation, Progress, SafOperation, SafPlan } from "./lib/platform/android";
  import { formatBytes, SCAN_CANCELLED } from "./lib/api";
  import { t } from "./lib/i18n";
  import Logo from "./lib/components/Logo.svelte";
  
  let view: "home" | "scan" | "plan" | "confirm" | "applying" | "history" = "home";
  let access: Access = { images: false, videos: false, partial: false };
  let busy = true;
  let error = "";
  let scope = "media";
  let rules: CleanupRules = {
    duplicates: true, screenshots: true, screenshot_days: 30,
    whatsapp_sent: false, old_whatsapp_video: false,
    large_videos: false, video_days: 90, video_megabytes: 100,
  };
  let plan: MediaPlan | null = null;
  let operations: Operation[] = [];
  let historyAfter: string | null = null;
  let historyNext: string | null = null;
  let historyPrevious: string | null = null;
  let operationAfter: Record<string, number> = {};
  let progress: Progress = { phase: "memindai", done: 0, total: 0 };
  let category: "duplikat" | "screenshot" | "whatsapp" | "saran" = "duplikat";
  let picked: string[] = [];
  let safTree: string | null = null;
  let safParents: string[] = [];
  let safPlan: SafPlan | null = null;
  let safOps: SafOperation[] = [];
  let safMode = false;
  let safAfter: number | null = null;
  let safOpsNext: number | null = null;
  // Reactive so the filter labels follow a language switch (F7).
  $: categories = [
    { key: "duplikat" as const, label: a.duplicateTab },
    { key: "screenshot" as const, label: a.screenshotTab },
    { key: "whatsapp" as const, label: a.whatsappTab },
    { key: "saran" as const, label: a.suggestionTab },
  ];
  $: selected = plan?.totals.selected ?? 0;
  $: selectedBytes = plan?.totals.selected_bytes ?? 0;
  $: visible = plan?.actions.filter((a) => a.category === category) ?? [];
  $: safSelected = safPlan?.selected_count ?? 0;
  const states = a.operationStates as Record<string, string>;
  const stateLabel = (state: string) => states[state] ?? a.operationStates.unknown;

  onMount(() => {
    let disposed = false;
    const unlisten = listen<Progress>("tidyr://mobile-progress", (event) => { progress = event.payload; });
    async function initialize() {
      try {
        access = await android.permissions();
        await loadMediaHistory();
        plan = await android.savedPlan();
        if (plan) {
          category = categories.find((c) => plan?.actions.some((a) => a.category === c.key))?.key ?? "duplikat";
          plan = await android.page(plan, 0, category);
        }
        await loadSafHistory();
        try {
          const saved = localStorage.getItem("tidyr-android-rules");
          if (saved) rules = { ...rules, ...JSON.parse(saved) };
        } catch { /* Unavailable local storage leaves the safe defaults. */ }
      } catch (e) { if (!disposed) error = String(e); }
      finally { if (!disposed) busy = false; }
    }
    void initialize();
    return () => { disposed = true; void unlisten.then((stop) => stop()); };
  });

  async function work(task: () => Promise<void>) {
    busy = true;
    error = "";
    try { await task(); }
    catch (e) {
      const message = String(e);
      if (!message.includes(SCAN_CANCELLED)) {
        error = message.includes("scan-low-battery") ? a.lowBattery
          : message.includes("large-batch-confirmation-required") ? $t.plan.confirmBody : message;
      }
    }
    finally { busy = false; }
  }

  async function scan() {
    view = "scan";
    progress = { phase: "memindai", done: 0, total: 0 };
    await work(async () => {
      try { localStorage.setItem("tidyr-android-rules", JSON.stringify(rules)); } catch { /* Keep the current settings in memory. */ }
      const result = await android.scan(rules, scope);
      safPlan = null;
      plan = result.plan;
      access = result.access;
      category = categories.find((c) => plan?.actions.some((a) => a.category === c.key))?.key ?? "duplikat";
      plan = await android.page(plan, 0, category);
      view = "plan";
    });
    if (view === "scan") view = "home";
  }
  async function refresh() {
    await work(async () => {
      await loadMediaHistory();
      await loadSafHistory();
      access = await android.permissions();
      view = "history";
    });
  }
  async function apply() {
    if (!plan) return;
    const { id: planId, revision } = plan;
    view = "applying";
    await work(async () => {
      await android.apply(planId, revision, true);
      plan = null;
      await loadMediaHistory();
      view = "history";
    });
    if (view === "applying") view = "home";
  }
  async function loadMediaHistory(after: string | null = null) {
    const page = await android.history(after);
    operations = page.items;
    historyAfter = after;
    historyNext = page.next_cursor;
    historyPrevious = page.previous_cursor;
    operationAfter = {};
  }
  async function mediaPage(after: number, nextCategory = category) {
    if (!plan) return;
    await work(async () => {
      plan = await android.page(plan!, after, nextCategory);
      category = nextCategory;
    });
  }
  async function operationPage(operation: Operation, after: number) {
    await work(async () => {
      const page = await android.operationPage(operation.id, after);
      operations = operations.map((entry) => entry.id === page.id ? page : entry);
      operationAfter = { ...operationAfter, [operation.id]: after };
    });
  }
  async function pick(tree: boolean) {
    await work(async () => {
      const result = await android.pickDocuments(tree);
      picked = result.uris;
      if (tree && result.uris[0]) {
        safTree = result.uris[0];
        safParents = [result.uris[0]];
      }
    });
  }
  async function loadSafHistory(before: number | null = null) {
    const page = await saf.operations(before);
    safOps = page.items;
    safOpsNext = page.next;
  }
  async function safPage(after: number | null) {
    if (!safPlan) return;
    await work(async () => {
      safPlan = await saf.page(safPlan!.id, safPlan!.revision, after);
      safAfter = after;
    });
  }
  async function safScan() {
    if (!safTree) return;
    view = "scan";
    await work(async () => {
      safPlan = await saf.scan(safTree, safParents, safMode);
      safAfter = null;
      plan = null;
      await loadSafHistory();
      view = "plan";
    });
    if (view === "scan") view = "home";
  }
  async function safToggle(index: number, selected: boolean) {
    if (!safPlan) return;
    await work(async () => {
      safPlan = await saf.setSelection(safPlan!.id, safPlan!.revision, index, selected, safAfter);
    });
  }
  async function safApply() {
    if (!safPlan) return;
    const { id: planId, revision } = safPlan;
    view = "applying";
    await work(async () => {
      await saf.apply(planId, revision, true);
      await loadSafHistory();
      safPlan = null;
      safMode = false;
      view = "history";
    });
    if (view === "applying") view = "home";
  }
  async function safUndo(operationId: number) {
    await work(async () => {
      await saf.undo(operationId);
      await loadSafHistory();
    });
  }
  async function purgeSaf(operationId: number) {
    await work(async () => {
      await saf.purge(operationId, 30);
      await loadSafHistory();
    });
  }
</script>

<div class="mobile-app">
  <header class="mobile-header">
    <Logo />
    <div><strong>{$t.appName}</strong><p>{a.tagline}</p></div>
  </header>
  <nav aria-label={$t.appName}>
    <button class:active={view === "home"} disabled={busy} on:click={() => { view = "home"; error = ""; }}>{$t.nav.home}</button>
    <button class:active={view === "plan" || view === "confirm"} disabled={busy || (!plan && !safPlan)} on:click={() => view = "plan"}>{a.plan}</button>
    <button class:active={view === "history"} disabled={busy} on:click={refresh}>{a.history}</button>
  </nav>
  <main aria-busy={busy}>
    {#if error}<section class="error" role="alert"><strong>{a.error}</strong><p>{error}</p></section>{/if}
    {#if view === "home"}
      <section>
        <h1>{a.access}</h1>
        <p>{access.partial ? a.partialAccess : access.images || access.videos ? a.fullAccess : a.deniedAccess}</p>
        <p>{a.imagesAccess}: {access.images ? "✓" : "—"} · {a.videosAccess}: {access.videos ? "✓" : "—"}</p>
        <button disabled={busy} on:click={() => work(async () => { access = await android.permissions(true); plan = null; })}>{a.allow}</button>
      </section>
      <section>
        <fieldset disabled={busy}>
          <legend>{a.source}</legend>
          <label><input type="radio" bind:group={scope} value="media" />{a.media}</label>
          <label><input type="radio" bind:group={scope} value="whatsapp" />{a.whatsapp}</label>
          <label><input type="radio" bind:group={scope} value="screenshots" />{a.screenshot}</label>
        </fieldset>
        <p class="muted">{a.scopeNote}</p>
      </section>
      <section>
        <fieldset disabled={busy}>
          <legend>{a.rules}</legend>
          <label><input type="checkbox" bind:checked={rules.duplicates} />{a.duplicates}</label>
          <label><input type="checkbox" bind:checked={rules.screenshots} />{a.oldScreenshots}</label>
          <label class="parameter"><input type="number" aria-label={a.oldScreenshots} min="1" max="36500" bind:value={rules.screenshot_days} />{a.days}</label>
          <label><input type="checkbox" bind:checked={rules.whatsapp_sent} />{a.sent}</label>
          <label><input type="checkbox" bind:checked={rules.old_whatsapp_video} />{a.oldWhatsapp}</label>
          <label><input type="checkbox" bind:checked={rules.large_videos} />{a.largeVideos}</label>
          <label class="parameter"><input type="number" aria-label={a.largeVideos} min="1" max="100000" bind:value={rules.video_megabytes} />{a.megabytes}</label>
          <label class="parameter"><input type="number" aria-label={a.oldWhatsapp} min="1" max="36500" bind:value={rules.video_days} />{a.days}</label>
        </fieldset>
        <button class="primary" disabled={busy || !(access.images || access.videos || access.partial)} on:click={scan}>{a.scan}</button>
      </section>
      <section>
        <h2>{a.manual}</h2><p>{a.safNote}</p>
        <div class="buttons"><button disabled={busy} on:click={() => pick(true)}>{a.pickFolder}</button><button disabled={busy} on:click={() => pick(false)}>{a.pickFiles}</button></div>
        {#if safTree}
          <p><strong>{a.documentsChosen}</strong></p>
          <label class="parameter"><input type="checkbox" bind:checked={safMode} />{a.safOrganize}</label>
          <p class="muted">{a.safJournaled}</p>
          <p class="muted">{a.safEmptyNote}</p>
          <button class="primary" disabled={busy} on:click={safScan}>{a.safScan}</button>
          {#if picked.length}<ul>{#each picked as uri}<li><code>{uri}</code></li>{/each}</ul>{/if}
        {/if}
      </section>
    {:else if view === "scan" || view === "applying"}
      <section role="status" aria-live="polite">
        <h1>{view === "applying" ? a.applying : progress.phase === "memindai" ? a.scanning : a.hashing}</h1>
        {#if view === "scan"}<p>{progress.done}{progress.total ? ` / ${progress.total}` : ""}</p>{/if}
        {#if progress.total > 0 && view === "scan"}<progress max={progress.total} value={progress.done}></progress>{/if}
        <button on:click={() => android.cancel().catch((e) => error = String(e))}>{a.cancel}</button>
      </section>
    {:else if view === "plan" && safPlan}
      <section><h1>{a.safPlanTitle}</h1>
        <p>{safPlan.files_found} {a.found} · {safSelected} {a.selected} · {formatBytes(safPlan.selected_bytes)}</p>
        <p class="muted">{a.safJournaled}</p>
        <p>{a.safEmptyFile}: {safPlan.empty_files} · {a.safEmptyDirectory}: {safPlan.empty_directories}</p>
        <p class="muted">{a.retention}</p>
      </section>
      {#each safPlan.actions as action (safPlan.id + "-" + action.index)}
        {@const document = safPlan.documents[action.document_index]}
        <section><label class="media-row">
          <input type="checkbox" checked={action.selected} disabled={busy} on:change={(event) => safToggle(action.index, event.currentTarget.checked)} />
          <span><strong>{document.display_name}</strong>
            <small>{action.kind === "quarantine_empty_file" ? a.safEmptyFile : action.kind === "quarantine_empty_directory" ? a.safEmptyDirectory : action.kind === "quarantine" ? a.safQuarantine : a.safOrganizeTo} {action.destination_by_type ?? ""}</small>
            <small>{formatBytes(document.size)}</small></span>
        </label></section>
      {/each}
      <div class="buttons">
        {#if safAfter !== null}<button disabled={busy} on:click={() => safPage(null)}>{a.back}</button>{/if}
        {#if safPlan.next !== null}<button disabled={busy} on:click={() => safPage(safPlan!.next)}>{a.more}</button>{/if}
      </div>
      <div class="buttons sticky">
        <button disabled={busy} on:click={() => { safPlan = null; safMode = false; view = "home"; }}>{a.back}</button>
        <button class="primary" disabled={busy || safSelected === 0} on:click={() => view = "confirm"}>{a.confirm} {safSelected}</button>
      </div>
    {:else if view === "confirm" && safPlan}
      <section><h1>{a.confirm}</h1>
        <p>{safSelected} {a.selected} · {formatBytes(safPlan.selected_bytes)}</p>
        <p>{a.safJournaled}</p><p>{$t.plan.confirmBody}</p>
        <div class="buttons">
          <button disabled={busy} on:click={() => view = "plan"}>{a.back}</button>
          <button class="primary" disabled={busy} on:click={safApply}>{$t.plan.confirmYes}</button>
        </div>
      </section>
    {:else if view === "plan" && plan}
      <section><h1>{a.plan}</h1><p>{plan.totals.items} {a.found} · {selected} {a.selected} · {formatBytes(selectedBytes)}</p><p class="muted">{a.retention}</p><p class="muted">{a.photoProof}</p></section>
      <div class="category-tabs" role="group" aria-label={a.plan}>
        {#each categories as c}<button disabled={busy} aria-pressed={category === c.key} on:click={() => mediaPage(0, c.key)}>{c.label}</button>{/each}
      </div>
      {#if !plan.actions.length}<section><p>{a.empty}</p></section>{/if}
      <div class="buttons"><button disabled={busy} on:click={() => work(async () => { plan = await android.selectAll(plan!, category, true); })}>{a.selectCategory}</button><button disabled={busy} on:click={() => work(async () => { plan = await android.selectAll(plan!, category, false); })}>{a.clearCategory}</button></div>
        {#each plan.groups as group (group.id)}
          <section>
            <p>{group.reason}</p>
            {#each [group.keeper, ...group.indices.filter((i) => i !== group.keeper)] as index}
              {@const item = plan.items[index]}
              <div class="media-row"><div><strong>{item.display_name}</strong><small>{item.relative_path} · {formatBytes(item.size)}</small></div>
              {#if index === group.keeper}<span class="kept">{a.keeper}</span>{:else}<button disabled={busy} on:click={() => work(async () => { plan = await android.keeper(plan!, group.id, plan!.item_ids[index]); })}>{a.keepThis}</button>{/if}</div>
            {/each}
          </section>
        {/each}
      {#each visible as action (action.id)}
        {@const item = plan.items[action.index]}
        <section><label class="media-row"><input type="checkbox" checked={action.enabled} disabled={busy} on:change={(event) => work(async () => { plan = await android.select(plan!, action.id, event.currentTarget.checked); })} /><span><strong>{item.display_name}</strong><small>{item.relative_path} · {formatBytes(item.size)}</small><small>{action.reason}</small></span></label></section>
      {/each}
      <div class="buttons">
        {#if plan.previous_cursor !== null}<button disabled={busy} on:click={() => mediaPage(plan!.previous_cursor!)}>{a.back}</button>{/if}
        {#if plan.next_cursor !== null}<button disabled={busy} on:click={() => mediaPage(plan!.next_cursor!)}>{a.more}</button>{/if}
      </div>
      <div class="buttons sticky"><button disabled={busy} on:click={() => view = "home"}>{a.newScan}</button><button class="primary" disabled={busy || selected === 0} on:click={() => view = "confirm"}>{a.review} {selected}</button></div>
    {:else if view === "confirm" && plan}
      <section><h1>{a.confirm}</h1><p>{selected} {a.selected} · {formatBytes(selectedBytes)}</p><p>{a.consentNote}</p><p>{Math.ceil(selected / 128)} {a.dialogs}</p><p>{a.retention}</p>
        <div class="buttons"><button disabled={busy} on:click={() => view = "plan"}>{a.back}</button><button class="primary" disabled={busy} on:click={apply}>{a.continue}</button></div>
      </section>
    {:else if view === "history"}
      <section><h1>{a.history}</h1><p>{a.retention}</p><button disabled={busy} on:click={refresh}>{a.refresh}</button></section>
      {#if !operations.length}<section><p>{a.emptyHistory}</p></section>{/if}
      {#each operations as operation (operation.id)}
        <section><h2>{stateLabel(operation.state)}</h2><p>{new Date(operation.started_at * 1000).toLocaleString("id-ID")}</p>
          {#each operation.items as entry (entry.id)}
            <div class="media-row"><div><strong>{entry.item.display_name}</strong><small>{stateLabel(entry.state)}</small>{#if entry.expires_at}<small>{a.expires}: {new Date(entry.expires_at * 1000).toLocaleDateString("id-ID")}</small>{/if}</div></div>
          {/each}
          <p>{operation.total_items} {a.found}</p>
          {#if operationAfter[operation.id]}<button disabled={busy} on:click={() => operationPage(operation, operation.previous_cursor ?? 0)}>{a.back}</button>{/if}
          {#if operation.next_cursor !== null}<button disabled={busy} on:click={() => operationPage(operation, operation.next_cursor!)}>{a.more}</button>{/if}
          {#if operation.trashed_items > 0}<button disabled={busy} on:click={() => work(async () => { await android.undo(operation.id); await loadMediaHistory(historyAfter); })}>{a.undo}</button>{/if}
        </section>
      {/each}
      <div class="buttons">
        {#if historyAfter !== null}<button disabled={busy} on:click={() => work(() => loadMediaHistory(historyPrevious))}>{a.back}</button>{/if}
        {#if historyNext !== null}<button disabled={busy} on:click={() => work(() => loadMediaHistory(historyNext))}>{a.more}</button>{/if}
      </div>
      {#if safOps.length}
        <section><h2>{a.safHistory}</h2><p class="muted">{a.safJournaled}</p></section>
        {#each safOps as operation (operation.id)}
          <section><h2>{stateLabel(operation.state)}</h2>
            <p>{operation.original.display_name}</p>
            <p class="muted">{operation.kind === "quarantine_empty_file" ? a.safEmptyFile : operation.kind === "quarantine_empty_directory" ? a.safEmptyDirectory : operation.kind === "quarantine" ? a.safQuarantine : a.safOrganizeTo}</p>
            <div class="buttons">
              {#if operation.state === "moved"}
                <button disabled={busy} on:click={() => safUndo(operation.id)}>{a.undo}</button>
                {#if operation.kind !== "organize"}
                  <button disabled={busy} on:click={() => purgeSaf(operation.id)}>{a.safPurge}</button>
                {/if}
              {/if}
            </div>
          </section>
        {/each}
        {#if safOpsNext !== null}<button disabled={busy} on:click={() => work(() => loadSafHistory(safOpsNext))}>{a.more}</button>{/if}
      {/if}
    {/if}
  </main>
  <footer>{a.local}</footer>
</div>

<style>
  .mobile-app{width:100%;max-width:720px;margin:auto;padding:env(safe-area-inset-top,16px) 0 env(safe-area-inset-bottom,16px)}
  .mobile-header{display:flex;align-items:center;gap:12px;padding:20px 0}.mobile-header strong{font-size:1.4rem}.mobile-header p{margin:0;color:var(--muted);font-size:.85rem}
  nav{display:flex;gap:6px;flex-wrap:wrap;margin-bottom:20px}nav button{flex:1;min-width:100px}nav .active{border-color:var(--accent);color:var(--accent)}
  section{background:var(--surface);border:1px solid var(--line-strong);border-radius:var(--r-card);padding:18px;margin-bottom:16px}h1{font-size:1.5rem;margin:0 0 12px}h2{font-size:1.15rem;margin:0 0 8px}p{margin:8px 0 14px}fieldset{padding:0;border:0;min-width:0}legend{font-weight:700;margin-bottom:12px}label{display:flex;align-items:center;gap:12px;min-height:48px;line-height:1.4;padding:8px 0}input[type=checkbox],input[type=radio]{width:22px;height:22px;flex-shrink:0;accent-color:var(--accent)}input[type=number]{width:100px;min-height:48px}.parameter{margin-left:34px;font-size:.85rem}.buttons{display:flex;gap:10px;flex-wrap:wrap}.primary{background:var(--accent);color:var(--accent-ink);border:1px solid var(--accent)}button{min-height:48px;white-space:normal;padding:10px 14px}button:disabled{opacity:.55}.muted,small{color:var(--muted)}small{display:block;font-size:.8rem;overflow-wrap:anywhere}.media-row{display:flex;gap:12px;align-items:center;padding:10px 0;border-bottom:1px solid var(--line)}.media-row div,.media-row span{min-width:0}.media-row>div{flex:1}.media-row strong{overflow-wrap:anywhere}.media-row button{flex-shrink:0;max-width:45%}.kept{font-weight:700;color:var(--accent);font-size:.8rem}.category-tabs{display:flex;gap:6px;overflow-x:auto;margin-bottom:16px}.category-tabs button[aria-pressed=true]{border-color:var(--accent);color:var(--accent)}.sticky{position:sticky;bottom:0;background:var(--bg);padding:12px 0}.sticky button{flex:1}.error{border-color:var(--danger);color:var(--danger)}code{overflow-wrap:anywhere;font-size:.75rem}footer{padding:20px;text-align:center;color:var(--muted);font-size:.8rem}progress{width:100%}
</style>
