import { vitePreprocess } from "@sveltejs/vite-plugin-svelte";

export default {
  // Tap into Vite's TS/TSX pipeline so <script lang="ts"> in Svelte
  // files just works.
  preprocess: vitePreprocess(),
};
