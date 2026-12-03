import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const options = {
  root: fileURLToPath(new URL("../", import.meta.url)),
  server: { middlewareMode: true, hmr: false, ws: false },
  appType: "custom",
};

test("preview diagnostics default off, persist independently and never fabricate findings", async () => {
  const descriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const values = new Map();
  Object.defineProperty(globalThis, "localStorage", {
    configurable: true,
    value: { getItem: (key) => values.get(key) ?? null, setItem: (key, value) => values.set(key, value) },
  });
  let server;
  try {
    server = await createServer(options);
    let { api } = await server.ssrLoadModule("/src/lib/api.ts");
    assert.deepEqual(await api.getDiagnosticsSettings(), { enabled: false });
    assert.deepEqual((await api.scanFolder("/fixture", "all")).diagnostics, {
      enabled: false, checked: 0, skipped: 0, findings: 0, truncated: false,
    });
    const staleSettings = await api.getSettings();
    await api.saveSimilaritySettings({ enabled: true });
    await api.saveDiagnosticsSettings({ enabled: true });
    await api.saveSettings({ ...staleSettings, retention_days: 17, diagnostics: { enabled: false } });
    assert.deepEqual(await api.getDiagnosticsSettings(), { enabled: true });
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: true });
    assert.equal((await api.getSettings()).retention_days, 17);
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getDiagnosticsSettings(), { enabled: true });
    assert.deepEqual((await api.scanFolder("/fixture", "all")).diagnostics, {
      enabled: true, checked: 0, skipped: 0, findings: 0, truncated: false,
    });
    assert.deepEqual(await api.diagnosticsPage(), { items: [], next: null, total: 0 });
    await api.saveDiagnosticsSettings({ enabled: false });
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getDiagnosticsSettings(), { enabled: false });
  } finally {
    await server?.close();
    if (descriptor) Object.defineProperty(globalThis, "localStorage", descriptor);
    else delete globalThis.localStorage;
  }
});

test("current diagnostics render without action plan, with limits and no mutation controls", async () => {
  const server = await createServer(options);
  let store;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    store.plan.set(null);
    const outcome = {
      plan: null, unreadable_count: 0, symlink_count: 0, empty_count: 0,
      diagnostics: { enabled: true, checked: 8, skipped: 2, findings: 0, truncated: true },
    };
    store.scanOutcome.set(outcome);
    const panel = render(PlanView).body.match(/<details[^>]*class="[^"]*\bfile-diagnostics\b[^"]*"[^>]*>[\s\S]*?<\/details>/)?.[0];
    assert.ok(panel, "review must remain detached from actions");
    assert.match(panel, /Diagnostik berkas/);
    assert.match(panel, /Entri diperiksa: 8/);
    assert.match(panel, /Entri dilewati: 2/);
    assert.match(panel, /Hasil dibatasi/);
    assert.match(panel, /Tidak ada temuan diagnostik/);
    assert.match(panel, /Header yang tidak dikenal bukan berarti berkas rusak/);
    assert.match(panel, /Target symlink di luar cakupan/);
    assert.match(panel, /Terapkan tidak memperbaiki/);
    assert.doesNotMatch(panel, /<(?:input|select|button)\b/);
    store.scanOutcome.set({ ...outcome, diagnostics: { ...outcome.diagnostics, findings: 3 } });
    const loading = render(PlanView).body;
    assert.match(loading, /Memuat temuan diagnostik/);
    assert.doesNotMatch(loading, /Tidak ada temuan diagnostik/);
    store.scanOutcome.set({ ...outcome, diagnostics: { ...outcome.diagnostics, enabled: false } });
    assert.doesNotMatch(render(PlanView).body, /<details\b/);
    store.scanOutcome.set(null);
    assert.doesNotMatch(render(PlanView).body, /<details\b/, "no stale review after scan state clears");
  } finally {
    store?.scanOutcome.set(null);
    store?.plan.set(null);
    await server.close();
  }
});

test("real findings render localized reasons and visibly escape hostile filename controls", async () => {
  const server = await createServer(options);
  try {
    const { default: FileDiagnostics } = await server.ssrLoadModule("/src/lib/components/FileDiagnostics.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const { body } = render(FileDiagnostics, { props: {
      summary: { enabled: true, checked: 3, skipped: 0, findings: 3, truncated: false },
      page: { items: [
        { id: 1, path: "/foto/日本語<img src=x onerror=alert(1)>\n\u202Egpj.exe", kind: "filename_control", expected: null, detected: null },
        { id: 2, path: "/foto/image.jpg", kind: "signature_mismatch", expected: "JPEG\n", detected: "PNG\u202E" },
        { id: 3, path: "/foto/link", kind: "unresolved_symlink", expected: null, detected: null },
      ], next: null, total: 3 },
    } });
    assert.match(body, /Nama berkas mengandung karakter kontrol/);
    assert.match(body, /Tanda tangan format yang dikenal berbeda dari ekstensi/);
    assert.match(body, /Target symlink tidak dapat diverifikasi/);
    assert.match(body, /日本語&lt;img/);
    assert.match(body, /\\u000a\\u202egpj\.exe/);
    assert.match(body, /JPEG\\u000a/);
    assert.match(body, /PNG\\u202e/);
    assert.doesNotMatch(body, /<img\b|\u202e/);
    assert.doesNotMatch(body, /<(?:input|select)\b/);
    const buttons = [...body.matchAll(/<button\b[^>]*>(.*?)<\/button>/g)].map((match) => match[1]);
    assert.deepEqual(buttons, ["Temuan sebelumnya", "Temuan berikutnya"]);
  } finally { await server.close(); }
});
