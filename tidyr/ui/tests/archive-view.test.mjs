import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const options = {
  root: fileURLToPath(new URL("../", import.meta.url)),
  server: { middlewareMode: true, hmr: false, ws: false },
  optimizeDeps: { noDiscovery: true, include: [] },
  appType: "custom",
};

function archiveAction(enabled = false) {
  return {
    id: "archive-1",
    action: { kind: "archive", from: "/fixture/reports/annual.pdf", to: "/fixture/Arsip ZIP/reports/annual.pdf.zip" },
    category: "archive", reason: "Old file", bytes_affected: 2048, enabled, group_id: null,
  };
}

function archivePlan() {
  return {
    root: "/fixture", fingerprints: {}, actions: [archiveAction()], dup_groups: [],
    catalog: true, action_next: 128,
    summary: {
      files_found: 1, duplicate_files: 0, duplicate_groups: 0, bytes_reclaimable: 0,
      photos_to_move: 0, installers_archived: 0, empty_dirs: 0, total_actions: 1,
      enabled_actions: 0, zip_archives: 1, archive_bytes: 2048,
    },
  };
}

test("archive opt-in defaults off, persists independently, and survives stale normal/watch saves", async () => {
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
    assert.deepEqual(await api.getArchiveSettings(), { enabled: false, min_age_days: 365 });
    const stale = { ...(await api.getSettings()), archive: { enabled: false, min_age_days: 365 } };
    await api.saveSettings({ ...stale, retention_days: 17 });
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getArchiveSettings(), { enabled: false, min_age_days: 365 });
    await api.saveSimilaritySettings({ enabled: true });
    await api.saveDiagnosticsSettings({ enabled: true });
    await api.saveFolderDuplicatesSettings({ enabled: true });
    await api.saveArchiveSettings({ enabled: true, min_age_days: 730 });
    assert.equal((await api.getSettings()).retention_days, 17);
    await api.saveSettings({ ...stale, retention_days: 23, excluded_folders: ["/keep"] });
    await api.applyWatchSettings({ ...stale, retention_days: 23, excluded_folders: ["/keep"] });
    assert.deepEqual(await api.getArchiveSettings(), { enabled: true, min_age_days: 730 });
    for (const get of [api.getSimilaritySettings, api.getDiagnosticsSettings, api.getFolderDuplicatesSettings]) {
      assert.deepEqual(await get(), { enabled: true });
    }
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getArchiveSettings(), { enabled: true, min_age_days: 730 });
    assert.equal((await api.getSettings()).retention_days, 23);
    assert.deepEqual((await api.getSettings()).excluded_folders, ["/keep"]);
    const scanned = await api.scanFolder("/fixture", "all");
    assert.equal(scanned.plan.actions.some((row) => row.action.kind === "archive"), false,
      "web preview must not invent old files eligible for archiving");
    await api.saveArchiveSettings({ enabled: false, min_age_days: 1 });
    await server.close();
    server = await createServer(options);
    ({ api } = await server.ssrLoadModule("/src/lib/api.ts"));
    assert.deepEqual(await api.getArchiveSettings(), { enabled: false, min_age_days: 1 });
    assert.deepEqual(await api.getFolderDuplicatesSettings(), { enabled: true });
  } finally {
    await server?.close();
    if (descriptor) Object.defineProperty(globalThis, "localStorage", descriptor);
    else delete globalThis.localStorage;
  }
});

test("archive settings keep the existing independent settings card and disclose safety in both languages", async () => {
  const server = await createServer(options);
  let store;
  let language;
  try {
    const { api } = await server.ssrLoadModule("/src/lib/api.ts");
    store = await server.ssrLoadModule("/src/lib/store.ts");
    ({ language } = await server.ssrLoadModule("/src/lib/i18n/index.ts"));
    const { default: SettingsView } = await server.ssrLoadModule("/src/lib/components/SettingsView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const old = { ...(await api.getSettings()) };
    delete old.archive;
    store.settings.set(old);
    for (const locale of ["id", "en"]) {
      language.set(locale);
      const { body } = render(SettingsView);
      const checkbox = body.match(/<input[^>]*aria-describedby="archive-settings-hint"[^>]*>/)?.[0];
      assert.ok(checkbox);
      assert.doesNotMatch(checkbox, /\bchecked\b/);
      const age = body.match(/<input[^>]*id="archive-min-age"[^>]*>/)?.[0];
      assert.ok(age);
      assert.match(body, /<label for="archive-min-age">/);
      assert.match(age, /min="1"/);
      assert.match(age, /max="3650"/);
      assert.match(age, /step="1"/);
      assert.match(age, /value="365"/);
      assert.match(body, /DEFLATE/);
      assert.match(body, /Arsip ZIP/);
      if (locale === "id") {
        assert.match(body, /Simpan pengaturan arsip ZIP/);
        assert.match(body, /Satu ZIP per berkas biasa yang tidak kosong/);
        assert.match(body, /hanya setelah isi ZIP diverifikasi/);
        assert.match(body, /masa retensi karantina yang berlaku/);
        assert.match(body, /ruang disk tambahan/);
        assert.match(body, /Kompresi tidak menjamin penghematan/);
        assert.match(body, /Menyimpan tidak memindai atau menerapkan/);
      } else {
        assert.match(body, /Save ZIP archive settings/);
        assert.match(body, /One ZIP per nonempty regular file/);
        assert.match(body, /only after the ZIP contents are verified/);
        assert.match(body, /existing quarantine retention period/);
        assert.match(body, /extra disk space/);
        assert.match(body, /Compression does not guarantee savings/);
        assert.match(body, /Saving does not scan or apply/);
      }
    }
  } finally {
    language?.set("id");
    store?.settings.set(null);
    await server.close();
  }
});

test("disabled archive rows show ZIP destinations and retention in the ordinary paged review", async () => {
  const server = await createServer(options);
  let store;
  let language;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    ({ language } = await server.ssrLoadModule("/src/lib/i18n/index.ts"));
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    store.plan.set(archivePlan());
    for (const locale of ["id", "en"]) {
      language.set(locale);
      const { body } = render(PlanView);
      const checkbox = body.match(/<input[^>]*aria-label="archive-1"[^>]*>/)?.[0];
      assert.ok(checkbox);
      assert.doesNotMatch(checkbox, /\bchecked\b/);
      assert.match(body, /\/fixture\/reports\/annual\.pdf/);
      assert.match(body, /\/fixture\/Arsip ZIP\/reports\/annual\.pdf\.zip/);
      if (locale === "id") {
        assert.match(body, /Buat ZIP/);
        assert.match(body, /tujuan ZIP baru/);
        assert.match(body, /Berkas asli disimpan di karantina selama retensi/);
        assert.match(body, /1 usulan ZIP/);
        assert.match(body, /bukan perkiraan penghematan/);
        assert.match(body, />Arsip<\/button>/);
        assert.match(body, /Halaman tindakan/);
        assert.match(body, /Pilih semua/);
        assert.match(body, /Terapkan rencana/);
      } else {
        assert.match(body, /Create ZIP/);
        assert.match(body, /new ZIP destination/);
        assert.match(body, /Original kept in quarantine during existing retention/);
        assert.match(body, /1 ZIP proposals/);
        assert.match(body, /not estimated savings/);
        assert.match(body, />Archive<\/button>/);
        assert.match(body, /Action pages/);
        assert.match(body, /Select all/);
        assert.match(body, /Apply plan/);
      }
      const controls = [...body.matchAll(/<button\b[^>]*>([\s\S]*?)<\/button>/g)].map((match) => match[1]).join(" ");
      assert.doesNotMatch(controls, /extract|ekstrak/i);
      assert.doesNotMatch(body, /NaN|undefined/);
    }
    const legacy = archivePlan();
    delete legacy.summary.zip_archives;
    delete legacy.summary.archive_bytes;
    store.plan.set(legacy);
    assert.doesNotMatch(render(PlanView).body, /NaN|undefined/);
  } finally {
    language?.set("id");
    store?.plan.set(null);
    await server.close();
  }
});

test("preview counts only selected archive source removals and ZIP destinations", async () => {
  const server = await createServer(options);
  try {
    const { api, actionTarget } = await server.ssrLoadModule("/src/lib/api.ts");
    const { plan } = await api.scanFolder("/fixture", "all");
    plan.actions = [archiveAction()];
    plan.dup_groups = [];
    plan.summary = archivePlan().summary;
    assert.equal(actionTarget(plan.actions[0].action), "/fixture/reports/annual.pdf");
    let preview = await api.previewTree();
    assert.deepEqual(preview.dirs["/fixture/reports"], { files_before: 1, files_after: 1, changed: false });
    assert.equal(preview.dirs["/fixture/Arsip ZIP/reports"], undefined);
    assert.equal((await api.setActionEnabled("archive-1", true)).enabled_actions, 1);
    preview = await api.previewTree();
    assert.deepEqual(preview.dirs["/fixture/reports"], { files_before: 1, files_after: 0, changed: true });
    assert.deepEqual(preview.dirs["/fixture/Arsip ZIP/reports"], { files_before: 0, files_after: 1, changed: true });
    await api.setAllEnabled("archive", false);
    assert.equal((await api.previewTree()).dirs["/fixture/Arsip ZIP/reports"], undefined);
    assert.equal((await api.setAllEnabled("archive", true)).enabled_actions, 1);
    assert.equal((await api.previewTree()).dirs["/fixture/Arsip ZIP/reports"].files_after, 1);
  } finally { await server.close(); }
});

test("existing apply completion keeps undo and partial-failure reporting after archive settings are enabled", async () => {
  const server = await createServer(options);
  let store;
  try {
    const { api } = await server.ssrLoadModule("/src/lib/api.ts");
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: Done } = await server.ssrLoadModule("/src/lib/components/Done.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    await api.saveArchiveSettings({ enabled: true, min_age_days: 365 });
    await api.scanFolder("/fixture", "all");
    const result = await api.applyPlan();
    store.applyResult.set(result);
    const { body } = render(Done);
    assert.match(body, /3 file dipindah/);
    assert.match(body, /2 file dikarantina/);
    assert.match(body, /Urungkan/);
    assert.match(body, /Dilewati: file berubah sejak dipindai/);
    assert.match(body, /skripsi_bab1\.docx/);
  } finally {
    store?.applyResult.set(null);
    await server.close();
  }
});
