<script lang="ts">
  import { onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { invoke } from "@tauri-apps/api/core";
  import { DEFAULT_THICKNESS, strokeScale as weightOf } from "./lib/overlay-weight";

  type Rect = { x: number; y: number; width: number; height: number };
  type OverlayUpdate = {
    kind: "box" | "subtitle" | "app_boundary" | "hint" | "candidates" | "none";
    bbox: Rect | null;
    text: string | null;
    virtual_origin: [number, number];
    virtual_size: [number, number];
    active_screen: Rect | null;
    work_area: Rect | null;
    ai_bbox: Rect | null;
    // Flow A: ranked candidate boxes (strongest first) for kind === "candidates".
    candidates: Rect[];
    // A NEW pointing (a step shown, not the tracker following a window): fly and lock on.
    arrive?: boolean;
    // The panel's goldfish on screen, the flight's start; null when the panel is hidden.
    origin?: Rect | null;
  };
  /** A flight in progress, in canvas (physical) px: the goldfish's rect (o*) and centre
   *  (f*), when it began, and how long the line takes to reach the mark. */
  type Flight = { ox: number; oy: number; ow: number; oh: number; fx: number; fy: number; start: number; dur: number };
  type OverlayTheme = {
    color: string;
    thickness: number;
    subtitle_enabled: boolean;
    /// Developer toggle: draw the AI-returned target_bbox as a distinct
    /// cyan dashed box alongside the production pointer.
    show_ai_bbox: boolean;
  };

  let canvas: HTMLCanvasElement;
  let currentUpdate: OverlayUpdate | null = null;
  let animFrame: number | null = null;
  let animStart = 0;

  // When the current mark landed (performance.now ms), or null with no mark up. Set only
  // by an ARRIVING update; the tracker's re-emits for the same step keep it, so a window
  // drag never replays the lock-on. A mark that shows without arriving (a restore, the
  // target uncovered again) is backdated by SETTLED_MS and drawn at rest.
  let markLandAt: number | null = null;
  let flight: Flight | null = null;
  const SETTLED_MS = 10_000;
  const LEADER_RETRACT_MS = 480;
  /** Shorter than this (logical px) from the goldfish, and the mark just locks on. */
  const MIN_FLIGHT = 80;
  // Windows' "Animation effects" off reaches WebView2 as prefers-reduced-motion: then no
  // flight, no lock-on and no breath -- the mark simply appears.
  const motionQuery = window.matchMedia?.("(prefers-reduced-motion: reduce)");
  let reducedMotion = motionQuery?.matches ?? false;
  motionQuery?.addEventListener?.("change", (e) => { reducedMotion = e.matches; });

  const easeOutCubic = (t: number) => 1 - Math.pow(1 - t, 3);
  const easeInOutCubic = (t: number) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);
  const easeOutBack = (t: number) => {
    const c1 = 1.70158, c3 = c1 + 1;
    return 1 + c3 * Math.pow(t - 1, 3) + c1 * Math.pow(t - 1, 2);
  };

  /** Plan the flight for an arriving mark, or null when there is none to fly: no
   *  goldfish on screen, the mark too close to it, or reduced motion. 0.5-0.8 s, longer
   *  for a longer way, so the eye can follow across a wide desktop without a near target
   *  feeling slow. Everything here is physical px; the distance test is in logical px. */
  function planFlight(u: OverlayUpdate, now: number): Flight | null {
    if (reducedMotion || !u.origin || !u.bbox) return null;
    const [ox, oy] = u.virtual_origin;
    const o = { x: u.origin.x - ox, y: u.origin.y - oy, w: u.origin.width, h: u.origin.height };
    const fx = o.x + o.w / 2, fy = o.y + o.h / 2;
    const tx = u.bbox.x - ox + u.bbox.width / 2, ty = u.bbox.y - oy + u.bbox.height / 2;
    const dpr = canvas?.clientWidth ? canvas.width / canvas.clientWidth : (window.devicePixelRatio || 1);
    const d = Math.hypot(tx - fx, ty - fy) / dpr;
    if (d < MIN_FLIGHT) return null;
    const dur = Math.min(820, Math.max(480, 460 + d * 0.22));
    return { ox: o.x, oy: o.y, ow: o.w, oh: o.h, fx, fy, start: now, dur };
  }

  // Phase 0.2: brief animated outline of the captured app's window. Lives
  // alongside the main overlay so it doesn't replace the locator highlight.
  let appBoundary: OverlayUpdate | null = null;
  let appBoundaryStart = 0;
  // Must match lib.rs's APP_BOUNDARY_DURATION_MS (no shared constant across
  // the Rust/Svelte boundary — keep both in sync by hand if this changes).
  const APP_BOUNDARY_DURATION_MS = 2_200; // 200ms flash + 1.3s calm hold + 700ms fade
  // Plain object — NOT $state. drawMark/drawFlight read this in rAF callbacks where
  // Svelte's reactive getters don't fire; mutating fields in-place ensures every
  // frame sees the latest values without any signal overhead.
  let theme: OverlayTheme = {
    color: "#FF6B35",
    thickness: 4,
    subtitle_enabled: true,
    show_ai_bbox: false,
  };

  // Pointer thickness: one weight multiplier applied to every stroke below. The widths
  // here are hand-tuned ratios, not free numbers — see src/lib/overlay-weight.ts for why
  // this scales rather than sets them, and why it is independent of display DPI.
  const strokeScale = () => weightOf(theme.thickness);

  /** Smallest mark we will draw, on either axis, in logical px.
   *
   *  A 17x17 toolbar glyph or an 8 px-tall OCR word gets a mark barely bigger than
   *  itself, which is exactly the target you most need help finding. Measured over
   *  196 real locates: the median mark is 55 px on its short axis and a 36 px floor
   *  lifts only the bottom 18% — a floor, not a redesign. (The alternative, a second
   *  pointer style for small targets, was rejected: it made the mark's appearance
   *  depend on a size judgement the model was making blind.) */
  const MIN_MARK = 36;

  /** The rect the MARK is built on: the located rect, padded, then floored.
   *
   *  The brackets used to sit exactly on the located rect (and the old pointer's ripples
   *  only 8 px past it), which reads as tracing the control rather than pointing at it -- and a
   *  locator that returns a tight text rect (an OCR word, a label without its button)
   *  made it look cramped. Measured against a live pointer on OrcaSlicer's "New
   *  Project": the on-screen mark ran ~102x39 around an ~87x22 element, which this
   *  reproduces. The located rect itself is never modified, so the reported
   *  position still names the real element.
   *
   *  THREE RENDERERS MUST AGREE. This, `mark_rect` in src-tauri/src/session_export.rs
   *  (the export) and the $pad/$MIN_MARK block in tools/annotate-session.ps1 (the
   *  re-annotator) all have to produce the same picture -- the script exists to redo
   *  what the export already did, and the export exists to reproduce what was on
   *  screen. Two divergences already shipped unnoticed. The Rust side pins the
   *  geometry in `mark_geometry_is_pinned` and renders both implementations against
   *  each other in `exporter_and_annotator_draw_the_same_pointer`; if you change the
   *  numbers here, change them there and re-run those tests.
   *
   *  This REPLACES a flat `padding = 12` that used to be applied at the render
   *  dispatch, in physical px, before the DPR divide -- which is why the exported
   *  pointer looked tighter than the on-screen one for so long: the exporter drew
   *  from the located rect and never knew about it. Padding lives here now, in
   *  logical px, so all three renderers can share one rule. Geometry, not weight, so
   *  none of it scales with Pointer thickness -- see src/lib/overlay-weight.ts. */
  function markRect(bx: number, by: number, bw: number, bh: number) {
    const pad = Math.min(20, Math.max(12, Math.min(bw, bh) * 0.45));
    let pw = bw + pad * 2, ph = bh + pad * 2;
    const cx = bx + bw / 2, cy = by + bh / 2;
    pw = Math.max(pw, MIN_MARK);
    ph = Math.max(ph, MIN_MARK);
    return { px: cx - pw / 2, py: cy - ph / 2, pw, ph };
  }

  function hexToRgb(hex: string): [number, number, number] {
    const m = /^#?([0-9a-f]{2})([0-9a-f]{2})([0-9a-f]{2})$/i.exec(hex);
    return m ? [parseInt(m[1], 16), parseInt(m[2], 16), parseInt(m[3], 16)] : [255, 107, 53];
  }

  // Device-pixel ratio for the overlay canvas: the backing buffer is physical px
  // (virtual_size) while CSS displays it at logical px, so width/clientWidth is the
  // DPR of the monitor it's on — 1 at 100%, 2 at 200%, 1.5 at 150%. Used to keep
  // fixed-pixel decorations (caption + pointer) a constant perceived size on any DPI.
  function dprOf(ctx: CanvasRenderingContext2D): number {
    return ctx.canvas.clientWidth > 0
      ? ctx.canvas.width / ctx.canvas.clientWidth
      : window.devicePixelRatio || 1;
  }

  // The pointer, "Calm" (2026-12-13, chosen from a prototype over the old one): rounded
  // corner brackets over a faint tint. It LOCKS ON as it arrives -- the brackets close in
  // from ~1.6x with a slight overshoot and one ring leaves the mark -- and afterwards only
  // breathes, one soft ring every 2.6 s. The old pointer ran six things at once (three
  // ripples, a pulsing glow, a scan line, a crosshair); attention comes from the arrival,
  // so the resting mark can be quiet. The rings are rounded RECTANGLES shaped like the
  // mark, so a wide row stays a flat row without the old short-axis growth cap.
  //
  // `land` is ms since the mark arrived (see `markLandAt`); a mark that did not arrive
  // (the tracker following a window, a restore) is drawn as long settled.
  //
  // A hint -- the AI's estimate when the locator found nothing -- is the same mark with
  // less claim: dashed brackets, no tint, fainter rings.
  function drawMark(
    ctx: CanvasRenderingContext2D,
    bx: number, by: number, bw: number, bh: number,
    land: number,
    hint: boolean,
  ) {
    // High-DPI: draw in logical coordinates (divide the physical bbox by the DPR, then
    // ctx.scale back up) so every fixed-pixel decoration is a constant perceived size.
    const scale = dprOf(ctx);
    ctx.save();
    ctx.scale(scale, scale);
    bx /= scale; by /= scale; bw /= scale; bh /= scale;
    const [r, g, b] = hexToRgb(theme.color);
    const rgba = (a: number) => `rgba(${r}, ${g}, ${b}, ${a})`;
    const k = strokeScale();
    const { px, py, pw, ph } = markRect(bx, by, bw, bh);

    // Lock-on: 340 ms from 1.6x to the mark, easeOutBack so it settles with a small
    // overshoot; fully opaque after 140 ms.
    const lock = Math.min(1, Math.max(0, land / 340));
    const grow = 1 + (1 - easeOutBack(lock)) * 0.6;
    const alpha = Math.min(1, Math.max(0, land / 140));
    const cx = px + pw / 2, cy = py + ph / 2;
    const W = pw * grow, H = ph * grow;
    const x0 = cx - W / 2, y0 = cy - H / 2;
    const radius = Math.min(10, Math.min(W, H) * 0.25);

    if (!hint) {
      ctx.beginPath();
      ctx.roundRect(x0, y0, W, H, radius);
      ctx.fillStyle = rgba(0.08 * alpha);
      ctx.fill();
    }

    // One impact ring, the moment it lands.
    if (land < 700) {
      const p = land / 700, ex = easeOutCubic(p) * 26;
      ctx.beginPath();
      ctx.roundRect(px - ex, py - ex, pw + 2 * ex, ph + 2 * ex, radius + ex);
      ctx.strokeStyle = rgba((1 - p) * (hint ? 0.4 : 0.65));
      ctx.lineWidth = (0.8 + 2.4 * (1 - p)) * k;
      ctx.stroke();
    }

    // The breath: one ring every 2.6 s, starting a second after landing.
    if (!reducedMotion && land > 1000) {
      const q = ((land - 1000) % 2600) / 1600;
      if (q < 1) {
        const ex = easeOutCubic(q) * Math.min(16, Math.min(pw, ph) * 0.5);
        ctx.beginPath();
        ctx.roundRect(px - ex, py - ex, pw + 2 * ex, ph + 2 * ex, radius + ex);
        ctx.strokeStyle = rgba(Math.pow(1 - q, 2) * (hint ? 0.3 : 0.45));
        ctx.lineWidth = 2 * k;
        ctx.stroke();
      }
    }

    // Corner brackets, each with a rounded corner. A dark stroke under the accent one so
    // the mark survives on any background.
    const arm = Math.min(24, Math.max(12, Math.min(W * 0.3, H * 0.45)));
    const cr = Math.min(7, arm * 0.45);
    ctx.lineJoin = "round";
    ctx.lineCap = hint ? "butt" : "round";
    ctx.setLineDash(hint ? [5, 4] : []);
    const corners: [number, number, number, number][] = [
      [x0, y0, 1, 1], [x0 + W, y0, -1, 1], [x0, y0 + H, 1, -1], [x0 + W, y0 + H, -1, -1],
    ];
    for (const [ox, oy, dx, dy] of corners) {
      ctx.beginPath();
      ctx.moveTo(ox + dx * arm, oy);
      ctx.arcTo(ox, oy, ox, oy + dy * arm, cr);
      ctx.lineTo(ox, oy + dy * arm);
      ctx.strokeStyle = `rgba(0,0,0,${0.5 * alpha})`;
      ctx.lineWidth = 6.5 * k;
      ctx.stroke();
      ctx.strokeStyle = rgba(alpha * (hint ? 0.85 : 1));
      ctx.lineWidth = 3.2 * k;
      ctx.shadowColor = rgba(0.6);
      ctx.shadowBlur = 10;
      ctx.stroke();
      ctx.shadowBlur = 0;
    }
    ctx.setLineDash([]);
    ctx.restore();
  }

  /** The flight: a leader line drawn out of the panel's goldfish to the mark, which then
   *  lands; the line retracts into the mark behind it. It exists so the user's eye goes
   *  from where it already is -- the panel they just pressed Next in -- to the target,
   *  wherever on the desktop that is. A gentle upward arc, eased in and out; its length
   *  sets its time (see `planFlight`). `e` is ms since the flight began. */
  function drawFlight(
    ctx: CanvasRenderingContext2D,
    f: Flight,
    tx: number, ty: number,
    e: number,
  ) {
    const scale = dprOf(ctx);
    ctx.save();
    ctx.scale(scale, scale);
    const P0 = { x: f.fx / scale, y: f.fy / scale };
    const P2 = { x: tx / scale, y: ty / scale };
    const dx = P2.x - P0.x, dy = P2.y - P0.y;
    const d = Math.hypot(dx, dy) || 1;
    let nx = -dy / d, ny = dx / d;
    if (ny > 0) { nx = -nx; ny = -ny; }
    const bend = Math.min(160, d * 0.1);
    const P1 = { x: (P0.x + P2.x) / 2 + nx * bend, y: (P0.y + P2.y) / 2 + ny * bend };
    const at = (u: number) => {
      const v = 1 - u;
      return { x: v * v * P0.x + 2 * v * u * P1.x + u * u * P2.x, y: v * v * P0.y + 2 * v * u * P1.y + u * u * P2.y };
    };
    const [r, g, b] = hexToRgb(theme.color);
    const k = strokeScale();

    // Launch: a ring leaves the goldfish, so the eye starts where it already is.
    if (e < 500) {
      const p = e / 500, ex = easeOutCubic(p) * 16;
      const fx = f.ox / scale, fy = f.oy / scale, fw = f.ow / scale, fh = f.oh / scale;
      ctx.beginPath();
      ctx.roundRect(fx - ex, fy - ex, fw + 2 * ex, fh + 2 * ex, 6 + ex);
      ctx.strokeStyle = `rgba(${r}, ${g}, ${b}, ${(1 - p) * 0.8})`;
      ctx.lineWidth = (2.5 * (1 - p) + 0.5) * k;
      ctx.stroke();
    }

    const head = easeInOutCubic(Math.min(1, e / f.dur));
    const tail = e > f.dur ? easeInOutCubic(Math.min(1, (e - f.dur) / LEADER_RETRACT_MS)) : 0;
    if (head - tail > 0.001) {
      const N = 40;
      ctx.beginPath();
      for (let i = 0; i <= N; i++) {
        const p = at(tail + (head - tail) * (i / N));
        if (i === 0) ctx.moveTo(p.x, p.y); else ctx.lineTo(p.x, p.y);
      }
      ctx.lineCap = "round";
      ctx.lineJoin = "round";
      ctx.strokeStyle = "rgba(0,0,0,0.35)";
      ctx.lineWidth = 5 * k;
      ctx.stroke();
      ctx.strokeStyle = `rgba(${r}, ${g}, ${b}, 0.95)`;
      ctx.lineWidth = 2.2 * k;
      ctx.stroke();
    }
    if (e < f.dur) {
      const h = at(head);
      ctx.fillStyle = theme.color;
      ctx.shadowColor = theme.color;
      ctx.shadowBlur = 10;
      ctx.beginPath();
      ctx.arc(h.x, h.y, 4.5 * k, 0, Math.PI * 2);
      ctx.fill();
      ctx.shadowBlur = 0;
    }
    ctx.restore();
  }

  // Draw subtitle strip confined to a single screen.
  // Strip width fits the text content rather than spanning the full screen.
  /** Lines the caption may grow to before it is cut with an ellipsis. The full
   *  instruction is always in the panel; the caption is a glance, not a document.
   *  Measured on 655 real instructions: median 85 chars, p95 348, max 1,119 (a
   *  Markdown pros-and-cons answer). Three lines of the measure set below hold
   *  ~220 Latin / ~165 CJK characters -- past p90 -- and stop a long answer from
   *  climbing a quarter of the way up the screen. (This paragraph used to quote
   *  110 chars a line off the old full-width measure; narrowing the strip is why
   *  it no longer does. A number in a comment ages with the code around it.) */
  const CAPTION_MAX_LINES = 3;

  /** Instruction text is read aloud and drawn as a caption, so Markdown that a
   *  model slips in (**bold**, ### headings, * bullets, `code`) is only noise
   *  there. Strip the markers; keep the words. */
  function plainCaption(text: string): string {
    return text
      .replace(/^#{1,6}\s+/gm, "")
      .replace(/\*\*(.+?)\*\*/g, "$1")
      .replace(/__(.+?)__/g, "$1")
      .replace(/`([^`]+)`/g, "$1")
      .replace(/^\s*[*\-•]\s+/gm, "")
      .replace(/\s+/g, " ")
      .trim();
  }

  /** Line-break opportunities.
   *
   *  `text.split(" ")` was the entire wrapper, and it is a Latin assumption:
   *  Chinese, Japanese and Thai put no spaces between words, so a CJK caption
   *  arrived as ONE token, became ONE line, and `fillText`'s maxWidth argument
   *  then CONDENSED the glyphs to make it fit -- the squashed full-width strip
   *  reported 2026-09-07. The three-line clamp never fired either: one token is
   *  one line, so there was nothing to clamp. Same text, same length, in English
   *  wrapped and read fine, which is why this survived every earlier look.
   *
   *  `Intl.Segmenter` gives real word boundaries in every script (WebView2 here
   *  is Chromium 152). Spaces come back as their own segments, so the caller
   *  CONCATENATES and can never insert a space that was not in the text -- which
   *  is the whole point, since joining CJK segments with " " would be wrong.
   *  The fallback only has to be reasonable, not correct. */
  const SEGMENTER = (() => {
    try { return new Intl.Segmenter(undefined, { granularity: "word" }); }
    catch { return null; }
  })();
  const HAS_CJK = /[\u3000-\u303F\u3040-\u30FF\u3400-\u4DBF\u4E00-\u9FFF\uF900-\uFAFF\uFF00-\uFFEF]/;
  function breakTokens(text: string): string[] {
    if (SEGMENTER) return Array.from(SEGMENTER.segment(text), (seg) => seg.segment);
    const out: string[] = [];
    for (const chunk of text.split(/(\s+)/)) {
      if (!chunk) continue;
      if (HAS_CJK.test(chunk)) out.push(...Array.from(chunk));
      else out.push(chunk);
    }
    return out;
  }

  /** CJK typography: a line never OPENS with closing punctuation. The segmenter
   *  hands these back as their own segments, so without this a break lands
   *  before a comma and the next line starts with it. */
  const NO_LINE_START = /^[、。，．！？：；」』）】〉》”’.,!?:;)\]}…]/;

  function drawSubtitle(
    ctx: CanvasRenderingContext2D,
    canvasW: number, canvasH: number,
    ox: number, oy: number,
    activeScreen: Rect | null,
    workArea: Rect | null,
    rawText: string,
    // The marks on screen (pointer, hint ring, candidates) in canvas coordinates, each with
    // the room its rings take. The caption must not cover what it is telling the user to click.
    avoid: Rect[] = [],
  ) {
    const text = plainCaption(rawText);
    const sx = activeScreen ? (activeScreen.x - ox) : 0;
    const sy = activeScreen ? (activeScreen.y - oy) : 0;
    const sw = activeScreen ? activeScreen.width  : canvasW;
    const sh = activeScreen ? activeScreen.height : canvasH;
    // Bottom edge the strip must stay above: the work area's, so the taskbar
    // stays visible and clickable. Falls back to the monitor's own bottom.
    const bottom = workArea ? (workArea.y - oy) + workArea.height : sy + sh;

    // Scale every caption metric by the DPR so the strip is a constant *logical*
    // size on any display (a fixed-px font would be half-size at 200%). See dprOf.
    const scale = dprOf(ctx);

    const hPad = 22 * scale;
    const vPad = 12 * scale;
    const r = 10 * scale;
    // A caption is read at a glance, so line LENGTH matters more than fitting it
    // all on one line: 78% of a 1080p screen is ~110 characters, roughly twice a
    // comfortable measure and the reason a long answer looked like a wall. Capped
    // to a LOGICAL width so a line holds the same number of characters at 100% and
    // 200% (the font is 18 logical px too); the proportional bound still governs a
    // narrow screen. ~74 Latin / ~55 CJK characters a line, ~3x that over the clamp.
    const maxTextW = Math.min(sw * 0.78, 1000 * scale);
    const cx = sx + sw / 2;

    // Measure text first so strip width can fit the content
    ctx.font = `600 ${Math.round(18 * scale)}px 'Inter Variable', Inter, -apple-system, 'Segoe UI', sans-serif`;
    ctx.textAlign = "center";
    ctx.textBaseline = "middle";

    // Pre-split any single token that is itself wider than the strip -- a long
    // URL, or a script the fallback could not break -- so it wraps by character
    // instead of being condensed by fillText's maxWidth.
    const tokens: string[] = [];
    for (const tok of breakTokens(text)) {
      if (ctx.measureText(tok).width <= maxTextW) tokens.push(tok);
      else for (const ch of tok) tokens.push(ch);
    }

    const lines: string[] = [];
    let line = "";
    for (const tok of tokens) {
      const test = line + tok;
      if (line && ctx.measureText(test).width > maxTextW) {
        lines.push(line.trimEnd());
        // Never open the next line with the space we happened to break at.
        line = tok.trim() ? tok : "";
      } else {
        line = test;
      }
    }
    if (line.trim()) lines.push(line.trim());

    // Pull orphaned closing punctuation back onto the line before it. One glyph
    // of overhang is what hanging punctuation is; the strip cap absorbs it.
    for (let i = 1; i < lines.length; i++) {
      while (NO_LINE_START.test(lines[i])) {
        lines[i - 1] += lines[i][0];
        lines[i] = lines[i].slice(1);
      }
    }
    // A line that was nothing but punctuation is now empty; do not draw a blank
    // row and do not let it spend one of the three.
    for (let i = lines.length - 1; i > 0; i--) if (!lines[i]) lines.splice(i, 1);

    // Clamp: keep the first CAPTION_MAX_LINES lines and ellipsize the last one so
    // it still fits its width. The panel carries the full text.
    if (lines.length > CAPTION_MAX_LINES) {
      lines.length = CAPTION_MAX_LINES;
      let last = lines[CAPTION_MAX_LINES - 1];
      while (last.length > 1 && ctx.measureText(last + "…").width > maxTextW) last = last.slice(0, -1).trimEnd();
      lines[CAPTION_MAX_LINES - 1] = last + "…";
    }

    const lineH = 22 * scale;
    const maxLineW = Math.max(...lines.map(l => ctx.measureText(l).width));
    const stripW = Math.min(maxLineW + hPad * 2, maxTextW + hPad * 2);
    const stripH = lines.length * lineH + vPad * 2;
    const left   = cx - stripW / 2;
    const right  = cx + stripW / 2;
    // Bottom centre by default, the top of the work area when the bottom would cover a mark.
    // Bottom centre is also where web pages put their notifications: on 2026-10-25 the caption
    // sat over Google's "全部更改" bar while the step told the user to click it, and the hint
    // ring drawn on the bar looked like a ring around the caption. The top is used only if it
    // covers less (a mark as tall as the screen keeps the caption where users expect it).
    const top = workArea ? (workArea.y - oy) : sy;
    const overlap = (y: number) => avoid.reduce((sum, a) => {
      const w = Math.min(right, a.x + a.width) - Math.max(left, a.x);
      const h = Math.min(y + stripH, a.y + a.height) - Math.max(y, a.y);
      return sum + (w > 0 && h > 0 ? w * h : 0);
    }, 0);
    const bottomY = bottom - stripH - 12 * scale;
    const topY = top + 12 * scale;
    const atBottom = overlap(bottomY);
    const stripY = atBottom > 0 && overlap(topY) < atBottom ? topY : bottomY;

    ctx.fillStyle = "rgba(0,0,0,0.52)";
    ctx.beginPath();
    ctx.moveTo(left + r, stripY);
    ctx.lineTo(right - r, stripY);
    ctx.quadraticCurveTo(right, stripY, right, stripY + r);
    ctx.lineTo(right, stripY + stripH - r);
    ctx.quadraticCurveTo(right, stripY + stripH, right - r, stripY + stripH);
    ctx.lineTo(left + r, stripY + stripH);
    ctx.quadraticCurveTo(left, stripY + stripH, left, stripY + stripH - r);
    ctx.lineTo(left, stripY + r);
    ctx.quadraticCurveTo(left, stripY, left + r, stripY);
    ctx.closePath();
    ctx.fill();

    ctx.fillStyle = "#FFFFFF";
    const startY = stripY + vPad + lineH / 2;
    for (let i = 0; i < lines.length; i++) {
      ctx.fillText(lines[i], cx, startY + i * lineH, maxTextW);
    }
  }

  /**
   * Phase 0.2: draw the "shared app" boundary overlay.
   * Three-stage animation over APP_BOUNDARY_DURATION_MS (2.2 s):
   *   0..200ms    — flash in at FLASH_OPACITY, easing down to the hold
   *   200..1500ms — hold at HOLD_OPACITY (calm, not solid)
   *   1500..2200ms — ease-out cubic fade to 0
   *
   * The box says "this is the window I can see", which is ambient information, not a
   * warning — so it is deliberately quieter than the pointer, which IS asking for an
   * action. Tune it with the three constants below.
   * A new capture replaces appBoundary immediately, resetting the timer.
   * Also cleared early (bbox goes null) if the backend detects the window
   * was minimized mid-flash — see track.rs's `watch_boundary`.
   * Returns true while the animation is still running, false when complete.
   */
  function drawAppBoundary(
    ctx: CanvasRenderingContext2D,
    bx: number, by: number, bw: number, bh: number,
    age: number,
  ): boolean {
    if (age >= APP_BOUNDARY_DURATION_MS) return false;

    const flashEnd = 200;
    const FADE_MS = 700;
    const HOLD_OPACITY = 0.6;   // what it sits at for most of its life
    const FLASH_OPACITY = 0.85; // brief lift so the eye catches the change
    const fadeStart = APP_BOUNDARY_DURATION_MS - FADE_MS;
    let opacity;
    if (age < flashEnd) {
      opacity = FLASH_OPACITY - (FLASH_OPACITY - HOLD_OPACITY) * (age / flashEnd);
    } else if (age > fadeStart) {
      const fadeProgress = (age - fadeStart) / FADE_MS;
      opacity = HOLD_OPACITY * Math.pow(1 - fadeProgress, 3); // ease-out cubic
    } else {
      opacity = HOLD_OPACITY;
    }

    const [r, g, b] = hexToRgb(theme.color);
    // Same weight model as the pointer so one setting means one thing everywhere;
    // at the default thickness this is 4, exactly what it was before.
    const lw = Math.max(2, DEFAULT_THICKNESS * strokeScale());

    // A canvas stroke is CENTRED on its path, so a stroke of width w drawn at inset w/2
    // has its outer edge exactly on the rect boundary: flush, with nothing spilling past
    // it onto the adjacent monitor. Each stroke therefore gets half of ITS OWN width.
    //
    // One shared inset cannot do this for two strokes of different widths, and that was
    // the bug: `lw * 1.1` for both left the accent line's outer edge 0.6*lw (~2.4px at
    // the default weight) inside the rect — a visible sliver of screen outside the box,
    // reported 2026-10-02 on both the app and the screen boxes.
    const haloW = lw * 1.9;
    // Returns a TUPLE, not number[]: `strokeRect` takes four arguments, and TypeScript
    // refuses to spread an array whose length it cannot prove.
    const flush = (w: number): [number, number, number, number] => [
      bx + w / 2,
      by + w / 2,
      Math.max(0, bw - w),
      Math.max(0, bh - w),
    ];

    // Subtle accent fill during the flash phase only — the whole rect, since the fill
    // has no stroke width to account for.
    if (age < flashEnd) {
      const flashFill = (1 - age / flashEnd) * 0.05;
      ctx.fillStyle = `rgba(${r}, ${g}, ${b}, ${flashFill})`;
      ctx.fillRect(bx, by, bw, bh);
    }

    // Dark halo for contrast against any background. Widest stroke, so the deepest
    // inset — its outer edge still lands on the boundary.
    ctx.shadowBlur = 0;
    ctx.strokeStyle = `rgba(0, 0, 0, ${0.40 * opacity})`;
    ctx.lineWidth = haloW;
    ctx.lineJoin = "round";
    ctx.strokeRect(...flush(haloW));

    // Accent outline with glow. The soft glow beyond the stroke is clipped to the
    // active screen by the caller (renderFrame).
    ctx.shadowColor = theme.color;
    ctx.shadowBlur = 6 * opacity + (age < flashEnd ? 6 : 0);
    ctx.strokeStyle = `rgba(${r}, ${g}, ${b}, ${opacity})`;
    ctx.lineWidth = lw;
    ctx.strokeRect(...flush(lw));
    ctx.shadowBlur = 0;

    return true;
  }

  // Flow A — ranked candidate boxes (kind "candidates"). Deliberately NOT the
  // confident-pointer language: no ripple rings, dashed outlines, a number chip
  // per box, opacity fading with rank (① strongest). The user is never asked to
  // click these — they act in the app as usual and the backend reads the result.
  function drawCandidates(
    ctx: CanvasRenderingContext2D,
    candidates: Rect[],
    ox: number, oy: number,
    t: number,
  ) {
    const scale = dprOf(ctx);
    const [r, g, b] = hexToRgb(theme.color);
    const k = strokeScale();
    const pulse = (Math.sin(t / 600) + 1) / 2;
    candidates.forEach((c, i) => {
      const pad = 8;
      ctx.save();
      ctx.scale(scale, scale);
      const bx = (c.x - ox - pad) / scale;
      const by = (c.y - oy - pad) / scale;
      const bw = (c.width + pad * 2) / scale;
      const bh = (c.height + pad * 2) / scale;
      // Rank styling: ① near-solid + gentle pulse, later ranks dimmer.
      const alpha = i === 0 ? 0.85 + pulse * 0.15 : Math.max(0.35, 0.65 - i * 0.15);
      ctx.setLineDash(i === 0 ? [] : [6, 5]);
      // Shadow pass for contrast on any background.
      ctx.strokeStyle = `rgba(0,0,0,${alpha * 0.6})`;
      ctx.lineWidth = 4 * k;
      roundRectPath(ctx, bx, by, bw, bh, 6);
      ctx.stroke();
      ctx.strokeStyle = `rgba(${r}, ${g}, ${b}, ${alpha})`;
      ctx.lineWidth = 2.2 * k;
      roundRectPath(ctx, bx, by, bw, bh, 6);
      ctx.stroke();
      ctx.setLineDash([]);
      // Number chip at the top-left corner.
      const chipR = 11;
      const chipX = bx + 2;
      const chipY = by + 2;
      ctx.beginPath();
      ctx.arc(chipX, chipY, chipR, 0, Math.PI * 2);
      ctx.fillStyle = `rgba(${r}, ${g}, ${b}, ${Math.min(1, alpha + 0.1)})`;
      ctx.shadowColor = "rgba(0,0,0,0.5)";
      ctx.shadowBlur = 4;
      ctx.fill();
      ctx.shadowBlur = 0;
      ctx.fillStyle = "#fff";
      ctx.font = `700 ${chipR + 2}px 'Inter Variable', Inter, 'Segoe UI', sans-serif`;
      ctx.textAlign = "center";
      ctx.textBaseline = "middle";
      ctx.fillText(String(i + 1), chipX, chipY + 0.5);
      ctx.restore();
    });
  }

  function roundRectPath(
    ctx: CanvasRenderingContext2D,
    x: number, y: number, w: number, h: number, radius: number,
  ) {
    const rr = Math.min(radius, w / 2, h / 2);
    ctx.beginPath();
    ctx.moveTo(x + rr, y);
    ctx.arcTo(x + w, y, x + w, y + h, rr);
    ctx.arcTo(x + w, y + h, x, y + h, rr);
    ctx.arcTo(x, y + h, x, y, rr);
    ctx.arcTo(x, y, x + w, y, rr);
    ctx.closePath();
  }

  /**
   * Developer overlay — draw the raw AI-returned bounding box.
   *
   * Visually distinct from the production pointer:
   *   - Cyan (#00D9FF) instead of accent orange
   *   - Animated marching-ants dashed border (no corner brackets, no rings)
   *   - "AI" tag in the top-left corner
   *
   * Purpose: compare the AI's spatial prediction against the local locator's
   * actual finding. When they disagree, the locator may be picking the wrong
   * element OR the AI's coordinate output may be miscalibrated.
   */
  function drawAiBbox(
    ctx: CanvasRenderingContext2D,
    bx: number, by: number, bw: number, bh: number,
    t: number,
  ) {
    const cyan = "#00D9FF";

    // Marching-ants dash offset (animated leftward to make the box feel "live")
    const dashOffset = -((t / 35) % 16);

    // Outer dark stroke for contrast against any background
    ctx.save();
    ctx.lineCap = "butt";
    ctx.lineJoin = "miter";

    ctx.strokeStyle = "rgba(0, 0, 0, 0.75)";
    ctx.lineWidth = 4;
    ctx.setLineDash([]);
    ctx.strokeRect(bx, by, bw, bh);

    // Cyan dashed accent
    ctx.strokeStyle = cyan;
    ctx.lineWidth = 2;
    ctx.setLineDash([10, 6]);
    ctx.lineDashOffset = dashOffset;
    ctx.shadowColor = cyan;
    ctx.shadowBlur = 6;
    ctx.strokeRect(bx, by, bw, bh);
    ctx.shadowBlur = 0;
    ctx.setLineDash([]);

    // "AI" tag — top-left corner, slightly outside the box
    const tagPad = 6;
    const tagFont = "bold 11px 'JetBrains Mono', ui-monospace, monospace";
    ctx.font = tagFont;
    const label = "AI";
    const labelW = ctx.measureText(label).width;
    const tagW = labelW + tagPad * 2;
    const tagH = 18;
    const tagX = bx;
    const tagY = by - tagH - 2;

    ctx.fillStyle = "rgba(0, 0, 0, 0.75)";
    ctx.fillRect(tagX, tagY, tagW, tagH);
    ctx.strokeStyle = cyan;
    ctx.lineWidth = 1;
    ctx.strokeRect(tagX + 0.5, tagY + 0.5, tagW - 1, tagH - 1);

    ctx.fillStyle = cyan;
    ctx.textAlign = "left";
    ctx.textBaseline = "middle";
    ctx.fillText(label, tagX + tagPad, tagY + tagH / 2);

    ctx.restore();
  }

  /** The marks this update draws, in canvas coordinates, each grown by the room its rings
   *  take (the landing ring reaches 26 logical px past the mark's own padding, 20 at
   *  most): what the caption must not cover. Empty for a caption-only step. */
  function marksRoom(ctx: CanvasRenderingContext2D, u: OverlayUpdate, ox: number, oy: number): Rect[] {
    const rects = u.kind === "candidates" ? u.candidates
      : (u.kind === "box" || u.kind === "hint") && u.bbox ? [u.bbox] : [];
    const scale = dprOf(ctx);
    return rects.map((r) => {
      const pad = 48 * scale;
      return { x: r.x - ox - pad, y: r.y - oy - pad, width: r.width + 2 * pad, height: r.height + 2 * pad };
    });
  }

  function renderFrame(timestamp: number) {
    if (!canvas) return;
    const ctx = canvas.getContext("2d")!;

    // Pick a virtual_origin/size — prefer currentUpdate, fall back to appBoundary.
    const reference = currentUpdate ?? appBoundary;
    if (!reference) {
      // Nothing active at all — animFrame must go back to null here, or the
      // "if (animFrame === null)" re-arm check in the app_boundary listener
      // below will wrongly believe a loop is still running (it holds this
      // frame's own now-spent id) and silently skip scheduling the next flash.
      animFrame = null;
      return;
    }
    const [ox, oy] = reference.virtual_origin;
    const [vw, vh] = reference.virtual_size;

    // Only reassign canvas dimensions when they actually change.
    // Assigning canvas.width/height clears the entire canvas even when the
    // value is unchanged — doing it every frame means a single throttled rAF
    // (e.g. Windows de-prioritising the overlay WebView when the panel
    // collapses) wipes the drawn box and never redraws it.
    if (canvas.width !== vw || canvas.height !== vh) {
      canvas.width = vw;
      canvas.height = vh;
    }
    ctx.clearRect(0, 0, vw, vh);

    let needNextFrame = false;

    // Phase 0.2: app-boundary flash overlay — sits beneath the locator
    // highlight, auto-clears after APP_BOUNDARY_DURATION_MS.
    if (appBoundary && appBoundary.bbox) {
      const ageMs = timestamp - appBoundaryStart;
      const abBox = appBoundary.bbox;
      const abx = abBox.x - ox;
      const aby = abBox.y - oy;
      const abw = abBox.width;
      const abh = abBox.height;
      // Confine the boundary (stroke + glow) to the monitor the app is on, so a
      // fullscreen window's outline never bleeds onto an adjacent screen.
      const abScreen = appBoundary.active_screen;
      ctx.save();
      if (abScreen) {
        ctx.beginPath();
        ctx.rect(abScreen.x - ox, abScreen.y - oy, abScreen.width, abScreen.height);
        ctx.clip();
      }
      const stillRunning = drawAppBoundary(ctx, abx, aby, abw, abh, ageMs);
      ctx.restore();
      if (stillRunning) {
        needNextFrame = true;
      } else {
        appBoundary = null;
      }
    }

    const u = currentUpdate;
    if (u) {
      const t = timestamp - animStart;

      if (u.kind === "none") {
        // No locator overlay — but still draw the subtitle caption if present
        // so the instruction text is always visible on screen.
        if (theme.subtitle_enabled && u.text) {
          drawSubtitle(ctx, vw, vh, ox, oy, u.active_screen, u.work_area, u.text);
        }
        // Developer: still draw the AI-bbox even when the locator failed —
        // this is the case where the comparison is most useful.
        if (theme.show_ai_bbox && u.ai_bbox) {
          const ax = u.ai_bbox.x - ox;
          const ay = u.ai_bbox.y - oy;
          drawAiBbox(ctx, ax, ay, u.ai_bbox.width, u.ai_bbox.height, t);
          animFrame = requestAnimationFrame(renderFrame);
          return;
        }
        animFrame = needNextFrame ? requestAnimationFrame(renderFrame) : null;
        return;
      }

      // Subtitle is drawn alongside every overlay kind (box, hint, subtitle).
      // Rust always passes step.instruction as u.text. It steps aside for the marks.
      if (theme.subtitle_enabled && u.text) {
        drawSubtitle(ctx, vw, vh, ox, oy, u.active_screen, u.work_area, u.text, marksRoom(ctx, u, ox, oy));
      }

      // Subtitle-only step — no bbox to locate, but AI bbox dev toggle may still apply.
      if (u.kind === "subtitle") {
        if (theme.show_ai_bbox && u.ai_bbox) {
          const ax = u.ai_bbox.x - ox;
          const ay = u.ai_bbox.y - oy;
          drawAiBbox(ctx, ax, ay, u.ai_bbox.width, u.ai_bbox.height, t);
          animFrame = requestAnimationFrame(renderFrame);
          return;
        }
        animFrame = needNextFrame ? requestAnimationFrame(renderFrame) : null;
        return;
      }

      if (u.kind === "candidates" && u.candidates && u.candidates.length >= 2) {
        // Flow A: every ranked candidate gets a numbered dashed box; the user's
        // next real click in the app resolves the ambiguity — no picker UI.
        drawCandidates(ctx, u.candidates, ox, oy, t);
      } else if (u.bbox) {
        // The located rect, unpadded — markRect() inside each draw function owns
        // how far the mark stands off it, so the exporter can share the same rule.
        const bx = u.bbox.x - ox;
        const by = u.bbox.y - oy;
        const bw = u.bbox.width;
        const bh = u.bbox.height;

        if (u.kind === "hint" || u.kind === "box") {
          const land = markLandAt === null ? SETTLED_MS : timestamp - markLandAt;
          if (flight) {
            const e = timestamp - flight.start;
            drawFlight(ctx, flight, bx + bw / 2, by + bh / 2, e);
            if (e > flight.dur + LEADER_RETRACT_MS) flight = null;
          }
          // Before it lands there is only the line; the mark appears where it ends.
          if (land >= 0) drawMark(ctx, bx, by, bw, bh, land, u.kind === "hint");
        }
      }

      // Developer: AI-returned bbox in cyan dashed alongside the production pointer.
      // No padding — show exactly what the AI returned, to-the-pixel.
      if (theme.show_ai_bbox && u.ai_bbox) {
        const ax = u.ai_bbox.x - ox;
        const ay = u.ai_bbox.y - oy;
        drawAiBbox(ctx, ax, ay, u.ai_bbox.width, u.ai_bbox.height, t);
      }

      if (u.bbox || (theme.show_ai_bbox && u.ai_bbox)) {
        animFrame = requestAnimationFrame(renderFrame);
        return;
      }
    }

    // Reached when only appBoundary was active (no currentUpdate) or it just
    // finished — must explicitly null animFrame, not just skip re-arming it,
    // so a later boundary-only flash isn't blocked by a stale non-null id.
    animFrame = needNextFrame ? requestAnimationFrame(renderFrame) : null;
  }

  function startAnimation(update: OverlayUpdate) {
    if (animFrame !== null) { cancelAnimationFrame(animFrame); animFrame = null; }
    currentUpdate = update;

    // Kind=none AND nothing to draw → real clear path.
    // Must also check for subtitle text: a completion step has no locator target
    // (kind=none) but still carries instruction text that should appear as caption.
    const hasAiBboxToDraw = theme.show_ai_bbox && update.ai_bbox;
    const hasSubtitleToDraw = theme.subtitle_enabled && update.text;
    if (update.kind === "none" && !hasAiBboxToDraw && !hasSubtitleToDraw) {
      if (canvas) {
        const ctx = canvas.getContext("2d");
        if (ctx) ctx.clearRect(0, 0, canvas.width, canvas.height);
      }
      return;
    }

    animStart = performance.now();
    // The mark's own clock: restarted only by an arriving update (see markLandAt).
    const hasMark = (update.kind === "box" || update.kind === "hint") && !!update.bbox;
    if (!hasMark) {
      markLandAt = null;
      flight = null;
    } else if (update.arrive) {
      flight = planFlight(update, animStart);
      markLandAt = reducedMotion ? animStart - SETTLED_MS : animStart + (flight ? flight.dur : 0);
    } else if (markLandAt === null) {
      markLandAt = animStart - SETTLED_MS;
    }
    animFrame = requestAnimationFrame(renderFrame);
  }

  onMount(async () => {
    // Tell Rust this page really loaded. The overlay window is created hidden and
    // is shown ONLY once this lands (and geometry is applied) — because an
    // overlay whose page failed to load is not a transparent canvas, it is an
    // opaque browser error page covering every monitor, always on top, over even
    // Task Manager. Reported live 2026-09-07; escaping it needed Win+Tab.
    invoke("overlay_script_alive").catch(() => {});

    await listen<OverlayUpdate>("overlay:update", (event) => {
      // Phase 0.2: AppBoundary is a transient flash, not a replacement for
      // the locator overlay. Run it on its own animation track.
      if (event.payload.kind === "app_boundary") {
        appBoundary = event.payload;
        appBoundaryStart = performance.now();
        if (animFrame === null) animFrame = requestAnimationFrame(renderFrame);
        return;
      }
      startAnimation(event.payload);
    });
    await listen<OverlayTheme>("overlay:theme", (event) => {
      // Mutate fields in-place so all active rAF callbacks immediately see the new values.
      theme.color = event.payload.color;
      theme.thickness = event.payload.thickness;
      theme.subtitle_enabled = event.payload.subtitle_enabled;
      theme.show_ai_bbox = event.payload.show_ai_bbox ?? false;
    });
  });
</script>

<canvas bind:this={canvas}></canvas>

<style>
  :global(html, body) {
    margin: 0;
    padding: 0;
    background: transparent;
    overflow: hidden;
    width: 100vw;
    height: 100vh;
    pointer-events: none;
  }

  canvas {
    position: fixed;
    top: 0;
    left: 0;
    width: 100%;
    height: 100%;
    pointer-events: none;
  }
</style>
