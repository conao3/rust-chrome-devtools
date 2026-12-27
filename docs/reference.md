# Reference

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

See [`docs/session-daemon-design.md`](session-daemon-design.md) for the per-profile daemon/broker design and future session ownership direction.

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
