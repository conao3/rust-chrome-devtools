# Configuration, Display, and Disabled Tools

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
