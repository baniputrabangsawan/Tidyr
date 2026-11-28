<script lang="ts">
  import { t } from "../i18n";
  import { STEP_ORDER, type StepId } from "../steps";

  export let current: StepId;

  $: currentIndex = STEP_ORDER.indexOf(current);

  function stateFor(step: StepId): "done" | "active" | "todo" {
    const i = STEP_ORDER.indexOf(step);
    if (i === currentIndex) return "active";
    return i < currentIndex ? "done" : "todo";
  }
</script>

<nav class="stepper" aria-label={$t.stepper.label}>
  {#each STEP_ORDER as step, i}
    {#if i > 0}
      <span class="bar" aria-hidden="true"></span>
    {/if}
    <span
      class="step"
      data-state={stateFor(step)}
      aria-current={stateFor(step) === "active" ? "step" : undefined}
    >
      <span class="num" aria-hidden="true">{stateFor(step) === "done" ? "✓" : i + 1}</span>
      {$t.stepper.steps[step]}
    </span>
  {/each}
</nav>
