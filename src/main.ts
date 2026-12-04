import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

type Phase = "idle" | "recording" | "processing" | "done" | "error";
interface StateEvent { phase: Phase; message?: string }

declare global {
  interface Window {
    /** Design/debug aid: drive the pill from the browser console or a preview without Tauri. */
    __stfuDemo: (phase: Phase, message?: string, stfu?: boolean) => void;
  }
}

function byId(id: string): HTMLElement {
  const el = document.getElementById(id);
  if (!el) throw new Error(`pill: #${id} is missing`);
  return el;
}

const pill = byId("pill");
const msg = byId("msg");
const wave = byId("wave");

// The wave is plain elements, not a <canvas>. On macOS a canvas in this window could keep showing
// an old frame (the last take's orange "processing" wave) after the window was hidden and shown
// again, while the script went on drawing into it unseen. Elements go through the same path as
// the rest of the pill, which always repaints.
//
// While recording the wave is an equalizer: the app sends how loud the voice is in 8 frequency
// bands, 15 times a second (bands.rs), and every bar shows one band. The lowest band is the
// centre bar and the rest mirror outwards, so a vowel lifts the middle and an "s" the edges. The
// two bars of a mirrored pair always match, so each pair is one element, its ::before and ::after
// (index.html), and a message touches at most 8 elements. Heights snap to whole screen pixels and
// a pair that has not moved a pixel is not touched, so silence costs nothing. Bars move by
// `transform` only: no layout or repaint, only GPU layers move. Nothing scrolls, so late or
// bunched messages cannot leave gaps; the bars just show the newest heights. MEASURED in Chromium
// at 4x CPU slowdown against the scrolling wave this replaced: see the pull request that added it.

/** Frequency bands per message (bands.rs `BANDS`). */
const BANDS = 8;
/** px from one bar to the next. */
const PITCH = 8;
/** Bar width in px (index.html `#wave i::before`). */
const BAR = 4;
/** Thinnest bar, as a fraction of the bar's full height: a dot, never nothing. */
const MIN_HEIGHT = 0.06;
/** Each pair's share of the full height: 1 in the centre, easing to 0.65 at the edges. */
const WEIGHT = Array.from({ length: BANDS }, (_, k) => 0.5 + 0.5 * (0.3 + 0.7 * Math.pow(Math.cos((k / (BANDS - 1)) * Math.PI / 2), 1.2)));

/** One message: each band's height from 0 (silence) to 255 (full), lowest band first. */
type Heights = readonly number[];

function parseHeights(payload: unknown): Heights | null {
  if (!Array.isArray(payload) || payload.length !== BANDS) return null;
  return payload.every((h) => typeof h === "number" && h >= 0 && h <= 255) ? payload : null;
}

const pairs: HTMLElement[] = [];
for (let k = 0; k < BANDS; k++) {
  const pair = wave.appendChild(document.createElement("i"));
  if (k === 0) pair.className = "mid";
  pair.style.setProperty("--k", String(k));
  pairs.push(pair);
}

let phase: Phase = "idle";
let stfu = false;     // this take is condensed (STFU mode); set before "recording" and on each switch
let steps = 0;        // screen pixels in a full-height bar, which heights snap to; 0 until laid out
let scales: string[] = [];        // the transform for each height in screen pixels, made once
const shown = new Array<number>(BANDS).fill(-1);  // each pair's height in screen pixels, -1 unset
let framePending = false;

// What this recording looked like from in here, reported to the log when it ends. A webview the
// OS has suspended draws nothing and hears no bands; the log then says so.
const take = { active: false, start: 0, frames: 0, levels: 0, peak: 0, visibility: "", tallest: 0 };
function startReport() {
  Object.assign(take, { active: true, start: performance.now(), frames: 0, levels: 0, peak: 0, visibility: document.visibilityState, tallest: 0 });
}
document.addEventListener("visibilitychange", () => { if (take.active) take.visibility += `>${document.visibilityState}`; });
function sendReport() {
  if (!take.active) return;
  take.active = false;
  const report = { ms: performance.now() - take.start, frames: take.frames, levels: take.levels, peak: take.peak, tallest: take.tallest, visibility: `${take.visibility}, ${document.visibilityState} at end` };
  invoke("pill_report", { report }).catch(() => {});
}

/**
 * Places the pairs, centred on whole pixels, and sizes the height steps to the screen. The wave
 * is hidden (zero wide) while the pill shows a message, so this waits until it can measure.
 */
function layout(): boolean {
  if (steps > 0) return true;
  const width = wave.clientWidth;
  if (width <= 0) return false;
  const centre = Math.round((width - (2 * BANDS - 1) * PITCH) / 2) + (BANDS - 1) * PITCH + PITCH / 2;
  pairs.forEach((pair, k) => {
    pair.style.left = `${centre - k * PITCH - BAR / 2}px`;
    pair.style.width = `${2 * k * PITCH + BAR}px`;
  });
  steps = Math.max(1, Math.round(wave.clientHeight * 0.85 * (window.devicePixelRatio || 1)));
  scales = Array.from({ length: steps + 1 }, (_, n) => `scaleY(${(n / steps).toFixed(4)})`);
  return true;
}

/** Shows one message's band heights, touching only the pairs that moved a screen pixel. */
function draw(heights: Heights) {
  const lowest = Math.round(MIN_HEIGHT * steps);
  heights.forEach((h, k) => {
    const n = Math.max(lowest, Math.round((h / 255) * WEIGHT[k] * steps));
    if (n === shown[k]) return;
    shown[k] = n;
    pairs[k].style.transform = scales[n];
  });
  if (take.active && take.levels % 15 === 0) {
    for (const pair of pairs) take.tallest = Math.max(take.tallest, pair.getBoundingClientRect().height);
  }
  countFrame();
}

/**
 * Counts the redraws that show new heights, for the pill report: proof the page still draws.
 * These follow the band messages (about 15 a second), not the display's frame rate.
 */
function countFrame() {
  if (framePending || !take.active) return;
  framePending = true;
  requestAnimationFrame(() => { framePending = false; if (take.active) take.frames++; });
}

/** Hands the bars back to the stylesheet: dots, or the "processing" and "done" animations. */
function releaseBars() {
  shown.fill(-1);
  for (const pair of pairs) pair.style.transform = "";
}

/** Errors always say something; "done" may carry a note, e.g. that the text went to the clipboard. */
function showMessage(p: Phase, message?: string) {
  const note = p === "done" && !!message;
  pill.className = note ? `${p} note` : p;
  pill.classList.toggle("stfu", stfu);
  msg.textContent = p === "error" ? (message ?? "Something went wrong") : note ? message ?? "" : "";
}

function enter(next: Phase, message?: string) {
  const was = phase;
  phase = next;
  showMessage(next, message);
  if (next === "recording") {
    // Measured again each take: the pill may have moved to a screen with another pixel density.
    steps = 0;
    releaseBars();
    // Replay the pop-in so the last take's faded-out frame never lingers.
    pill.style.animation = "none";
    void pill.offsetWidth;
    pill.style.animation = "";
  } else if (was === "recording") {
    releaseBars();
  }
}

function onHeights(heights: Heights) {
  if (take.active) {
    take.levels++;
    take.peak = Math.max(take.peak, ...heights.map((h) => h / 255));
  }
  if (phase === "recording" && layout()) draw(heights);
}

listen<unknown>("bands", (e) => {
  const heights = parseHeights(e.payload);
  if (heights) onHeights(heights);
});

// "stfu" or "clean": sent as a take starts and each time the switch key flips it.
listen<string>("style", (e) => {
  stfu = e.payload === "stfu";
  pill.classList.toggle("stfu", stfu);
});

// Sent when the hotkey is released, also for takes dropped as too short or silent.
listen("recording-ended", () => sendReport());

listen<StateEvent>("state", (e) => {
  const next = e.payload.phase;
  if (next !== "recording") sendReport();
  if (next === "recording") {
    sendReport();
    startReport();
  }
  enter(next, e.payload.message);
});

// window.__stfuDemo("recording" | "processing" | "done" | "error", message?, stfu?)
let demoTimer: number | undefined;
window.__stfuDemo = (p, m, s) => {
  if (demoTimer) { clearInterval(demoTimer); demoTimer = undefined; }
  stfu = !!s;
  enter(p, m);
  if (p === "recording") {
    // Random bands, smoothed like bands.rs, louder low than high.
    const level = new Array<number>(BANDS).fill(0);
    demoTimer = window.setInterval(() => {
      const voiced = Math.random() < 0.7;
      for (let k = 0; k < BANDS; k++) {
        const target = voiced ? Math.random() * 255 * (1 - k / 10) : 0;
        level[k] = target > level[k] ? level[k] + (target - level[k]) * 0.5 : Math.max(target, level[k] * 0.8);
      }
      onHeights(level.map(Math.round));
    }, 1000 / 15);
  }
};
