# Security policy

## Supported versions

| Version | Supported |
|---|---|
| 0.1.x | Yes |

## Reporting a vulnerability

Please **do not** open a public issue for security problems.

Use [GitHub private vulnerability reporting](https://github.com/KiranTejz20005/OpenDive/security/advisories/new) on this repository. Include:

- A short description of the issue
- Steps to reproduce, or a proof of concept if you have one
- Impact (what an attacker could do)
- Affected version or commit, if known

You should hear back within a few days. Please give us a reasonable window to fix and release before any public disclosure.

## Scope notes

OpenDive can control the mouse and keyboard when you switch out of Dry run. Treat API keys, confirmation prompts, and mode settings as part of your security boundary. Reports about third-party model providers or Windows itself are out of scope unless OpenDive mishandles them (for example, leaking keys into logs or screenshots).
