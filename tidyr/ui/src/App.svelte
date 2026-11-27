<script lang="ts">
  import DesktopApp from "./DesktopApp.svelte";
  import AndroidApp from "./AndroidApp.svelte";
  import { isAndroid } from "./lib/platform/environment";
</script>

{#if isAndroid()}
  <AndroidApp />
{:else}
  <DesktopApp />
{/if}
