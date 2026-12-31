import { defineConfig } from "vite";

import { examplesPlugin } from "./examples.ts";

export default defineConfig({
  // Relative so the build works at any path — GitHub Pages serves it under
  // /<repo>/.
  base: "./",
  plugins: [examplesPlugin()],
  build: {
    target: "es2022",
    outDir: "dist",
  },
  worker: {
    format: "es",
  },
});
