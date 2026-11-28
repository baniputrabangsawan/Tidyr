<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api, formatBytes, isTauri, SCAN_CANCELLED } from "../api";
  import type { DetectedFolder } from "../api";
  import { id } from "../i18n/id";
  import { screen, scanOutcome, plan, settings } from "../store";

  let folder = "";
  // F4: additional folders scanned together with `folder`. Empty means the
  // single-folder behaviour this screen had before.
  let extraFolders: string[] = [];
  let mode: "by-type" | "by-date" = "by-type";
  let error = "";
  let busy = false;
  let dragOver = false;
  let unlisten: (() => void) | null = null;

  let detected: DetectedFolder[] = [];
  let detecting = true;
  let detectError = "";
  // Preselect must wait for BOTH detection and settings: they load
  // concurrently from different mounts, and settings carry `last_folder`,
  // which outranks the detected list. A plain "onMount read" raced here and
  // silently fell back to the first detected folder.
  let preselected = false;

  $: {
    if (!preselected && !detecting && $settings !== null) {
      preselected = true;
      const remembered = $settings.last_folder ?? "";
      if (remembered) {
        folder = remembered;
      } else {
        const last = detected.find((d) => d.last_used) ?? detected[0];
        if (last) folder = last.path;
      }
    }
  }

  onMount(async () => {
    // Detection is a bounded exists-check plus a shallow stat, never a scan.
    try {
      detected = await api.detectFolders();
    } catch (e) {
      detectError = String(e);
    } finally {
      detecting = false;
    }

    // In the desktop shell HTML5 drop never carries paths (Tauri v2 intercepts
    // OS drags); the webview event is the real drop channel.
    if (!isTauri()) return;
    try {
      const { getCurrentWebview } = await import("@tauri-apps/api/webview");
      unlisten = await getCurrentWebview().onDragDropEvent((event) => {
        if (event.payload.type === "enter" || event.payload.type === "over") {
          dragOver = true;
        } else if (event.payload.type === "leave") {
          dragOver = false;
        } else if (event.payload.type === "drop") {
          dragOver = false;
          if (event.payload.paths.length > 0) {
            folder = event.payload.paths[0];
            extraFolders = event.payload.paths.slice(1);
            error = "";
          }
        }
      });
    } catch {
      /* older shell: the picker button still works */
    }
  });

  onDestroy(() => {
    unlisten?.();
  });

  // Selecting a detected chip is the fast path: one click, then Analisis.
  function selectDetected(d: DetectedFolder) {
    folder = d.path;
    error = "";
  }

  async function choose() {
    error = "";
    try {
      const picked = await api.pickFolder();
      if (picked) folder = picked;
    } catch (e) {
      error = String(e);
    }
  }

  async function rememberFolder(path: string) {
    if (!$settings) return;
    settings.update((s) => (s ? { ...s, last_folder: path } : s));
    try {
      await api.saveSettings($settings);
    } catch {
      /* remembering is best-effort; never block the flow */
    }
  }

  async function analyze() {
    error = "";
    if (!folder) return;
    busy = true;
    try {
      // validate_folder explains *why* a system path is refused.
      const valid = await api.validateFolder(folder);
      await rememberFolder(valid);
      screen.set("scan");
      const extra: string[] = [];
      for (const candidate of extraFolders) {
        // Validate each extra folder: a protected path is refused, never
        // silently skipped as if it had been scanned.
        extra.push(await api.validateFolder(candidate));
      }
      const outcome = await api.scanFolder(valid, mode, extra.length ? extra : undefined);
      let currentScreen: string = "";
      const unsub = screen.subscribe((s) => (currentScreen = s));
      unsub();
      if (currentScreen === "scan") {
        scanOutcome.set(outcome);
        plan.set(outcome.plan);
        screen.set("plan");
      }
    } catch (e) {
      screen.set("home");
      const msg = String(e);
      if (msg.includes(SCAN_CANCELLED)) return; // user pressed Batal
      error = msg;
    } finally {
      busy = false;
    }
  }

  // Web-preview fallback only: a browser has no webview drop channel.
  function onDrop(e: DragEvent) {
    e.preventDefault();
    dragOver = false;
    if (isTauri()) return;
    const files = e.dataTransfer?.files;
    if (files && files.length > 0) {
      const path = (files[0] as unknown as { path?: string }).path;
      if (path) folder = path;
    }
  }

  function chipMeta(d: DetectedFolder): string {
    if (d.file_count === null || d.bytes === null) return id.home.files;
    return `${d.file_count.toLocaleString("id-ID")} ${id.home.files} · ${formatBytes(d.bytes)}`;
  }

  function shortPath(p: string): string {
    const parts = p.split(/[\\/]/).filter(Boolean);
    return parts.length <= 2 ? p : "…/" + parts.slice(-2).join("/");
  }
</script>

<!-- Step 1: auto-detected quick targets -->
<section class="card">
  <h2>{id.home.detectedTitle}</h2>
  <p class="muted" style="margin-top: -4px;">{id.home.detectedHint}</p>

  {#if detecting}
    <p class="muted" aria-live="polite">{id.home.detectedLoading}</p>
  {:else if detected.length === 0}
    <p class="muted">{id.home.detectedNone}</p>
  {:else}
    <div class="folder-grid">
      {#each detected as d (d.key)}
        <button
          class="folder-chip"
          aria-pressed={folder === d.path}
          on:click={() => selectDetected(d)}
        >
          <span class="chip-name">
            {d.label}
            {#if d.last_used}
              <span class="chip-tag">{id.home.lastUsedBadge}</span>
            {/if}
          </span>
          <span class="chip-meta">{chipMeta(d)}</span>
          <span class="chip-desc">{d.description}</span>
        </button>
      {/each}
    </div>
  {/if}
  {#if detectError}
    <p class="muted" style="margin-top: 10px;">{detectError}</p>
  {/if}
</section>

<!-- Selected target + mode + the single primary action -->
<section class="card">
  <h2>{id.home.selectedTitle}</h2>
  {#if folder}
    <p style="margin: 0 0 4px; font-weight: 600;">{shortPath(folder)}</p>
    <p class="muted" style="margin-top: 0;">{id.home.selectedHint}</p>
  {:else}
    <p class="muted">{id.home.empty}</p>
  {/if}

  <div class="row" style="margin-top: 16px; gap: 16px;">
    <div class="segmented" role="group" aria-label={id.home.mode}>
      <button
        aria-pressed={mode === "by-type"}
        on:click={() => (mode = "by-type")}
      >
        {id.home.modeByType}
      </button>
      <button
        aria-pressed={mode === "by-date"}
        on:click={() => (mode = "by-date")}
      >
        {id.home.modeByDate}
      </button>
    </div>
    <button class="primary" disabled={!folder || busy} on:click={analyze}>
      {busy ? id.home.scanningNow : id.home.analyze}
    </button>
  </div>

  {#if error}
    <p class="error" role="alert" style="margin-top: 14px;">{error}</p>
  {/if}
</section>

<!-- Secondary: custom folder, de-emphasised but always available -->
<section class="card">
  <h3>{id.home.customTitle}</h3>
  <div
    class="dropzone"
    class:over={dragOver}
    role="button"
    tabindex="0"
    aria-label={id.home.dropHint}
    on:keydown={(e) => {
      if (e.key === "Enter" || e.key === " ") choose();
    }}
    on:click={choose}
    on:dragover={(e) => {
      e.preventDefault();
      dragOver = true;
    }}
    on:dragleave={() => (dragOver = false)}
    on:drop={onDrop}
  >
    <span class="dropzone-title">{id.home.chooseFolder}</span>
    <span class="dropzone-hint">{id.home.dropHint}</span>
    {#if extraFolders.length > 0}
      <span class="dropzone-hint">
        {extraFolders.length} {id.home.extraFolders}
      </span>
    {/if}
  </div>
</section>
