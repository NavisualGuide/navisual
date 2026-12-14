// Web-trial spike (navisual-internal docs/web-trial-plan.md, section 7, items 1-5).
// Local only. Prompts come from the app's own prompts.rs, built to WebAssembly
// (web/prompt-core); the request goes to the production relay on an anonymous account.

const SUPABASE_URL = 'https://gwekzberpfuxsoddwwqj.supabase.co';
// Supabase's publishable key: public by design, the same one the app ships (ai/config.rs).
const PUBLISHABLE_KEY = 'sb_publishable_JdJ3ukbsp7aw5w5jPXNEyQ_45lW9VHK';
// The app's capture cap and JPEG quality (capture/mod.rs: MAX_CAP_W/H, AI_JPEG_QUALITY).
const MAX_W = 1536, MAX_H = 768, JPEG_Q = 0.75;
const TRIAL_STEPS = 5;

const $ = (id) => document.getElementById(id);
const logEl = $('log');
function log(...parts) {
  const t = new Date().toLocaleTimeString();
  const line = parts.map((p) => (typeof p === 'string' ? p : JSON.stringify(p))).join(' ');
  logEl.textContent += `[${t}] ${line}\n`;
  logEl.scrollTop = logEl.scrollHeight;
  console.log(line);
}

// ---------- the app's prompt code, in WebAssembly ----------
const wasm = (await WebAssembly.instantiate(await (await fetch('prompt_core.wasm')).arrayBuffer(), {})).instance.exports;
const enc = new TextEncoder(), dec = new TextDecoder();
function put(s) {
  const b = enc.encode(s);
  const p = wasm.alloc(b.length);
  new Uint8Array(wasm.memory.buffer, p, b.length).set(b);
  return [p, b.length];
}
const take = (n) => dec.decode(new Uint8Array(wasm.memory.buffer, wasm.out_ptr(), n).slice());
const SYSTEM = take(wasm.system_prompt_out());
const TOOL = JSON.parse(take(wasm.tool_out()));
const turn1Text = (task) => take(wasm.turn1_out(...put(task), ...put('auto')));
const nextText = (line, summary, goal) =>
  take(wasm.continuation_out(...put(line), ...put(summary), ...put(goal), ...put('auto')));
log(`prompt core loaded: system prompt ${SYSTEM.length} chars, tool "${TOOL.function.name}"`);

// ---------- state ----------
let stream = null, pip = null, ui = null;
let task = '', summary = '', steps = [], idx = 0, requests = 0;
let lastFrame = null; // full-resolution canvas of the last capture, for the zoom crop

// ---------- item 2: one click, two permissions ----------
$('startA').onclick = async () => { log('--- start A: window first'); await openPip(); await share(); };
$('startB').onclick = async () => { log('--- start B: share first'); await share(); await openPip(); };

async function share() {
  if (stream) return true;
  try {
    stream = await navigator.mediaDevices.getDisplayMedia({
      video: { displaySurface: 'monitor' }, audio: false,
      selfBrowserSurface: 'exclude', monitorTypeSurfaces: 'include',
    });
  } catch (e) {
    log(`share FAILED: ${e.name}: ${e.message}`);
    offerButton('共享屏幕', share);
    return false;
  }
  const track = stream.getVideoTracks()[0];
  const s = track.getSettings();
  log(`share ok: ${s.displaySurface} ${s.width}x${s.height}, activation still there: ${navigator.userActivation?.isActive}`);
  if (s.displaySurface !== 'monitor') log('NOTE: not a whole screen; the plan asks for the whole screen');
  track.onended = () => { log('sharing stopped by the user'); stream = null; };
  const v = $('screen');
  v.srcObject = stream;
  await v.play();
  return true;
}

async function openPip() {
  if (pip && !pip.closed) return true;
  if (!('documentPictureInPicture' in window)) {
    log('openPip: this browser has no Document Picture-in-Picture (Chrome/Edge only)');
    return false;
  }
  try {
    pip = await documentPictureInPicture.requestWindow({ width: 380, height: 600 });
  } catch (e) {
    log(`openPip FAILED: ${e.name}: ${e.message}`);
    offerButton('打开小窗', openPip);
    return false;
  }
  log(`pip ok: ${pip.innerWidth}x${pip.innerHeight} at screen ${pip.screenX},${pip.screenY}, dpr ${pip.devicePixelRatio}`);
  buildPipUi();
  pip.addEventListener('pagehide', () => { log('pip closed'); pip = null; ui = null; });
  return true;
}

// A second click for whatever the first one could not open.
function offerButton(label, fn) {
  const host = ui?.root ?? document.querySelector('main section');
  const doc = host.ownerDocument;
  const b = doc.createElement('button');
  b.textContent = `再点一下：${label}`;
  b.className = 'primary';
  b.onclick = async () => { if (await fn()) b.remove(); };
  host.prepend(b);
}

// ---------- the floating window ----------
function buildPipUi() {
  const d = pip.document;
  const css = d.createElement('link');
  css.rel = 'stylesheet';
  css.href = new URL('spike.css', location.href).href;
  d.head.append(css);
  d.body.className = 'pip';
  d.body.innerHTML = `
    <div class="row"><textarea id="task" placeholder="你想做什么？例如：怎么打开深色模式"></textarea></div>
    <div class="row"><button id="go" class="primary">带我做</button><span class="count" id="count"></span></div>
    <div class="step" id="step">共享屏幕后，输入任务，点"带我做"。</div>
    <canvas id="zoom" width="720" height="400" hidden></canvas>
    <div class="estimate" id="estimate" hidden>虚线框是估计的位置。正式版会把指针直接指在按钮上。</div>
    <div class="meta" id="meta"></div>
    <div class="row">
      <button id="next" disabled>→ 下一步</button>
      <button id="wrong" disabled>✗ 不对</button>
      <button id="speak" disabled>🔊</button>
    </div>
    <div class="meta">鼠标在"下一步"上停一秒就继续，不用点：点了会关掉开始菜单这类弹出的菜单。</div>
    <div class="meta"><a href="https://navisualguide.com" target="_blank">下载正式版</a></div>`;
  const q = (id) => d.getElementById(id);
  ui = { root: d.body, task: q('task'), go: q('go'), step: q('step'), zoom: q('zoom'),
         estimate: q('estimate'), meta: q('meta'), next: q('next'), wrong: q('wrong'),
         speak: q('speak'), count: q('count') };
  ui.go.onclick = () => start(ui.task.value.trim());
  ui.next.onclick = () => { cancelDwell(); next(); };
  // Dwell to continue: a hover does not activate the floating window, so an open Start menu or
  // dropdown in the guided app stays open. Does the unfocused window get pointer events at all?
  // The log line says, with whether it had focus.
  ui.next.addEventListener('pointerenter', () => {
    if (ui.next.disabled) return;
    ui.next.classList.add('dwell');
    dwellTimer = setTimeout(() => {
      log(`dwell: next by hover, floating window focused: ${d.hasFocus()}`);
      cancelDwell();
      next();
    }, DWELL_MS);
  });
  ui.next.addEventListener('pointerleave', cancelDwell);
  ui.wrong.onclick = () => wrong();
  ui.speak.onclick = () => say(steps[idx]?.instruction ?? '');
  updateCount();
}

const DWELL_MS = 1000;
let dwellTimer = null;
function cancelDwell() {
  clearTimeout(dwellTimer);
  dwellTimer = null;
  ui?.next.classList.remove('dwell');
}

const updateCount = () => { if (ui) ui.count.textContent = `${requests}/${TRIAL_STEPS} 次`; };

// ---------- capture (items 3 and 4) ----------
// Where the floating window sits in the captured frame, in frame pixels; null when it cannot be told.
function pipRectInFrame(fw, fh) {
  if (!pip || pip.closed) return null;
  const scr = pip.screen, dpr = pip.devicePixelRatio;
  const left = scr.left ?? scr.availLeft ?? 0, top = scr.top ?? scr.availTop ?? 0;
  const sx = fw / (scr.width * dpr), sy = fh / (scr.height * dpr);
  const r = {
    x: Math.round((pip.screenX - left) * dpr * sx), y: Math.round((pip.screenY - top) * dpr * sy),
    w: Math.round(pip.outerWidth * dpr * sx), h: Math.round(pip.outerHeight * dpr * sy),
  };
  const matches = Math.abs(sx - 1) < 0.05 && Math.abs(sy - 1) < 0.05;
  log(`mask: screen ${scr.width}x${scr.height}@${left},${top} dpr ${dpr}; pip ${pip.screenX},${pip.screenY} ` +
      `${pip.outerWidth}x${pip.outerHeight} -> frame rect ${r.x},${r.y} ${r.w}x${r.h}; ` +
      `frame/screen scale ${sx.toFixed(3)},${sy.toFixed(3)}${matches ? '' : ' (DIFFERENT SCREEN? mask skipped)'}`);
  return matches ? r : null;
}

function capture() {
  const v = $('screen');
  if (!stream || !v.videoWidth) throw new Error('no screen shared');
  const fw = v.videoWidth, fh = v.videoHeight;
  const full = document.createElement('canvas');
  full.width = fw; full.height = fh;
  const fc = full.getContext('2d');
  fc.drawImage(v, 0, 0);
  const r = pipRectInFrame(fw, fh);
  if (r) { fc.fillStyle = '#808080'; fc.fillRect(r.x, r.y, r.w, r.h); }
  lastFrame = full;
  const scale = Math.min(1, MAX_W / fw, MAX_H / fh);
  const out = document.createElement('canvas');
  out.width = Math.max(1, Math.round(fw * scale)); out.height = Math.max(1, Math.round(fh * scale));
  const oc = out.getContext('2d');
  oc.imageSmoothingQuality = 'high';
  oc.drawImage(full, 0, 0, out.width, out.height);
  const url = out.toDataURL('image/jpeg', JPEG_Q);
  $('sentPreview').src = url;
  $('sentPreview').onclick = () => window.open().document.write(`<img src="${url}">`);
  log(`capture: frame ${fw}x${fh} -> sent ${out.width}x${out.height}, ${Math.round(url.length * 0.75 / 1024)} KB jpeg`);
  return url.slice(url.indexOf(',') + 1);
}

// ---------- the relay (item 5) ----------
async function session() {
  let s = JSON.parse(localStorage.getItem('nv_spike_session') || 'null');
  if (s && s.expires_at * 1000 > Date.now() + 60_000) return s;
  const body = s?.refresh_token
    ? { url: '/auth/v1/token?grant_type=refresh_token', data: { refresh_token: s.refresh_token } }
    : { url: '/auth/v1/signup', data: { data: {} } };
  const r = await fetch(SUPABASE_URL + body.url, {
    method: 'POST', headers: { apikey: PUBLISHABLE_KEY, 'Content-Type': 'application/json' },
    body: JSON.stringify(body.data),
  });
  if (!r.ok) {
    localStorage.removeItem('nv_spike_session');
    throw new Error(`sign-in ${r.status}: ${(await r.text()).slice(0, 200)}`);
  }
  s = await r.json();
  localStorage.setItem('nv_spike_session', JSON.stringify(s));
  log(`signed in anonymously (${body.url.includes('refresh') ? 'refreshed' : 'new account'}), user ${s.user?.id?.slice(0, 8)}`);
  return s;
}

async function ask(userText, b64) {
  const s = await session();
  const payload = {
    model: 'managed', tier: 'speed', max_tokens: 1024,
    messages: [
      { role: 'system', content: SYSTEM },
      { role: 'user', content: [
        { type: 'image_url', image_url: { url: `data:image/jpeg;base64,${b64}` } },
        { type: 'text', text: userText },
      ] },
    ],
    tools: [TOOL],
    tool_choice: { type: 'function', function: { name: 'navigate_step' } },
  };
  const t0 = performance.now();
  const r = await fetch(`${SUPABASE_URL}/functions/v1/relay`, {
    method: 'POST',
    headers: { Authorization: `Bearer ${s.access_token}`, 'Content-Type': 'application/json' },
    body: JSON.stringify(payload),
  });
  const ms = Math.round(performance.now() - t0);
  const text = await r.text();
  if (!r.ok) throw new Error(`relay ${r.status} after ${ms} ms: ${text.slice(0, 300)}`);
  const body = JSON.parse(text);
  requests++;
  updateCount();
  log(`relay ok in ${ms} ms, model ${body.model ?? '?'}, free left ${body.free_remaining ?? body.navisual?.free_remaining ?? '?'}`);
  return toolArgs(body);
}

function toolArgs(body) {
  if (body.output) {
    const call = body.output.find((i) => i.type === 'function_call');
    if (call) return JSON.parse(call.arguments);
  }
  const m = body.choices?.[0]?.message;
  const a = m?.tool_calls?.[0]?.function?.arguments;
  if (a) return JSON.parse(a);
  throw new Error(`no navigate_step in the answer: ${JSON.stringify(body).slice(0, 300)}`);
}

// ---------- the guidance loop ----------
async function run(userText) {
  busy(true);
  try {
    const b64 = capture();
    const a = await ask(userText, b64);
    summary = a.state_summary ?? summary;
    steps = Array.isArray(a.steps) ? a.steps : [];
    idx = 0;
    log('answer:', { goal: a.goal, steps: steps.map((s) => [s.instruction, s.target_text, s.target_bbox]) });
    show();
  } catch (e) {
    log(`FAILED: ${e.message}`);
    if (ui) ui.step.textContent = `出错了：${e.message}`;
  } finally {
    busy(false);
  }
}

async function start(t) {
  if (!t) return;
  if (!stream && !(await share())) return;
  task = t; summary = ''; requests = 0;
  await run(turn1Text(task));
}

async function next() {
  const cur = steps[idx];
  if (cur && !cur.checkpoint && idx + 1 < steps.length) { idx++; show(); return; }
  if (requests >= TRIAL_STEPS) { ui.step.textContent = '试用的 5 次用完了。下载正式版，指针会直接指在屏幕上。'; return; }
  await run(nextText(`[User completed: ${JSON.stringify(cur?.instruction ?? '')}]`, summary, task));
}

async function wrong() {
  if (requests >= TRIAL_STEPS) return;
  const cur = steps[idx];
  // The app's CORRECTION_CONTEXT, worded the same (prompts.rs); phase 1 takes it from the crate.
  const line = `The user pressed the 'wrong' button on the previous instruction ${JSON.stringify(cur?.instruction ?? '')}. ` +
    'Re-examine the current screen carefully and provide a corrected instruction that resolves the problem.';
  await run(nextText(line, summary, task));
}

function busy(on) {
  if (!ui) return;
  for (const b of [ui.go, ui.next, ui.wrong]) b.disabled = on;
  if (on) ui.step.textContent = '正在看你的屏幕……';
}

function show() {
  const s = steps[idx];
  if (!ui) return;
  ui.next.disabled = ui.wrong.disabled = ui.speak.disabled = !s;
  if (!s) { ui.step.textContent = '模型没有给出步骤。'; ui.zoom.hidden = ui.estimate.hidden = true; return; }
  ui.step.textContent = s.instruction;
  ui.meta.textContent = [s.target_text && `目标：${s.target_text}`, s.target_region && `位置：${s.target_region}`,
    steps.length > 1 && `第 ${idx + 1}/${steps.length} 小步`].filter(Boolean).join(' · ');
  drawZoom(s.target_bbox);
  say(s.instruction);
}

// The "look here" crop: the area around the model's box, enlarged, with a dashed box (an estimate).
function drawZoom(bbox) {
  const c = ui.zoom;
  if (!lastFrame || !Array.isArray(bbox) || bbox.length !== 4) {
    c.hidden = ui.estimate.hidden = true;
    const s = steps[idx];
    if (s?.target_text) {
      ui.meta.textContent = `目标：${s.target_text} · 这一步模型没给出位置，所以没有放大图`;
      log(`zoom: none, the answer named "${s.target_text}" but gave no box`);
    }
    return;
  }
  const [ymin, xmin, ymax, xmax] = bbox.map(Number);
  const fw = lastFrame.width, fh = lastFrame.height;
  const bx = (xmin / 1000) * fw, by = (ymin / 1000) * fh, bw = ((xmax - xmin) / 1000) * fw, bh = ((ymax - ymin) / 1000) * fh;
  const aspect = c.width / c.height;
  // A wide box (a search field) must not grow the crop to the whole screen, where its dashed
  // outline shrinks to a hairline: pad it by a fixed margin instead of four times its width.
  let cw = Math.max(420, Math.min(bw * 4, bw + 480)), ch = cw / aspect;
  if (ch < bh * 3) { ch = bh * 3; cw = ch * aspect; }
  cw = Math.min(cw, fw); ch = Math.min(ch, fh);
  const cx = Math.min(Math.max(bx + bw / 2 - cw / 2, 0), fw - cw);
  const cy = Math.min(Math.max(by + bh / 2 - ch / 2, 0), fh - ch);
  const g = c.getContext('2d');
  g.imageSmoothingQuality = 'high';
  g.clearRect(0, 0, c.width, c.height);
  g.drawImage(lastFrame, cx, cy, cw, ch, 0, 0, c.width, c.height);
  const k = c.width / cw;
  const rx = (bx - cx) * k, ry = (by - cy) * k, rw = bw * k, rh = bh * k;
  g.setLineDash([10, 7]);
  g.lineWidth = 6; g.strokeStyle = 'rgba(0,0,0,.55)'; g.strokeRect(rx - 4, ry - 4, rw + 8, rh + 8);
  g.lineWidth = 3; g.strokeStyle = '#ffb020'; g.strokeRect(rx - 4, ry - 4, rw + 8, rh + 8);
  c.hidden = ui.estimate.hidden = false;
  log(`zoom: box ${Math.round(bx)},${Math.round(by)} ${Math.round(bw)}x${Math.round(bh)} in a ${Math.round(cw)}x${Math.round(ch)} crop`);
}

function say(text) {
  if (!text || !('speechSynthesis' in window)) return;
  speechSynthesis.cancel();
  const u = new SpeechSynthesisUtterance(text);
  const zh = /[㐀-鿿]/.test(text);
  u.lang = zh ? 'zh-CN' : 'en-US';
  const voices = speechSynthesis.getVoices().filter((v) => v.lang.startsWith(zh ? 'zh' : 'en'));
  u.voice = voices.find((v) => /Natural|Online/.test(v.name)) ?? voices[0] ?? null;
  speechSynthesis.speak(u);
}
