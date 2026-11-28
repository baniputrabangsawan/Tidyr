<script lang="ts">
  import DesktopApp from "./DesktopApp.svelte";
  import AndroidApp from "./AndroidApp.svelte";
  import { isAndroid } from "./lib/platform/environment";
  import { restoreLanguage } from "./lib/i18n";

  // Read the remembered choice once, before the screens render (F7). A missing
  // or unsupported value falls back to Indonesian, never to a blank UI.
  restoreLanguage();
</script>

{#if isAndroid()}
  <AndroidApp />
{:else}
  <DesktopApp />
{/if}
