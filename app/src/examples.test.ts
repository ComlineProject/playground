/// Every example schema (from the `comline-examples` git dependency) compiles
/// against *this* build of the editor wasm with no error in any file — so a
/// `comline-core` or language server change that breaks one is caught here,
/// not in the playground UI. And every example there is either in the menu or
/// left out on purpose, so a new one isn't missed when the pin moves.

import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { strict as assert } from "node:assert";
import { test } from "node:test";

import { loadExamples, packagedExamples } from "../examples.ts";
import { MENU, NOT_IN_MENU } from "./examples.ts";

const initWasm = (await import("comline-web-kit/editor-wasm")).default;
const { compile_project } = await import("comline-web-kit/editor-wasm");
await initWasm(
  readFileSync(fileURLToPath(import.meta.resolve("comline-web-kit/editor-wasm/bg.wasm"))),
);

test("every example is in the menu, or left out on purpose", () => {
  const listed = [...MENU.map((entry) => entry.id), ...NOT_IN_MENU];
  assert.deepEqual(listed.sort(), packagedExamples().sort());
});

for (const ex of loadExamples()) {
  test(`example "${ex.id}" compiles with no errors`, () => {
    assert.ok(
      ex.files.some((f) => f.name === ex.entry),
      `entry "${ex.entry}" is one of the files`,
    );
    const res = compile_project(
      ex.files.map((f) => ({ path: f.name, source: f.source })),
    ) as { files: { path: string; ok: boolean; diagnostics: { severity?: number; message?: string }[] }[] };
    assert.equal(res.files.length, ex.files.length, "a report per file");
    for (const file of res.files) {
      // LSP severity: 1 is an error.
      const errors = file.diagnostics.filter((d) => d.severity === 1);
      assert.equal(errors.length, 0, `${file.path}: ${JSON.stringify(errors)}`);
      assert.ok(file.ok, `${file.path} builds`);
    }
  });
}
