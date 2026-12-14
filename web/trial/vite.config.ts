// The web trial's build: `npm run build:trial` (build.mjs) builds the prompt core to WebAssembly,
// then this. Relative paths (`base: './'`), so the same files work under /try/ and /zh/try/.
import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { fileURLToPath } from 'node:url';

const here = fileURLToPath(new URL('.', import.meta.url));

export default defineConfig({
  root: here,
  base: './',
  plugins: [svelte({ configFile: false })],
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    // Document Picture-in-Picture is Chrome/Edge 116+; nothing older can run the trial anyway.
    target: 'es2022',
  },
  server: { host: '127.0.0.1', port: 8766, strictPort: true },
});
