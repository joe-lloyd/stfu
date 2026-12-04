// What the pill's bars show while recording. The app sends how loud the voice is in 8 frequency
// bands, 15 times a second (bands.rs); a style turns each message into bar heights. The tray's
// "Pill" menu picks the style, and a switch shows at the next message, even mid-take.
//
// Every style measures the voice against its own range, never against full volume: a level sits
// between the room's noise (the quietest it has been lately) and the loudest it has been lately.
// So a quiet voice on a quiet microphone fills the bars like a loud one, each microphone's tone
// is evened out band by band, and the room's hiss stays flat.

export const STYLES = ["pulse", "spectrum", "ripple", "meter"] as const;
export type Style = (typeof STYLES)[number];

export function parseStyle(value: unknown): Style {
  return STYLES.find((style) => style === value) ?? "pulse";
}

/** Frequency bands per message (bands.rs `BANDS`), lowest first. The pill draws one pair each. */
export const BANDS = 8;

/** One message: each band's level in dB below full scale, lowest band first. */
export type Levels = readonly number[];

/** bands.rs sends each level as a byte: half-dB steps up from -120 dB, so 0 is nothing at all. */
export function parseLevels(payload: unknown): Levels | null {
  if (!Array.isArray(payload) || payload.length !== BANDS) return null;
  if (!payload.every((byte) => Number.isInteger(byte) && byte >= 0 && byte <= 255)) return null;
  return payload.map((byte: number) => byte / 2 - 120);
}

/** A level at or below this is digital silence, as microphones send while starting up. */
const SILENT_DB = -119;
/** How far above the room's noise a sound must be before it lifts a bar. */
const MARGIN_DB = 6;
/** A band's noise jumps about more than the whole voice's, so a band needs a wider margin. */
const BAND_MARGIN_DB = 10;
/** The least a bar's range spans above the margin, so faint sounds stay low until something
 * louder has been heard. */
const MIN_SPAN_DB = 18;
/** How fast the noise estimate creeps up per message when nothing is quieter: 1 dB a second, so it
 * follows a fan switching on but stays at the floor between words. */
const FLOOR_RISE_DB = 1 / 15;
/** How fast the loudest of late fades per message: 9 dB a second, so after a loud word quieter
 * speech soon fills the bars again. */
const PEAK_FALL_DB = 9 / 15;
/** The share of the range that fills a bar, so loud syllables reach the top, not only the loudest. */
const FILL = 0.85;
/** How far a bar moves towards a taller target per message. */
const ATTACK = 0.75;
/** How much of its height a bar keeps per message when its target is lower. With `ATTACK`, bars
 * jump up with each syllable and fall between them, so the rhythm of speech shows. */
const RELEASE = 0.6;
/** "pulse": the centre pair tallest, the outer ones shorter, like a voice's own spectrum. */
const BELL = [1, 0.95, 0.88, 0.8, 0.72, 0.64, 0.56, 0.48];

const clamp01 = (x: number) => Math.min(1, Math.max(0, x));

/** The range one level has used lately: the room's noise below, the loudest of late above. */
class Range {
  private floor = Infinity;
  private peak = -Infinity;
  private readonly margin: number;

  constructor(margin: number) {
    this.margin = margin;
  }

  /** Learns from `db`, then says where it sits: 0 at the noise (plus the margin), 1 near the top. */
  read(db: number): number {
    this.floor = db < this.floor ? db : this.floor + FLOOR_RISE_DB;
    this.peak = db > this.peak ? db : this.peak - PEAK_FALL_DB;
    const span = Math.max(this.peak - this.floor - this.margin, MIN_SPAN_DB) * FILL;
    return clamp01((db - this.floor - this.margin) / span);
  }
}

/** The whole voice's level: the bands' power added up. */
function loudness(levels: Levels): number {
  return 10 * Math.log10(levels.reduce((sum, db) => sum + 10 ** (db / 10), 0));
}

const ease = (shown: number, target: number) =>
  target > shown ? shown + (target - shown) * ATTACK : Math.max(target, shown * RELEASE);

/** Turns messages into bar heights. One lives as long as the pill: what it learns about the room
 * and the voice carries over from take to take. */
export class Voice {
  style: Style = "pulse";
  private readonly whole = new Range(MARGIN_DB);
  private readonly bands = Array.from({ length: BANDS }, () => new Range(BAND_MARGIN_DB));
  /** The whole voice, eased. */
  private level = 0;
  /** "ripple": the eased level of the last messages, newest first. */
  private readonly past = new Array<number>(BANDS).fill(0);
  /** Each pair's eased height. */
  private readonly shown = new Array<number>(BANDS).fill(0);

  /** A new take starts flat. */
  restart() {
    this.level = 0;
    this.past.fill(0);
    this.shown.fill(0);
  }

  /** Takes one message and returns each pair's height from 0 to 1, centre pair first. */
  next(levels: Levels): readonly number[] {
    const silent = levels.every((db) => db <= SILENT_DB);
    const voice = silent ? 0 : this.whole.read(loudness(levels));
    const bands = levels.map((db, k) => (silent ? 0 : this.bands[k].read(db)));
    this.level = ease(this.level, voice);
    this.past.unshift(this.level);
    this.past.pop();
    switch (this.style) {
      case "pulse": {
        // The voice's level sets the height; each band's own level shapes it a little.
        const most = Math.max(...bands, 1e-6);
        return this.eased(bands.map((b, k) => voice * BELL[k] * (0.6 + 0.4 * (b / most))));
      }
      case "spectrum":
        // Each bar is one band against its own range, curved so only a band's loud moments reach
        // the top; the whole voice gates out the room.
        return this.eased(bands.map((b) => b ** 1.8 * Math.min(1, voice * 3)));
      case "ripple":
        // The centre is now; each pair outwards shows the level one message earlier.
        return this.past.map((level, k) => level * (1 - 0.05 * k));
      case "meter": {
        // The louder the voice, the more pairs light up from the centre.
        const lit = this.level ** 3 * BANDS;
        return this.past.map((_, k) => clamp01(lit - k) * (0.4 + 0.6 * this.level));
      }
    }
  }

  private eased(targets: readonly number[]): readonly number[] {
    targets.forEach((target, k) => (this.shown[k] = ease(this.shown[k], target)));
    return this.shown;
  }
}
