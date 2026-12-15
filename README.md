# Freefall for Windows

Talk, it clicks. A Windows version of [Freefall](https://github.com/walidboulanouar/freefall), the voice and screen agent for macOS, rewritten as one small Rust program.

Hold **Ctrl+Space**, say what you want ("open Notepad and write a shopping list", "turn on dark mode"), let go. Freefall looks at your screen, plans one command per line, and clicks and types for you. Press **Esc twice** to stop it at any time.

- One `freefall.exe`, about 1.4 MB. No Python, no Electron, no web view, no installer.
- Starts in **Dry run**: it draws what it would do on screen and touches nothing.
- Risky steps (send, delete, pay, passwords, shell commands) ask first.
- API keys live in Windows Credential Manager, never in a file.

> **Status: early.** It builds cleanly and its logic is unit tested on Linux, but it has not yet been run on a real Windows PC. See [What is untested](#what-is-untested) before you rely on it.

## Credit and license

This is a port of **Freefall** (MIT, Copyright (c) 2026 Freefall contributors), <https://github.com/walidboulanouar/freefall>. The command language, planner prompts, safety rules, modes and overall design come from Freefall. The original `LICENSE` is kept in this repository unchanged.

The Windows key table, extended-key list and Unicode typing follow the Windows port in the [aievolutionpl/Voice-control-agent](https://github.com/aievolutionpl/Voice-control-agent) fork of Freefall (MIT), by way of Freefall's own experimental Rust client in `clients/windows`, which also guided the UI Automation role map and press order.

## Quick start

1. Download `freefall.exe` (or build it, below) and put it anywhere.
2. Run it. A tray icon appears and a short welcome explains the keys.
3. Set a model key from the tray menu (**Set API key…**), or from a terminal:

   ```
   freefall key set openrouter
   ```

4. Hold **Ctrl+Space** and talk, or click the tray icon and type.
5. When you trust it, switch the tray menu's **Mode** to **Drive**.

No key yet? `freefall demo` runs a dry run with a built-in demo model on a blank fake screen.

## Modes

| Mode | What it does |
|---|---|
| Dry run (default) | Plans and draws on screen; never clicks or types. |
| Drive | Clicks, types and presses keys for you. Risky steps ask first. |
| Guide | Points at what to click; you do the clicking. |
| Background | Keyboard only, no pointer moves, so you can keep using the mouse. Global shortcuts are refused. |

**Private mode** (tray menu) captures only the window that was in front when you asked, even when other windows cover it.

**Live mode** (tray menu, or `freefall live`) listens all the time. Say "Freefall, …" when the wake word is on, or just talk. Say "stop" to stop.

## Command line

```
freefall                       start the tray app
freefall run "task"            run one task in the terminal  [--mode drive] [--provider openai:gpt-5-mini] [--fake] [--yes]
freefall demo                  dry run with the demo model, no key needed
freefall live                  always-listening mode in the terminal
freefall mcp                   MCP server on stdio for other agents
freefall key set VENDOR        store a key in Credential Manager (reads stdin)
freefall key delete VENDOR
freefall doctor                settings, keys found, screens, data folder
freefall bench [N] [--model]   capture and encode timing, and the model's first token
freefall replay FILE.jsonl     read a saved run and re-check it against today's safety rules
freefall config                print the settings file
```

Settings are in `%APPDATA%\Freefall\config.json`, run logs (with keys redacted) in `%APPDATA%\Freefall\runs`.

### Providers

`provider` is `vendor:model`:

- `openai:…` (Responses API), `anthropic:…`, `gemini:…`, `openrouter:…`
- Local or self-hosted, OpenAI-compatible: `ollama:…`, `lmstudio:…`, `vllm:…`, `openai-compatible:…` (set `base_urls`)

Keys are read from Credential Manager (`Freefall/<vendor>`), or from `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`.

Speech to text uses `stt` (default `openai:gpt-4o-mini-transcribe`, or `gemini:…`). Spoken replies use the built-in Windows voice, offline.

### MCP server

`freefall mcp` gives other agents six tools: `freefall_observe`, `freefall_elements`, `freefall_act`, `freefall_run_task`, `freefall_task_status`, `freefall_stop`. It runs in dry run unless you start it with `FREEFALL_MCP_ALLOW_DRIVE=1`. Every command still goes through the safety gate.

## What leaves your computer

- Screenshots of the screen under the pointer (or of one window in private mode), scaled to 1280 px, and your request, go to the model service you choose. Nothing goes anywhere else.
- Your voice goes to the speech-to-text service you choose, only while you hold Ctrl+Space or while live mode is on. Audio is never saved.
- Freefall's own overlay is excluded from its screenshots.
- Use a local model (`ollama:…`) to keep screenshots on your machine.

## How it maps to the Mac app

| Freefall (macOS) | Freefall for Windows |
|---|---|
| Swift menu-bar app + Python brain | One Rust binary: tray app, brain and CLI |
| ScreenCaptureKit | GDI `BitBlt`; `PrintWindow` for private mode |
| CGEvent | `SendInput`, tagged so its own input is never mistaken for yours |
| Accessibility (AX) elements | UI Automation (`#N` elements) |
| Fn / hotkey push to talk | Ctrl+Space via a low-level keyboard hook |
| Esc twice | Esc twice via the same hook |
| Keychain | Windows Credential Manager |
| AVSpeechSynthesizer | SAPI (`SpVoice`) |
| Overlay window | Layered, click-through, capture-excluded window |

## Why these crates

Small and boring on purpose:

- **`windows`** (Microsoft's official bindings): Win32 for capture, input, UI Automation, audio, speech, tray and Credential Manager. No GUI framework: the tray menu, overlay and text box are plain Win32, which is what keeps the binary small and memory low.
- **`ureq`** with **`native-tls`**: blocking HTTP with streaming. No async runtime, and TLS comes from Windows itself (SChannel), so no TLS stack is compiled in.
- **`serde_json`**: the protocol and settings.
- **`regex-lite`**: the command grammar and safety rules, without Unicode tables.
- **`jpeg-encoder`**: a pure-Rust JPEG encoder with no dependencies.
- Threads and channels from the standard library instead of an async runtime.

Release builds use `opt-level = "s"`, LTO, one codegen unit, `panic = "abort"` and stripped symbols.

## Build

On Windows with Rust 1.85 or newer:

```
cargo build --release
```

Cross-compiling from Linux (how the release `.exe` was made):

```
rustup target add x86_64-pc-windows-gnu
sudo apt-get install mingw-w64
cargo build --release --target x86_64-pc-windows-gnu
```

Tests run on any OS, because the brain, grammar, safety rules, image code, providers, MCP server, replay and bench are platform-free and use a fake screen:

```
cargo test
```

## What is untested

Everything below compiles for Windows but has **not yet been run on a real Windows PC**:

- Screen capture on high-DPI and multi-monitor setups, and `PrintWindow` in private mode.
- Clicking, typing (including non-English text) and key combos through `SendInput`.
- UI Automation element lists and pressing `#N` elements in real apps.
- The Ctrl+Space and Esc-twice keyboard hook, and the microphone recorder.
- The tray menu, overlay drawing (and its exclusion from screenshots, which needs Windows 10 2004 or later), the text box and confirmation boxes.
- Credential Manager storage and SAPI speech.
- Live calls to each model provider and speech-to-text service (they are tested against recorded responses only).

Not ported from the Mac app yet:

- Realtime voice backends (OpenAI Realtime, Gemini Live). Live mode here uses a voice detector plus speech to text.
- The separate pointer model (`point "…"` is refused; the planner uses coordinates or `#N` elements instead).
- MCP over HTTP (stdio only).

Bug reports from real Windows machines are the most useful thing right now.
