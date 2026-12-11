import babel from "@rolldown/plugin-babel";
import tailwindcss from "@tailwindcss/vite";
import react, { reactCompilerPreset } from "@vitejs/plugin-react";
import { readFileSync, readdirSync } from "node:fs";
import path from "path";
import { type PluginOption, type UserConfig } from "vite";
import { configDefaults, defineConfig } from "vitest/config";
import Inspect from "vite-plugin-inspect";
import { createDevWatchIgnore } from "./scripts/dev-watch.mjs";

const host = process.env.TAURI_DEV_HOST;

// Bundle/treemap analysis is opt-in: `ANALYZE=true npm run build` emits stats.html.
const analyze = process.env.ANALYZE === "true";

// Module-graph inspector is opt-in via `npm run dev:inspect`; keeps plain
// `npm run dev` from paying its transform-tracking overhead on every run.
const inspectGraph = process.env.INSPECT === "true";

// Node's own test runner and Vitest both discover *.test.mjs in scripts/.
// Only exclude genuine node:test files from Vitest; the adjacent Vitest
// *.test.mjs suites must remain discovered. CI separately executes EVERY
// node:test script through scripts/run-node-script-tests.mjs.
function nodeNativeScriptSuites(dir = path.resolve(__dirname, "scripts")): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) return nodeNativeScriptSuites(full);
    if (!entry.isFile() || !entry.name.endsWith(".test.mjs")) return [];
    if (!readFileSync(full, "utf8").includes("node:test")) return [];
    return [path.relative(__dirname, full).replaceAll("\\", "/")];
  });
}

// https://vite.dev/config/
export default defineConfig(async ({ mode }): Promise<UserConfig> => ({
  test: {
    // Exclude only actual node:test suites, not all scripts/*.test.mjs.
    exclude: [
      ...configDefaults.exclude,
      // Cargo's target directory contains archived source checkouts and test
      // evidence from earlier acceptance runs. Those copies are not the live
      // frontend suite and can execute stale tests against today's workspace.
      "**/src-tauri/target/**",
      // The root outputs/ directory is operator-owned generated evidence and
      // external worktree material, not checked-in application test source.
      "outputs/**",
      ...nodeNativeScriptSuites(),
    ],
  },
  plugins: [
    babel({
      presets: [reactCompilerPreset({ target: "19" })],
    }),
    react(),
    tailwindcss(),
    // Module-graph inspector at /__inspect (who-imports-what, per-plugin
    // transforms). Opt-in via `npm run dev:inspect`, never in a production build.
    ...(mode === "development" && inspectGraph
      ? [Inspect() as PluginOption]
      : []),
    ...(analyze
      ? [
          (await import("rollup-plugin-visualizer")).visualizer({
            filename: "stats.html",
            template: "treemap",
            gzipSize: true,
            brotliSize: true,
            open: true,
          }) as PluginOption,
        ]
      : []),
  ],
  resolve: {
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
  build: {
    target:
      process.env.TAURI_ENV_PLATFORM === "windows" ? "chrome120" : "es2022",
    chunkSizeWarningLimit: 1500,
    rolldownOptions: {
      input: {
        main: path.resolve(__dirname, "index.html"),
        settings: path.resolve(__dirname, "settings.html"),
      },
      // Oxc drops `debugger` by default. These calls return undefined, so
      // marking them pure lets DCE strip them from production builds.
      treeshake: {
        manualPureFunctions: [
          "console.debug",
          "console.info",
          "console.trace",
        ],
      },
      output: {
        manualChunks(id: string) {
          // Vite's __vitePreload helper is a virtual module. Left to Rollup it
          // gets hoisted into whichever chunk it happens to land in (observed:
          // the 480kB streamdown chunk), and since every lazy importer pulls the
          // helper, that heavy chunk gets dragged into the eager startup graph.
          // Pin it to the always-eager react chunk so it costs nothing extra.
          if (id.includes("vite/preload-helper") || id.includes("/vite/dist/"))
            return "react";

          if (!id.includes("node_modules")) {
            // These attachment UI modules are reached by the same on-demand
            // ChipsRow boundary. Packing their shared code together reduces
            // per-file gzip overhead without eagerly loading archive controls.
            // Do not include attachment normalization or native policy modules.
            const sourceId = id.replaceAll("\\", "/");
            if (
              /\/src\/modules\/ai\/(?:components\/(?:ChipsRow|ArchiveAttachmentChip|AttachmentDetailsPopover)\.tsx|lib\/attachmentPresentation\.ts)$/.test(
                sourceId,
              )
            )
              return "attachment-chips";
            return null;
          }

          // Ubiquitous styling utils used by `cn()` on nearly every eager
          // component. Left unassigned, Rollup absorbs them into whichever
          // feature chunk claims them first (observed: streamdown), dragging
          // that heavy chunk into the eager graph. Pin them to react (eager).
          if (
            id.includes("/clsx/") ||
            id.includes("/tailwind-merge/") ||
            id.includes("/class-variance-authority/")
          )
            return "react";

          // Each AI provider SDK in its own chunk so unused providers
          // don't bloat the initial load (lazy-imported in agent.ts).
          if (id.includes("@ai-sdk/anthropic")) return "ai-anthropic";
          if (id.includes("@ai-sdk/google")) return "ai-google";
          if (id.includes("@ai-sdk/openai-compatible"))
            return "ai-openai-compat";
          if (id.includes("@ai-sdk/openai")) return "ai-openai";
          if (id.includes("@ai-sdk/cerebras")) return "ai-cerebras";
          if (id.includes("@ai-sdk/groq")) return "ai-groq";
          if (id.includes("@ai-sdk/xai")) return "ai-xai";
          if (id.includes("@ai-sdk/")) return "ai-sdk-shared";

          if (id.includes("/xterm/") || id.includes("@xterm/")) return "xterm";
          // Lang packs and legacy modes are dynamically imported by
          // languageResolver; give each its own named chunk so they load on
          // demand instead of being glued into the codemirror core chunk.
          // (bundle audit, issue #551)
          {
            const m = id.match(/@codemirror\/lang-([\w-]+)/);
            if (m) return `cm-lang-${m[1]}`;
          }
          {
            const m = id.match(/@codemirror\/legacy-modes\/mode\/([\w-]+)/);
            if (m) return `cm-legacy-${m[1]}`;
          }
          if (
            id.includes("@codemirror/") ||
            id.includes("@uiw/codemirror") ||
            id.includes("@replit/codemirror")
          )
            return "codemirror";
          if (id.includes("/streamdown/") || id.includes("@streamdown/"))
            return "streamdown";
          if (
            id.includes("/react-dom/") ||
            id.includes("/react/") ||
            id.includes("/scheduler/")
          )
            return "react";
          // React already statically imports the Radix chunk in the emitted
          // production graph. Co-locate these eager dependencies so gzip can
          // share its dictionary across them without changing lazy boundaries.
          // Measured with gzip9 per emitted JS file: -1,610 B total and
          // -747 B against the startup size-limit patterns (TF4 audit).
          if (id.includes("@radix-ui/") || id.includes("/radix-ui/"))
            return "react";

          return null;
        },
      },
    },
  },
  clearScreen: false,
  server: {
    port: 1420,
    strictPort: true,
    host: host || false,
    hmr: host
      ? {
          protocol: "ws",
          host,
          port: 1421,
        }
      : undefined,
    watch: {
      ignored: ["**/src-tauri/**", createDevWatchIgnore(__dirname)],
    },
  },
}));
