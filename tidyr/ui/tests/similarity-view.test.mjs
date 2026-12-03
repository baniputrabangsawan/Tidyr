import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const options = {
  root: fileURLToPath(new URL("../", import.meta.url)),
  server: { middlewareMode: true, hmr: false, ws: false },
  appType: "custom",
};

test("preview similarity opt-in persists without inventing scan matches", async () => {
  const storageDescriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const values = new Map();
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: {
      getItem: (key) => values.get(key) ?? null,
      setItem: (key, value) => values.set(key, value),
    },
  });
  let server;
  try {
    server = await createServer(options);
    let { api } = await server.ssrLoadModule("/src/lib/api.ts");
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: false });
    await api.saveSimilaritySettings({ enabled: true });
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: true });
    assert.equal(JSON.parse(values.get("tidyr-mock-settings")).similarity.enabled, true);
    const scan = await api.scanFolder("/fixture", "all");
    assert.deepEqual(scan.similarity, {
      enabled: true, processed: 0, skipped: 0, pairs: 0, truncated: false,
    });
    assert.deepEqual(await api.similarImagesPage(), { items: [], next: null, total: 0 });
    await api.saveSimilaritySettings({ enabled: false });
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: false });
    assert.equal(JSON.parse(values.get("tidyr-mock-settings")).similarity.enabled, false);
    // A fresh module/server simulates restarting the preview, not just reading memory.
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: false });
  } finally {
    await server?.close();
    if (storageDescriptor) Object.defineProperty(globalThis, "localStorage", storageDescriptor);
    else delete globalThis.localStorage;
  }
});

test("current scan similarity review remains visible without plan actions and has no mutation inputs", async () => {
  const server = await createServer(options);
  let store;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    store.plan.set(null);
    store.scanOutcome.set({
      plan: null, unreadable_count: 0, symlink_count: 0, empty_count: 0,
      similarity: { enabled: true, processed: 5, skipped: 2, pairs: 0, truncated: true },
    });
    const { body } = render(PlanView);
    const panel = body.match(/<details[^>]*>[\s\S]*?<\/details>/)?.[0];
    assert.ok(panel, "scan review must not require an actionable plan");
    assert.match(panel, /Foto mirip/);
    assert.match(panel, /Berkas dilewati: 2/);
    assert.match(panel, /Hasil dibatasi/);
    assert.match(panel, /Tidak ditemukan pasangan/);
    assert.doesNotMatch(panel, /<(?:input|select|button)\b/);
    assert.doesNotMatch(panel, /<img\b/);
    store.scanOutcome.set(null);
    assert.doesNotMatch(render(PlanView).body, /<details\b/, "old opt-in alone must not expose a stale review");
  } finally {
    store?.scanOutcome.set(null);
    store?.plan.set(null);
    await server.close();
  }
});
