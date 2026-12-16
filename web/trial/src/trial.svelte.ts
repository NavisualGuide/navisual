// The trial's state and its flow, shared by the page (App.svelte) and the floating window
// (Pip.svelte, mounted into the Document Picture-in-Picture window). No Autopilot (founder,
// 2026-12-13): every step waits for the user to move on.

import { mount, unmount } from 'svelte';
import Pip from './Pip.svelte';
import { loadPromptCore, type Memory, type PromptCore, type Turn } from './prompt';
import { ask, logRequest, RelayError, verify, type Answer, type Step, type TrialKind } from './relay';
import { capture, freshFrame, say, shareScreen, stopSpeaking } from './screen';
import { t, type Key } from './i18n';
import { TRIAL_STEPS } from './config';

type Phase = 'start' | 'running' | 'ended';

/**
 * A task handed over by the home page's box (`/try/#task=...`). In the fragment, not the query, so
 * what someone typed never reaches the web server's logs; it is sent only as a typed task is, once
 * they press Start.
 */
function handedTask(): string {
  const m = /(?:^#|&)task=([^&]*)/.exec(location.hash);
  if (!m) return '';
  try {
    return decodeURIComponent(m[1].replace(/\+/g, ' ')).trim().slice(0, 500);
  } catch {
    return '';
  }
}

export const trial = $state({
  phase: 'start' as Phase,
  /** The floating window is open. */
  pipOpen: false,
  /** A screen is being shared. */
  sharing: false,
  /** What is shared, as the browser says: 'monitor', 'window' or 'browser' (a tab). */
  surface: 'monitor' as string,
  /** Steps this browser has left, as the relay last said. */
  remaining: TRIAL_STEPS as number,
  busy: false,
  /** The task under way, as typed; empty when there is none (a new task's words start one). */
  task: '',
  /** What the AI calls the task (its `goal`), restated on every later turn as the app does. */
  goal: '',
  /** The window's text box. Here, not in the window, so a task the page runs can clear it. */
  draft: handedTask(),
  /** The home page's task, run as the first step once the screen is shared. */
  pending: handedTask(),
  steps: [] as Step[],
  idx: 0,
  summary: '',
  needsInput: false,
  /** A line under the step: an error or a hint, already in the page's language. */
  notice: '',
  /** The JPEG the model got for the last request, as a data URL: the window can show it whole. */
  shot: '',
  /** Bumped on every new step so the window redraws its zoom picture. */
  shown: 0,
  /** Start found this browser cannot do it after all (no floating window, or no screen share):
   * the page then shows the browsers that can, as for one turned away at once. */
  unsupported: false,
});

let core: PromptCore | null = null;
let corePromise: Promise<PromptCore> | null = null;
let stream: MediaStream | null = null;
let pipWin: Window | null = null;
let pipApp: Record<string, unknown> | null = null;
let sessionId = '';
let lastFrame: HTMLCanvasElement | null = null;

/** Kept notes held at most, as the app holds them (session.rs MAX_KEPT_NOTES). */
const MAX_KEPT_NOTES = 15;
const emptyMemory = (): Memory => ({ kept: [], plan: [], done: 0, conversation: [], rejected: [] });
/** The session's memory, as the app's `Session` holds it; prompt-core words it on every turn. */
let memory: Memory = emptyMemory();

const video = document.createElement('video');
video.muted = true;

export const frame = () => lastFrame;
export const shotUrl = () => trial.shot;
export const currentStep = (): Step | undefined => trial.steps[trial.idx];

export function supported(): boolean {
  // A browser built into another app (Electron: VS Code's, seen 2026-12-15) can have both and use
  // neither: its screen share fails unless the app wires it up, which none we know of does.
  if (/\bElectron\//.test(navigator.userAgent)) return false;
  return 'documentPictureInPicture' in window && !!navigator.mediaDevices?.getDisplayMedia;
}

export function preload() {
  corePromise ??= loadPromptCore().then((c) => (core = c));
  return corePromise;
}

/**
 * Start, on the user's click. The window and the share prompt are opened at once, while the click
 * still counts as a user gesture (both need one; measured 2026-12-13: one click opens both). The
 * robot check and the anonymous sign-in run beside them, needing no gesture.
 */
export async function start(turnstileToken: string | null): Promise<void> {
  const checked = verify(turnstileToken)
    .then((left) => {
      trial.remaining = left;
      if (left <= 0) end();
    })
    .catch((e) => {
      trial.notice = errorText(e);
      if (e instanceof RelayError && e.code === 'web_trial_exhausted') end();
    });
  if (!(await openWindow())) {
    trial.unsupported = true;
    return;
  }
  await share();
  if (trial.unsupported) {
    pipWin?.close();
    return;
  }
  trial.phase = trial.phase === 'ended' ? 'ended' : 'running';
  guardTab();
  await checked;
  await preload();
  // The home page's task goes at once: the visitor already said what they want to do.
  const handed = trial.pending;
  trial.pending = '';
  // The page has just switched from its start card: let the shared screen show that first.
  if (handed && trial.sharing && trial.phase === 'running') {
    await freshFrame(video);
    await go(handed);
  }
}

export async function openWindow(): Promise<boolean> {
  if (pipWin && !pipWin.closed) return true;
  const dpip = (window as unknown as { documentPictureInPicture: { requestWindow(o: object): Promise<Window> } })
    .documentPictureInPicture;
  try {
    pipWin = await dpip.requestWindow({ width: 380, height: 620 });
  } catch {
    return false;
  }
  copyStyles(pipWin.document);
  pipWin.document.title = t('pageTitle');
  pipWin.document.documentElement.lang = document.documentElement.lang;
  pipWin.document.body.className = 'pip';
  pipApp = mount(Pip, { target: pipWin.document.body });
  trial.pipOpen = true;
  pipWin.addEventListener('pagehide', () => {
    if (pipApp) unmount(pipApp);
    pipApp = null;
    pipWin = null;
    trial.pipOpen = false;
    stopSpeaking();
  });
  return true;
}

/**
 * The page's stylesheets, copied into the floating window, which starts with none. A linked
 * sheet goes across as a link, not as its text: its font files are named relative to the sheet
 * (assets/), and copied text would look for them beside the page instead.
 */
function copyStyles(doc: Document) {
  for (const sheet of Array.from(document.styleSheets)) {
    if (sheet.href) {
      const link = doc.createElement('link');
      link.rel = 'stylesheet';
      link.href = sheet.href;
      doc.head.append(link);
      continue;
    }
    try {
      const style = doc.createElement('style');
      style.textContent = Array.from(sheet.cssRules, (r) => r.cssText).join('\n');
      doc.head.append(style);
    } catch {
      /* a sheet we cannot read is one we did not write */
    }
  }
}

export async function share(): Promise<boolean> {
  if (stream) return true;
  try {
    // A window or a tab is allowed (founder, 2026-12-14, after first refusing one): its picture
    // leaves out the menus and lists that open from it (Word's Styles gallery, seen live), so the
    // window says so for as long as it lasts and offers the entire screen instead.
    const s = await shareScreen(video);
    stream = s.stream;
    trial.surface = s.surface;
  } catch (e) {
    // NotAllowedError is a choice: the picker cancelled, or permission refused. Anything else
    // (NotSupportedError, a TypeError) is a browser that cannot share at all.
    const name = e instanceof Error ? e.name : '';
    if (name && name !== 'NotAllowedError' && name !== 'AbortError') {
      console.warn('[trial] screen share unavailable:', name);
      trial.unsupported = true;
      trial.notice = t('shareUnsupported');
      return false;
    }
    trial.notice = t('shareFailed');
    return false;
  }
  trial.sharing = true;
  trial.notice = '';
  stream.getVideoTracks()[0].addEventListener('ended', () => {
    stream = null;
    trial.sharing = false;
    trial.notice = t('shareStopped');
  });
  return true;
}

/** Stop sharing from our own button: the browser's bar can be hidden, and then it is hard to find.
 * A track stopped by the page fires no 'ended', so the state is set here. */
export function stopSharing() {
  stream?.getTracks().forEach((tr) => tr.stop());
  stream = null;
  video.srcObject = null;
  trial.sharing = false;
  trial.notice = t('shareStopped');
}

/** Only a window or tab is shared: share again, on the user's click, so the screen can be picked.
 * The old share is kept until the new one is chosen, so a cancelled picker leaves things as they
 * were. */
export async function shareWholeScreen() {
  const old = stream;
  stream = null;
  if (await share()) {
    old?.getTracks().forEach((tr) => tr.stop());
  } else {
    // Cancelled: the old share goes on (the picker threw before the video changed source).
    stream = old;
    trial.sharing = !!old;
    if (old) trial.notice = '';
  }
}

/** The window's box sent: words that continue the task under way, or start one (App.svelte
 * `guide`: a reply while guiding keeps the session; from idle it is a new task). */
export async function submit(text: string) {
  text = text.trim();
  if (!text || trial.busy) return;
  trial.draft = '';
  if (trial.task) await reply(text);
  else await go(text);
}

/** ＋ New task: the task under way and everything remembered about it are dropped. */
export function newTask() {
  if (trial.busy) return;
  stopSpeaking();
  trial.task = '';
  trial.goal = '';
  trial.summary = '';
  trial.steps = [];
  trial.idx = 0;
  trial.needsInput = false;
  trial.notice = '';
  trial.shown++;
  memory = emptyMemory();
}

/** A new task. */
export async function go(task: string) {
  task = task.trim();
  if (!task || trial.busy) return;
  trial.draft = '';
  trial.task = task;
  trial.goal = task;
  trial.summary = '';
  memory = emptyMemory();
  sessionId = crypto.randomUUID();
  const c = await preload();
  await run(c.turn1(task), 'task', { role: 'user', content: task, pinned: true });
}

/** → Next: the next step of this answer, or a new request once a checkpoint is done. */
export async function next() {
  const cur = currentStep();
  if (trial.busy) return;
  if (cur && !cur.checkpoint && trial.idx + 1 < trial.steps.length) {
    trial.idx++;
    show();
    return;
  }
  const c = await preload();
  // The user moved on: what they rejected on the last screen no longer applies (lib.rs).
  memory.rejected = [];
  // Worded exactly as the app's panel words it (App.svelte, the Next completion).
  const line = `[User completed: "${cur?.instruction ?? ''}"]`;
  await run(c.continuation(line, trial.summary, trial.goal, memory), 'next', { role: 'user', content: line, pinned: false });
}

/** ✗ Wrong: the app's own correction text, with the steps already rejected on this screen. */
export async function wrong() {
  if (trial.busy) return;
  const cur = currentStep();
  if (cur) memory.rejected.push({ instruction: cur.instruction, target: cur.target_text ?? '' });
  const c = await preload();
  // The turn keeps the correction's own text, as the app's does (lib.rs `send_correction`).
  const turn = { role: 'correction' as const, content: c.correctionText(memory), pinned: false };
  await run(c.wrong(trial.goal, memory), 'wrong', turn, trial.summary);
}

/** Words typed while a task is under way: an answer to the AI's question, or a follow-up. */
export async function reply(text: string) {
  text = text.trim();
  if (!text || trial.busy) return;
  const c = await preload();
  await run(c.reply(text, trial.goal, memory), 'reply', { role: 'user', content: text, pinned: true }, trial.summary);
}

async function run(userText: string, kind: TrialKind, turn: Turn, context = '') {
  if (trial.remaining <= 0) {
    end();
    return;
  }
  if (!stream && !(await share())) return;
  trial.busy = true;
  trial.notice = '';
  stopSpeaking();
  try {
    const shot = capture(video, pipWin);
    lastFrame = shot.frame;
    trial.shot = `data:image/jpeg;base64,${shot.jpegBase64}`;
    const a = await ask(core!, userText, shot.jpegBase64, kind, trial.surface, core!.history(memory), context);
    if (a.remaining !== null) trial.remaining = a.remaining;
    trial.summary = a.state_summary ?? trial.summary;
    remember(a, turn);
    trial.steps = a.steps;
    trial.idx = 0;
    trial.needsInput = a.needs_input === true;
    if (kind === 'task') logRequest(trial.task, a.model, a.steps[0]?.target_text, sessionId);
    if (!a.steps.length) trial.notice = t('noSteps');
    show();
  } catch (e) {
    trial.notice = errorText(e);
    if (e instanceof RelayError && e.code === 'web_trial_exhausted') end();
  } finally {
    trial.busy = false;
  }
}

/** What the app keeps from an answer (lib.rs, after each answer): the user's turn, the facts to
 * keep numbered with it, the route and how far along it is, the goal, then the answer's
 * instructions as the assistant's turn. */
function remember(a: Answer, turn: Turn) {
  memory.conversation.push(turn);
  const userTurns = memory.conversation.filter((t) => t.role !== 'assistant').length;
  const norm = (s: string) => s.split(/\s+/).filter(Boolean).join(' ').toLowerCase();
  for (const k of a.keep) {
    const text = k.trim();
    if (!text || memory.kept.some((m) => norm(m.text) === norm(text))) continue;
    memory.kept.push({ turn: userTurns, text });
  }
  memory.kept = memory.kept.slice(-MAX_KEPT_NOTES);
  if (a.plan_outline.length) memory.plan = a.plan_outline;
  if (a.plan_completed_count !== undefined) memory.done = a.plan_completed_count;
  memory.done = Math.max(0, Math.min(memory.done, memory.plan.length));
  if (a.goal?.trim()) trial.goal = a.goal.trim();
  memory.conversation.push({ role: 'assistant', content: a.steps.map((s) => s.instruction).join('\n'), pinned: false });
}

/**
 * The trial's tab stays open while it guides: leaving it closes the floating window and ends the
 * trial. A step once had the user type an address into this tab's own address bar (2026-12-15);
 * the model is now told not to ([Web trial], prompts.rs), and the browser asks before the tab goes.
 */
let guarded = false;
function guardTab() {
  if (guarded) return;
  guarded = true;
  window.addEventListener('beforeunload', (e) => {
    if (trial.phase !== 'running' || !trial.pipOpen || !trial.task) return;
    e.preventDefault();
    e.returnValue = '';
  });
}

function show() {
  trial.shown++;
  const s = currentStep();
  if (s) say(s.instruction);
}

/** Out of steps: the window says so, and the page shows the comparison and the download. */
function end() {
  trial.remaining = 0;
  trial.phase = 'ended';
}

export function speakAgain() {
  const s = currentStep();
  if (s) say(s.instruction);
}

function errorText(e: unknown): string {
  if (e instanceof RelayError) {
    const map: Record<string, Key> = {
      web_trial_exhausted: 'errExhausted',
      web_trial_busy: 'errBusy',
      web_trial_unavailable: 'errUnavailable',
      web_trial_off: 'errOff',
      web_trial_verify: 'errVerify',
      no_step: 'noSteps',
    };
    const key = map[e.code];
    if (key) return t(key, { n: TRIAL_STEPS });
    return t('errOther', { msg: e.message });
  }
  return t('errOther', { msg: e instanceof Error ? e.message : String(e) });
}
