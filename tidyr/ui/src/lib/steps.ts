// Shared step model for the 4-step flow. Lives outside the component so both
// the stepper and App.svelte can import it without a Svelte `<script module>`.

export type StepId = "pick" | "scan" | "plan" | "apply";

export const STEP_ORDER: StepId[] = ["pick", "scan", "plan", "apply"];
