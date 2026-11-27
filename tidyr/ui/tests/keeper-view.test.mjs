import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { createServer } from "vite";

// Exercise the actual compiled component and existing store, not its source text.
test("a keeper beyond the duplicate-card cap retains its badge and identity", async () => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false },
    appType: "custom",
  });
  let store;
  try {
    store = await server.ssrLoadModule("/src/lib/store.ts");
    const { default: PlanView } = await server.ssrLoadModule("/src/lib/components/PlanView.svelte");
    const { render } = await server.ssrLoadModule("svelte/server");
    const files = Array.from({ length: 12 }, (_, index) => ({
      path: `/fixture/copy-${index}.txt`,
      size: 10,
      mtime: 100,
      is_readonly: false,
      file_id: null,
    }));
    store.plan.set({
      root: "/fixture",
      fingerprints: {},
      actions: [],
      dup_groups: [{ id: "group", hash: "verified", files, keeper: 11, reason: "Selected copy", reclaimable_bytes: 110 }],
      summary: {
        files_found: 12, duplicate_files: 11, duplicate_groups: 1,
        bytes_reclaimable: 110, photos_to_move: 0, installers_archived: 0,
        empty_dirs: 0, total_actions: 0, enabled_actions: 0,
      },
    });
    const { body } = render(PlanView);
    const rows = body.match(/<div[^>]*class="dup-file[^\"]*"[^>]*>[\s\S]*?<\/div>/g) ?? [];
    const keeperRow = rows.find((row) => row.includes("/fixture/copy-11.txt"));
    assert.ok(keeperRow, "the selected keeper must remain visible when earlier copies are capped");
    assert.match(keeperRow, /Dipertahankan/, "the badge must identify the actual selected file");
    assert.doesNotMatch(keeperRow, /<button/, "the selected keeper must not be offered as a different member");
    const earlierCopy = rows.find((row) => row.includes("/fixture/copy-0.txt"));
    assert.ok(earlierCopy);
    assert.doesNotMatch(earlierCopy, /Dipertahankan/, "a truncated display index must never acquire the keeper badge");
  } finally {
    store?.plan.set(null);
    await server.close();
  }
});

test("English includes every message key and value shape used by Indonesian", async () => {
  const server = await createServer({
    root: fileURLToPath(new URL("../", import.meta.url)),
    server: { middlewareMode: true, hmr: false, ws: false },
    appType: "custom",
  });
  try {
    const { id } = await server.ssrLoadModule("/src/lib/i18n/id.ts");
    const { en } = await server.ssrLoadModule("/src/lib/i18n/en.ts");
    const shape = (value) => {
      if (Array.isArray(value)) return value.map(shape);
      if (value !== null && typeof value === "object") {
        return Object.fromEntries(Object.keys(value).sort().map((key) => [key, shape(value[key])]));
      }
      return typeof value;
    };
    assert.deepEqual(shape(en), shape(id), "switching languages must not expose missing messages");
  } finally {
    await server.close();
  }
});
