// The shared screen: capture one frame, grey out our own floating window, downscale as the
// app does, and draw the "look here" crop with a dashed box (an estimate: nothing on this side
// checks the model's box, so it is never drawn as a solid "this is it").

import { JPEG_Q, MAX_H, MAX_W } from './config';

export interface Capture {
  /** Full-resolution frame, our window greyed: the zoom crop is cut from it. */
  frame: HTMLCanvasElement;
  /** What goes to the model. */
  jpegBase64: string;
}

/** Ask the browser to share a screen. Throws when the user cancels. */
export async function shareScreen(video: HTMLVideoElement): Promise<{ stream: MediaStream; surface: string }> {
  const stream = await navigator.mediaDevices.getDisplayMedia({
    video: { displaySurface: 'monitor' },
    audio: false,
    // Chrome/Edge hints: offer screens first, keep this tab out of the list.
    selfBrowserSurface: 'exclude',
    monitorTypeSurfaces: 'include',
  } as DisplayMediaStreamOptions);
  video.srcObject = stream;
  await video.play();
  const surface = stream.getVideoTracks()[0]?.getSettings().displaySurface;
  // A browser that does not say is taken as a screen: nothing to warn about that we know of.
  return { stream, surface: surface ?? 'monitor' };
}

/**
 * Resolves once the video shows a frame presented at least `afterMs` from now, or after `maxMs`.
 * A shared screen sends a frame only when something on it changes, so a capture taken the moment
 * the page switches is the picture from before: from the home page, the model's first picture
 * was still the start card with its start button, and it told the user to press it (2026-12-15,
 * in Chinese and English). Waited for only there: on a still screen no frame comes, and every
 * step would wait the whole `maxMs`.
 */
export function freshFrame(video: HTMLVideoElement, afterMs = 300, maxMs = 1500): Promise<void> {
  const since = performance.now() + afterMs;
  const v = video as HTMLVideoElement & {
    requestVideoFrameCallback?: (cb: (now: number) => void) => number;
  };
  return new Promise((resolve) => {
    const timer = setTimeout(resolve, maxMs);
    const done = () => {
      clearTimeout(timer);
      resolve();
    };
    if (!v.requestVideoFrameCallback) {
      setTimeout(done, afterMs);
      return;
    }
    const wait = (now: number) => (now >= since ? done() : v.requestVideoFrameCallback!(wait));
    v.requestVideoFrameCallback(wait);
  });
}

/**
 * Where the floating window sits in a frame of `fw` x `fh`, or null when it cannot be told (a
 * different screen shared than the one the window is on: the scale check fails). Measured on the
 * founder's screen 2026-12-13: the rect lined up exactly at scale 1.
 */
export function windowRectInFrame(win: Window | null, fw: number, fh: number) {
  if (!win || win.closed) return null;
  const scr = win.screen as Screen & { left?: number; top?: number; availLeft?: number; availTop?: number };
  const dpr = win.devicePixelRatio;
  const left = scr.left ?? scr.availLeft ?? 0;
  const top = scr.top ?? scr.availTop ?? 0;
  const sx = fw / (scr.width * dpr);
  const sy = fh / (scr.height * dpr);
  if (Math.abs(sx - 1) > 0.05 || Math.abs(sy - 1) > 0.05) return null;
  return {
    x: Math.round((win.screenX - left) * dpr * sx),
    y: Math.round((win.screenY - top) * dpr * sy),
    w: Math.round(win.outerWidth * dpr * sx),
    h: Math.round(win.outerHeight * dpr * sy),
  };
}

export function capture(video: HTMLVideoElement, ownWindow: Window | null): Capture {
  const fw = video.videoWidth;
  const fh = video.videoHeight;
  if (!fw || !fh) throw new Error('no frame');
  const frame = document.createElement('canvas');
  frame.width = fw;
  frame.height = fh;
  const fc = frame.getContext('2d')!;
  fc.drawImage(video, 0, 0);
  // The model must not read our own window as part of the task (the app blanks its panel too).
  const r = windowRectInFrame(ownWindow, fw, fh);
  if (r) {
    fc.fillStyle = '#808080';
    fc.fillRect(r.x, r.y, r.w, r.h);
  }
  const scale = Math.min(1, MAX_W / fw, MAX_H / fh);
  const out = document.createElement('canvas');
  out.width = Math.max(1, Math.round(fw * scale));
  out.height = Math.max(1, Math.round(fh * scale));
  const oc = out.getContext('2d')!;
  oc.imageSmoothingQuality = 'high';
  oc.drawImage(frame, 0, 0, out.width, out.height);
  const url = out.toDataURL('image/jpeg', JPEG_Q);
  return { frame, jpegBase64: url.slice(url.indexOf(',') + 1) };
}

/**
 * The "look here" picture: the area around the model's box ([ymin, xmin, ymax, xmax], 0-1000),
 * enlarged, with a dashed box. Returns false (nothing drawn) when there is no usable box.
 */
export function drawZoom(canvas: HTMLCanvasElement, frame: HTMLCanvasElement, bbox: unknown): boolean {
  if (!Array.isArray(bbox) || bbox.length !== 4) return false;
  const [ymin, xmin, ymax, xmax] = bbox.map(Number);
  if (![ymin, xmin, ymax, xmax].every(Number.isFinite) || xmax <= xmin || ymax <= ymin) return false;
  const fw = frame.width;
  const fh = frame.height;
  const bx = (xmin / 1000) * fw;
  const by = (ymin / 1000) * fh;
  const bw = ((xmax - xmin) / 1000) * fw;
  const bh = ((ymax - ymin) / 1000) * fh;
  const aspect = canvas.width / canvas.height;
  // A wide box (a search field) must not grow the crop to the whole screen, where its outline
  // shrinks to a hairline (seen 2026-12-13): pad it by a fixed margin, not four times its width.
  let cw = Math.max(420, Math.min(bw * 4, bw + 480));
  let ch = cw / aspect;
  if (ch < bh * 3) {
    ch = bh * 3;
    cw = ch * aspect;
  }
  cw = Math.min(cw, fw);
  ch = Math.min(ch, fh);
  const cx = Math.min(Math.max(bx + bw / 2 - cw / 2, 0), fw - cw);
  const cy = Math.min(Math.max(by + bh / 2 - ch / 2, 0), fh - ch);
  const g = canvas.getContext('2d')!;
  g.imageSmoothingQuality = 'high';
  g.clearRect(0, 0, canvas.width, canvas.height);
  g.drawImage(frame, cx, cy, cw, ch, 0, 0, canvas.width, canvas.height);
  const k = canvas.width / cw;
  const rx = (bx - cx) * k - 4;
  const ry = (by - cy) * k - 4;
  const rw = bw * k + 8;
  const rh = bh * k + 8;
  g.setLineDash([10, 7]);
  g.lineWidth = 6;
  g.strokeStyle = 'rgba(0,0,0,.55)';
  g.strokeRect(rx, ry, rw, rh);
  g.lineWidth = 3;
  g.strokeStyle = '#ff6b35'; // the app's pointer colour (Overlay.svelte)
  g.strokeRect(rx, ry, rw, rh);
  return true;
}

/** Read a step aloud. Edge offers Microsoft's online natural voices to a web page (the founder
 *  found them nicer than the app's, 2026-12-13), so those are preferred when present. */
export function say(text: string) {
  if (!text || !('speechSynthesis' in window)) return;
  speechSynthesis.cancel();
  const u = new SpeechSynthesisUtterance(text);
  const zh = /[㐀-鿿]/.test(text);
  u.lang = zh ? 'zh-CN' : 'en-US';
  const voices = speechSynthesis.getVoices().filter((v) => v.lang.toLowerCase().startsWith(zh ? 'zh' : 'en'));
  u.voice = voices.find((v) => /Natural|Online/.test(v.name)) ?? voices[0] ?? null;
  speechSynthesis.speak(u);
}

export function stopSpeaking() {
  if ('speechSynthesis' in window) speechSynthesis.cancel();
}
