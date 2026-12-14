// npm run build:trial -- builds web/prompt-core (the app's prompts.rs) to WebAssembly, then the
// page with Vite into web/trial/dist. Copy dist/ to the site's try/ and zh/try/ folders.
import { execSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../..', import.meta.url));
const run = (cmd, cwd) => execSync(cmd, { cwd, stdio: 'inherit' });

run('cargo build --release --target wasm32-unknown-unknown', `${root}web/prompt-core`);
run('npx vite build --config web/trial/vite.config.ts', root);
