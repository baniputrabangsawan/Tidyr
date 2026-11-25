<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { api, isTauri, SCAN_CANCELLED } from "../api";
  import { id } from "../i18n/id";
  import { screen, scanOutcome, plan } from "../store";

  let folder = "";
  let mode: "by-type" | "by-date" = "by-type";
  let error = "";
  let busy = false;
  let dragOver = false;
  let recent: string[] = [];
  let unlisten: (() => void) | null = null;

  try {
    recent = JSON.parse(localStorage.getItem("tidyr-recent") ?? "[]");
  } catch {
    recent = [];
  }

  function remember(p: string) {
    recent = [p, ...recent.filter((r) => r !== p)].slice(0, 5);
    try {
      localStorage.setItem("tidyr-recent", JSON.stringify(recent));
    } catch {
      /* ignore */
    }
  }

  // A dropped path may be a file; the scan root must be a directory, so let
  // validateFolder report a non-folder clearly instead of guessing here.
  function acceptDropped(paths: string[]) {
    if (paths.length > 0) {
      folder = paths[0];
      error = "";
    }
  }

  onMount(async () => {
    // In the desktop shell, HTML5 drop events never carry file paths (Tauri v2
    // intercepts OS drags), so the real drop channel is the webview event.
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
          acceptDropped(event.payload.paths);
        }
      });
    } catch {
      /* older shell: fall back to the picker button */
    }
  });

  onDestroy(() => {
    unlisten?.();
  });

  async function choose() {
    error = "";
    try {
      const picked = await api.pickFolder();
      if (picked) folder = picked;
    } catch (e) {
      error = String(e);
    }
  }

  async function analyze() {
    error = "";
    if (!folder) return;
    busy = true;
    try {
      const valid = await api.validateFolder(folder);
      screen.set("scan");
      const outcome = await api.scanFolder(valid, mode);
      let currentScreen: string = "";
      const unsub = screen.subscribe((s) => (currentScreen = s));
      unsub();
      if (currentScreen === "scan") {
        scanOutcome.set(outcome);
        plan.set(outcome.plan);
        remember(valid);
        screen.set("plan");
      }
    } catch (e) {
      screen.set("home");
      const msg = String(e);
      // Cancelling is a normal outcome, not a failure: stay quiet.
      if (msg.includes(SCAN_CANCELLED)) {
        return;
      }
      error = msg.includes("dilindungi") ? id.home.protectedError : msg;
    } finally {
      busy = false;
    }
  }

  // Web-preview fallback: a plain browser has no webview drop channel, so keep
  // the HTML5 path there. It stays inert in the desktop shell.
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
</script>

<div class="card">
  <div class="row">
    <button class="ghost" on:click={choose} aria-label={id.home.chooseFolder}>
      {id.home.chooseFolder}
    </button>
    {#if folder}
      <code>{folder}</code>
    {/if}
  </div>
  <div
    class="dropzone"
    class:over={dragOver}
    role="button"
    tabindex="0"
    aria-label={id.home.dropHint}
    on:dragover={(e) => {
      e.preventDefault();
      dragOver = true;
    }}
    on:dragleave={() => (dragOver = false)}
    on:drop={onDrop}
  >
    {id.home.dropHint}
  </div>
  <div class="row" style="margin-top: 12px">
    <label>
      {id.home.mode}:
      <select bind:value={mode} aria-label={id.home.mode}>
        <option value="by-type">{id.home.modeByType}</option>
        <option value="by-date">{id.home.modeByDate}</option>
      </select>
    </label>
    <button class="primary" disabled={!folder || busy} on:click={analyze}>
      {id.home.analyze}
    </button>
  </div>
  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}
</div>

{#if recent.length > 0}
  <div class="card">
    <h2>{id.home.recent}</h2>
    {#each recent as r}
      <div class="row">
        <button
          class="ghost"
          on:click={() => {
            folder = r;
          }}
        >
          {r}
        </button>
      </div>
    {/each}
  </div>
{/if}
