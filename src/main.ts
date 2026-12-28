import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

type Phase = "idle" | "recording" | "processing" | "done" | "error";
interface StateEvent { phase: Phase; message?: string }

/** What a take becomes: plain clean-up, condensed (STFU), or the recording as a file (file dump). */
const OUTPUTS = ["clean", "stfu", "dump"] as const;
type Output = (typeof OUTPUTS)[number];

function isOutput(value: unknown): value is Output {
  return OUTPUTS.some((o) => o === value);
}

declare global {
  interface Window {
    /** Design/debug aid: drive the pill from the browser console or a preview without Tauri. */
    __stfuDemo: (phase: Phase, message?: string, output?: Output) => void;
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
// While recording, the bars show how loud the voice is, 60 times a second (loudness.rs), as a
// ripple: the centre pair shows the newest level and each pair outwards the level one step
// (17 ms) earlier, so a syllable lifts the centre at once and spreads to the edges within 0.13 s.
// Each level is drawn the moment it arrives: nothing is eased or queued in here, so the bars are
// never further behind the voice than the message itself. The two bars of a mirrored pair always
// match, so each pair is one element with a bar masked out at each end (index.html), and a level
// touches at most 8 elements. Heights snap to whole screen pixels and a pair that has not moved a
// pixel is not touched, so silence costs nothing. Bars move by `transform` only: no layout or
// repaint, only GPU layers move.

/** Mirrored pairs of bars, the centre one a single bar. */
const PAIRS = 8;
/** px from one bar to the next. */
const PITCH = 8;
/** Bar width in px (index.html `#wave i`, the mask's size). */
const BAR = 4;
/** Thinnest bar, as a fraction of the bar's full height: a dot, never nothing. */
const MIN_HEIGHT = 0.06;
/** Each pair's full height: the centre tallest, the outer ones shorter, like a voice's echo. */
const TAPER = [1, 0.95, 0.88, 0.8, 0.72, 0.64, 0.57, 0.5];

const pairs: HTMLElement[] = [];
for (let k = 0; k < PAIRS; k++) {
  const pair = wave.appendChild(document.createElement("i"));
  pair.style.setProperty("--k", String(k));
  pairs.push(pair);
}

/** One level from loudness.rs: when it was measured (ms since the epoch) and how loud, 0 to 1. */
interface Level { measured: number; loudness: number }

function parseLevel(payload: unknown): Level | null {
  if (!Array.isArray(payload) || payload.length !== 2) return null;
  const [measured, byte] = payload;
  if (typeof measured !== "number" || !Number.isFinite(measured)) return null;
  if (!Number.isInteger(byte) || byte < 0 || byte > 255) return null;
  return { measured, loudness: byte / 255 };
}

/** The last levels, newest first: the centre pair's, then each pair's outwards. */
const recent = new Array<number>(PAIRS).fill(0);
let phase: Phase = "idle";
let output: Output = "clean";  // set before "recording" and on each press of the switch key
let steps = 0;        // screen pixels in a full-height bar, which heights snap to; 0 until laid out
let scales: string[] = [];        // the transform for each height in screen pixels, made once
const shown = new Array<number>(PAIRS).fill(-1);  // each pair's height in screen pixels, -1 unset
let framePending = false;

// A development build's test take asks for a trace of every redraw: when, and each pair's height.
let tracing = false;
let trace: number[][] = [];
listen("pill-trace", () => { tracing = true; });

// What this recording looked like from in here, reported to the log when it ends. A webview the
// OS has suspended draws nothing, and one the app cannot reach in time gets its levels late; the
// log then says so.
const take = { active: false, start: 0, frames: 0, levels: 0, peak: 0, visibility: "", tallest: 0, lags: [] as number[] };
function startReport() {
  Object.assign(take, { active: true, start: performance.now(), frames: 0, levels: 0, peak: 0, visibility: document.visibilityState, tallest: 0, lags: [] });
}
/** The median and the slowest 5% of the levels' lags, in ms. */
function lagSummary(): [number, number] {
  const sorted = [...take.lags].sort((a, b) => a - b);
  const at = (q: number) => sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))] ?? 0;
  return [at(0.5), at(0.95)];
}
document.addEventListener("visibilitychange", () => { if (take.active) take.visibility += `>${document.visibilityState}`; });
function sendReport() {
  if (!take.active) return;
  take.active = false;
  const report = { ms: performance.now() - take.start, frames: take.frames, levels: take.levels, peak: take.peak, lag: lagSummary(), tallest: take.tallest, visibility: `${take.visibility}, ${document.visibilityState} at end`, trace: tracing ? trace : undefined };
  trace = [];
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
  const centre = Math.round((width - (2 * PAIRS - 1) * PITCH) / 2) + (PAIRS - 1) * PITCH + PITCH / 2;
  pairs.forEach((pair, k) => {
    pair.style.left = `${centre - k * PITCH - BAR / 2}px`;
    pair.style.setProperty("--twin", `${2 * k * PITCH}px`);
  });
  steps = Math.max(1, Math.round(wave.clientHeight * 0.85 * (window.devicePixelRatio || 1)));
  scales = Array.from({ length: steps + 1 }, (_, n) => `scaleY(${(n / steps).toFixed(4)})`);
  return true;
}

/** Shows each pair's height (0 to 1, centre first), touching only the pairs that moved a pixel. */
function draw(heights: readonly number[]) {
  const lowest = Math.round(MIN_HEIGHT * steps);
  pairs.forEach((pair, k) => {
    const n = Math.max(lowest, Math.round((heights[k] ?? 0) * steps));
    if (n === shown[k]) return;
    shown[k] = n;
    pair.style.transform = scales[n] ?? "";
  });
  if (tracing) trace.push([Date.now(), ...heights]);
  if (take.active && take.levels % 60 === 0) {
    for (const pair of pairs) take.tallest = Math.max(take.tallest, pair.getBoundingClientRect().height);
  }
  countFrame();
}

/**
 * Counts the redraws that show new heights, for the pill report: proof the page still draws.
 * These follow the levels (up to 60 a second), not the display's frame rate.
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
  showOutput();
  msg.textContent = p === "error" ? (message ?? "Something went wrong") : note ? message ?? "" : "";
}

function enter(next: Phase, message?: string) {
  const was = phase;
  phase = next;
  showMessage(next, message);
  if (next === "recording") {
    recent.fill(0);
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

function onLevel({ measured, loudness }: Level) {
  if (take.active) {
    take.levels++;
    take.peak = Math.max(take.peak, loudness);
    take.lags.push(Date.now() - measured);
  }
  recent.unshift(loudness);
  recent.pop();
  if (phase === "recording" && layout()) draw(recent.map((level, k) => level * (TAPER[k] ?? 0)));
}

listen<unknown>("level", (e) => {
  const level = parseLevel(e.payload);
  if (level) onLevel(level);
});

/** Purple for an STFU take and pink for a file dump, while recording (index.html). */
function showOutput() {
  pill.classList.toggle("stfu", output === "stfu");
  pill.classList.toggle("dump", output === "dump");
}

// Sent as a take starts and each time the switch key moves it on.
listen<unknown>("style", (e) => {
  if (!isOutput(e.payload)) return;
  output = e.payload;
  showOutput();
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

// window.__stfuDemo("recording" | "processing" | "done" | "error", message?, "clean" | "stfu" | "dump"?)
let demoTimer: number | undefined;
window.__stfuDemo = (p, m, o) => {
  if (demoTimer) { clearInterval(demoTimer); demoTimer = undefined; }
  output = o ?? "clean";
  enter(p, m);
  if (p === "recording") {
    // Syllables about four a second, rising at once and falling as loudness.rs lets them.
    let t = 0;
    let level = 0;
    demoTimer = window.setInterval(() => {
      const target = Math.max(0, Math.sin(t++ * 0.42)) * (0.6 + 0.4 * Math.random());
      level = target > level ? target : Math.max(target, level * 0.85);
      onLevel({ measured: Date.now(), loudness: level });
    }, 1000 / 60);
  }
};
