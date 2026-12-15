// The app's own prompt code (src-tauri/src/ai/prompts.rs), built to WebAssembly by
// web/prompt-core. Every word the model reads comes from there; nothing is retyped here.

import { osLine } from './os';
import wasmUrl from '../../prompt-core/target/wasm32-unknown-unknown/release/navisual_prompt_core.wasm?url';

interface Exports {
  memory: WebAssembly.Memory;
  alloc(len: number): number;
  out_ptr(): number;
  system_prompt_out(): number;
  correction_out(): number;
  tool_out(): number;
  turn1_out(t: number, tl: number, o: number, ol: number, l: number, ll: number): number;
  continuation_out(a: number, al: number, b: number, bl: number, c: number, cl: number, o: number, ol: number, d: number, dl: number): number;
}

export interface PromptCore {
  system: string;
  tool: Record<string, unknown>;
  correction: string;
  turn1(task: string): string;
  continuation(line: string, summary: string, task: string): string;
}

// "auto": the reply language follows the task's own words, as the app does when no voice
// language is set.
const VOICE_LANGUAGE = 'auto';

export async function loadPromptCore(): Promise<PromptCore> {
  const [bytes, os] = await Promise.all([fetch(wasmUrl).then((r) => r.arrayBuffer()), osLine()]);
  const w = (await WebAssembly.instantiate(bytes, {})).instance.exports as unknown as Exports;
  const enc = new TextEncoder();
  const dec = new TextDecoder();
  // The module takes ownership of what `put` writes and frees it.
  const put = (s: string): [number, number] => {
    const b = enc.encode(s);
    const p = w.alloc(b.length);
    new Uint8Array(w.memory.buffer, p, b.length).set(b);
    return [p, b.length];
  };
  const take = (n: number) => dec.decode(new Uint8Array(w.memory.buffer, w.out_ptr(), n).slice());
  return {
    system: take(w.system_prompt_out()),
    tool: JSON.parse(take(w.tool_out())),
    correction: take(w.correction_out()),
    turn1: (task) => take(w.turn1_out(...put(task), ...put(os), ...put(VOICE_LANGUAGE))),
    continuation: (line, summary, task) =>
      take(w.continuation_out(...put(line), ...put(summary), ...put(task), ...put(os), ...put(VOICE_LANGUAGE))),
  };
}
