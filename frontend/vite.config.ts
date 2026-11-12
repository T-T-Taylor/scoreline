import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";

// Scoreline is now a web app: the Svelte dev server talks to the
// `api` binary (crates/service) through a `/api` proxy — same-origin,
// so the session cookie flows naturally. `npm run build` produces a
// static app the API serves when SCORELINE_STATIC_DIR points at `dist`.
export default defineConfig({
  plugins: [svelte()],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
    proxy: {
      "/api": {
        target: "http://localhost:8080",
        changeOrigin: true,
      },
    },
  },
  build: {
    target: "esnext",
  },
});