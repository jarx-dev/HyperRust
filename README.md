<p align="center">
  <b>English</b> | <a href="README.pl.md">Polski</a>
</p>

<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" width="112" alt="HyperRust icon">
</p>

<h1 align="center">HyperRust</h1>

<p align="center">
  <b>Dictation for AI agent prompts on Windows, written in Rust.</b><br>
  Hold a hotkey, speak, let go, and the text lands in the active window a quarter of a second later.
</p>

<p align="center">
  <b><a href="https://github.com/jarx-dev/HyperRust/releases/latest">Download the latest version</a></b>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Rust-Tauri%202-orange?logo=rust" alt="Rust, Tauri 2">
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4?logo=windows" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/license-MIT-green" alt="MIT license">
</p>

<p align="center">
  <img src="docs/screenshots/en/overview.png" alt="Settings window, Overview page: hotkey, mode, providers, account balances and recent dictations">
  <br><sub>All screenshots show demo data (made-up dictations and balances).</sub>
</p>

> The interface is in English or Polish: new installations start in English, and General → Language / Język switches it.

---

## Why

Dictating commands to Claude Code, Codex or ChatGPT is faster than typing, but only if the tool
doesn't make you wait. HyperRust focuses on the time from releasing the key to seeing the text.
With streaming enabled on a supported model, transcription starts while you speak.
Batch recognition and optional text cleanup run after you release the key.

When GPT-6.3 Astra came out, I found it particularly good at following what was happening
in a video. That's why I added [narrated screen recording](#narrated-screen-recordings-for-t3).
Now I can show an agent the exact state of a project, click through the steps that reproduce
a bug and say what I expected to happen while the relevant screen is still in view.

Here's how dictation works:

```
keyboard hook (WH_KEYBOARD_LL) → microphone (WASAPI, 16 kHz mono, 300 ms from before the keypress)
  → live STT (WebSocket) → [LLM post-processing, SSE streaming]
  → clipboard + Ctrl+V → restore the previous clipboard
```

## Features

**Dictation**
- Global dictation hotkey, `Ctrl+Shift+Space` by default: hold it (push-to-talk) or double-tap it
  (recording without holding). It can be a lone modifier, e.g. `RightCtrl`. Escape cancels.
- A short beep at the start and end of the recording, and a recording indicator with a level meter
  that doesn't steal focus. Click it to finish dictating, or click the mode name to switch modes.
- Resilience: if streaming fails, the same recording is sent as a batch; if the LLM fails, the raw
  transcript is pasted. A second ElevenLabs account takes over dictation when the first one runs
  out of credits.
- Offline backup: when the provider fails or there is no internet, a local model
  ([TinyASR](https://github.com/dkaraush/tinyasr) by Telegram, 75 languages) recognizes the
  recording on your CPU. It is less accurate with names and technical terms, so it only steps in when
  the cloud cannot. The app downloads it once (about 35 MB), tells you when there is a newer model and
  updates it with one click on the "Speech recognition" page.

<p align="center"><img src="docs/screenshots/en/overlay.png" width="420" alt="Recording indicator with a sound wave and the mode name"></p>

**Modes and post-processing**
- "No AI" pastes the transcript as is, "Text cleanup" fixes
  punctuation and filler words, and "Agent prompt" edits minimally: it removes
  "um"s and self-corrections and fixes technical names ("git check out" → `git checkout`), but
  leaves your words and tone alone.
- Each mode can have its own model and prompt. The backend can be OpenRouter, any
  OpenAI-compatible endpoint (e.g. CLIProxy on a subscription), `claude -p` or `codex exec`.
- A dictionary of names that speech recognition tends to mangle (`Claude Code = Cloud Code`): it is
  passed to ElevenLabs as a hint, added to the prompt, and used to fix the pasted text even
  without AI.
- A ranking of post-processing models, refreshed daily: every new OpenRouter chat model gets the
  same Polish dictations, a blind judge scores the output, and the table shows score, time and
  cost. You pick a model from the ranking with one click.

<p align="center"><img src="docs/screenshots/en/modes.png" alt="Modes page: active mode, mode type, model and prompt"></p>

**Overview and history**
- ElevenLabs and OpenRouter balances with a forecast of how long they will last, also in the
  tooltip of the tray icon.
- New STT and LLM models from the last 45 days, usage over 7 and 30 days, stage timings and the
  cost of each dictation.
- When the vendor of your speech recognition model adds a newer one, a Windows notification (once)
  and a bar in the settings window tell you.
- Dictation history with search: the raw transcript next to the pasted text.

<p align="center"><img src="docs/screenshots/en/history.png" alt="History page: dictations grouped by day with the transcript and the result"></p>

**Appearance**
- Light and dark theme following the Windows setting; the interface in English or Polish.

<p align="center"><img src="docs/screenshots/en/dark.png" alt="Settings window in the dark theme"></p>

## Speed

Measured from the moment the key is released, with 12 s of Polish speech:

| Setup | Time |
|---|---|
| ElevenLabs live, "No AI" mode | 0.21–0.30 s |
| ElevenLabs live + Gemini 3.1 Flash Lite via OpenRouter | 0.96–1.18 s |
| ElevenLabs live + Haiku 5.5 via OpenRouter | 1.49–1.75 s |
| Recognition and Haiku 5.5, both via OpenRouter (no streaming) | 2.23–2.49 s |

Pasting takes a few milliseconds. Full measurements, a comparison of providers and models, and the
reasoning behind the defaults (in Polish): [docs/szczegoly.md](docs/szczegoly.md).

## Download

The ready-made EXE is on the [releases page](https://github.com/jarx-dev/HyperRust/releases/latest).
Download it to a writable folder, e.g. `%LOCALAPPDATA%\HyperRust\`, and run it; there is no
installer (Windows 10 or 11, WebView2 is part of the system). The app downloads later releases
itself when you are not dictating. The file is not signed, so the first time Windows may warn about
an unknown publisher: "More info" → "Run anyway".

First run for dictation (for video only, skip to [screen recording](#narrated-screen-recordings-for-t3)):

1. The settings open. On the "API keys" page, enter your [ElevenLabs](https://elevenlabs.io)
   key (speech recognition) and your [OpenRouter](https://openrouter.ai) key (post-processing).
   To use only OpenRouter, select it under **Speech recognition → Provider** and save.
   This uses batch recognition (~1 s slower).
2. Hold `Ctrl+Shift+Space` in any text field, say something and let go.
3. Optionally turn on "Start with Windows", in the tray icon menu or on the
   "General" page.

## Narrated screen recordings for T3

### Set up the recording PC

- **Local MP4** requires Windows 10/11, WebView2, free disk space and a working microphone.
  Allow desktop apps to access the microphone in Windows. To use a different microphone from
  the Windows default, select it in HyperRust under **Sound and microphone** and click **Save**.
  You can record offline without an API key, T3 or a particular AI model. Without a speech
  recognition key, HyperRust opens settings at startup. You can go straight to **Shortcuts**.
- **FFmpeg 7.1 or newer** with `gdigrab`, `libx264` and `aac` is required only for video.
  Assign a shortcut under **Shortcuts → Screen and microphone**. HyperRust checks FFmpeg
  without recording. If it's missing, click **Install FFmpeg** to download and install
  `Gyan.FFmpeg` for your account using WinGet. This starts immediately, independently of
  saving the shortcut. Wait for the check to finish, then save your shortcut.
  If WinGet is unavailable or the check fails, download a [Windows build of FFmpeg](https://ffmpeg.org/download.html#build-windows),
  extract it and add the full path of the folder containing `ffmpeg.exe` (usually `bin`) to your
  user `Path` under **Environment Variables** in Windows. Replace any older version or put
  the new folder before it in PATH. Quit HyperRust from the tray and relaunch it.
- **Optional SRT subtitles** require internet access and an API key under **API keys** for
  the provider selected in **Speech recognition**. Under **Speech recognition → Language**,
  the default is Polish (`pl`) even with the English interface. Set `en` for English or clear
  the field for automatic detection, then save. Only enable subtitles if you agree to send audio.

With a shortcut assigned, opening **Shortcuts** checks FFmpeg again. A failed installation
or restart prompt stays visible until you click **Check again** or restart HyperRust. If FFmpeg is missing
when you try to record, HyperRust opens that page. Nothing is installed automatically.
Use **Check again** after a manual installation. You can also check from PowerShell.
In a new window, check the path and version, then look for `gdigrab`, `libx264` and `aac`:

```powershell
where.exe ffmpeg.exe
ffmpeg.exe -version
ffmpeg.exe -hide_banner -devices | Select-String 'gdigrab'
ffmpeg.exe -hide_banner -encoders | Select-String '\s(libx264|aac)\s'
```

### Record and share

1. Recording is off by default. Open **Shortcuts → Screen and microphone → Change**,
   press a combination such as `Ctrl+Shift+F9` and save. Leave subtitles off for the first test.
2. Hide private windows and notifications on **all monitors**. Press your chosen shortcut.
   When “Screen + mic” appears, demonstrate the problem and speak into the microphone selected
   in HyperRust. A few seconds of narration is enough for the test. Dictation pauses during capture. System audio is excluded.
   By default, a red trail follows the cursor for 0.7 seconds and a ring pulses on each click,
   both on the desktop and in the video. Large cursor movements can shorten the trail.
   Adjust **Shortcuts → Trail duration** from 0.2 to 2.0 seconds in 0.1-second steps.
   This leaves click pulses unchanged. Turn off “Highlight the cursor” to disable both effects.
   Save your settings before recording.
3. Press the shortcut again or click the indicator to save. Recording stops and saves after
   5 minutes. Esc in any app or starting shortcut capture discards the recording. Disable it with Change → Delete → Save.
   Quitting from the tray finishes saving. An encoding error may leave a partial movie in the folder.
4. Explorer selects the MP4 in `%LOCALAPPDATA%\HyperRust\Recordings`. Play it back and check its contents.
   Narration stays local by default. To transcribe it, enable **Shortcuts → Save SRT subtitles**
   and save before recording. After successfully saving the MP4, HyperRust sends microphone audio to
   your speech recognition provider (charges may apply). The video stays on your computer.
   ElevenLabs supplies word timings. For other providers HyperRust sends short clips separately
   and estimates timings from speech pauses. You can dictate while subtitles are being created.
   Wait for transcription to finish (up to 2 minutes) before opening or moving the locked MP4
   or recording another video. The dictation dictionary is not sent with the audio.
   If you're dictating when transcription finishes, open the Recordings folder manually.
   Subtitle errors leave the MP4 intact. Neither file is automatically sent to history or T3.
5. On the recording PC, open the target environment's T3 thread and drag the **MP4 and optional
   matching SRT file** into the composer.
   Wait for the upload, then send a message such as “Review the video and narration with timestamps.”
   A remote agent cannot use a local Windows path. If the server rejects the attachment, manually
   transfer it to a private folder outside Git on the agent's machine and share that path.

## Privacy

- Screen recordings stay local by default. With SRT enabled, HyperRust sends microphone audio
  to your speech recognition provider after saving the MP4. HyperRust never uploads the video.

- Keys are stored only in the Windows Credential Manager (service `HyperRust`), never in the
  settings file. Each key goes only to its own provider.
- Dictated audio goes to the speech-recognition provider you chose, and the transcript goes to the
  post-processing backend you chose. Dictation history stays in
  `%LOCALAPPDATA%\HyperRust\logs\history.jsonl`; only when history is on and you fill in "History
  server" are the newest entries also sent to that address. The application log contains no dictated
  text. After a crash the app also sends the report described below.
- After start-up and then once a day the app downloads OpenRouter's public model list, without a key
  or any data of yours, to check for a newer speech recognition model.
- With "Offline backup" on (the default), it also downloads the offline model from Hugging Face and
  asks there after start-up and then once a day for a newer one. Recordings recognized offline are
  not sent for that; the transcript still goes to your post-processing backend when the mode uses AI.
- Settings: `%APPDATA%\HyperRust\settings.json`. You can turn history off on the "General"
  page.

## Crash reports

When HyperRust crashes (a Rust panic), it sends one anonymous report about it. This is on by
default; turn it off with "Send crash reports" on the "General" page. The change applies once the
settings are saved.

The report holds only the app version (the build id the updater compares), the Windows version and
the place in HyperRust's source code where it crashed (`file:line`). It goes after the first panic
in a run, at most once per run. This is the whole report (three
lines of a Sentry envelope):

```json
{"event_id":"5f0c9a2e7b1d4e3f8a6b0c1d2e3f4a5b"}
{"type":"event"}
{"event_id":"5f0c9a2e7b1d4e3f8a6b0c1d2e3f4a5b","level":"fatal","platform":"native","release":"hyperrust@3f74580-1763800000","environment":"production","contexts":{"os":{"name":"Windows","version":"10.0.26100"}},"exception":{"values":[{"type":"panic","value":"src/controller.rs:123","mechanism":{"type":"panic","handled":false}}]},"fingerprint":["src/controller.rs:123"]}
```

The request also carries the headers `User-Agent` and `X-Sentry-Auth` with the app's name and
version and the project's public key; nothing more.

It never contains:

- the panic message (it can quote a dictation, a file name or a key);
- names or paths of your files, the computer name, your user name, e-mail addresses, dictated text,
  settings, keys, logs or environment variables;
- an installation or user id, breadcrumbs or session data.

For code from libraries, the path keeps only `<crate>/src/...` (e.g.
`tokio-1.48.0/src/runtime/park.rs`), for the standard library `core/src/...`, and for any other
absolute path only the file name, so no directory of the machine that built the EXE is sent.

The report goes to a Rustrak server (open source, Sentry-compatible) at `errors.jarx.pl`, run by
the author. It is not passed to third-party services; the traffic goes through Cloudflare, like any
site behind it. The report has no IP address in it, but the server, like any web server, sees the
connection's IP address in its access log. Only Windows release builds send reports, with a
3-second limit, and any error is ignored. The code is in
[`src-tauri/src/crash_report.rs`](src-tauri/src/crash_report.rs).

## Building

You need Rust (stable), Node.js 22 and pnpm 10.

```sh
pnpm install
pnpm tauri build          # on Windows: src-tauri/target/release/hyperrust.exe
```

On Linux, cross-compiling for Windows:

```sh
cargo install cargo-xwin
pnpm build
cd src-tauri && cargo xwin build --release --target x86_64-pc-windows-msvc --features tauri/custom-protocol
```

A regular build does not update itself. GitHub releases are built by GitHub Actions (the "Wydanie"
(Release) workflow, run manually from `main`): the EXE, `latest.json` for updates, and a build
provenance attestation for the file. Every PR goes through tests, clippy and a Windows build (the
"build" workflow).

Your own server on a Tailscale network (updates after every change, collecting dictation history
to tune the prompt, a daily ranking of post-processing models) is optional:
[docs/wlasny-serwer.md](docs/wlasny-serwer.md).

## Structure

```
src-tauri/crates/core   core without Tauri: settings, hotkey state machine, audio DSP, STT providers,
                        post-processing, dictionary, timing measurement, updates, balance, ranking
                        (tests run on recorded responses in tests/fixtures)
src-tauri/src           the app: keyboard hook, microphone (cpal), pasting, indicator, tray, updater
src/, *.html            settings window and recording indicator (TypeScript, no framework, Vite)
scripts/                your own server (updates, history, ranking) and README screenshots
```

- Tests and lint: `cd src-tauri && cargo test --workspace && cargo clippy --workspace --all-targets -- -D warnings`,
  frontend: `pnpm build` (with `tsc --noEmit`). The `.githooks/pre-push` hook runs the same
  (`git config core.hooksPath .githooks`).
- Tools in `src-tauri/crates/core/examples/`: `smoke` (the whole path on a WAV file), `llm_bench`,
  `prompt_eval`, `catalog`, `balance`, `ranking`. Described in [docs/szczegoly.md](docs/szczegoly.md).
- Manual test on Windows: [docs/windows-manual-test.md](docs/windows-manual-test.md).

## About the author

HyperRust was written by **Jarosław Hartwich** ([github.com/jarx-dev](https://github.com/jarx-dev)).
You can find the same in the app: the "General" page → "About".

If you find HyperRust useful, you can [buy me a coffee](https://buymeacoffee.com/jarx) ☕

<img src="docs/screenshots/en/about.png" width="640" alt="General page with the About section: author, repository link and the Buy me a coffee button">

## License

[MIT](LICENSE). You may use, modify and distribute the code, including commercially.
