<p align="center"><img src="assets/icon-180.png" width="96" alt="OpenDive icon"></p>

# OpenDive

[![CI](https://github.com/KiranTejz20005/OpenDive/actions/workflows/ci.yml/badge.svg)](https://github.com/KiranTejz20005/OpenDive/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/KiranTejz20005/OpenDive)](https://github.com/KiranTejz20005/OpenDive/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Talk, it clicks. OpenDive is a voice and screen agent for Windows and Linux, in one small Rust program.

Hold **Ctrl+Space**, say what you want ("open Notepad and write a shopping list", "turn on dark mode"), let go. OpenDive looks at your screen, plans one command per line, and clicks and types for you. Press **Esc twice** to stop it at any time.

- One `opendive.exe`, about 1.4 MB. No Python, no Electron, no web view, no installer.
- Starts in **Dry run**: it draws what it would do on screen and touches nothing.
- Risky steps (send, delete, pay, passwords, shell commands) ask first.
- API keys live in Windows Credential Manager, never in a file.

**Site:** [kirantejz20005.github.io/OpenDive](https://kirantejz20005.github.io/OpenDive/) · **Code:** this repo

## Quick start

1. Download [`opendive.exe`](https://github.com/KiranTejz20005/OpenDive/releases/latest/download/opendive.exe) from the [latest release](https://github.com/KiranTejz20005/OpenDive/releases/latest) (or the zip / `SHA256SUMS.txt` there), or build it below.
2. Run it. A tray icon appears and a short welcome explains the keys.
3. Add a model key from the tray menu (**API keys…**), where a Test button checks each key, or from a terminal:

   ```
   opendive key set openrouter
   ```

4. Hold **Ctrl+Space** and talk, or click the tray icon and type.
5. When you trust it, switch the tray menu's **Mode** to **Drive**.

No key yet? `opendive demo` runs a dry run with a built-in demo model on a blank fake screen.

`opendive.exe` is a console program. Started from Explorer or the Start menu it hides its own console and runs in the tray; started from a terminal it prints there.

## Linux

OpenDive runs on Linux desktops that use X11, and on apps running under XWayland in a Wayland session. It is one `opendive` binary of about 2 MB that talks to the X server directly, with no C libraries to install.

```
cargo build --release
opendive key set openai        # paste the key, it goes to the keyring
opendive mode drive            # optional; it starts in dry run
opendive                       # a notch appears at the top; hold Ctrl+Space to talk, Esc twice to stop
```

`opendive doctor` shows the display, screens, the tools it found and where keys are stored. `opendive app --live`, `opendive live`, `opendive run "task"`, `opendive mcp` and `opendive bench` work as on Windows.

It uses tools you likely have already:

- Microphone: `pw-record` (PipeWire), `parec` (PulseAudio) or `arecord` (ALSA).
- Voice: `spd-say` or `espeak-ng` (optional).
- Keys: `secret-tool` (libsecret); without it, an owner-only `keys.json` in the data folder.
- Confirmations for risky steps: `zenity` or `kdialog`; without them the risky step is skipped.

There is no tray or settings window on Linux yet: change settings with `opendive key`, `opendive mode` and `opendive provider`, or edit the file `opendive config` prints. Native Wayland apps can't be seen or driven yet, and buttons aren't read as `#N` elements (no AT-SPI yet), so the planner uses coordinates.

## Modes

| Mode | What it does |
|---|---|
| Dry run (default) | Plans and draws on screen; never clicks or types. |
| Drive | Clicks, types and presses keys for you. Risky steps ask first. |
| Guide | Points at what to click; you do the clicking. |
| Background | Keyboard only, no pointer moves, so you can keep using the mouse. Global shortcuts are refused. |

**Private mode** (tray menu) captures only the window that was in front when you asked, even when other windows cover it.

**Live mode** (tray menu, or `opendive live`) listens all the time. Say "OpenDive, …" when the wake word is on, or just talk. Say "stop" to stop.

## Safety

- Every command line passes a safety gate first. Dangerous shell text (`rm -rf`, `Remove-Item -Recurse`, `format`, `shutdown` and the like) is refused, also when it is typed in pieces across several lines.
- Delete shortcuts (shift+delete, ctrl+delete) ask first, also when the modifier is held in one step and the key pressed in another.
- Risky words in a request or a click target (send, delete, pay, password, API key, empty the recycle bin), in all their forms, ask first.
- If the model repeats the same actions twice without success, OpenDive stops before a third identical try.
- Esc twice stops a run and releases held keys. If that watcher isn't running, OpenDive refuses to send any input.
- Scroll distances are capped, and run logs have keys and tokens removed.

## Command line

```
opendive                       start the tray app
opendive run "task"            run one task in the terminal  [--mode drive] [--provider openai:gpt-5-mini] [--fake] [--yes]
opendive demo                  dry run with the demo model, no key needed
opendive live                  always-listening mode in the terminal
opendive mcp                   MCP server on stdio for other agents
opendive key set VENDOR        store a key in Credential Manager (reads stdin)
opendive key delete VENDOR
opendive doctor                settings, keys found, screens, data folder
opendive bench [N] [--model]   capture and encode timing, and the model's first token
opendive replay FILE.jsonl     read a saved run and re-check it against today's safety rules
opendive config                print the settings file
```

Settings are in `%APPDATA%\OpenDive\config.json` (set `OPENDIVE_HOME` to use another folder), run logs in `%APPDATA%\OpenDive\runs`. A settings file that can't be read is moved aside to `config.json.bad`, not lost.

### Providers

`provider` is `vendor:model`:

- `openai:…` (Responses API), `anthropic:…`, `gemini:…`, `openrouter:…`
- Local or self-hosted, OpenAI-compatible: `ollama:…`, `lmstudio:…`, `vllm:…`, `openai-compatible:…` (set `base_urls`, or `OPENDIVE_<VENDOR>_BASE_URL`)
- `fake:demo`, and `fake:script:FILE`, which plays model replies from a file (turns separated by lines of `---`), for tests and demos.

Keys are read from Credential Manager (`OpenDive/<vendor>`), or from `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `GROQ_API_KEY`, `CARTESIA_API_KEY`, `NVIDIA_API_KEY`. If the chosen planner or speech service has no key, OpenDive switches to one that has a key (Anthropic, then Gemini, then OpenAI, then OpenRouter).

Speech to text uses `stt`: `gemini:gemini-3.1-flash-lite` (default), `openai:gpt-transcribe`, `groq:whisper-large-v3-turbo`, `cartesia:ink-whisper` or `nvidia:parakeet-tdt-0.6b`. Noise tags like `[music]` are removed, and quoted dictation after "type" is kept as said. Spoken replies use the built-in Windows voice, offline.

### MCP server

`opendive mcp` gives other agents six tools: `opendive_observe`, `opendive_elements`, `opendive_act`, `opendive_run_task`, `opendive_task_status`, `opendive_stop`. It runs in dry run unless you start it with `OPENDIVE_MCP_ALLOW_DRIVE=1`. Every command still goes through the safety gate.

## What leaves your computer

- Screenshots of the screen under the pointer (or of one window in private mode), scaled to 1280 px, and your request, go to the model service you choose. Nothing goes anywhere else.
- Your voice goes to the speech-to-text service you choose, only while you hold Ctrl+Space or while live mode is on. Audio is never saved.
- OpenDive's own overlay is excluded from its screenshots.
- Use a local model (`ollama:…`) to keep screenshots on your machine.

## How it is built

| Part | Windows API |
|---|---|
| Screen | GDI `BitBlt`; `PrintWindow` for private mode |
| Input | `SendInput`, tagged so its own input is never mistaken for yours |
| App elements | UI Automation (`#N` elements) |
| Push to talk, Esc twice | A low-level keyboard hook |
| Microphone | `waveIn`, 16 kHz mono |
| Keys | Windows Credential Manager |
| Spoken replies | SAPI (`SpVoice`) |
| Tray, overlay, boxes | Plain Win32: layered, click-through, capture-excluded overlay |

### Why these crates

Small and boring on purpose:

- **`windows`** (Microsoft's official bindings): Win32 for capture, input, UI Automation, audio, speech, tray and Credential Manager. No GUI framework, which keeps the binary small and memory low.
- **`ureq`** with **`native-tls`**: blocking HTTP with streaming. No async runtime, and TLS comes from Windows itself (SChannel), so no TLS stack is compiled in.
- **`serde_json`**: the protocol and settings.
- **`regex-lite`**: the command grammar and safety rules, without Unicode tables.
- **`jpeg-encoder`**: a pure-Rust JPEG encoder with no dependencies.
- **`embed-resource`** (build time only): puts the icon into the exe.
- Threads and channels from the standard library instead of an async runtime.

Release builds use `opt-level = "s"`, LTO, one codegen unit, `panic = "abort"` and stripped symbols.

## Build

On Windows with Rust 1.85 or newer:

```
cargo build --release
```

Cross-compiling from Linux:

```
rustup target add x86_64-pc-windows-gnu
sudo apt-get install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
```

The icon is drawn by `assets/make_icon.py` (Pillow).

## Tests

- `cargo test` runs on any OS: the brain, grammar, safety rules, image code, MCP server, replay and bench use a fake screen, and every model provider and speech-to-text client is tested against a local stand-in server.
- `tests/e2e-linux.sh` runs the real Linux binary on a virtual X screen (Xvfb) in CI: the commands, the owner-only key file, capture, mouse and keyboard (including non-English text), launching apps from `.desktop` files, the Ctrl+Space and Esc-twice listener, the notch, and a full push-to-talk request with a stand-in microphone.
- `tests/e2e.ps1` runs the real `opendive.exe` on a Windows desktop in CI with a scripted model: it opens Notepad and types into it in Drive mode and reads the text back through UI Automation, checks that dangerous shell text is refused and not typed, takes real screenshots through `bench` and MCP, replays the saved run, and starts the tray app.

## What is untested

These need a real Windows PC and are not covered by CI:

- Live calls to each model and speech-to-text service with real keys (CI uses a scripted model and local stand-in servers).
- The microphone, push to talk and live mode, and SAPI speech.
- High-DPI and multi-monitor capture, and private mode.
- Typing non-English text, and pressing `#N` elements in a wide range of apps.
- Credential Manager storage, the tray menu clicks and the confirmation boxes.

On Linux, these need a real desktop: a real microphone and speaker, `secret-tool`, a full desktop with a window manager (CI runs without one), Wayland sessions, and high-DPI screens.

Not built yet: realtime voice backends (live mode uses a voice detector plus speech to text), a separate pointer model (`point "…"` is refused; the planner uses coordinates or `#N` elements), and MCP over HTTP (stdio only).

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Please follow the [Code of Conduct](CODE_OF_CONDUCT.md). Security issues go through [SECURITY.md](SECURITY.md), not public issues.

## License

MIT. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

The bundled [Geist](https://vercel.com/font) font (assets/fonts) is © Vercel, under the SIL Open Font License 1.1 ([OFL.txt](assets/fonts/OFL.txt)).
