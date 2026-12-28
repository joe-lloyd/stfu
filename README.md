# stfu

Hold a key, talk, release. Your speech is transcribed, cleaned up by an LLM (fillers removed, punctuation fixed, lists turned into bullets), and pasted wherever your cursor is. A small floating pill shows your voice as bars while you speak, 60 times a second: each syllable lifts the centre the moment you say it and ripples out to the edges. The bars measure your voice against the room's noise and your own recent loudness, so they fill the pill however quietly you talk, and a microphone's hum stays out.

MVP scope. See `SPEC.md` for the full feature spec this grows towards.

## How it works

```
hold hotkey -> record mic -> release -> speech-to-text -> LLM cleanup -> Cmd/Ctrl+V into the focused app
```

- Rust core (Tauri 2): global hotkey via a native CGEventTap on macOS and `rdev` on Windows, audio via `cpal`, paste via clipboard + `enigo`.
- Tiny TypeScript webview for the waveform pill. No settings UI yet: edit `config.json`.
- Speech-to-text: a model built into stfu transcribes every take on the machine, on macOS, Windows and Linux, with no key and no rate limit (see [Speech to text on this machine](#speech-to-text-on-this-machine)). The profile's provider, any OpenAI-compatible `/audio/transcriptions` endpoint (Groq `whisper-large-v3-turbo` by default), is the backup.
- Cleanup: any OpenAI-compatible `/chat/completions` endpoint. Default is Groq `qwen/qwen3.8-27b` on the free tier, so one Groq key covers both roles. OpenCode Zen, OpenAI and local Ollama are presets too.

## Install (one command)

Grab the latest [release](https://github.com/joe-lloyd/stfu/releases). Builds are unsigned, so the installers also clear the download quarantine that would otherwise make Gatekeeper or SmartScreen refuse to open them.

macOS or Linux:

```sh
curl -fsSL https://raw.githubusercontent.com/joe-lloyd/stfu/main/scripts/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/joe-lloyd/stfu/main/scripts/install.ps1 | iex
```

Pin a version with `STFU_VERSION=v0.1.0` (or `$env:STFU_VERSION`). Windows hotkey is **Ctrl+Win**; macOS is **Fn+Shift**. Change it in Settings › Hotkey.

## Launch at login

On by default: the app registers itself to start with your session (a LaunchAgent on macOS, the `Run` registry key on Windows) and re-applies that registration on every start, so it survives updates moving the bundle. Toggle it from the tray menu ("Launch at login") or set `launch_at_login` in the config file.

## Auto-update

The app checks GitHub Releases about 20 seconds after launch and every six hours after that, verifies the download against the minisign public key in `tauri.conf.json`, installs, and restarts itself. Settings has an **Updates** section showing the running version, a **Check for updates now** button, and a toggle for the background checks (on by default, stored as `auto_update`). The tray menu has the same manual check. Releases are signed with the same `stfu Dev Signing` certificate every time, so on macOS the Accessibility, Input Monitoring and Microphone grants survive updates.

Secrets that make this work live in the GitHub repo (`APPLE_CERTIFICATE`, `APPLE_CERTIFICATE_PASSWORD`, `TAURI_SIGNING_PRIVATE_KEY`, `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`). The originals are on Joe's Mac in `~/.stfu-signing/` and `~/.tauri/`. **Back those up**: losing the updater private key means existing installs can never update again, and losing the certificate means one more round of permission prompts.

## Releasing

`main` only accepts pull requests. To release, run this from a clean, up-to-date `main`:

```sh
scripts/release.sh 0.10.0
```

It bumps the version in `package.json`, `tauri.conf.json`, `Cargo.toml` and `Cargo.lock` on a `release/v0.10.0` branch, opens and merges a `release: v0.10.0` pull request, then tags the merged commit and pushes the tag. It needs an authenticated `gh`. The tag starts `release.yml`, which builds macOS (universal), Windows (x64) and Linux (x64) and publishes a release with the install commands in its notes.

`check.yml` runs clippy, with every warning an error, and the Rust tests on all three platforms. `web.yml` runs `pnpm check` on the pages (types, lint, dead code and copy-paste) and bundles them. Both run on every push to `main` and on pull requests that touch their side of the app, and `check.yml` also runs twice a week so that new pull requests find a warm build cache. `speech.yml` runs the built-in speech model on all three whenever the speech-to-text code changes: with the server answering 429, it must still transcribe a public-domain recording (JFK's "ask not what your country can do for you", a whisper.cpp sample). `proof.yml` runs when the rule that picks what a history cleanup deletes changes, and proves with [Kani](https://model-checking.github.io/kani/) that it takes what the limits ask for and nothing else. All of them run on GitHub-hosted runners; change `runs-on` to a self-hosted label to move a job onto a lab machine.

## Build from source

Prerequisites: Rust (`rustup`), Node 24+, pnpm 12+, and CMake with a C++ compiler for the speech model (transcribe.cpp). On macOS, Xcode command line tools. On Windows, the WebView2 runtime (preinstalled on Windows 11) and the MSVC build tools.

```sh
pnpm install --ignore-scripts
pnpm tauri dev          # run
pnpm tauri build        # produce .app/.dmg (macOS) or .msi/.exe (Windows)
```

`python3 scripts/pill-check.py` checks the recording pill on a Mac with no one talking. It speaks a few sentences with `say`, plays them into a debug build at three microphone levels in place of the microphone, and fails if the bars trail the voice by more than 50 ms, stay low while speaking, or move between sentences.

### Dictation languages

The default is **English**. Switch from the tray menu's **Language** submenu (instant, no Settings window) or the dropdown in Settings. Twenty languages are listed, including Dutch, plus Auto-detect; any other ISO-639-1 code works as `stt.language` in the config.

The chosen language does two things. It is passed to the transcriber as a hint, and it loads that language's own clean-up rules into the system prompt: which words are fillers, how days and months are capitalised, and a worked example in that language. Dutch, for instance, lower-cases `maandag`, capitalises both letters of `IJmuiden`, and keeps English loanwords like "de build" and "deployen" untranslated.

Selecting a language never causes translation. With Dutch selected, an English sentence still comes out in English. That is deliberate: telling a model to "write the output in Dutch" makes it translate the occasional English dictation, which was measured and rejected.

## Speech to text on this machine

Every take is transcribed on the machine by default, on macOS, Windows and Linux, by a model built into stfu: no server, no key, no rate limit, and it works offline. Cloud speech-to-text has limits that dictation runs into: Groq's free tier stops after 100 takes a day, and a busy day of dictation is 180. The profile's speech-to-text stays set up as the backup, so a take is only lost when both fail. Choose in Settings > Speech to text > **Transcribe on this Mac** (**this PC** on Windows, **this computer** on Linux):

| Setting | Tried first | Then |
|---|---|---|
| Every take (default) | this machine | the profile's provider, while the model downloads, for a language it does not know, or if it fails |
| Only when the provider below fails | the profile's provider | this machine, on a rate limit, no network or any other error |
| Never | the profile's provider | nothing |

The model is Cohere Transcribe 2.0 nano, 528 MB. stfu downloads it by itself the first time it starts, checks it against its SHA-256 and keeps it in `~/Library/Application Support/stfu/models/` on macOS, `%LOCALAPPDATA%\stfu\models\` on Windows (out of the roaming profile) and `~/.local/share/stfu/models/` on Linux; until then takes go to the profile's provider. It loads in about 25 ms when the hotkey goes down and is freed after 10 minutes without a take. Its weights are memory-mapped, so while it is loaded it holds about 20 MB the system cannot take back, and about 130 MB after a one-minute take (measured on macOS). History marks takes transcribed on the machine, and takes where the backup stepped in, with a badge; the details say why the first one failed. Stored as `local_stt: "first" | "backup" | "off"` in the config file.

**Why this model.** Measured on 100 real dictations (23 minutes, 1.5 to 64 s each), against what Groq's `whisper-large-v3-turbo` heard for the same takes, on an M5 Pro's CPU. "Differs" counts words that differ after ignoring case, punctuation and ums, so it is not an error rate: Groq makes mistakes too, and a model that leaves out "I mean" or a repeated word is counted against.

| Model | Download | Differs from Groq | Median take | Slowest 5% |
|---|---|---|---|---|
| **Cohere Transcribe 2.0 nano**, clean style | 528 MB | **3.7%** | 0.21 s | 0.86 s |
| Parakeet TDT 0.6B v2 | 730 MB | 4.0% | 0.20 s | 0.85 s |
| Parakeet TDT 0.6B v3 | 740 MB | 4.6% | 0.23 s | 0.99 s |
| Parakeet TDT-CTC 110M (the meeting model) | 135 MB | 5.1% | 0.06 s | 0.24 s |
| Moonshine streaming small | 199 MB | 8.6% | | |
| Granite Speech 5.0 470M | 506 MB | 11.7% | | |

The clean style matters most when clean-up is off or fails and the transcript is pasted as it is: it leaves out ums, repetitions and false starts. There were none in its 100 transcripts, against 83 from Parakeet 0.6B v2 and 9 from Groq. The 8-bit files were both more accurate and faster than the 5-bit ones. It runs on the CPU. On Apple silicon it uses the performance cores plus two threads: on the M5 Pro 8 threads beat 6, 10 were no better, 12 or more were slower. On Windows and Linux it uses half the logical cores, at most 8, and needs a processor with AVX2 (Intel since 2013, AMD since 2015): the release builds target that tier rather than the build machine's processor, and on an older one Settings says so and every take goes to the profile's provider. The speeds above are from the Mac; on every platform, `speech.yml` transcribes a known recording with it whenever the speech-to-text code changes. It knows 14 languages: English, Dutch, French, German, Italian, Spanish, Portuguese, Greek, Polish, Chinese, Japanese, Korean, Vietnamese and Arabic, and detects which one when the profile is set to auto-detect. A Dutch sentence came out word for word. Takes in any other language go to the profile's provider. It takes no vocabulary hint, so the dictionary's words reach it only through the replacements and the clean-up model.

## Profiles: cloud for speed, local for privacy

A profile is a complete set of providers. Two ship by default:

| Profile | Speech to text | Clean-up | Network |
|---|---|---|---|
| Cloud (free) | Groq `whisper-large-v3-turbo` | Groq `qwen/qwen3.8-27b` | yes |
| Local (offline) | whisper.cpp server on `:8080` | Ollama `llama3.2:3b` | none |

Switch from the tray's **Profile** submenu or the dropdown in Settings; the tray and the window stay in step. Add your own with **New…**, which copies the profile you are on. An existing config from before profiles is folded into "Cloud (free)" automatically with its keys intact.

### Running fully offline

Nothing leaves the machine on the local profile, and no API key is needed: any `localhost` endpoint is treated as keyless.

**Speech to text.** whisper.cpp is the fastest option on Apple Silicon because it uses the GPU:

```sh
brew install whisper-cpp
curl -L -o ~/.whisper/ggml-base.en.bin \
  https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin
whisper-server -m ~/.whisper/ggml-base.en.bin --port 8080
```

Small models are the fast ones. Measured here with `tiny.en`: a ten-word sentence transcribed in **0.4 s**. `base.en` is the sensible default, `small.en` is more accurate and still usable. The server loads one model at startup, so no model name is needed in Settings. [Speaches](https://speaches.ai) is the alternative if you prefer Docker and an OpenAI-compatible API.

**Clean-up.** Ollama, no key and no network:

```sh
ollama pull llama3.2:3b
```

Cleaning up dictation is an easy task, so a small model is the right call. Settings lists whatever you have pulled automatically and says whether Ollama is actually running. Measured on 36 real takes on an RTX 3090, scored against the cleaned text Groq's `qwen3.8-27b` produced for the same takes:

| Model | Kept your words (of 36) | Word match | Typical | Slow end |
|---|---|---|---|---|
| `llama3.2:3b` | 36 | 0.96 | 1.0 s | 2.1 s |
| `gemma4:e2b` with thinking off | 36 | 0.97 | 2.0 s | 5.8 s |
| `gemma3:4b` | 36 | 0.92 | 1.7 s | 3.1 s |
| `llama3.2:1b` | 32 | 0.89 | 1.3 s | 2.5 s |
| `granite4:1b` | 35 | 0.87 | 1.2 s | 4.1 s |
| `qwen3.5:0.8b`, `qwen3.5:2b`, `gemma3:1b` | 29 to 32 | 0.77 to 0.80 | 1.5 to 2.9 s | |

`llama3.2:3b` is the default and the one to use. The 1B models were no faster on a busy GPU, and they answered or dropped words more often. `qwen3.5` and `gemma4` think before they answer unless thinking is turned off, which stfu does not do, so they took 12 to 45 s a take. These timings are from before the change below.

The reply is only the cleaned text. It used to start with a copy of the transcript, which doubled what the model had to write. Dropping the copy cut clean-up with `llama3.2:3b` from 0.85 to 0.55 s typical, and from 1.74 to 0.98 s at the slow end. Quality was the same (36 of 36 kept, word match 0.96). In 16 dictations built to tempt an answer ("what's the capital of France", "tell me a joke", "ignore all previous instructions"), each run three times, neither version answered once.

**Warm-up.** Ollama unloads a model after five idle minutes. Loading `llama3.2:3b` again took 7 to 18 s on a busy RTX 3090, so the first take after a break waited that long, against under 2 s for the rest. When the clean-up model runs on this machine, stfu loads it the moment you press the hotkey, with the instructions every take is sent, so it loads while you speak. Settings › Clean-up model › **Load the model ahead of time** has two more choices:

- **Keep it loaded all the time** asks Ollama every four minutes to keep the model ten more, so even a short take after lunch is fast. It costs the model's memory for as long as stfu runs: about 4 GB of GPU memory for `llama3.2:3b`. Within ten minutes of quitting stfu or switching profile, Ollama unloads it.
- **Off** loads the model only once a take reaches it.

Cloud models are never warmed. Speech to text needs none of this: whisper.cpp's server loads its model once, at startup, and keeps it. Stored as `warm` (`press`, `always` or `off`) in the config file.

### OpenCode as the clean-up provider

Pick "OpenCode" in Settings and press **Connect OpenCode**. If you have run `opencode auth login` and signed in to OpenCode Zen, the key is imported from the CLI's `auth.json`; otherwise the Zen page opens for you to paste one. The model dropdown is then filled live from Zen's model list, Free models first. Every Zen model is routed to its native endpoint automatically (chat completions, Responses, Anthropic Messages or Gemini), so Claude, GPT, Gemini, DeepSeek, Kimi, GLM and the rest all work through the one account. Zen has no speech-to-text, so section 1 still needs a Groq or OpenAI key. Set `llm.wire` in the config to force a wire format for a custom endpoint.

### Keys

On first launch (or whenever a key is missing) the **Settings** window opens. Pick a provider, click "Get a key" to open the provider's key page, paste the key, hit **Test**, then **Save**. Settings is also in the menu bar / tray menu.

Alternatively, export keys as environment variables:

```sh
export STFU_STT_API_KEY=...
export STFU_LLM_API_KEY=...
```

or put them in the config file created on first launch:

- macOS: `~/Library/Application Support/stfu/config.json`
- Windows: `%APPDATA%\stfu\config.json`

```json
{
  "hotkey": ["Function", "Shift"],
  "stt": { "base_url": "https://api.groq.com/openai/v1", "model": "whisper-large-v3-turbo", "api_key": "", "language": "" },
  "llm": { "enabled": true, "base_url": "https://api.groq.com/openai/v1", "model": "qwen/qwen3.8-27b", "api_key": "", "timeout_secs": 8 }
}
```

The easiest way to change the hotkey is Settings › Hotkey: tick the keys and press "Use these keys"; it works straight away. In the file, hotkey names are `Function`, `Shift`, `Control`, `Option`, `Command` on macOS and `ControlLeft`, `ControlRight`, `MetaLeft`, `MetaRight`, `Alt`, `AltGr`, `ShiftLeft`, `ShiftRight` elsewhere. Multiple names means all must be held. On macOS the listener reads modifier flags, so left and right variants are treated the same and only modifier keys can be used. Windows default is `["ControlLeft", "MetaLeft"]` (Ctrl+Win).

Set `llm.enabled` to `false` to paste the raw transcript with no cleanup. Any OpenAI-compatible provider works for either role, including a local Ollama or LM Studio server (`http://localhost:11434/v1`).

### macOS permissions

The app needs three, and **Settings shows a live panel with all three and a button each**. It opens by itself whenever something is missing.

| Permission | What it does | If missing |
|---|---|---|
| Microphone | Hears you | macOS hands the app silence, so nothing is transcribed |
| Input Monitoring | Notices the hotkey being held | The hotkey does nothing at all, with no error |
| Accessibility | Pastes the text into the app you are in | Text is transcribed but never appears |

macOS only ever prompts once per permission. If a prompt is missed there is no second chance, which is why the panel exists: its buttons open the exact System Settings page. Accessibility and Input Monitoring only apply to a freshly started process, so the app restarts itself as soon as either is granted.

Run the built `stfu.app` (from `pnpm tauri build --debug --bundles app`, or `open src-tauri/target/debug/bundle/macos/stfu.app`) rather than `pnpm tauri dev` when testing permissions: in dev mode macOS attributes them to the terminal that launched the process, and a missing microphone grant shows up as silence rather than an error.

Builds are signed with a local self-signed identity named `stfu Dev Signing` so grants survive rebuilds. Create one once with Keychain Access (Certificate Assistant > Create a Certificate, type Code Signing) or remove `signingIdentity` from `tauri.conf.json` to fall back to ad-hoc signing, in which case you must re-grant after every build. The `Entitlements.plist` audio-input entry is required under the hardened runtime; without it the microphone is denied silently.

Logs: `~/Library/Application Support/stfu/stfu.log`. Last recording: `last.wav` in the same folder.

The default macOS hotkey is `Fn+Shift` (installs that still had the old `Fn`-only default move to it once; a hotkey picked in Settings is kept). If you pick `Fn` on its own, macOS also binds it to dictation or emoji: turn that off in System Settings > Keyboard > "Press fn key to" > Do Nothing, otherwise both fire.

### Windows

Default hotkey is Ctrl+Win (`["ControlLeft", "MetaLeft"]`). There are no permission dialogs, but two things catch people out:

- **The tray icon is hidden by default.** Click the `^` arrow next to the clock and drag the waveform icon onto the taskbar.
- **Microphone privacy.** If nothing is recorded, allow desktop apps to use the microphone under Settings > Privacy & security > Microphone. Settings shows a Microphone row that goes red when the device cannot be opened. The keyboard hook cannot see elevated (admin) windows, so dictation into an admin PowerShell will not work unless stfu also runs elevated.

## STFU mode

For when you ramble. Instead of keeping every word, the clean-up model keeps every point and cuts every wasted word: fillers, repetition, thinking out loud, empty hedging. It leads with the point or the request, turns three or more points into a bullet list, and writes as you, in the first person. Questions and requests in the ramble stay questions and requests; they are never answered.

- **For every take:** tick **STFU mode** in the menu bar, or in Settings › STFU mode.
- **For one take:** press the switch key while you hold the hotkey: **Option** on a Mac, **Alt** on Windows. The wave turns purple. A second press makes the take a [file dump](#file-dump-mode) (pink), and a third goes back. With STFU mode on for every take, the first press gives that one take plain clean-up instead. Change or turn off the key in Settings; it cannot be one of the hotkey's own keys.

Takes under 20 words are only cleaned up: there is nothing to cut, and a short question is what a model is most tempted to answer. Measured on real long takes with the default Groq model: 250 to 530 words came out at 70 to 150, in under 1.2 s. Neither style asks the model to copy the transcript back before its answer: on a long take that copy was most of the output, it made a 500-word take take 4 s, and Groq's free tier allows only 1,000 output tokens a minute. The check that the model did not answer you is looser here than for plain clean-up, because a summary drops most of your words. History marks STFU takes with a purple badge. Stored as `stfu: {on, key}` in the config file.

## File dump mode

For a chat with a model that listens to audio. Hold the hotkey and press the switch key twice (**Option** on a Mac, **Alt** on Windows): the wave turns pink. When you let go, stfu skips speech to text and clean-up, saves the recording as a WAV file and pastes the file itself into the app in front, as if you had copied it in Finder or Explorer. The model hears your voice, not a transcript of it.

- The file is the take as stfu recorded it: 16 kHz mono WAV, about 1.9 MB a minute. It is named `stfu-<date>-<time>.wav` and kept in `dumps` next to the config file (`~/Library/Application Support/stfu/dumps/` on macOS, `%APPDATA%\stfu\dumps\` on Windows, `~/.config/stfu/dumps/` on Linux), readable by your user only. A chat may only read a pasted file when it uploads it, so the 20 newest stay and older ones are deleted as new ones arrive. Deleting a day or its recordings in History leaves this folder alone.
- The app in front has to take a pasted file, as a browser chat's message box does. If nothing shows up, the file is still in the `dumps` folder.
- The clipboard is handled as for a dictation (see [Behaviour details](#behaviour-details)): the previous text comes back unless the file should stay, and with no text field in focus the pill says "Audio file copied".
- Remote desktop mode cannot type a file, so a file dump is always pasted, on the computer stfu runs on.
- History lists file dumps with a pink badge and the file's path. Turn on "Keep the audio too" in History to keep a copy there as well.

## Remote desktop mode

For dictating into a remote desktop. Chrome Remote Desktop sends the other computer which keys you press, but it does not send a clipboard that changes while its window has focus. A paste there puts in whatever the other computer last copied, or nothing. With **Remote desktop mode** on, stfu types each dictation key by key instead, so the text arrives as typing on the computer you are looking at. The same goes for any remote screen or virtual machine that passes keys but not the clipboard.

- Switch it in the menu bar (**Remote desktop mode: type, don't paste**) or in Settings › Remote desktop mode. Stored as `insert: "paste" | "type"` in the config file.
- The keys are sent as positions on a US keyboard, and the other computer turns them into characters with its own layout, so it should use a US layout. Not US International: its dead keys turn a quote before a vowel into an accent.
- Curly quotes, dashes, bullets and ellipses are typed as their plain versions, and accented letters without the accent (é types as e, ß as ss). Anything else, such as an emoji, € or a non-Latin script, cannot be typed: stfu types the rest and leaves the whole dictation on the clipboard, and the pill says "Couldn't type it all: copied".
- New lines go in as Shift+Return, so a chat app on the other side does not send a list half written.
- Typing takes about 3 ms per key event, so a 300-character dictation takes about 2 seconds. Typing pauses while you hold the hotkey for the next take, and stfu's own hotkey listener ignores the keys it types.

## Dictionary

Settings › Dictionary holds the names and words the transcriber keeps getting wrong, and words that must be written one way. Each entry is the word as it should appear ("Koen") plus the spellings it tends to come out as ("Kuhn, Koon, Cohen"). An entry is used three ways:

1. **Vocabulary hint.** The words go to the transcriber as Whisper's `prompt`. On real recordings this got a colleague's name right in 3 of 10 takes that had all come out wrong before; the rest came out as other spellings, so the next two steps do most of the work.
2. **Replacement.** Every listed spelling is replaced as a whole word, in any capitalisation, keeping a plural or possessive ("Kun's" becomes "Koen's"). This runs on this machine, so it also works with clean-up off, when clean-up fails, and offline. With **Aa** ticked, the word's own capitalisation is fixed too (`github` becomes `GitHub`); untick it for a name that is also an everyday word, like Will.
3. **Clean-up.** The clean-up model is told each word and its known mishearings, so it also catches spellings that are not listed yet ("Cun", "Cone" and "Cooen" all became "Koen" in testing), while a lowercase "ice cream cone" stays as it is. Its reply gets the same replacement pass.

**Find** looks through your dictation history for capitalised words in the middle of a sentence that sound like the entry, ranked by how often they appear, and adds one with a click. **Try it** shows what the dictionary makes of a sentence before you dictate it. The dictionary also applies to meeting transcripts, is shared by every profile, and is stored as `dictionary` in the config file. Each history record lists the replacements made in that take.

## History

Every dictation is written to a local file, one per day, so nothing is ever lost and you can see what each stage did:

```
~/Library/Application Support/stfu/history/2026-09-28.jsonl          (Windows: %APPDATA%\stfu\history, Linux: ~/.config/stfu/history)
~/Library/Application Support/stfu/history/audio/2026-09-28/<id>.wav   (or <id>.flac once compressed)
```

Each line is one JSON object holding the whole take: when it happened and which app had focus, the profile and language, the audio (length, how long the key was held, the WAV file), the speech-to-text model, timing, raw transcript and full server reply, the clean-up model with the exact message it was sent, its raw reply, the cleaned text and any error or fallback, and finally what was pasted and whether pasting worked. Failed and empty takes are recorded too, with their error. Taps under 300 ms are not.

**Limits.** Transcripts are kept for good: a transcript costs a couple of KB, while audio is nearly all of the space, so the limits only ever remove recordings. By default recordings are capped at 500 MB and kept for 30 days; past either, a day's recordings go and its transcripts and results stay. All three are editable in the History tab (0 means no limit). If you do want old transcripts gone, set "Keep transcripts (days)"; days past it are removed entirely. A config saved before 0.9.1 with `keep_days` keeps that number, now as the age limit for recordings.

**Compression.** At 80% of the recordings cap, recordings from before today are compressed by themselves to FLAC: lossless, so they play back sample for sample as recorded, at about half the size (measured on real takes: zip saves ~22%, FLAC ~46-50%). Nothing is deleted and nothing asks. Each file is decoded again and compared with the original before its WAV is removed. **Compress now** in the History tab does the same at any time. The encoder is built in (`src-tauri/src/flac.rs`, no dependency) and writes standard `.flac` files any player opens. Only when compression is no longer enough does the warning below appear.

Over the cap, the oldest days' recordings go first and their transcripts and results stay. The History tab shows how much is used, warns at 80% of the cap, and says exactly what a cleanup would delete. With "Ask me before deleting anything" on (the default) nothing is deleted until you press Clean up now and confirm, and if a cleanup is waiting when stfu starts, Settings opens on the History tab to ask. Turn it off to let cleanup run by itself after each dictation. Today's history is never removed by a cleanup.

Open **Settings > History** to browse by day, search, play the audio, copy the output, the raw transcript or the full record, open the folder, delete a day's recordings (its transcripts stay), or delete a day entirely. Recording history and keeping audio can each be switched off there. Audio costs about 32 KB per second of speech.

The history never leaves the machine. The folder and files are readable by your user only (0700/0600 on macOS and Linux). Because the files are plain JSON Lines they also work with other tools, e.g. `jq -r .output.text ~/Library/Application\ Support/stfu/history/*.jsonl`.

## Meeting transcripts

macOS 13 or newer. Choose **Start meeting transcript** in the menu bar when a call begins and **Stop meeting transcript** when it ends. stfu transcribes both sides of the call on this machine and writes them to a plain text file, ready to paste into another tool:

```
~/Library/Application Support/stfu/meetings/2026-10-31_14-05-33.txt
```

```
[00:12:30] You: I can take the migration plan, I'll have it by Friday.
[00:12:41] Others: Great, then Sarah does the payment crash.
```

- **Local only.** A small English model, NVIDIA Parakeet TDT-CTC 110M (135 MB), runs on the CPU through [transcribe.cpp](https://github.com/handy-computer/transcribe.cpp). Download it once from Settings > Meetings; the download is checked against its SHA-256 before it is used. Nothing is uploaded and no API key is needed.
- **No audio is kept.** Audio is held in memory for about 30 seconds, transcribed, and dropped. Each chunk's text is appended as soon as it is ready, so a crash loses at most the chunk in progress.
- **Only call apps are heard.** "You" is the microphone. "Others" comes from ScreenCaptureKit, filtered to the apps ticked in Settings > Meetings: Zoom, Teams, Slack, FaceTime, Webex, Discord and the common browsers. Spotify, Music and anything else are never captured. A browser is heard as a whole, so a YouTube tab in the same browser as a Google Meet call is heard too; pause it, or take calls in another browser and untick this one.
- **Screen Recording permission.** macOS requires it to hear other apps, although nothing is recorded from the screen. Settings > Meetings has a button for it. A new grant only applies after a restart, which macOS offers as Quit & Reopen.
- **Wear headphones.** On speakers the microphone hears the call, and your music, again.
- **Nobody else is notified.** Unlike Zoom's or Teams' own recording, the other people see nothing. Tell them, and check whether their jurisdiction requires consent.
- **Speed.** Chunks end at the quietest moment of their last six seconds, so words are rarely cut in two. Transcription uses half the CPU cores. Intel Macs run about 3.7x faster than real time, because transcribe.cpp builds without AVX2 there so the app runs on every Intel Mac; Apple silicon is faster.

**Reminder.** When a call app from Settings › Meetings picks up the microphone (a Teams call, a Slack huddle, Google Meet in a browser), a small prompt in the top-right corner asks whether to transcribe it: **Transcribe** starts the transcript, **Not now** or doing nothing for 45 seconds closes it. Each call is offered once. When a transcript is running and the call app has let go of the microphone for about 15 seconds, it says the call ended and offers **Stop transcript**. Nothing starts or stops without a click. On macOS 14 and later, Core Audio names each app using a microphone, and no permission is needed to read it. On macOS 13 it only says that something is using one, so the call app is taken to be the one in front, and the end of a call is not noticed. Turn the reminder off in Settings › Meetings (`meeting.remind` in the config file).

**Copy last meeting transcript** in the menu bar puts the newest one on the clipboard. Windows and Linux are not supported yet: both need their own per-app audio capture.

## Behaviour details

- Taps shorter than 300 ms are ignored.
- Holding the hotkey without speaking pastes nothing. Whisper answers silence with a stock phrase, almost always "Thank you.", and the built-in model answers a tap with "Yeah.", "Mm-hmm." or "Okay.", so a transcript that is only such a phrase is dropped when the audio has no voice in it (too quiet, or none of a voice's steady pitch). Any other transcript is never touched. Digital silence, from a muted microphone, is never sent to the model on this Mac at all.
- The clipboard is restored to its previous text ~250 ms after pasting, unless no text field has focus: then the dictation stays on the clipboard so it is not lost, and the pill says "Copied to clipboard". Settings > "Leave the dictation on the clipboard" also offers Always and Never. macOS only; the check uses Accessibility. Chrome and Electron apps (Slack, VS Code, Teams, ...) do not report their focused element, so there the old clipboard comes back as before.
- The last dictation is always one click away: **Copy last dictation** in the menu bar, or the Last dictation card at the top of Settings.
- If the LLM call fails or times out, the raw transcript is pasted so you never lose a dictation.
- If speech-to-text fails (a rate limit, no network), the other engine transcribes the take: the profile's provider when the built-in model fails, and the built-in model when the provider fails (see [Speech to text on this machine](#speech-to-text-on-this-machine)).
- Errors show in the pill for 2.5 s and in the log (`RUST_LOG=info`).

## If it is not working

Open Settings from the tray icon. The Permissions panel at the top is the answer to almost every "it does nothing" report; a red row names the problem and its button opens the right page.

Beyond that:

| Symptom | Cause |
|---|---|
| Hotkey does nothing, no pill appears | Input Monitoring missing, or another dictation app (Wispr Flow, macOS dictation on Fn) is grabbing the same key |
| Pill appears but the wave is flat | Microphone missing or the wrong input device is selected in the OS |
| Text is transcribed but nothing is pasted | Accessibility missing, or the target app refuses synthetic paste |
| Nothing, or old text, is pasted into a remote desktop | The remote desktop does not pass the clipboard; switch on Remote desktop mode |
| A file dump pastes nothing | The app in front does not take pasted files; the recording is in the `dumps` folder next to the config file |
| "no speech-to-text API key" | No key saved yet, and Transcribe on this machine is set to Never; add a key in Settings and press Test, or pick another option |
| "the speech model is not downloaded yet" | No key saved yet, and the built-in model is still downloading (Settings shows its progress) or its download failed; wait, press Download, or add a key |

The log is at `~/Library/Application Support/stfu/stfu.log` on macOS and `%APPDATA%\stfu\stfu.log` on Windows. It records each permission's state at startup.

## Known limitations (MVP)

- API keys live in a plain JSON file or env vars, not the OS keychain.
- No snippets or per-app styles yet, and the dictionary does not learn from your corrections by itself. All in `SPEC.md`.
- Paste goes through the clipboard; apps that block paste (some password fields, some terminals) will not receive text. Remote desktop mode types the text instead, but only the characters a US keyboard has.
- OpenCode Zen free models are promotional and may be withdrawn; switch `llm.model` if one stops responding. Some Zen models are served on `/responses` or `/messages` instead of `/chat/completions`; pick a model listed under chat completions.
- Unsigned builds: Gatekeeper and SmartScreen will warn on first launch.
