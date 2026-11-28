// Reactive language selection (F7).
//
// Every UI module reads strings through this store instead of importing a
// dictionary directly, so switching language re-renders the running screen.
// The legacy named exports stay readable for tests and tooling, but components
// must use `$t`.
import { derived, writable } from "svelte/store";

import { en } from "./en";
import { id } from "./id";

export type Language = "id" | "en";

/** Values used when the persisted language is unknown or unsupported. */
export const DEFAULT_LANGUAGE: Language = "id";

export function isLanguage(value: unknown): value is Language {
  return value === "id" || value === "en";
}

/** Coerce any stored value to a supported language, never throwing. */
export function normalizeLanguage(value: unknown): Language {
  return isLanguage(value) ? value : DEFAULT_LANGUAGE;
}

export const language = writable<Language>(DEFAULT_LANGUAGE);

/** The active dictionary. Components read `$t.section.key`. */
export const t = derived(language, ($language) => ($language === "en" ? en : id));

export function setLanguage(value: unknown): Language {
  const next = normalizeLanguage(value);
  language.set(next);
  return next;
}

/** Persist the choice where the app already keeps lightweight UI state. */
export function rememberLanguage(value: unknown): Language {
  const next = setLanguage(value);
  try {
    localStorage.setItem("tidyr-language", next);
  } catch {
    /* private mode: the choice lasts for this session only */
  }
  return next;
}

/** Load the remembered choice once at startup. */
export function restoreLanguage(): Language {
  let stored: string | null = null;
  try {
    stored = localStorage.getItem("tidyr-language");
  } catch {
    /* storage unavailable: keep the default */
  }
  return setLanguage(stored);
}

export { en, id };
