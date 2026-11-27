import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

const summary = {
  files_found: 50000, duplicate_files: 49999, duplicate_groups: 1,
  bytes_reclaimable: 499990, photos_to_move: 0, installers_archived: 0,
  empty_dirs: 0, total_actions: 49999, enabled_actions: 49999,
};

async function harness(run) {
  const server = await createServer({ root: fileURLToPath(new URL("../", import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false }, appType: "custom" });
  let store;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { render } = await server.ssrLoadModule("svelte/server");
    await run(server, store, render);
  } finally {
    store?.plan.set(null);
    store?.applyResult.set(null);
    await server.close();
  }
}

test("a paged duplicate card identifies its off-page keeper and exposes remaining copies", async () => {
  await harness(async (server, store, render) => {
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const files = [1, 2, 3, 4, 5, 50000].map((n) => ({
      path: `/fixture/${n}.txt`, size: 10, mtime: 100, is_readonly: false, file_id: null,
    }));
    store.plan.set({ root: "/fixture", fingerprints: {}, actions: [], summary,
      catalog: true, action_next: 128,
      dup_groups: [{ id: "dup", hash: "verified", files, keeper: 5, reason: "Keeper",
        reclaimable_bytes: 499990, member_ids: [1, 2, 3, 4, 5, 50000],
        member_count: 50000, member_next: 5, enabled: true }],
    });
    const { body } = render(PlanView);
    const keeper = (body.match(/<div[^>]*class="dup-file[^\"]*"[^>]*>[\s\S]*?<\/div>/g) ?? [])
      .find((row) => row.includes("/fixture/50000.txt"));
    assert.ok(keeper);
    assert.match(keeper, /Dipertahankan/);
    assert.doesNotMatch(keeper, /<button/);
    assert.match(body, /49994 berkas lainnya/);
    assert.match(body, /aria-label="Halaman salinan"/);
    assert.match(body, /aria-label="Halaman tindakan"/);
  });
});

test("a failure beyond the first outcome page remains visible in the completion report", async () => {
  await harness(async (server, store, render) => {
    const { default: Done } = await server.ssrLoadModule("/src/lib/components/Done.svelte");
    const { id } = await server.ssrLoadModule("/src/lib/i18n/id.ts");
    store.applyResult.set({ session_id: "session", outcomes: [{ action_id: "first", path: "/fixture/first", status: "done", note: "" }],
      files_moved: 128, files_quarantined: 0, cancelled: false, outcome_next: 128, not_applied_count: 2 });
    const { body } = render(Done);
    assert.ok(body.includes(`${id.done.notAppliedTitle}: 2`), "global failures must not disappear because the first page succeeded");
    assert.match(body, /Halaman berikutnya/);
  });
});
