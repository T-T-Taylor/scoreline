import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";

// Tauri conventions: fixed dev port (src-tauri's tauri.conf.json points
// its devUrl here), no vite's own console clearing, modern JS target
// (the webview is evergreen).
export default defineConfig({
  plugins: [svelte()],
  clearScreen: false,
  server: {
    port: 5173,
    strictPort: true,
  },
  build: {
    target: "esnext",
  },
});
