// Talking to our server: an anonymous Supabase session, the relay's web-trial path
// (navisual-internal supabase/functions/relay/webtrial.ts), and the one feedback row per typed
// task that the app also writes (kind 'request').

import { APP_VERSION, PUBLISHABLE_KEY, SUPABASE_URL } from './config';
import type { HistoryMessage, PromptCore } from './prompt';

interface Session {
  access_token: string;
  refresh_token: string;
  expires_at: number;
  user?: { id?: string; email?: string; is_anonymous?: boolean };
}

const SESSION_KEY = 'navisual_trial_session';

/** The anonymous user this browser is, kept in localStorage; renewed when it is about to expire. */
async function session(): Promise<Session> {
  let s: Session | null = null;
  try {
    s = JSON.parse(localStorage.getItem(SESSION_KEY) || 'null');
  } catch {
    s = null;
  }
  if (s && s.expires_at * 1000 > Date.now() + 60_000) return s;
  const refresh = s?.refresh_token;
  const r = await fetch(
    SUPABASE_URL + (refresh ? '/auth/v1/token?grant_type=refresh_token' : '/auth/v1/signup'),
    {
      method: 'POST',
      headers: { apikey: PUBLISHABLE_KEY, 'Content-Type': 'application/json' },
      body: JSON.stringify(refresh ? { refresh_token: refresh } : { data: {} }),
    },
  );
  if (!r.ok) {
    localStorage.removeItem(SESSION_KEY);
    // A refresh that failed (revoked, expired): start over as a new anonymous user once.
    if (refresh) return session();
    throw new RelayError('signin', r.status);
  }
  s = (await r.json()) as Session;
  localStorage.setItem(SESSION_KEY, JSON.stringify(s));
  return s;
}

/** A refusal the page has words for (i18n err* keys), or anything else. */
export class RelayError extends Error {
  constructor(
    public code: string,
    public status: number,
    public remaining: number | null = null,
  ) {
    super(`${code} (${status})`);
  }
}

async function post(body: unknown, extra: Record<string, string> = {}, keepalive = false): Promise<Response> {
  const s = await session();
  return fetch(`${SUPABASE_URL}/functions/v1/relay`, {
    method: 'POST',
    keepalive,
    headers: {
      Authorization: `Bearer ${s.access_token}`,
      'Content-Type': 'application/json',
      'X-App-Version': APP_VERSION,
      ...extra,
    },
    body: JSON.stringify(body),
  });
}

async function refusal(r: Response): Promise<RelayError> {
  let code = 'http';
  let remaining: number | null = null;
  try {
    const b = await r.json();
    if (typeof b?.error === 'string') code = b.error;
    if (typeof b?.trial_remaining === 'number') remaining = b.trial_remaining;
  } catch {
    // not JSON: keep 'http'
  }
  return new RelayError(code, r.status, remaining);
}

/** Start: the robot check while its token is fresh, and how many steps this browser has left. */
export async function verify(turnstileToken: string | null): Promise<number> {
  const r = await post({ verify_only: true }, turnstileToken ? { 'X-Turnstile-Token': turnstileToken } : {});
  if (!r.ok) throw await refusal(r);
  const b = await r.json();
  return typeof b.trial_remaining === 'number' ? b.trial_remaining : 0;
}

export interface Step {
  instruction: string;
  target_text?: string;
  target_bbox?: number[];
  checkpoint?: boolean;
  clipboard?: string;
}

export interface Answer {
  steps: Step[];
  state_summary?: string;
  needs_input?: boolean;
  /** The session-memory fields the app reads back (lib.rs, after each answer). */
  keep: string[];
  plan_outline: string[];
  plan_completed_count?: number;
  goal?: string;
  model: string;
  remaining: number | null;
}

/** What a step request was, for the relay's phase-2 counts (webtrial.ts trialKind). */
export type TrialKind = 'task' | 'next' | 'wrong' | 'reply';

/**
 * A download link was clicked (phase 2's third number). Only a browser that pressed Start has a
 * user to count it under; one that did not is not signed in just for this. `keepalive` lets the
 * request finish while the link opens. Best effort.
 */
export function downloadClick(where: 'start' | 'window' | 'ended') {
  if (!localStorage.getItem(SESSION_KEY)) return;
  post({ download_click: true, where }, {}, true).catch(() => {});
}

/** One step request: the app's system prompt and tool, this turn's text, one screenshot. */
/** What the step's picture was of (the share's displaySurface): the relay counts how many share
 * only a window or a tab, whose pictures leave out the menus they open. */
/** `history`: the earlier turns, as messages between the system prompt and this turn's, as
 * managed.rs `build_messages` puts them. `context`: the state summary, sent as the app sends it
 * beside a typed reply or a Wrong (a `[Context]` part before the picture). */
export async function ask(
  core: PromptCore,
  userText: string,
  jpegBase64: string,
  kind: TrialKind,
  surface: string,
  history: HistoryMessage[] = [],
  context = '',
): Promise<Answer> {
  const r = await post({
    model: 'managed',
    tier: 'speed',
    max_tokens: 1024,
    messages: [
      { role: 'system', content: core.system },
      ...history,
      {
        role: 'user',
        content: [
          ...(context ? [{ type: 'text', text: `[Context] ${context}` }] : []),
          { type: 'image_url', image_url: { url: `data:image/jpeg;base64,${jpegBase64}` } },
          { type: 'text', text: userText },
        ],
      },
    ],
    tools: [core.tool],
    tool_choice: { type: 'function', function: { name: 'navigate_step' } },
  }, { 'X-Trial-Kind': kind, 'X-Trial-Surface': surface });
  if (!r.ok) throw await refusal(r);
  const left = r.headers.get('X-Trial-Remaining');
  const model = r.headers.get('X-Model-Used') ?? '';
  const body = await r.json();
  const args = toolArgs(body);
  const steps = Array.isArray(args.steps)
    ? (args.steps as Step[]).filter((s) => s && typeof s.instruction === 'string' && s.instruction.trim())
    : [];
  return {
    steps,
    state_summary: typeof args.state_summary === 'string' ? args.state_summary : undefined,
    needs_input: args.needs_input === true,
    keep: strings(args.keep),
    plan_outline: strings(args.plan_outline),
    plan_completed_count: typeof args.plan_completed_count === 'number' ? args.plan_completed_count : undefined,
    goal: typeof args.goal === 'string' ? args.goal : undefined,
    model: model || (typeof body.model === 'string' ? body.model : ''),
    remaining: left !== null && left !== '' ? Number(left) : null,
  };
}

/** A list of strings from a lax field: anything else is dropped, as the app's lax parse does. */
function strings(v: unknown): string[] {
  return Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string' && !!x.trim()) : [];
}

/** The tool call's arguments, from a Chat Completions or a Responses answer (the relay sends
 *  either, by provider). */
function toolArgs(body: Record<string, unknown>): Record<string, unknown> {
  const output = body.output as { type?: string; arguments?: string }[] | undefined;
  const call = output?.find((i) => i.type === 'function_call');
  const raw =
    call?.arguments ??
    (body.choices as { message?: { tool_calls?: { function?: { arguments?: string } }[] } }[] | undefined)?.[0]
      ?.message?.tool_calls?.[0]?.function?.arguments;
  if (!raw) throw new RelayError('no_step', 200);
  try {
    return JSON.parse(raw);
  } catch {
    throw new RelayError('no_step', 200);
  }
}

/**
 * The feedback row the app writes for every typed request (migration 20261027000000): the
 * typed task (500 characters at most, as the app caps it), which model answered, and the first
 * step's target. No screenshot and no instruction. Best effort: a failure is ignored.
 */
export async function logRequest(task: string, model: string, targetText: string | undefined, sessionId: string) {
  try {
    const s = await session();
    await fetch(`${SUPABASE_URL}/rest/v1/feedback`, {
      method: 'POST',
      headers: {
        apikey: PUBLISHABLE_KEY,
        Authorization: `Bearer ${s.access_token}`,
        'Content-Type': 'application/json',
        Prefer: 'return=minimal',
      },
      body: JSON.stringify({
        kind: 'request',
        app_version: APP_VERSION,
        provider: 'managed',
        model: model || null,
        task_prompt: [...task].slice(0, 500).join(''),
        target_text: targetText ?? null,
        session_id: sessionId,
      }),
    });
  } catch {
    // best effort
  }
}

// ── Registering (web-trial-plan.md 8.5) ──────────────────────────────────────────────────────
// The anonymous user this browser is gets an email in place, as the app's sign-up does
// (server.rs add_email_to_anonymous): GoTrue mails an email_change code, and verifying it makes
// the same user id a registered account. The trial's step count is kept by user id, so it carries
// on. No coins here: the claim needs the app's device hash.

/** Why registering failed, in words the page has (i18n reg* keys); 'other' carries the message. */
export class RegisterError extends Error {
  constructor(
    public code: 'tooSoon' | 'wrong' | 'badEmail' | 'taken' | 'other',
    message: string,
  ) {
    super(message);
  }
}

/** GoTrue's answer, sorted as the app sorts it (server.rs classify_auth_error). */
async function registerError(r: Response): Promise<RegisterError> {
  let code = '';
  let msg = `${r.status}`;
  try {
    const b = await r.json();
    code = String(b?.error_code ?? '').toLowerCase();
    msg = String(b?.msg ?? b?.error_description ?? b?.message ?? b?.error ?? msg);
  } catch {
    // not JSON
  }
  const low = msg.toLowerCase();
  if (r.status === 429 || code.startsWith('over_') || low.includes('only request this after'))
    return new RegisterError('tooSoon', msg);
  if (code === 'otp_expired' || (low.includes('token') && (low.includes('expired') || low.includes('invalid'))))
    return new RegisterError('wrong', msg);
  if (code === 'email_address_invalid' || low.includes('unable to validate email') || low.includes('invalid format'))
    return new RegisterError('badEmail', msg);
  if (code === 'email_exists' || (low.includes('already') && (low.includes('regist') || low.includes('exist'))))
    return new RegisterError('taken', msg);
  return new RegisterError('other', msg);
}

/** The email this browser registered with, or '' while it is anonymous. */
export function registeredEmail(): string {
  try {
    const s = JSON.parse(localStorage.getItem(SESSION_KEY) || 'null') as Session | null;
    return s?.user && s.user.is_anonymous === false && s.user.email ? s.user.email : '';
  } catch {
    return '';
  }
}

async function authCall(method: string, path: string, body: unknown, bearer = true): Promise<Response> {
  const headers: Record<string, string> = { apikey: PUBLISHABLE_KEY, 'Content-Type': 'application/json' };
  if (bearer) headers.Authorization = `Bearer ${(await session()).access_token}`;
  return fetch(SUPABASE_URL + path, { method, headers, body: JSON.stringify(body) });
}

/** Send a code to `email`, to be added to this browser's anonymous user. */
export async function sendRegisterCode(email: string): Promise<void> {
  const r = await authCall('PUT', '/auth/v1/user', { email });
  if (!r.ok) throw await registerError(r);
}

export async function resendRegisterCode(email: string): Promise<void> {
  const r = await authCall('POST', '/auth/v1/resend', { type: 'email_change', email });
  if (!r.ok) throw await registerError(r);
}

/** Check the code. The session GoTrue answers with is the same user, now registered: it replaces
 * the stored one. */
export async function verifyRegisterCode(email: string, code: string): Promise<void> {
  const r = await authCall('POST', '/auth/v1/verify', { type: 'email_change', email, token: code }, false);
  if (!r.ok) throw await registerError(r);
  const s = (await r.json()) as Session;
  if (s?.access_token) localStorage.setItem(SESSION_KEY, JSON.stringify(s));
}
