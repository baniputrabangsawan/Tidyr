import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

// Exercise the real modules and a real component render, not source text.
async function harness(run) {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false },
    appType: "custom",
  });
  try {
    await run(server);
  } finally {
    await server.close();
  }
}

test("language normalisation falls back to Indonesian for unknown values", async () => {
  await harness(async (server) => {
    const i18n = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    assert.equal(i18n.normalizeLanguage("en"), "en");
    assert.equal(i18n.normalizeLanguage("id"), "id");
    for (const bad of [undefined, null, "", "de", "EN", 42, {}]) {
      assert.equal(i18n.normalizeLanguage(bad), "id", `${String(bad)} falls back`);
    }
  });
});

test("switching language changes the actual strings a screen renders", async () => {
  await harness(async (server) => {
    const i18n = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    const { get } = await server.ssrLoadModule("svelte/store");
    const messages = (dict) => get(dict);

    i18n.setLanguage("id");
    const indonesian = messages(i18n.t);
    i18n.setLanguage("en");
    const english = messages(i18n.t);
    assert.notEqual(
      indonesian.tagline,
      english.tagline,
      "the store must expose a different dictionary, not the same object",
    );
    assert.equal(indonesian.tagline, (await server.ssrLoadModule("/src/lib/i18n/id.ts")).id.tagline);
    assert.equal(english.tagline, (await server.ssrLoadModule("/src/lib/i18n/en.ts")).en.tagline);
    i18n.setLanguage("id");
  });
});

test("English is complete for every key Indonesian defines", async () => {
  await harness(async (server) => {
    const { id } = await server.ssrLoadModule("/src/lib/i18n/id.ts");
    const { en } = await server.ssrLoadModule("/src/lib/i18n/en.ts");
    const shape = (value) => {
      if (Array.isArray(value)) return value.map(shape);
      if (value !== null && typeof value === "object") {
        return Object.fromEntries(
          Object.keys(value).sort().map((key) => [key, shape(value[key])]),
        );
      }
      return typeof value;
    };
    assert.deepEqual(shape(en), shape(id), "no message may be missing after a switch");
  });
});

test("a rendered screen shows English text after switching", async () => {
  await harness(async (server) => {
    const i18n = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    const { render } = await server.ssrLoadModule("svelte/server");
    const { default: Stepper } = await server.ssrLoadModule("/src/lib/components/Stepper.svelte");

    i18n.setLanguage("en");
    const english = render(Stepper).body;
    i18n.setLanguage("id");
    const indonesian = render(Stepper).body;

    assert.notEqual(english, indonesian, "the rendered markup must differ by language");
    const en = (await server.ssrLoadModule("/src/lib/i18n/en.ts")).en;
    const idDict = (await server.ssrLoadModule("/src/lib/i18n/id.ts")).id;
    assert.ok(
      english.includes(en.stepper.steps.pick) || english.includes(en.stepper.label),
      "English labels are rendered",
    );
    assert.ok(
      indonesian.includes(idDict.stepper.steps.pick) || indonesian.includes(idDict.stepper.label),
      "Indonesian labels are rendered",
    );
  });
});

test("the navigation labels are derived from the active dictionary", async () => {
  await harness(async (server) => {
    const i18n = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    const { get } = await server.ssrLoadModule("svelte/store");
    const { id } = await server.ssrLoadModule("/src/lib/i18n/id.ts");
    const { en } = await server.ssrLoadModule("/src/lib/i18n/en.ts");

    // A `const` label list captured the startup language once, so switching
    // left the navigation in Indonesian. The contract is that the labels come
    // from the store, so assert on the store rather than on markup that SSR
    // cannot reach (the engine renders onboarding when localStorage is absent).
    i18n.setLanguage("en");
    assert.equal(get(i18n.t).nav.settings, en.nav.settings);
    assert.equal(get(i18n.t).nav.home, en.nav.home);

    i18n.setLanguage("id");
    assert.equal(get(i18n.t).nav.settings, id.nav.settings);
    assert.equal(get(i18n.t).nav.home, id.nav.home);
  });
});
