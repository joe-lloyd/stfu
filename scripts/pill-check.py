#!/usr/bin/env python3
"""Checks the recording pill end to end on a Mac, with no one talking.

Speaks a few sentences with `say`, mixes in a room's hiss, mains hum and a DC offset at three
microphone levels, and plays each into the real app (a debug build, STFU_TEST_TAKE in audio.rs)
instead of the microphone. The pill sends back a trace of every redraw, and this script checks:

- the centre bar trails the voice by at most 50 ms,
- while speaking, the centre bar's median height is at least 0.5,
- between sentences, every bar stays below 0.1, apart from the 0.2 s fade after the last word.

The trace is what the page set on the bars and when; a locked screen still runs the check but
draws nothing, so the report's frame count is then 0. Run from the repository root:

    python3 scripts/pill-check.py

It starts the Vite dev server on port 1420 if nothing serves it, builds the app, and keeps the
app's config in a temporary home, so the real one is not touched.
"""

import array
import json
import math
import os
import random
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
import wave

RATE = 48_000
STEP = RATE // 200  # 5 ms
SENTENCES = [
    "Hold a key, talk, and let go. The bars should move with every word I say.",
    "Short words. Then a pause.",
    "And then a longer sentence that keeps going for a while, to see that it keeps up.",
]
LEVELS = {"normal mic": (0.25, 0.0015), "quiet mic": (0.03, 0.0006), "loud room": (0.3, 0.02)}
ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


def speech(tmp):
    """The sentences spoken by `say`, as 48 kHz mono samples, with a second of silence between."""
    out = []
    for i, sentence in enumerate(SENTENCES):
        aiff, wav = os.path.join(tmp, f"s{i}.aiff"), os.path.join(tmp, f"s{i}.wav")
        subprocess.run(["say", "-o", aiff, sentence], check=True)
        subprocess.run(["afconvert", "-f", "WAVE", "-d", f"LEI16@{RATE}", "-c", "1", aiff, wav], check=True)
        with wave.open(wav) as w:
            out += [s / 32768 for s in array.array("h", w.readframes(w.getnframes()))]
        out += [0.0] * RATE
    return [0.0] * int(RATE * 0.8) + out


def take(clean, peak, hiss, path):
    """Writes `clean` scaled to `peak`, over hiss, a 50 Hz hum and a DC offset, as a WAV."""
    loudest = max(abs(s) for s in clean)
    rnd = random.Random(7)
    pink = 0.0
    samples = array.array("h")
    for i, s in enumerate(clean):
        pink = 0.97 * pink + 0.18 * rnd.uniform(-1, 1)
        x = s * peak / loudest + hiss * pink + 0.004 * math.sin(math.tau * 50 * i / RATE) + 0.01
        samples.append(max(-32767, min(32767, int(x * 32767))))
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(RATE)
        w.writeframes(samples.tobytes())


def envelope(clean):
    """The speech's loudness in dB per 5 ms."""
    return [10 * math.log10(sum(x * x for x in clean[i:i + STEP]) / STEP + 1e-12) for i in range(0, len(clean) - STEP, STEP)]


def serving():
    try:
        urllib.request.urlopen("http://localhost:1420/", timeout=2)
        return True
    except OSError:
        return False


def run_app(home, wav, trace):
    """Runs one test take; returns the app's log and when the recording's first sample played."""
    env = dict(os.environ, HOME=home, RUST_LOG="info", STFU_TEST_TAKE=wav, STFU_TEST_TRACE=trace)
    app = subprocess.run([os.path.join(ROOT, "src-tauri/target/debug/stfu")], env=env, capture_output=True, text=True, timeout=120)
    log = app.stdout + app.stderr
    started = re.search(r"sample 0 at (\d+) ms", log)
    if not started or not os.path.exists(trace):
        sys.exit(f"the test take did not run:\n{log[-2000:]}")
    return log, int(started.group(1))


def correlation(a, b):
    ma, mb = sum(a) / len(a), sum(b) / len(b)
    num = sum((p - ma) * (q - mb) for p, q in zip(a, b))
    den = math.sqrt(sum((p - ma) ** 2 for p in a) * sum((q - mb) ** 2 for q in b))
    return num / den if den else 0.0


def check(name, env_db, trace, t0, log):
    """Prints the take's numbers and returns whether they pass."""
    n = len(env_db)
    # Each 5 ms step: the centre bar as last drawn, and the tallest bar.
    centre, tallest, k = [0.0] * n, [0.0] * n, 0
    current = [0.0] * 8
    for i in range(n):
        while k < len(trace) and (trace[k][0] - t0) / 5 <= i:
            current = trace[k][1:]
            k += 1
        centre[i], tallest[i] = current[0], max(current)
    loudest = max(env_db)
    speaking = [d > loudest - 25 for d in env_db]
    voice = [max(0.0, d - (loudest - 40)) for d in env_db]
    lag = max(range(0, 60), key=lambda d: correlation(voice[: n - d], centre[d:])) * 5
    during = sorted(c for c, s in zip(centre, speaking) if s)
    fill = during[len(during) // 2]
    # Between sentences: no speech at all in the last 0.2 s, only the room.
    silent = [d < -100 for d in env_db]
    quiet = [t for i, t in enumerate(tallest) if i >= 40 and all(silent[i - 40: i + 1])]
    still = max(quiet) if quiet else 0.0
    report = re.search(r"pill: (.*)", log).group(1)
    ok = lag <= 50 and fill >= 0.5 and still < 0.1
    print(f"{'PASS' if ok else 'FAIL'} {name}: centre bar {lag} ms behind the voice, median {fill:.2f} while speaking, tallest {still:.2f} between sentences")
    print(f"     {report}")
    return ok


def main():
    if sys.platform != "darwin":
        sys.exit("pill-check needs macOS: it uses `say` and runs the Mac app")
    server = None
    if not serving():
        server = subprocess.Popen(["pnpm", "exec", "vite", "--port", "1420", "--strictPort"], cwd=ROOT, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(60):
            if serving():
                break
            time.sleep(0.5)
    try:
        subprocess.run(["cargo", "build", "--quiet"], cwd=os.path.join(ROOT, "src-tauri"), check=True)
        with tempfile.TemporaryDirectory() as tmp:
            home = os.path.join(tmp, "home")
            config = os.path.join(home, "Library/Application Support/stfu")
            os.makedirs(config)
            with open(os.path.join(config, "config.json"), "w") as f:
                json.dump({"hotkey": ["Function", "Shift"], "launch_at_login": False, "auto_update": False}, f)
            clean = speech(tmp)
            env_db = envelope(clean)
            results = []
            for name, (peak, hiss) in LEVELS.items():
                wav, trace = os.path.join(tmp, "take.wav"), os.path.join(tmp, "trace.json")
                take(clean, peak, hiss, wav)
                log, t0 = run_app(home, wav, trace)
                with open(trace) as f:
                    results.append(check(name, env_db, json.load(f), t0, log))
                os.remove(trace)
    finally:
        if server:
            server.terminate()
    sys.exit(0 if all(results) else 1)


if __name__ == "__main__":
    main()
