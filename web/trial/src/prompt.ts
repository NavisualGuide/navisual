// The app's own prompt code (src-tauri/src/ai/prompts.rs), built to WebAssembly by
// web/prompt-core. Every word the model reads comes from there; nothing is retyped here.

import { osLine } from './os';
import wasmUrl from '../../prompt-core/target/wasm32-unknown-unknown/release/navisual_prompt_core.wasm?url';

interface Exports {
  memory: WebAssembly.Memory;
  alloc(len: number): number;
  out_ptr(): number;
  system_prompt_out(): number;
  tool_out(): number;
  turn1_out(t: number, tl: number, o: number, ol: number, l: number, ll: number): number;
  continuation_out(a: number, al: number, b: number, bl: number, c: number, cl: number, o: number, ol: number, d: number, dl: number, m: number, ml: number): number;
  reply_out(a: number, al: number, b: number, bl: number, o: number, ol: number, d: number, dl: number, m: number, ml: number): number;
  wrong_out(b: number, bl: number, o: number, ol: number, d: number, dl: number, m: number, ml: number): number;
  history_out(m: number, ml: number): number;
  correction_text_out(m: number, ml: number): number;
}

/** One turn of the conversation, as the app's `Session` keeps it. */
export interface Turn {
  role: 'user' | 'correction' | 'assistant';
  content: string;
  /** The user's own words (the task, a typed reply): kept in the window however old. */
  pinned: boolean;
}

/** An earlier turn as it goes to the model, ahead of this turn's message. */
export interface HistoryMessage {
  role: 'user' | 'assistant';
  content: string;
}

/**
 * What the app's `Session` holds for the memory blocks it adds to every later turn (lib.rs
 * `with_session_memory`): the facts the model kept, its planned route, the user-side turns so far,
 * and the steps marked Wrong on this screen. prompt-core words them; the page only keeps them.
 */
export interface Memory {
  kept: { turn: number; text: string }[];
  plan: string[];
  done: number;
  conversation: Turn[];
  rejected: { instruction: string; target: string }[];
}

export interface PromptCore {
  system: string;
  tool: Record<string, unknown>;
  turn1(task: string): string;
  /** A Next: the summary rides in the text, as the app's continuation turn has it. */
  continuation(line: string, summary: string, goal: string, memory: Memory): string;
  /** A typed reply mid-task; the summary goes beside it as [Context]. */
  reply(text: string, goal: string, memory: Memory): string;
  /** A Wrong; the summary goes beside it as [Context]. */
  wrong(goal: string, memory: Memory): string;
  /** The earlier turns the app would send as messages (its conversation window). */
  history(memory: Memory): HistoryMessage[];
  /** What a Wrong turn keeps as its own text: the correction and the steps rejected. */
  correctionText(memory: Memory): string;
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
    turn1: (task) => take(w.turn1_out(...put(task), ...put(os), ...put(VOICE_LANGUAGE))),
    continuation: (line, summary, goal, memory) =>
      take(w.continuation_out(...put(line), ...put(summary), ...put(goal), ...put(os), ...put(VOICE_LANGUAGE), ...put(JSON.stringify(memory)))),
    reply: (text, goal, memory) =>
      take(w.reply_out(...put(text), ...put(goal), ...put(os), ...put(VOICE_LANGUAGE), ...put(JSON.stringify(memory)))),
    history: (memory) => JSON.parse(take(w.history_out(...put(JSON.stringify(memory))))),
    correctionText: (memory) => take(w.correction_text_out(...put(JSON.stringify(memory)))),
    wrong: (goal, memory) =>
      take(w.wrong_out(...put(goal), ...put(os), ...put(VOICE_LANGUAGE), ...put(JSON.stringify(memory)))),
  };
}
