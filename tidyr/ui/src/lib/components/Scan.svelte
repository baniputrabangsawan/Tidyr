<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { api, formatBytes, isTauri } from "../api";
  import { t } from "../i18n";
  import { screen, scanOutcome } from "../store";

  let files = 0;
  let bytes = 0;
  let phase: string = $t.scan.phase_scan;
  let hashing = false;
  let hashedDone = 0;
  let hashedTotal = 0;
  let startedAt = performance.now();
  let now = startedAt;
  let unlistenScan: UnlistenFn | null = null;
  let unlistenHash: UnlistenFn | null = null;
  let ticker: ReturnType<typeof setInterval> | null = null;

  // Percent only when we can honestly compute it; otherwise the bar stays
  // indeterminate rather than pretending to know.
  $: percent = hashing
    ? hashedTotal > 0
      ? Math.min(100, (hashedDone / hashedTotal) * 100)
      : 0
    : 0;

  // ETA from observed hashing rate. Only shown once there is enough signal.
  $: elapsedSecs = Math.max(0.05, (now - startedAt) / 1000);
  $: rate = hashedDone > 0 ? hashedDone / elapsedSecs : 0;
  $: etaSecs = rate > 0 && hashedTotal > hashedDone ? (hashedTotal - hashedDone) / rate : 0;
  $: showEta = hashing && hashedDone > 0 && etaSecs > 0.5;

  onMount(async () => {
    startedAt = performance.now();
    // Repaint the elapsed clock so the ETA refines even between hash events.
    ticker = setInterval(() => (now = performance.now()), 500);
    if (!isTauri()) return;

    unlistenScan = await listen<{ files: number; bytes: number; phase: string }>(
      "tidyr://scan-progress",
      (e) => {
        files = e.payload.files;
        bytes = e.payload.bytes;
        if (e.payload.phase === "mencari-duplikat") {
          hashing = true;
          phase = $t.scan.phase_hash;
        } else if (e.payload.phase === "mencari-foto-mirip") {
          hashing = false;
          phase = $t.similarity.scanning;
        } else if (e.payload.phase === "mencari-folder-duplikat") {
          hashing = false;
          phase = $t.folderDuplicates.scanning;
        } else if (e.payload.phase === "memeriksa-diagnostik") {
          hashing = false;
          phase = $t.diagnostics.scanning;
        } else {
          phase = $t.scan.phase_scan;
        }
      },
    );

    unlistenHash = await listen<{ files: number; bytes: number }>(
      "tidyr://hash-progress",
      (e) => {
        hashing = true;
        phase = $t.scan.phase_hash;
        hashedDone = e.payload.files;
        hashedTotal = e.payload.bytes;
        now = performance.now();
      },
    );
  });

  onDestroy(() => {
    unlistenScan?.();
    unlistenHash?.();
    if (ticker) clearInterval(ticker);
  });

  async function cancel() {
    await api.cancelScan();
    screen.set("home");
  }

  function fmtEta(s: number): string {
    if (s < 60) return `±${Math.max(1, Math.round(s))} ${$t.scan.seconds}`;
    const m = Math.floor(s / 60);
    return `±${m} ${$t.scan.minutes}`;
  }
</script>

<div class="card" role="status" aria-live="polite">
  <h2>{$t.scan.title}</h2>
  <p>{phase}…</p>

  <!-- Informative counter, not a generic spinner -->
  {#if hashing && hashedTotal > 0}
    <div class="progress" style="margin-top: 6px;">
      <div style="width: {percent}%"></div>
    </div>
    <p class="muted" style="margin-top: 8px;">
      {hashedDone.toLocaleString("id-ID")} / {hashedTotal.toLocaleString("id-ID")}
      {$t.scan.hashed}
      {#if showEta}· {$t.scan.remaining} {fmtEta(etaSecs)}{/if}
    </p>
  {:else if files > 0}
    <p class="muted" style="margin-top: 8px;">
      {files.toLocaleString("id-ID")} {$t.scan.files}
      {#if bytes > 0}· {formatBytes(bytes)}{/if}
    </p>
  {:else}
    <p class="muted" style="margin-top: 8px;">{$t.scan.starting}</p>
  {/if}

  {#if $scanOutcome}
    <p class="muted">
      {$scanOutcome.unreadable_count} {$t.scan.unreadable} ·
      {$scanOutcome.symlink_count} {$t.scan.symlinks} ·
      {$scanOutcome.empty_count} {$t.scan.emptyFiles}
    </p>
  {/if}
  <button class="ghost" on:click={cancel} style="margin-top: 6px;">{$t.scan.cancel}</button>
</div>
