# Contributing to OpenDive

Thanks for helping. OpenDive is a small Windows-first Rust app; keep changes focused and easy to review.

## Before you start

1. Read the [README](README.md) and [SECURITY](SECURITY.md) policy.
2. Search [existing issues](https://github.com/KiranTejz20005/OpenDive/issues) before opening a new one.
3. For large changes, open an issue first so we can agree on the approach.

## Development

You need **Windows 10/11** and **Rust 1.85+** (MSVC toolchain recommended).

```powershell
git clone https://github.com/KiranTejz20005/OpenDive.git
cd OpenDive
cargo test
cargo build --release
```

Optional desktop end-to-end check (opens UI, needs a desktop session):

```powershell
./tests/e2e.ps1 -Exe target/release/opendive.exe
```

Unit tests also run on Linux in CI (`cargo test` only). The tray UI, capture, input, and Credential Manager paths are Windows-only.

## Pull requests

- Keep PRs small and one topic each.
- Match the existing style: plain English comments, small modules, no extra frameworks.
- Add or update tests when you change behavior (safety rules, providers, MCP, replay).
- Do not commit secrets, real API keys, or personal config from `%APPDATA%\OpenDive`.
- Update `docs/release-notes/` when a change belongs in the next release notes.

## Code of conduct

By participating you agree to the [Code of Conduct](CODE_OF_CONDUCT.md).
