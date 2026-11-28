<script lang="ts">
  import { onMount } from "svelte";
  import { fade, fly } from "svelte/transition";
  import { api, formatBytes, isTauri } from "./lib/api";
  import type { SessionInfo } from "./lib/api";
  import { t } from "./lib/i18n";
  import {
    screen,
    scanOutcome,
    plan,
    applyResult,
    settings,
    onboarded,
    markOnboarded,
  } from "./lib/store";
  import Home from "./lib/components/Home.svelte";
  import Scan from "./lib/components/Scan.svelte";
  import PlanView from "./lib/components/PlanView.svelte";
  import Applying from "./lib/components/Applying.svelte";
  import Done from "./lib/components/Done.svelte";
  import History from "./lib/components/History.svelte";
  import SettingsView from "./lib/components/SettingsView.svelte";
  import Inbox from "./lib/components/Inbox.svelte";
  import Stepper from "./lib/components/Stepper.svelte";
  import type { StepId } from "./lib/steps";
  import Logo from "./lib/components/Logo.svelte";

  // Which stepper step each screen belongs to. History/Settings are outside the
  // flow, so the stepper is hidden there rather than showing a lie.
  const STEP_FOR_SCREEN: Record<string, StepId | null> = {
    home: "pick",
    scan: "scan",
    plan: "plan",
    applying: "apply",
    done: "apply",
    history: null,
    settings: null,
  };

  $: currentStep = STEP_FOR_SCREEN[$screen]
    ? (STEP_FOR_SCREEN[$screen] as StepId)
    : null;

  let onboardStep = 0;
  let purgeNotice = "";
  let interruptedSessions: SessionInfo[] = [];
  let showRecoveryModal = false;
  let recoveryError = "";
  let updateBanner: { version: string; body: string } | null = null;
  onMount(async () => {
    try {
      settings.set(await api.getSettings());
      applyTheme($settings?.theme ?? "system");
      // Purge expired quarantine on startup and report results
      const report = await api.purgeQuarantine($settings?.retention_days ?? 30);
      if (report && report.count > 0) {
        purgeNotice = `${report.count} ${$t.history.purgedNotice} (${formatBytes(report.bytes)})`;
      }
      // Check for interrupted crash sessions
      const crashed = await api.interruptedSessions();
      if (crashed && crashed.length > 0) {
        interruptedSessions = crashed;
        showRecoveryModal = true;
      }
      // 24-hour automatic update check
      const nowSecs = Math.floor(Date.now() / 1000);
      if ($settings?.auto_update_check && (nowSecs - ($settings.last_update_check_secs ?? 0) >= 86400)) {
        try {
          const { check } = await import("@tauri-apps/plugin-updater");
          const update = await check();
          settings.update((s) => (s ? { ...s, last_update_check_secs: nowSecs } : s));
          if ($settings) await api.saveSettings($settings);

          if (update && update.version !== $settings?.skipped_version) {
            updateBanner = {
              version: update.version,
              body: update.body ?? "",
            };
          }
        } catch {
          // Offline or placeholder pubkey - graceful, no panic
        }
      }
    } catch {
      /* first run: defaults apply */
    }
  });

  // F17: a scheduled review runs only while the app is open. Asking on mount and
  // on focus is enough; a timer process would break the no-daemon promise.
  onMount(() => {
    const ask = () => {
      void api.scheduleRunIfDue().catch(() => {});
    };
    ask();
    window.addEventListener("focus", ask);
    return () => window.removeEventListener("focus", ask);
  });

  async function rollbackAllInterrupted() {
    recoveryError = "";
    try {
      for (const s of interruptedSessions) {
        await api.undoSession(s.id);
      }
      interruptedSessions = [];
      showRecoveryModal = false;
      purgeNotice = $t.history.recoverySuccess;
    } catch (e) {
      recoveryError = String(e);
    }
  }

  function dismissRecovery() {
    showRecoveryModal = false;
  }

  async function installUpdate() {
    try {
      const { check } = await import("@tauri-apps/plugin-updater");
      const update = await check();
      if (update) {
        await update.downloadAndInstall();
      }
    } catch (e) {
      purgeNotice = `${$t.common.error}: ${String(e)}`;
    }
  }

  async function skipThisVersion() {
    if (updateBanner && $settings) {
      const ver = updateBanner.version;
      settings.update((s) => (s ? { ...s, skipped_version: ver } : s));
      await api.saveSettings($settings);
    }
    updateBanner = null;
  }

  function applyTheme(theme: string) {
    const root = document.documentElement;
    if (theme === "light" || theme === "dark") root.dataset.theme = theme;
    else delete root.dataset.theme;
  }

  $: if ($settings) applyTheme($settings.theme);

  // Reactive, not `const`: a const captured the labels once at init, so the
  // navigation stayed in the startup language after a switch (F7).
  $: tabs = [
    { id: "home" as const, label: $t.nav.home },
    { id: "plan" as const, label: $t.nav.plan },
    { id: "history" as const, label: $t.nav.history },
    { id: "inbox" as const, label: $t.nav.inbox },
    { id: "settings" as const, label: $t.nav.settings },
  ];
</script>

<svelte:window
  on:keydown={(e) => {
    if (e.key === "Escape") {
      if (updateBanner) updateBanner = null;
      if (showRecoveryModal) showRecoveryModal = false;
    }
  }}
/>
<header class="topbar">
  <Logo size={32} alt="Tidyr" />
  <h1>{$t.appName}</h1>
  <span class="muted">{$t.tagline}</span>
</header>

{#if !isTauri()}
  <div
    class="card"
    role="note"
    style="margin: 0 0 16px 0; padding: 12px 16px; font-size: 0.9rem; background: var(--accent-soft); border-color: var(--accent-line); box-shadow: none;"
  >
    <span>
      <strong>{$t.previewNoticeTitle}</strong> {$t.previewNoticeBody}
    </span>
  </div>
{/if}

{#if !$onboarded}
  <main>
    <div class="card" role="dialog" aria-label="Pengenalan">
      <h2>{$t.onboarding[onboardStep].title}</h2>
      <p>{$t.onboarding[onboardStep].body}</p>
      <div class="row">
        {#if onboardStep < $t.onboarding.length - 1}
          <button class="primary" on:click={() => (onboardStep += 1)}>
            {$t.onboardingNext}
          </button>
        {:else}
          <button class="primary" on:click={markOnboarded}>
            {$t.onboardingStart}
          </button>
        {/if}
      </div>
    </div>
  </main>
{:else}
  <nav class="tabs" aria-label="Navigasi">
    {#each tabs as t}
      <button
        aria-current={$screen === t.id ? "page" : undefined}
        on:click={() => screen.set(t.id)}
      >
        {t.label}
      </button>
    {/each}
  </nav>

  <main>
    {#if updateBanner}
      <div class="card" role="alert" style="margin-bottom: 12px; border-left: 4px solid var(--accent, #3182ce);">
        <h3>{$t.settings.updateAvailable}: v{updateBanner.version}</h3>
        {#if updateBanner.body}
          <p class="muted" style="margin-top: 4px;">{updateBanner.body}</p>
        {/if}
        <div class="row" style="margin-top: 10px; gap: 8px;">
          <button class="primary" on:click={installUpdate}>{$t.settings.updateNow}</button>
          <button class="ghost" on:click={() => (updateBanner = null)}>{$t.settings.updateLater}</button>
          <button class="ghost" on:click={skipThisVersion}>{$t.settings.updateSkip}</button>
        </div>
      </div>
    {/if}

    {#if purgeNotice}
      <div class="card" role="status" style="margin-bottom: 12px; display: flex; justify-content: space-between; align-items: center;">
        <span>{purgeNotice}</span>
        <button class="ghost" on:click={() => (purgeNotice = "")}>{$t.common.close}</button>
      </div>
    {/if}

    {#if showRecoveryModal && interruptedSessions.length > 0}
      <div class="card" role="alertdialog" aria-label={$t.history.crashTitle} style="margin-bottom: 16px;">
        <h2>{$t.history.crashTitle}</h2>
        <p>{$t.history.crashBody}</p>
        <ul>
          {#each interruptedSessions as s}
            <li><strong>{s.label}</strong> ({s.started_at}) — {s.files_moved} dipindah, {s.files_quarantined} dikarantina</li>
          {/each}
        </ul>
        {#if recoveryError}
          <p class="error" role="alert">{recoveryError}</p>
        {/if}
        <div class="row" style="margin-top: 12px; gap: 8px;">
          <button class="primary" on:click={rollbackAllInterrupted}>{$t.history.recoveryRollbackAll}</button>
          <button class="ghost" on:click={dismissRecovery}>{$t.history.recoveryLater}</button>
        </div>
      </div>
    {/if}

    {#if currentStep}
      <Stepper current={currentStep} />
    {/if}

    {#key $screen}
      {#if $screen === "home"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <Home />
        </div>
      {:else if $screen === "scan"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <Scan />
        </div>
      {:else if $screen === "plan"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <PlanView />
        </div>
      {:else if $screen === "applying"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <Applying />
        </div>
      {:else if $screen === "done"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <Done />
        </div>
      {:else if $screen === "history"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <History />
        </div>
      {:else if $screen === "inbox"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <Inbox />
        </div>
      {:else if $screen === "settings"}
        <div in:fly={{ y: 8, duration: 260 }} out:fade={{ duration: 110 }}>
          <SettingsView />
        </div>
      {/if}
    {/key}
  </main>
{/if}
