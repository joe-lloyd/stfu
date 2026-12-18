#!/usr/bin/env python3
"""Checks file dump mode end to end on a Mac, with no one talking.

Speaks a sentence with `say` and plays it into the real app (a debug build, STFU_TEST_TAKE in
audio.rs) instead of the microphone. The test take presses the switch key twice, which makes it
a file dump, and lets go of the hotkey, so the take goes all the way through. Then it checks:

- the switch key went clean, STFU, file dump, and nothing was transcribed or cleaned up,
- the recording was saved in `dumps/` as a 16 kHz mono WAV, the same bytes as `last.wav`,
- history has the take as a file dump, with the file's path,
- with the clipboard mode "always", the clipboard holds the file itself, as Finder's Copy does,
- with the default mode, the text that was on the clipboard comes back after the paste.

The paste keystroke only reaches an app when this process is allowed to control the computer
(Accessibility); without it macOS drops the keystroke, and the clipboard checks still run. Your
clipboard text is put back at the end. Run from the repository root:

    python3 scripts/dump-check.py

It starts the Vite dev server on port 1420 if nothing serves it, builds the app, and keeps the
app's config in a temporary home, so the real one is not touched.
"""

import glob
import json
import os
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
import wave

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SENTENCE = "Here is a voice note for the model, pasted as a file instead of a transcript."
MARKER = "stfu dump-check: the clipboard text before the take"


def serving():
    try:
        urllib.request.urlopen("http://localhost:1420/", timeout=2)
        return True
    except OSError:
        return False


def speech(tmp):
    """The sentence spoken by `say`, as a 48 kHz mono WAV, the rate a microphone delivers."""
    aiff, wav = os.path.join(tmp, "say.aiff"), os.path.join(tmp, "take.wav")
    subprocess.run(["say", "-o", aiff, SENTENCE], check=True)
    subprocess.run(["afconvert", "-f", "WAVE", "-d", "LEI16@48000", "-c", "1", aiff, wav], check=True)
    return wav


def clipboard_text():
    return subprocess.run(["pbpaste"], capture_output=True, text=True).stdout


def set_clipboard_text(text):
    subprocess.run(["pbcopy"], input=text, text=True, check=True)


def clipboard_file():
    """The path of the file on the clipboard, or None when it holds no file."""
    got = subprocess.run(
        ["osascript", "-e", "POSIX path of (the clipboard as «class furl»)"], capture_output=True, text=True
    )
    return got.stdout.strip() if got.returncode == 0 else None


def run_take(tmp, name, clipboard_mode, take):
    """One file dump take in a fresh home; returns the app's log and the home's stfu folder."""
    home = os.path.join(tmp, name)
    config = os.path.join(home, "Library/Application Support/stfu")
    os.makedirs(config)
    with open(os.path.join(config, "config.json"), "w") as f:
        json.dump(
            {"hotkey": ["Function", "Shift"], "launch_at_login": False, "auto_update": False, "clipboard": clipboard_mode},
            f,
        )
    env = dict(os.environ, HOME=home, RUST_LOG="info", STFU_TEST_TAKE=take, STFU_TEST_SWITCH="2", STFU_TEST_LET_GO="1")
    app = subprocess.run(
        [os.path.join(ROOT, "src-tauri/target/debug/stfu")], env=env, capture_output=True, text=True, timeout=120
    )
    return app.stdout + app.stderr, config


def history_records(config):
    records = []
    for day in glob.glob(os.path.join(config, "history", "*.jsonl")):
        with open(day) as f:
            records += [json.loads(line) for line in f if line.strip()]
    return records


def same_file(a, b):
    """The clipboard holds the real path: /var is a link to /private/var on macOS."""
    return a is not None and b is not None and os.path.realpath(a) == os.path.realpath(b)


def check(name, ok, detail):
    print(f"{'PASS' if ok else 'FAIL'} {name}: {detail}")
    return ok


def check_dump(log, config, take):
    """The checks every file dump take must pass. Returns (all passed, the dumped file, its record)."""
    styles = re.findall(r"switch key: this take is (\w+)", log)
    results = [check("switch key", styles == ["stfu", "dump"], f"clean -> {' -> '.join(styles)}")]
    untouched = not re.search(r"\] (stt on |llm \d)", log)
    results.append(check("no speech to text or clean-up", untouched, "the log has no transcript" if untouched else log[-1500:]))

    dumps = glob.glob(os.path.join(config, "dumps", "stfu-*.wav"))
    results.append(check("one dump saved", len(dumps) == 1, ", ".join(os.path.basename(d) for d in dumps) or "none"))
    if len(dumps) != 1:
        return False, None, {}
    dumped = dumps[0]
    with wave.open(dumped) as w, wave.open(take) as t:
        seconds, spoken = w.getnframes() / w.getframerate(), t.getnframes() / t.getframerate()
        shape = (w.getframerate(), w.getnchannels(), w.getsampwidth())
    results.append(check("16 kHz mono 16-bit", shape == (16000, 1, 2), f"{shape[0]} Hz x{shape[1]}, {8 * shape[2]}-bit"))
    results.append(check("whole take", seconds >= spoken, f"{seconds:.2f} s saved for {spoken:.2f} s spoken"))
    with open(dumped, "rb") as a, open(os.path.join(config, "last.wav"), "rb") as b:
        results.append(check("same as last.wav", a.read() == b.read(), "the dump is the take's recording"))

    records = history_records(config)
    rec = records[0] if len(records) == 1 else {}
    output = rec.get("output", {})
    recorded = rec.get("outcome") == "dumped" and output.get("file") == dumped and output.get("pasted") and not rec.get("stt", {}).get("text")
    results.append(check("history", recorded, f"outcome {rec.get('outcome')}, file {output.get('file')}"))
    pasted = f"file dump saved to {dumped}" in log and "file dump pasted" in log
    results.append(check("pasted", pasted, "the paste ran" if pasted else log[-1500:]))
    return all(results), dumped, rec


def main():
    if sys.platform != "darwin":
        sys.exit("dump-check needs macOS: it uses `say` and runs the Mac app")
    server = None
    if not serving():
        server = subprocess.Popen(
            ["pnpm", "exec", "vite", "--port", "1420", "--strictPort"],
            cwd=ROOT,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for _ in range(60):
            if serving():
                break
            time.sleep(0.5)
    saved = clipboard_text()
    try:
        subprocess.run(["cargo", "build", "--quiet"], cwd=os.path.join(ROOT, "src-tauri"), check=True)
        with tempfile.TemporaryDirectory() as tmp:
            take = speech(tmp)

            print("-- clipboard mode always: the file stays on the clipboard")
            set_clipboard_text(MARKER)
            log, config = run_take(tmp, "always", "always", take)
            ok_always, dumped, _ = check_dump(log, config, take)
            on_clipboard = clipboard_file()
            ok_always &= check("file on the clipboard", same_file(on_clipboard, dumped), f"{on_clipboard}")

            print("-- default clipboard mode: the old text comes back, unless no text field had focus")
            set_clipboard_text(MARKER)
            log, config = run_take(tmp, "default", "when_no_text_field", take)
            ok_default, dumped, rec = check_dump(log, config, take)
            focus = rec.get("output", {}).get("focus")
            if focus == "no_text_field":
                on_clipboard = clipboard_file()
                ok_default &= check("file left on the clipboard", same_file(on_clipboard, dumped), f"focus {focus}: {on_clipboard}")
            else:
                back = clipboard_text()
                ok_default &= check("clipboard text restored", back == MARKER, f"focus {focus}: {back[:60]!r}")
    finally:
        set_clipboard_text(saved)
        if server:
            server.terminate()
    sys.exit(0 if ok_always and ok_default else 1)


if __name__ == "__main__":
    main()
