/// The Examples menu, read from the packages `comline-examples` installs. It
/// runs in Node: the site gets the result as `virtual:examples`, through the
/// Vite plugin, and the tests call `loadExamples` themselves.

import { existsSync, readdirSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join } from "node:path";
import type { Plugin } from "vite";

import { MENU, type Example } from "./src/examples.ts";

const root = dirname(createRequire(import.meta.url).resolve("comline-examples/package.json"));

/** The id of every example the dependency has, in the menu or not. */
export function packagedExamples(): string[] {
  return readdirSync(root).filter((id) => existsSync(join(root, id, "meta.json")));
}

/** The menu's examples, in its order. */
export function loadExamples(): Example[] {
  const packaged = packagedExamples();

  return MENU.map(({ id, hint }) => {
    if (!packaged.includes(id)) {
      throw new Error(`the Examples menu lists "${id}", which comline-examples (${root}) doesn't have`);
    }

    const meta = JSON.parse(readFileSync(join(root, id, "meta.json"), "utf8")) as {
      title: string;
      description: string;
      entry: string;
    };
    const src = join(root, id, "package", "src");
    const files = readdirSync(src, { recursive: true, encoding: "utf8" })
      .map((path) => path.replaceAll("\\", "/"))
      .filter((path) => path.endsWith(".ids"))
      .sort((a, b) => Number(b === meta.entry) - Number(a === meta.entry) || a.localeCompare(b))
      .map((name) => ({ name, source: readFileSync(join(src, name), "utf8") }));

    if (files[0]?.name !== meta.entry) {
      throw new Error(`example "${id}": its entry "${meta.entry}" isn't in package/src`);
    }

    const blurb = hint ? `${meta.description} ${hint}` : meta.description;
    return { id, title: meta.title, blurb, entry: meta.entry, files };
  });
}

/** Serves `loadExamples()` to the site as `virtual:examples`. */
export function examplesPlugin(): Plugin {
  const id = "virtual:examples";
  const resolved = `\0${id}`;

  return {
    name: "comline-examples",
    resolveId: (source) => (source === id ? resolved : undefined),
    load: (source) =>
      source === resolved ? `export default ${JSON.stringify(loadExamples())};` : undefined,
  };
}
