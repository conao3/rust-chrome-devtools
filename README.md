<p align="center"><img src="docs/assets/banner.png" alt="chrome-devtools: A command-line tool that runs Chrome DevTools MCP with separate, isolated Chrome profiles" width="880"></p>

<p align="center"><strong>A command-line tool that runs Chrome DevTools MCP with separate, isolated Chrome profiles</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-chrome-devtools/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-chrome-devtools/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="https://github.com/conao3/rust-chrome-devtools/releases"><img src="https://img.shields.io/github/v/tag/conao3/rust-chrome-devtools" alt="Latest tag"></a> <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-chrome-devtools" alt="License"></a> <a href="https://github.com/conao3/rust-chrome-devtools/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-chrome-devtools?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#quick-start">Quick Start</a> | <a href="#key-capabilities">Capabilities</a> | <a href="#installation">Installation</a> | <a href="#commands">Commands</a> | <a href="#documentation">Docs</a> | <a href="#development">Development</a></p>

# chrome-devtools

Driving one logged-in Chrome profile from multiple coding agents with raw `chrome-devtools-mcp` breaks down fast: snapshot `uid` state vanishes across CLI invocations (`No snapshot found for page 1`), concurrent agents overwrite each other's active tab, and a single slow snapshot or unhandled `confirm()` dialog stalls the whole queue.

`chrome-devtools` runs one long-lived broker daemon per Chrome profile. Each agent mints an isolated session pinned to its own background tab, keeps session-scoped `u:<session>:<epoch>:<uid>` tokens across CLI calls, and runs fast CDP-native tools without waiting in MCP's global queue.

## Quick Start

Install from crates.io, mint a session, run a multi-step browser batch on an isolated tab, and close the session:

```sh
cargo install chrome-devtools
SESSION=$(chrome-devtools session create-session --profile default | jq -r .SessionId)
chrome-devtools mcp run-batch --profile default --session-id "$SESSION" --steps \
  'Type=tool,Name=goto,Args={"url":"https://example.com"}' \
  'Type=tool,Name=evaluate_script,Label=title,Args={"function":"() => document.title"}'
chrome-devtools session close-session --profile default --session-id "$SESSION"
```

### Before and After

**Before** (raw `chrome-devtools-mcp` across separate CLI calls or parallel agents):

```text
# Invocation 1 takes a snapshot (uid=1_8); Invocation 2 tries to click it:
Error: No snapshot found for page 1

# Agent B navigates while Agent A fills a form on the same profile:
Agent A clicks on Agent B's newly selected tab instead of its own page.
```

**After** (`chrome-devtools` per-profile daemon):

```json
{
  "Steps": [
    {
      "Type": "tool",
      "Name": "goto",
      "Label": null,
      "Result": { "content": [{ "type": "text", "text": "navigated to https://example.com/" }] },
      "Error": null
    },
    {
      "Type": "tool",
      "Name": "evaluate_script",
      "Label": "title",
      "Result": { "content": [{ "type": "text", "text": "Script ran on page and returned:\n```json\n\"Example Domain\"\n```" }] },
      "Error": null
    }
  ]
}
```

## Key Capabilities

- **Isolated per-profile daemons**: Every operation names `--profile <name>` with its own Chrome user data directory, systemd user scope on Linux, and auto-respawning MCP broker.
- **Session-pinned tabs and tokens**: Each session owns its CDP target ID and `u:<session>:<epoch>:<uid>` snapshot tokens across separate CLI processes, with automatic JavaScript dialog handling (`alert`/`beforeunload` accepted, `confirm`/`prompt` dismissed).
- **Zero-queue CDP-native tools**: `goto`, `evaluate_script`, `navigate_page`, `screenshot_quiet`, `wait_for_js`, `click_selector`, `click_text`, `list_clickables`, `set_file_input`, `type_into`, `print_pdf_quiet`, and `close_page_quiet` run directly over CDP with `>>>` iframe piercing.
- **On-demand headless or host display**: Runs Chrome inside an on-demand `sellaite` Wayland desktop on Linux by default, a configured `wayland_display`, or your host screen via `profile start-profile --display host`.
- **Safe defaults for agents**: Hides whole-browser blocking tools (`take_screenshot`, `wait_for`, `resize_page`, `lighthouse_audit`, `performance_*`, `screencast_*`) by default and points callers to their per-tab CDP replacements.

## Installation

```sh
# crates.io
cargo install chrome-devtools

# Nix flake (includes patched chrome-devtools-mcp with zero-queue page_id_for_target)
nix profile install github:conao3/rust-chrome-devtools

# Agent skill (optional, Vercel Labs skills CLI)
npx skills add https://github.com/conao3/rust-chrome-devtools
```

## Commands

Uses AWS CLI grammar (`chrome-devtools [global options] <command> <subcommand> [--param value]`, `--output json|text|table`, `file://` values).

| Command | Description |
|---|---|
| `session create-session \| list-sessions \| close-session` | Mint, inspect, or close tab-pinned daemon sessions |
| `mcp run-batch --steps ...` | Execute ordered tool and `sleep_ms` steps with `$ref` chaining |
| `mcp list-tools \| forward-requests` | List active tools or stream JSON-RPC through a session |
| `daemon start-daemon \| get-daemon-status \| stop-daemon` | Manage the per-profile broker daemon and inspect health |
| `profile list-profiles \| get-profile-status \| doctor` | Inspect configured profiles, display mode, and runtime files |
| `profile start-profile \| new-tab \| stop-profile` | Launch Chrome (`--display auto\|sellaite\|host`), open tabs, or stop Chrome |

## Documentation

- [Configuration, Display, and Disabled Tools](docs/configuration.md): `~/.config/chrome-devtools/config.toml`, `CHROME_DEVTOOLS_*` environment overrides, display modes, and `disabled_tools`.
- [Reference](docs/reference.md): architecture, concurrency queues, daemon-native tools, JavaScript dialogs, focus rules, full CLI reference, and release workflow.
- [Session Daemon Design](docs/session-daemon-design.md), [Display Modes](docs/display-modes.md), and [Tab Parallel Sessions](docs/tab-parallel-sessions.md).

## Development

```sh
nix develop -c make check
nix develop -c make proofs
nix flake check
```

`make proofs` verifies the Lean 4 models in `proofs/` (queue gate, snapshot uid isolation, new-tab URL encoding, and control line fields).

## License

Apache-2.0. See [LICENSE](LICENSE).
