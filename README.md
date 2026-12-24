<p align="center"><img src="docs/assets/banner.png" alt="chrome-devtools: A command-line tool that runs Chrome DevTools MCP with separate, isolated Chrome profiles" width="880"></p>

<p align="center"><strong>A command-line tool that runs Chrome DevTools MCP with separate, isolated Chrome profiles</strong></p>

<p align="center"><a href="https://github.com/conao3/rust-chrome-devtools/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-chrome-devtools/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a> <a href="https://github.com/conao3/rust-chrome-devtools/releases"><img src="https://img.shields.io/github/v/tag/conao3/rust-chrome-devtools" alt="Latest tag"></a> <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-chrome-devtools" alt="License"></a> <a href="https://github.com/conao3/rust-chrome-devtools/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-chrome-devtools?style=flat" alt="GitHub stars"></a></p>

<p align="center"><a href="#quick-start">Quick Start</a> | <a href="#installation">Installation</a> | <a href="#configuration">Configuration</a> | <a href="#disabled-tools">Disabled tools</a> | <a href="#commands">Commands</a> | <a href="#development">Development</a> | <a href="#release">Release</a></p>

<h1>chrome-devtools</h1>

## Problem

Driving one logged-in Chrome profile from multiple coding agents with raw `chrome-devtools-mcp` fails in three ways:

1. **Snapshot `uid` state vanishes across CLI calls.** Each process starts its own `chrome-devtools-mcp`, so a `take_snapshot` in one command cannot feed `click` or `fill` in the next (`No snapshot found for page 1`).
2. **Concurrent agents steal each other's active tab.** Raw MCP routes actions through a single global selected page, so parallel agents overwrite navigation, focus, and modal dialogs.
3. **One slow snapshot or modal dialog stalls everything.** Heavy accessibility-tree dumps and unhandled `confirm()` prompts block the shared MCP queue without self-healing.

`chrome-devtools` runs one long-lived broker daemon per Chrome profile. Each agent mints its own session pinned to an isolated background tab, gets session-scoped `u:<session>:<epoch>:<uid>` tokens that survive across CLI calls, and executes fast CDP-native tools without waiting in MCP's global queue. The tool is invoked directly as a regular CLI from coding agents rather than registered as a standalone MCP server.

## Quick Start

Mint a session, run a multi-step browser batch on an isolated tab, and close the session:

```sh
SESSION=$(chrome-devtools session create-session --profile default | jq -r .SessionId)
chrome-devtools mcp run-batch --profile default --session-id "$SESSION" --steps \
  'Type=tool,Name=goto,Args={"url":"https://example.com"}' \
  'Type=tool,Name=evaluate_script,Label=title,Args={"function":"() => document.title"}'
chrome-devtools session close-session --profile default --session-id "$SESSION"
```

### Before and After

**Before (raw `chrome-devtools-mcp` across separate CLI invocations or parallel agents):**

```text
# Invocation 1 takes a snapshot (uid=1_8), then Invocation 2 tries to click it:
Error: No snapshot found for page 1

# Agent B navigates while Agent A is filling a form on the same profile:
Agent A clicks on Agent B's newly selected tab instead of its own page.
```

**After (`chrome-devtools` per-profile daemon):**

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

## Installation

### CLI Installation

Install from crates.io with Cargo:

```sh
cargo install chrome-devtools
```

Or install from the Nix flake (includes the patched `chrome-devtools-mcp` package with zero-queue `page_id_for_target` tab opening):

```sh
nix profile install github:conao3/rust-chrome-devtools
```

### Agent Skill Installation

This repository is also a single-skill repository. Install the skill with the Vercel Labs `skills` CLI:

```sh
npx skills add https://github.com/conao3/rust-chrome-devtools
```

Install it for Codex explicitly:

```sh
npx skills add https://github.com/conao3/rust-chrome-devtools -a codex
```

Install it globally:

```sh
npx skills add https://github.com/conao3/rust-chrome-devtools -g
```

For local development, install from a checkout:

```sh
npx skills add ./rust-chrome-devtools
```

## Design

- Profiles are explicit: every operation that targets a browser profile requires `--profile <name>`.
- Profiles own their Chrome user data directory. The daemon picks a free DevTools port at start time and records it under `~/.cache/chrome-devtools/daemons/<profile>.port`.
- On Linux with a systemd user manager, the daemon and the Chrome it launches each run in their own transient scope (`chrome-devtools-<profile>-daemon-<n>.scope` / `chrome-devtools-<profile>-chrome-<n>.scope`) via `systemd-run --user --scope`. Chrome's browser process moves itself to `app-com.google.Chrome-<pid>.scope`, but its zygote, GPU, renderer and utility processes stay in the cgroup of whatever started Chrome; giving them a scope of their own keeps them alive when the agent session that ran `daemon start-daemon` ends and its unit is stopped. Without that, Chrome cannot relaunch its GPU process and exits with `GPU process isn't usable. Goodbye.`
- Chrome's stdout and stderr go to `~/.cache/chrome-devtools/daemons/<profile>.chrome.log`. Each Chrome launch moves the previous file to `<profile>.chrome.log.1`, so the output of a Chrome that just crashed is kept after the daemon relaunches it.
- Profiles are read from `~/.config/chrome-devtools/config.toml`.
- If the config file is missing on startup, the CLI creates a `default` profile using `~/.config/chrome-devtools/profiles/default`.
- `user_data_dir` is optional; when omitted, it defaults to `~/.config/chrome-devtools/profiles/<profile-name>`.
- `wayland_display` is optional; when set, the profile's Chrome runs on that Wayland compositor socket instead of the caller's display (see Configuration).
- Without `wayland_display`, on Linux with `sellaite` in `PATH`, the CLI runs the profile's Chrome inside an on-demand sellaite desktop that exists only while that Chrome runs. `profile start-profile --display host` runs it on your own screen instead; see Display.
- Prefer `user_data_dir` values under `~/.config/chrome-devtools/profiles/<profile-name>` so Chrome profile data stays with the tool config.
- The CLI may execute `chrome-devtools-mcp` internally for a selected profile.
- MCP JSON-RPC input and output are routed through one long-lived per-profile daemon by default.
- Client-side Chrome DevTools MCP server registration is not required for this workflow.
- Daemon-routed snapshot `uid` values are session uid tokens. Keep `take_snapshot -> click/fill` on the same daemon session.
- The daemon owns one `chrome-devtools-mcp` process per profile, so multiple CLI invocations do not create competing MCP processes for the same Chrome profile. If Chrome's DevTools endpoint or MCP probe fails, the daemon respawns MCP and drops in-memory sessions so clients can mint fresh ones. `chrome-devtools-mcp` grows with the pages it watches, so on Linux the daemon also replaces a grown process while no session owns a tab, which drops no session (`CHROME_DEVTOOLS_MCP_RECYCLE_MB`).
- The daemon accepts control commands independently of MCP forwarding, so `session create-session`, `session list-sessions`, `session close-session`, `daemon get-daemon-status`, and `daemon stop-daemon` respond while clients are bound.
- The daemon rewrites client JSON-RPC ids internally and restores the original id in responses, including string ids.
- The daemon sends the requests of all sessions to MCP at the same time; see Concurrency.
- `mcp forward-direct-requests` and `mcp list-direct-tools` remain available as a fallback and take a per-profile lock under `~/.cache/chrome-devtools/locks`.
- `mcp forward-requests` and `mcp run-batch` require an explicit `--session-id <id>` minted by `session create-session`. Sessions live in-memory on the daemon and expire after 2 hours of inactivity (24 hours for a session that owns no tab); an `unknown session` error says whether the session was reaped, closed, dropped by an MCP respawn, or never existed on this daemon. Concurrent agents must mint and use their own session ids; the daemon assigns each session to a page and injects `pageId` for page-scoped tools: the tools whose schema in chrome-devtools-mcp's `tools/list` has a `pageId` argument, other than `close_page` and `select_page`.

## Configuration

```toml
[[profiles]]
name = "default"

[[profiles]]
name = "work"
user_data_dir = "~/.config/chrome-devtools/profiles/work"
wayland_display = "/run/user/1000/sellaite-chrome/wayland-0"
disabled_tools = "take_screenshot, lighthouse_audit, take_heapsnapshot, screencast_*, wait_for, resize_page"
```

Profile keys:

- `name` (required): the profile name passed to `--profile`. Use one nonempty filename, not `.` or `..`, with no slash, backslash, control characters, or leading/trailing whitespace. Runtime filenames replace everything except ASCII letters, digits, hyphens and underscores with underscores; two profiles in the same configuration cannot have the same runtime name (case-insensitive on macOS).
- `user_data_dir`: Chrome's user data directory. `~/` is expanded. Default: `~/.config/chrome-devtools/profiles/<name>`.
- `wayland_display`: absolute path of a Wayland compositor socket, such as a headless sway desktop. `~/` is expanded. When set, every Chrome the CLI launches for the profile gets `WAYLAND_DISPLAY=<path>`, runs without `DISPLAY` and with `--ozone-platform=wayland` (after any `CHROME_DEVTOOLS_CHROME_EXTRA_ARGS`), so its windows open on that desktop and never on the screen of the shell that ran the command. `XDG_RUNTIME_DIR` and the D-Bus address stay as they are, so the keyring and 1Password keep working. If the socket does not exist when Chrome has to be launched, the command fails with `wayland_display <path> of profile <name> does not exist; the Wayland compositor that owns the socket must be running ...` instead of falling back to `DISPLAY`; `daemon start-daemon` checks this before it starts the daemon. A Chrome that is already running for the profile is reused as it is, so after adding the key stop the daemon and the profile (`daemon stop-daemon`, then `profile stop-profile`) once. `profile list-profiles` and `profile get-profile-status` show the value as `WaylandDisplay`.
- `disabled_tools`: tools the profile's daemon hides from its clients, as one string of names separated by commas or whitespace. A name ending in `*` matches every tool that starts with the rest, and `*` alone matches every tool. Default when the key is missing: `take_screenshot`, `lighthouse_audit`, `take_heapsnapshot`, `performance_*`, `screencast_*`, `wait_for`, `resize_page`, `open_devtools`, `reveal_in_devtools`. `""` disables nothing. See Disabled tools.

The file is TOML, and every value is a string. Any other key is an error, as is a value of another type; the message names the line.

Environment overrides:

- `CHROME`: Chrome executable path or binary name used when launching a browser directly. Default: macOS Chrome/Chromium app bundle when present, else `google-chrome-stable`.
- `CHROME_DEVTOOLS_CHROME_EXTRA_ARGS`: extra whitespace-separated flags appended to the Chrome command line at launch.
- `CHROME_DEVTOOLS_DISPLAY`: display mode used when a command has to launch Chrome for a profile without `wayland_display`: `auto` (default), `sellaite` or `host`. A profile with `wayland_display` keeps its socket; only `profile start-profile --display host` moves it to the host display. See Display.
- `CHROME_DEVTOOLS_SELLAITE_COMMAND`: the `sellaite` binary (a path or a name looked up in `PATH`). An empty value turns on-demand sellaite off. Default: `sellaite` from `PATH` on Linux.
- `CHROME_DEVTOOLS_MCP_COMMAND`: executable path or command for `chrome-devtools-mcp` (set automatically by the Nix wrapper; overrides `npx`).
- `CHROME_DEVTOOLS_MCP_VERSION`: `chrome-devtools-mcp` npm version passed to `npx` when `CHROME_DEVTOOLS_MCP_COMMAND` is unset (`[A-Za-z0-9._-]`). Default: `1.17.0`.
- `CHROME_DEVTOOLS_MCP_MAX_OLD_SPACE_MB`: positive integer Node heap limit in MiB for the `chrome-devtools-mcp` process. Default: `2048`.
- `CHROME_DEVTOOLS_MCP_RECYCLE_MB`: resident plus swapped memory in MiB at which the daemon replaces the `chrome-devtools-mcp` process while no request runs and no session owns a tab. Sessions without a tab are kept, and their `select_page` and `close_page` calls with a `pageId` fail until they run `list_pages` again, because the new process numbers pages anew. `0` turns it off. Linux only. Default: `1024`.
- `CHROME_DEVTOOLS_MCP_REQUEST_TIMEOUT_SECS`: per-request timeout in seconds for standard MCP tools once admitted by the queue gate. Default: `120`.
- `CHROME_DEVTOOLS_MCP_HEAVY_REQUEST_TIMEOUT_SECS`: per-request timeout in seconds for heavy tools (`take_snapshot`, `take_screenshot`, `performance_*`). Default: `300`.
- `CHROME_DEVTOOLS_MCP_PROBE_TIMEOUT_SECS`: timeout in seconds for `tools/list` schema and post-timeout liveness probes. Default: `10`.
- `CHROME_DEVTOOLS_MCP_GATE_TIMEOUT_SECS`: maximum wait in seconds to acquire a slot in the daemon's local MCP queue gate before respawning a stalled runtime. Default: `max(heavy_timeout, request_timeout) + probe_timeout`.
- `CHROME_DEVTOOLS_MCP_ABANDONED_TIMEOUT_SECS`: maximum time in seconds a timed-out MCP call may continue holding its queue slot before the daemon marks the runtime stalled and respawns it. Default: `2 * max(heavy_timeout, request_timeout)`.
- `CHROME_DEVTOOLS_CONTROL_TIMEOUT_SECS`: CLI read timeout in seconds for daemon control commands. Default: `10`.
- `CHROME_DEVTOOLS_BIND_TIMEOUT_SECS`: CLI timeout in seconds while waiting for `bind` acknowledgement from the daemon. Default: `120`.
- `CHROME_DEVTOOLS_LOCK_TIMEOUT_SECS`: timeout in seconds when acquiring a per-profile file lock. Default: `30`.
- `CHROME_DEVTOOLS_SESSION_IDLE_TTL_SECS`: idle expiry in seconds for sessions that own a tab (sessions without a tab are kept for at least 24 hours). Default: `7200`.
- `CHROME_DEVTOOLS_SESSION_REAPER_INTERVAL_MS`: background expired-session sweep interval in milliseconds. Default: `60000`.
- `CHROME_DEVTOOLS_CONTROL_WARN_LATENCY_MS`: control command slow-log threshold in milliseconds. Default: `1000`.
- `CHROME_DEVTOOLS_FORWARD_WARN_LATENCY_MS`: MCP forward slow-log threshold in milliseconds. Default: `30000`.
- `CHROME_DEVTOOLS_DIAGNOSTIC_WINDOW_SECS`: `daemon get-daemon-status` rolling latency window in seconds. Default: `600`.
- `CHROME_DEVTOOLS_DISABLED_TOOLS`: replaces the profile's `disabled_tools` in the daemon, in the same syntax. Set but empty, it disables nothing. The daemon reads it from its own environment, so it applies only to a daemon started with it (`daemon start-daemon`, or the first command that starts the daemon); setting it on a client of a running daemon has no effect.
- `CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK`: set to `1` or `true` in the daemon environment to enable the CDP `DOM.setFileInputFiles` fallback when `upload_file` fails in MCP. Default: off.

Heavy-tool note: Chrome's `Accessibility.getFullAXTree` (used by `take_snapshot`) scales super-linearly with DOM size: pages with 100k+ nodes can take minutes. Timing out early does not help: a running tool call keeps its place in MCP's queues until it finishes, even when cancelled, so the daemon lets it finish (see Concurrency). That is why heavy tools get a longer deadline. On very large pages prefer `evaluate_script` for targeted inspection over full snapshots.

## Concurrency

chrome-devtools-mcp runs each tool call on a queue:

- Page tools (`take_snapshot`, `click`, `fill`, `fill_form`, `hover`, `drag`, `type_text`, `press_key`, `upload_file`, `navigate_page`, `handle_dialog`, `list_console_messages`, `list_network_requests`, `take_screenshot`, `wait_for`, `mock_network`, `set_logpoints` and their `get_*` siblings) run on the queue of their page. Calls on different pages run at the same time; calls on one page run one after another.
- Every other tool (`new_page`, `list_pages`, `select_page`, `close_page`, `emulate`, `resize_page`, `evaluate_script`, `lighthouse_audit`, `take_heapsnapshot`, `performance_*`, `screencast_*`) is a whole-browser call. It starts when every running page call has finished, and runs alone.
- Calls start in the order they arrive. A whole-browser call that is waiting holds back every call that arrives after it, on every page.

The daemon sends the requests of all sessions to MCP at the same time, so page tools of different sessions run in parallel. It mirrors MCP's queues to decide when a request starts (the queue of each tool is in `nix/mcp-tool-queues.json`, which `nix/mcp-tool-queues.mjs` generates from the pinned package and the Nix build checks), and a request's timeout (`CHROME_DEVTOOLS_MCP_REQUEST_TIMEOUT_SECS`, or the heavy-tool timeout) counts from that moment: time spent waiting behind another session's call does not count against it. A request that times out keeps its place until MCP answers it, because MCP keeps running it.

A session's tab is opened when the session makes its first call. The daemon opens it in the background over CDP (`Target.createTarget`) and asks MCP for its page id with `page_id_for_target`, a tool the Nix package of chrome-devtools-mcp adds. That tool reads MCP's page list outside every queue, so a new session does not wait for other sessions' calls. The daemon uses the tool for itself: it is not in `tools/list`, and a client call of it fails. With a chrome-devtools-mcp that lacks the tool (the npm package that `npx` runs), the daemon opens the tab with `new_page`, a whole-browser call.

Sessions still wait for each other on whole-browser calls. A page call that runs for minutes stalls the profile as soon as any whole-browser call queues behind it, and a new session's first page tool then waits too. The default `disabled_tools` and the daemon-native tools keep such calls rare: `evaluate_script` (without uid `args`) and `navigate_page` run in the daemon over CDP and never enter MCP's queues.

`close_page` and `close_page_quiet` close only tabs of the calling session or of none. A tab belongs to the session that opened it, also while another session has selected it; a tab that no session opened can be closed by every session that selected it. Closing another session's tab gets an `isError: true` result that names the owner. `session close-session` ends a session and closes the tab it opened.

Chrome is always launched with `--disable-features=PasswordLeakDetection`: the native "Change your password" dialog is invisible to MCP snapshots and blocks page input, which makes automated actions appear to hang. Chrome flags only apply when the daemon starts a new Chrome process; an already-running Chrome for the profile is reused as-is, so after upgrading run `chrome-devtools daemon stop-daemon --profile <name>` followed by `chrome-devtools profile stop-profile --profile <name>` (kills Chrome) once.

## Display

Chrome of a profile runs on one of these displays, chosen when Chrome is launched:

- **Configured Wayland socket.** A profile with `wayland_display` always uses that socket, as described under Configuration.
- **On-demand sellaite desktop** (default on Linux when `sellaite` is found). The CLI starts a hidden supervisor, `chrome-devtools daemon run-sellaite-chrome`, in the Chrome scope (`chrome-devtools-<profile>-chrome-<n>.scope`). It runs `sellaite mcp serve-mcp`, calls `start_desktop` (1920x1080, no Xwayland), and launches Chrome with `WAYLAND_DISPLAY=<XdgRuntimeDir>/<WaylandDisplay>`, without `DISPLAY` and with `--ozone-platform=wayland` (after `CHROME_DEVTOOLS_CHROME_EXTRA_ARGS`). It records the desktop in `~/.cache/chrome-devtools/daemons/<profile>.sellaite.json`. When Chrome exits (window closed, crash, `profile stop-profile`), the supervisor closes sellaite's stdin, sellaite stops sway, wayvnc and `/tmp/sel.<Id>`, and the record is removed. No systemd unit is needed. Because the supervisor lives in the Chrome scope, `daemon stop-daemon` and a daemon upgrade leave the desktop and Chrome running. On SIGTERM or SIGINT it stops Chrome first and then the desktop. If sellaite cannot start a desktop, the command that launches Chrome fails at once with the end of the Chrome log; it never falls back to the host display.
- **Host display.** Chrome opens on the caller's screen with the caller's `DISPLAY` / `WAYLAND_DISPLAY`. On Linux, when neither is set and `/tmp/.X11-unix/X0` exists, `DISPLAY=:0` is set, so commands run over SSH or by agents open on the X11 desktop. This is the default on macOS and on Linux without sellaite.

To use a profile on your own screen, run:

```sh
chrome-devtools profile start-profile --profile work --display host
```

While that window is open, every command (`session create-session`, `mcp run-batch`, `profile new-tab`, ...) reuses it. After you close it, the next command launches Chrome in an on-demand sellaite desktop again. A running daemon does this as well: `session create-session` and `profile new-tab` restart a Chrome that is gone before they answer.

`profile start-profile --profile <name> [--display auto|sellaite|host] [--force]`:

- Chrome not running: launches it on the requested display (`--display` defaults to `CHROME_DEVTOOLS_DISPLAY`, else `auto`).
- Chrome running on the requested display, or `--display auto`: reuses it (`"Reused": true`).
- Chrome running on another display: restarts it on the requested one (`"Switched": true`, `"SwitchedFrom"`). The CLI stops the daemon, stops Chrome and waits until Chrome and its sellaite desktop are gone, launches Chrome, then starts the daemon again (`"DaemonRestarted": true`). While the daemon holds sessions this is refused unless `--force`, which drops those sessions.

`profile get-profile-status` reports `Display` (`sellaite`, `host`, or `null` while Chrome is not running), `SellaiteDesktopId` (the on-demand desktop, else `null`) and `WaylandDisplay` (the socket Chrome uses, or the configured `wayland_display`). A `<profile>.sellaite.json` whose supervisor is gone is removed when the status is read.

## Disabled tools

The daemon can hide tools of the chrome-devtools-mcp tool set and of its own from the agents that use it. A disabled tool is missing from `tools/list` (and `mcp list-tools`), and a `tools/call` of it, through `mcp forward-requests` or as a `mcp run-batch` step, is answered by the daemon without reaching MCP: the result has `isError: true` and a text that names the tool, the active list and its source, and the replacement when there is one (`take_screenshot` → `screenshot_quiet`, `wait_for` → `wait_for_js`, `resize_page` → `emulate {viewport}`, `click` → `click_selector` / `click_at`, `close_page` → `close_page_quiet`, `upload_file` → `set_file_input`, `type_text` → `type_into`; a replacement that is disabled itself is not named). A batch step for a disabled tool is a failed step, so `--fail-fast` stops there.

Agents pick tools from `tools/list`, whatever the documentation recommends. Removing a tool from the list is the only reliable way to keep them away from it.

- The list comes from `CHROME_DEVTOOLS_DISABLED_TOOLS` in the daemon's environment when that is set, else from the profile's `disabled_tools`, else from the default (`take_screenshot`, `lighthouse_audit`, `take_heapsnapshot`, `performance_*`, `screencast_*`, `wait_for`, `resize_page`, `open_devtools`, `reveal_in_devtools`). `daemon get-daemon-status` shows the active list as `DisabledTools` and where it came from as `DisabledToolsSource` (`env`, `config` or `default`). A change takes effect when the daemon restarts.
- Matching is exact or, for an entry ending in `*`, by prefix. An entry with `*` anywhere else, or with characters other than letters, digits, `_` and `-`, makes the config invalid (`invalid disabled_tools entry`); in the environment variable it is ignored with a warning in the daemon log.
- Names that match no tool (a typo, a tool this chrome-devtools-mcp version lacks) are not an error. The daemon logs `warning: disabled_tools entries match no tool: <names>` once, at the first `tools/list`.
- The check applies only to calls from clients. The daemon's own MCP calls (looking up a session's tab with `page_id_for_target` or opening it with `new_page`, pinning it with `evaluate_script`, closing it, the liveness probe) keep working whatever the list says.
- `mcp forward-direct-requests` and `mcp list-direct-tools` without a running daemon talk to a private MCP process and are not filtered.

Why these tools are disabled by default (see Concurrency):

- `take_screenshot`: a heavy page tool (300-second deadline, and Puppeteer's `protocolTimeout` is raised to match) that waits for the page, so on a slow page it runs for minutes and does not stop when the client times out. Any whole-browser call queued meanwhile, such as another session's `list_pages`, waits for it, and every call after that waits too. `screenshot_quiet` captures through CDP on the session's own tab without entering MCP's queues, and covers the same uses: the viewport by default, the whole page with `fullPage: true`, one element with `selector`.
- `lighthouse_audit`, `take_heapsnapshot`, `performance_*`, `screencast_*`: whole-browser calls that run for a long time (an audit, a trace, a heap dump, a recording), and every session on the profile waits for their whole run (a trace or a recording also keeps state open between calls). Agents almost never call them; a profile that needs one sets its own `disabled_tools`.
- `wait_for`: a page tool that holds its page queue for up to its timeout, with the same effect as a slow `take_screenshot`. `wait_for_js` (an expression such as `document.body.innerText.includes('...')`, or a selector) waits on the session's own connection.
- `resize_page`: resizes the Chrome window, which changes every tab in it, other sessions' tabs and the window the user sees included. `emulate {viewport: "<width>x<height>x<devicePixelRatio>"}` changes only the session's tab.
- `open_devtools`, `reveal_in_devtools`: open a DevTools window on the shared Chrome (the daemon never opens another window), and as whole-browser calls they make every session wait. `take_snapshot`, `list_console_messages`, `list_network_requests` and `evaluate_script` inspect the session's tab without a window.

`take_snapshot` stays enabled: it is the only source of the uids that `click`, `fill` and `evaluate_script` `args` take. `evaluate_script` and `navigate_page` stay enabled because the daemon runs them itself (see Daemon-native tools).

## Daemon-native tools

Besides forwarding the chrome-devtools-mcp tool set, the daemon implements tools of its own directly over CDP (they are listed in `tools/list` and called like any MCP tool). They run on the session's page without the MCP process, so they never wait in MCP's queues, keep working while a whole-browser MCP call is running, and never trigger an accessibility snapshot:

- `evaluate_script {function | sourcePath, format?, args?, filePath?, waitForStableDom?, timeout?}`: chrome-devtools-mcp's tool under the same name, arguments and output (`Script ran on page and returned:` and the JSON in a fenced block), run with `Runtime.evaluate` on the session's own connection, so a slow script does not hold up other sessions. The function is awaited and its result passed through `JSON.stringify`; `format: "script"` evaluates classic JavaScript; `filePath` saves the output with a `.json` extension; `waitForStableDom` (default true) then waits until the DOM has not changed for 100ms, at most 3 seconds. `timeout` (default 120000ms, max 300000) bounds the script. A call with element uids in `args` is passed to chrome-devtools-mcp, which owns the snapshot the uids come from. Dialogs follow the daemon's policy (see JavaScript dialogs), so `confirm()` returns false; `dialogAction` is ignored. `sourcePath` must be absolute and under `$HOME` or the OS temp directory.
- `navigate_page {type?, url?, ignoreCache?, timeout?, initScript?}`: chrome-devtools-mcp's tool under the same name and arguments, run over CDP on the session's own connection. `type` is `url` (the default when `url` is given), `back`, `forward` or `reload`; the call waits until the new document is `complete` (default timeout 30000ms, max 120000) and answers `Successfully navigated to ...` like chrome-devtools-mcp, without its page list. Back and forward also cover same-document entries (`pushState`, fragments) and pages restored from the back/forward cache. `handleBeforeUnload: "dismiss"` is refused, because the daemon accepts `beforeunload` dialogs.
- `goto {url, waitSelector?, waitExpression?, timeout?, interval?}`: navigate the session page without foregrounding Chrome and wait in the same call. With no explicit wait condition it waits for `document.readyState === 'complete'`. A wait that times out reports the current URL, title, `readyState` and the condition's value.
- `screenshot_quiet {filePath, format?, quality?, fullPage?, selector?}`: capture the session page directly with `Page.captureScreenshot`, outside MCP's queues, leaving the user's active tab alone. By default it captures the visible viewport; `fullPage: true` captures the whole scrollable page and `selector` the border box of the first element that matches a CSS selector of the top document (no `>>>`). `fullPage` and `selector` are mutually exclusive. An attempt that gets no answer is retried on a new connection with a longer wait (5, 20, then 60 seconds), so WebGL pages and pages with a busy main thread can be captured too. `filePath` must be absolute and under `$HOME` or the OS temp directory.
- `wait_for_js {expression | selector, timeout?, interval?}`: poll a JS expression (or CSS selector) until truthy; replaces fixed sleeps for SPA waits.
- `click_selector {selector}`: scroll the first match into view and click its center. Inside iframes the click point is translated to the top frame's viewport.
- `click_text {text, exact?, index?}`: click a visible clickable element (link, button, input, ...) chosen by its visible text or aria-label, resolved in the page at call time, so no snapshot uid is needed. Top frame only; for elements inside iframes use `click_selector`. When several elements match, the error lists them with the numbers `list_clickables` shows; pass `index` to pick one.
- `list_clickables {filter?}`: list the visible clickable elements of the top frame as compact numbered lines, without a full snapshot. The numbers are the `index` values `click_text` accepts.
- `click_at {x, y}`: raw left click at viewport coordinates.
- `dispatch_key {key, modifiers?}`: single key press (Escape, Enter, arrows, single characters; modifiers bitmask Alt=1 Ctrl=2 Meta=4 Shift=8).
- `set_file_input {selector, filePaths}`: attach files to the `input[type=file]` matched by a selector through `DOM.setFileInputFiles`. No snapshot and no file chooser, so it picks the exact input on pages that have several and never crosses into another session's page. The element is resolved through `Runtime.evaluate`, so it works on pages with a large DOM (Gmail, for one). Paths must be absolute and under `$HOME` or the OS temp directory.
- `print_pdf_quiet {filePath, landscape?, printBackground?, scale?}`: save the session page as a PDF with `Page.printToPDF`, without foregrounding the tab. Use it to keep invoices, receipts and emails as they were rendered. Same path rules as `screenshot_quiet`.
- `close_page_quiet {}`: close the session's own tab through the DevTools HTTP endpoint. `close_page` is a whole-browser call, so it waits for every running page call, including a call stuck on the tab (a JavaScript dialog, a tool that never returns). Closing the tab ends that call, and the session picks up a fresh tab on its next call.
- `type_into {selector, text, clear?}`: focus the matched element and insert text with `Input.insertText`. Use it when a native value setter plus an `input` event does not reach framework state (some React-based forms).

`click_selector`, `set_file_input` and `type_into` reach into iframes with `>>>` in the selector (`iframe#form >>> input[name=email]`, nested as `iframe#a >>> iframe#b >>> input`), for same-origin and cross-origin (out-of-process) iframes alike. A missing element is reported with the frame, its URL and the iframes it contains; `could not focus selector` also says whether the element is hidden, disabled or read-only.

Each session is pinned to the CDP target id of its tab, which stays the same for the life of that tab. Navigation, redirects and SPA route changes alter the URL but not the target, tabs that share a URL are told apart (`new_page` and `select_page` pin the target id), and daemon-native tools never fall back to another tab: if the session's tab is gone they fail with `session page target <id> is gone` instead of acting on somebody else's page. This matters when several agents share one Chrome profile.

## JavaScript dialogs

A session's tab is watched for JavaScript dialogs from the moment the daemon assigns it. `alert` and `beforeunload` are accepted, `confirm` and `prompt` are dismissed, and each one is logged as `dialog_handled session=... target=... type=... accept=...`.

This runs on a CDP connection the daemon keeps open for the tab, because Chrome tracks a pending dialog per client: a connection that was not listening when the dialog opened gets `No dialog is showing` and cannot close it. Without the watcher, a call stuck on an open dialog holds its page queue, and the next whole-browser call, with every call after it, waits behind it.

If the watcher cannot attach, the daemon logs `dialog_watch_failed` and carries on; recover a stuck tab with `close_page_quiet`.

## Focus

Work in new tabs of the Chrome window already open; the daemon never opens another window. `new_page` opens a background tab unless the call passes `background: false`. `select_page` passes `bringToFront` through to chrome-devtools-mcp: without it the page is selected in the background, and `bringToFront: true` makes it the active tab of its window. Daemon-native tools work on the session's tab without activating it.

When an operation needs the page to be visible, make its new tab active with `select_page {pageId, bringToFront: true}`. A browser extension's inline menu (1Password, for one) opens only in the active tab of the window that has the OS focus. To use it, open a new tab with `new_page`, make it active with `select_page {pageId, bringToFront: true}`, and if Chrome's window is not in front, raise it with `xdotool windowactivate`. The focus can stay with Chrome afterwards.

## Commands

The CLI takes input in the AWS CLI grammar: `chrome-devtools [global options] <command> <subcommand> [--parameter value ...]`. Every parameter is named, booleans come in `--flag` / `--no-flag` pairs, a parameter value starting with `file://` is read from that file (`file:///dev/stdin` reads standard input) except for URL parameters (`--url`), which keep it as a URL, and nothing after `--` is read from a file; the global options are `--output json|text|table` (default `json`), `--debug` and `--version`. `help` works at every level (`chrome-devtools help`, `chrome-devtools mcp help`, `chrome-devtools mcp run-batch help`).

```sh
chrome-devtools session create-session --profile default
chrome-devtools session list-sessions [--profile default]
chrome-devtools session close-session --profile default --session-id <id>
chrome-devtools mcp list-tools --profile default
chrome-devtools mcp run-batch --profile default --session-id <id> --steps file://steps.json
chrome-devtools mcp forward-requests --profile default --session-id <id>
chrome-devtools mcp list-direct-tools --profile default
chrome-devtools mcp forward-direct-requests --profile default
chrome-devtools daemon start-daemon --profile default
chrome-devtools daemon get-daemon-status [--profile default]
chrome-devtools daemon stop-daemon --profile default [--force]
chrome-devtools profile list-profiles
chrome-devtools profile get-profile-status --profile default
chrome-devtools profile doctor [--profile default]
chrome-devtools profile start-profile --profile default [--display auto|sellaite|host] [--force]
chrome-devtools profile new-tab --profile default [--url <url>]
chrome-devtools profile stop-profile --profile default [--force]
```

Output is JSON with PascalCase keys. Exit codes: `0` success, `252` a syntax, parameter or configuration error (including an invalid step, a malformed config file and an invalid `CHROME_DEVTOOLS_*` value), `254` an error on the target side (unknown profile, locked profile, unknown or busy session, a refused stop, a daemon, Chrome or display that cannot be started or reached, an MCP error that stopped a batch), `255` any other failure, such as a file that cannot be written.

Use `profile doctor` to inspect runtime files without connecting to Chrome or the daemon, starting anything, or changing files. It reports a `Profiles` array (all configured profiles by default, or only the named profile). If there is no config yet, it inspects the implicit `default` profile without creating it. The records are:

- `DaemonPid` and `ProfileLock`: `pid-present` if the recorded PID exists, or `stale` if it does not. An existing PID is not proof of ownership; the OS may have reused it.
- `DevToolsPort`: `recorded` if a valid port is saved. The command does not check whether anything answers there.
- `DaemonSocket`: `present` if the socket file exists. The command does not open a connection to check it.

Each record includes its `Path` and may instead say `missing`, `invalid`, `unexpected-type` or `unreadable`. These are diagnostic results, not command failures. For live endpoint checks use `profile get-profile-status` or `daemon get-daemon-status`. If a daemon does not answer its control socket, `stop-daemon` will not signal a process based on a PID file. A subsequent daemon start clears stale PID and socket files after acquiring the profile lock. A dead PID in a lock file is reclaimed during the next lock acquisition; do not remove the adjacent `.lock.guard` file while clients may use it.

`session create-session` starts the profile daemon when needed and mints a new in-memory session id. The session expires after 2 hours of inactivity (at least 24 hours when it owns no tab; the daemon reads `CHROME_DEVTOOLS_SESSION_IDLE_TTL_SECS`) or when the daemon stops. Output looks like `{"SessionId": "sess-xxxxxxxxxxxxxxxx", "Created": <ts>, "LastUsed": <ts>, "Owned": false, ...}`; take the id with `jq -r .SessionId`.

`session list-sessions` prints `{"Sessions": [...]}` with one object per active session (`Profile`, `SessionId`, `Owned`, `OwnerPid`, `Page`, `PageUrl`, `TargetId`, ...). Without `--profile` it lists the sessions of every profile in the config file. `session close-session` drops the named session when it is idle and answers right away; the daemon then closes its daemon-created page when Chrome has another tab, and `list_pages`, `new_page`, `select_page` and `close_page` calls made after the answer see the page closed.

`mcp list-tools` starts the profile daemon when needed, queries `tools/list` through that daemon, and prints `{"Tools": [...]}` with the MCP tool objects as MCP returns them.

`mcp forward-requests` binds the given session, forwards stdin JSON-RPC lines to the daemon-owned `chrome-devtools-mcp` process, and streams the JSON-RPC responses to stdout as they arrive (`--output` does not apply to the stream). Closing stdin sends EOF to the daemon and still lets the CLI drain responses. If the daemon closes first, the CLI exits even when stdin is still open. The session is held for the lifetime of this invocation, and when the invocation dies mid-request, until chrome-devtools-mcp answers that request (`session in use` says when its holder has exited); other clients can use control commands while the bind is active, and another MCP bind waits up to `CHROME_DEVTOOLS_BIND_TIMEOUT_SECS`. Activity refreshes the session's idle timer.

`daemon get-daemon-status` without `--profile` prints `{"Daemons": [...]}` with the status of every profile in the config file. The status includes `McpRequestsInFlight`, `MaxControlLatencyMs`, and `MaxForwardLatencyMs` for the recent diagnostic window, `Chrome` (`ready`, `unreachable` or `unknown`) with `ChromePort`, `DisabledTools` and `DisabledToolsSource` (see Disabled tools), and `Respawns`, `AbnormalExits` and `LastEvent` from the health file. The default window is 600 seconds and can be changed with `CHROME_DEVTOOLS_DIAGNOSTIC_WINDOW_SECS`. When Chrome is `unreachable`, restart the daemon to reattach it.

`upload_file` uses `chrome-devtools-mcp`. When MCP reports that direct upload and file chooser triggering both failed, the daemon returns that error with a hint to use `set_file_input` with a CSS selector; the Chrome DevTools Protocol fallback is off by default and runs only when `CHROME_DEVTOOLS_UPLOAD_FILE_CDP_FALLBACK=1` is set in the daemon environment (logging `upload_file_fallback`).

`mcp run-batch` binds the given session and runs the `--steps` in order through the profile daemon. One `initialize` handshake is performed; then each `tool` step is issued as a `tools/call` and each `sleep_ms` step pauses the runner. Each `--steps` value is a JSON array of steps, one JSON step object, or one step in shorthand syntax, and several values are run in the order given:

```sh
chrome-devtools mcp run-batch --profile default --session-id "$SESSION" --steps \
  'Type=tool,Name=navigate_page,Args={"type":"reload"}' \
  Type=sleep_ms,Ms=5000,Label=wait-load \
  'Type=tool,Name=evaluate_script,Label=title,Args={"function":"() => document.title"}'
```

The same steps as a JSON file passed with `--steps file://steps.json`:

```json
[
  { "Type": "tool", "Name": "navigate_page", "Args": { "type": "reload" } },
  { "Type": "sleep_ms", "Ms": 5000, "Label": "wait-load" },
  { "Type": "tool", "Name": "evaluate_script", "Label": "title", "Args": { "function": "() => document.title" } }
]
```

The output is `{"Steps": [...]}` with one entry per step: `{"Type": "tool", "Name": ..., "Label": ..., "Result": <MCP tools/call result>, "Error": <MCP error or null>}` or `{"Type": "sleep_ms", "Label": ..., "Ms": ...}`. `Result` is the MCP result as MCP returns it, so the text of a tool result is `Result.content[0].text`. Select a step with `jq`, e.g. `jq -r '.Steps[] | select(.Label == "title") | .Result.content[0].text'`.

Inside `Args`, replace any value with `{"$ref":"<label>.<path>"}` to substitute it with a previous step's output entry. `<path>` is dot-separated; numeric segments index arrays. For example, `{"$ref":"snap.Result.content.0.text"}` resolves to the text of the first content entry of the step whose `Label` was `snap`.

By default a tool step that returns an error (non-null `Error` or `Result.isError: true`) is recorded and the batch continues. An `Execution context was destroyed` error (the step navigated the page) is recorded as `"Navigated": true` with `Error: null` and `Result.isError: false` instead. The steps are validated before the first one runs, so an unknown key, a `tool` step named `sleep_ms`, `sleep` or `wait`, or a step without `Type` fails with exit code 252 and the list of step types. Pass `--fail-fast` (or `"OnError": "stop"` on a step) to abort on the first error; the partial `Steps` are still printed and `chrome-devtools` exits with 254. When the batch fails before the first step (an unknown session, say), the output is `{"Steps": [], "Error": "<message>"}`, so `jq '.Steps[]'` keeps working.

Use `--steps file:///dev/stdin` to read the steps from stdin (a heredoc, say), and `--output-file <path>` to write the output to a file instead of stdout.

Important: daemon-routed `take_snapshot` result `uid` values use the form `u:<session>:<epoch>:<raw-uid>`. Pass those tokens back to later `click`/`fill` calls in the same session. Tokens from another session or an older snapshot are rejected before the request reaches MCP.

`daemon start-daemon` starts one background broker for the profile. Daemon metadata lives under `~/.cache/chrome-devtools/daemons`. `daemon stop-daemon` asks the broker to stop and cleans up its socket/pid files. By default (`--no-force`), `daemon stop-daemon` is refused while sessions exist unless `--force` is passed (which destroys those sessions), and `profile stop-profile` is refused while the profile daemon runs unless `--force` is passed.

`mcp forward-direct-requests` and `mcp list-direct-tools` bypass the daemon and run `chrome-devtools-mcp` directly (while the profile daemon runs it holds the profile lock, so `list-direct-tools` lists the tools through the daemon instead). Use them only for fallback/manual debugging; they cannot preserve snapshot state across independent process invocations.

See [`docs/session-daemon-design.md`](docs/session-daemon-design.md) for the per-profile daemon/broker design and future session ownership direction.

## Development

This repository intentionally provides Rust through the Nix flake development shell. Do not assume `cargo` is installed globally.

```sh
nix develop -c make check
nix develop -c make fmt
nix develop -c make proofs
nix flake check
nix build --no-link .#chrome-devtools-mcp .#default
```

`make proofs` checks the Lean 4 models in `proofs/`: the queue gate, snapshot uid isolation, the encoding of new-tab URLs and the fields of control lines. `nix flake check` runs them too, with the formatting checks. The Nix build of `.#default` runs the unit tests, and on Linux the integration tests as well.

## Release

Dispatch the Release workflow from `master`. It bumps the version, verifies the crate, pushes the version commit and the tag `v<version>`, publishes `chrome-devtools` to crates.io through trusted publishing, and creates the GitHub Release.

```sh
gh workflow run release.yml --ref master -f version_bump=patch
```

Use `minor` or `major` for the other bumps.
