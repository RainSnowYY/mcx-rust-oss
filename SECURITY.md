# Security Policy

## Supported versions

Only the latest release on `main` receives security fixes.

## Reporting a vulnerability

Please **do not** open a public issue for security problems.

- Use GitHub's private vulnerability reporting: go to the repository **Security** tab → **Report a vulnerability** (Security Advisories).
- Include: affected version or commit, reproduction steps, impact, and a suggested fix if you have one.

Please allow a reasonable window for a fix to be prepared and released before any public disclosure.

## Scope notes

- `mcx` stores API keys in plain text in the config file you choose (`~/.mcx/mcx.json` or a workspace `mcx.json`). Never commit `mcx.json` / `minicodex.json` — they are gitignored by default.
- The approval gate (`/mode ask`) is a lightweight confirmation layer, not a sandbox. Review the commands you approve.
- `computer` (desktop control) is opt-in and defaults to `Ask`; only enable `yolo` for it if you accept unattended GUI automation.
