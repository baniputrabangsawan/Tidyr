import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const options = {
  root: fileURLToPath(new URL("../", import.meta.url)),
  server: { middlewareMode: true, hmr: false, ws: false },
  appType: "custom",
};
const summary = { enabled: true, checked: 8, skipped: 2, groups: 0, truncated: true };
const emptyPage = { items: [], next: null, total: 0 };

function review(body) {
  return body.match(/<details[^>]*class="[^"]*\bfolder-duplicates\b[^"]*"[^>]*>[\s\S]*?<\/details>/)?.[0];
}

function assertReviewControls(body, allowed) {
  assert.doesNotMatch(body, /<(?:input|select|img)\b/);
  const buttons = [...body.matchAll(/<button\b[^>]*>([\s\S]*?)<\/button>/g)].map((match) => match[1].replace(/<!--.*?-->/g, "").trim());
  assert.deepEqual(buttons, allowed);
}

test("legacy preview defaults off; independent and normal saves preserve all review opt-ins", async () => {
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
    assert.deepEqual(await api.getFolderDuplicatesSettings(), { enabled: false });
    assert.deepEqual((await api.scanFolder("/fixture", "all")).folder_duplicates, {
      enabled: false, checked: 0, skipped: 0, groups: 0, truncated: false,
    });
    const stale = { ...(await api.getSettings()), retention_days: 17, excluded_folders: ["/keep"],
      similarity: { enabled: false }, diagnostics: { enabled: false }, folder_duplicates: { enabled: false } };
    await api.saveSettings(stale);
    await api.saveSimilaritySettings({ enabled: true });
    await api.saveDiagnosticsSettings({ enabled: true });
    await api.saveFolderDuplicatesSettings({ enabled: true });
    assert.equal((await api.getSettings()).retention_days, 17);
    assert.deepEqual((await api.getSettings()).excluded_folders, ["/keep"]);
    await api.saveSettings({ ...stale, retention_days: 23 });
    await api.applyWatchSettings({ ...stale, retention_days: 23 });
    for (const get of [api.getSimilaritySettings, api.getDiagnosticsSettings, api.getFolderDuplicatesSettings]) {
      assert.deepEqual(await get(), { enabled: true });
    }
    await api.saveDiagnosticsSettings({ enabled: false });
    await api.saveSimilaritySettings({ enabled: false });
    assert.deepEqual(await api.getFolderDuplicatesSettings(), { enabled: true });
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getFolderDuplicatesSettings(), { enabled: true });
    assert.deepEqual(await api.getDiagnosticsSettings(), { enabled: false });
    assert.deepEqual(await api.getSimilaritySettings(), { enabled: false });
    assert.equal((await api.getSettings()).retention_days, 23);
    assert.deepEqual((await api.scanFolder("/fixture", "all")).folder_duplicates, {
      enabled: true, checked: 0, skipped: 0, groups: 0, truncated: false,
    });
    assert.deepEqual(await api.folderDuplicateGroupsPage(), emptyPage);
    assert.deepEqual(await api.folderDuplicateMembersPage(1), emptyPage);
    await api.saveFolderDuplicatesSettings({ enabled: false });
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getFolderDuplicatesSettings(), { enabled: false });
  } finally {
    await server?.close();
    if (descriptor) Object.defineProperty(globalThis, "localStorage", descriptor);
    else delete globalThis.localStorage;
  }
});

test("current folder review renders without actions, never from saved settings alone", async () => {
  const server = await createServer(options);
  let store;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    store.plan.set(null);
    store.settings.set({ folder_duplicates: { enabled: false } });
    const outcome = { plan: null, unreadable_count: 0, symlink_count: 0, empty_count: 0, folder_duplicates: summary };
    store.scanOutcome.set(outcome);
    const panel = review(render(PlanView).body);
    assert.ok(panel, "current scan is authoritative even with no actionable plan and settings disabled");
    assert.match(panel, /Folder duplikat/);
    assert.match(panel, /Folder diperiksa: 8/);
    assert.match(panel, /Folder dilewati: 2/);
    assert.match(panel, /Kelompok: 0/);
    assert.match(panel, /Cakupan sebagian/);
    assert.match(panel, /Tidak ditemukan kelompok/);
    assert.match(panel, /BLAKE3/);
    assert.match(panel, /tersembunyi/);
    assert.match(panel, /Tindakan perapian terpisah/);
    assertReviewControls(panel, []);
    store.scanOutcome.set({ ...outcome, folder_duplicates: { ...summary, groups: 2 } });
    const loading = review(render(PlanView).body);
    assert.match(loading, /Memuat kelompok folder/);
    assert.doesNotMatch(loading, /Tidak ditemukan kelompok/);
    assertReviewControls(loading, ["Batalkan pemuatan kelompok"]);
    store.scanOutcome.set({ ...outcome, folder_duplicates: { ...summary, enabled: false } });
    assert.equal(review(render(PlanView).body), undefined);
    store.settings.set({ folder_duplicates: { enabled: true } });
    store.scanOutcome.set(null);
    assert.equal(review(render(PlanView).body), undefined, "saved opt-in must not show stale results");
    store.scanOutcome.set({ ...outcome, folder_duplicates: undefined });
    assert.equal(review(render(PlanView).body), undefined, "old outcomes have no folder review");
  } finally {
    store?.scanOutcome.set(null);
    store?.plan.set(null);
    store?.settings.set(null);
    await server.close();
  }
});

test("group and separately paged member fixtures escape paths and expose only review controls in both languages", async () => {
  const server = await createServer(options);
  try {
    const { default: DuplicateFolders } = await server.ssrLoadModule("/src/lib/components/DuplicateFolders.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const { language } = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    const props = {
      summary: { ...summary, groups: 3 },
      page: { items: [{ id: 17, folders: 3, files: 0, bytes: 0 }], next: 17, total: 3 },
      selectedGroupId: 17,
      membersPage: { items: [{ id: 42, path: "/日本語<img src=x onerror=alert(1)>\n\u202Eempty\u0000\u2066" }], next: 42, total: 3 },
    };
    let body = render(DuplicateFolders, { props }).body;
    assert.match(body, /日本語&lt;img/);
    assert.match(body, /\\u000a\\u202eempty\\u0000\\u2066/);
    assert.doesNotMatch(body, /<img\b|\u202e|\u0000|\u2066/);
    assert.match(body, /Berkas per folder: 0/);
    assert.match(body, /Ukuran logis per folder: 0 B/);
    assert.match(body, /bukan perkiraan penghematan ruang/);
    assert.match(body, /Folder kosong/);
    assertReviewControls(body, ["Tampilkan folder", "Kelompok sebelumnya", "Kelompok berikutnya", "Folder sebelumnya", "Folder berikutnya"]);
    const collapsed = render(DuplicateFolders, { props: { ...props, selectedGroupId: null } }).body;
    assert.doesNotMatch(collapsed, /日本語/);
    language.set("en");
    body = render(DuplicateFolders, { props }).body;
    assert.match(body, /Duplicate folders/);
    assert.match(body, /Files per folder: 0/);
    assert.match(body, /Logical bytes per folder: 0 B/);
    assert.match(body, /not an estimate of space savings/);
    assertReviewControls(body, ["Show folders", "Previous groups", "Next groups", "Previous folders", "Next folders"]);
    language.set("id");
  } finally { await server.close(); }
});

test("settings render a localized independent unchecked opt-in for old settings", async () => {
  const server = await createServer(options);
  let store;
  try {
    const { api } = await server.ssrLoadModule("/src/lib/api.ts");
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: SettingsView } = await server.ssrLoadModule("/src/lib/components/SettingsView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const { language } = await server.ssrLoadModule("/src/lib/i18n/index.ts");
    const old = { ...(await api.getSettings()) };
    delete old.folder_duplicates;
    store.settings.set(old);
    let body = render(SettingsView).body;
    const checkbox = body.match(/<input[^>]*aria-describedby="folder-duplicates-settings-hint"[^>]*>/)?.[0];
    assert.ok(checkbox);
    assert.doesNotMatch(checkbox, /\bchecked\b/);
    assert.match(body, /Simpan pengaturan folder duplikat/);
    language.set("en");
    body = render(SettingsView).body;
    assert.match(body, /Enable duplicate-folder review \(off by default\)/);
    assert.match(body, /Save duplicate-folder setting/);
    language.set("id");
  } finally {
    store?.settings.set(null);
    await server.close();
  }
});

test("zero-action plans retain folder review and skipped-only scans disclose partial coverage", async () => {
  const server = await createServer(options);
  let store;
  try {
    const { api } = await server.ssrLoadModule("/src/lib/api.ts");
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const outcome = await api.scanFolder("/fixture", "all");
    const noActions = { ...outcome.plan, actions: [], dup_groups: [],
      summary: { ...outcome.plan.summary, total_actions: 0, enabled_actions: 0 } };
    store.plan.set(noActions);
    store.scanOutcome.set({ ...outcome, plan: noActions,
      folder_duplicates: { ...summary, truncated: false } });
    const panel = review(render(PlanView).body);
    assert.ok(panel);
    assert.match(panel, /Cakupan sebagian: folder yang dilewati/);
    assert.match(panel, /Tidak ditemukan kelompok/);
    assertReviewControls(panel, []);
    store.scanOutcome.set(null);
    assert.equal(review(render(PlanView).body), undefined);
  } finally {
    store?.scanOutcome.set(null);
    store?.plan.set(null);
    await server.close();
  }
});
