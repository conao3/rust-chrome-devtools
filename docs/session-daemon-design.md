# Session daemon design

## Problem

`chrome-devtools-mcp` keeps browser interaction state inside one MCP process. In practice, `take_snapshot` creates `uid` values that are only valid inside the same MCP process/session that produced the snapshot. Running `take_snapshot` in one process and `click` or `fill` in another process can fail with errors such as:

```text
No snapshot found for page 1
```

Profile-level Chrome isolation is still useful, but it is not enough for concurrent agents. Multiple coding agents can attach to the same Chrome profile and accidentally depend on the selected page, active tab, or the MCP process-local snapshot cache.

## Direction

Use a long-lived broker per Chrome profile.

```text
Coding agent A \
Coding agent B  -> chrome-devtools daemon --profile work -> one Chrome profile
Coding agent C /
```

The daemon owns:

- one Chrome process/profile/DevTools port;
- one long-lived `chrome-devtools-mcp` child process;
- per-profile concurrency control;
- in-memory session metadata (id, created/last-used timestamps, owned flag);
- a background reaper that drops sessions idle for more than 2 hours (24 hours when the session owns no tab).
- MCP respawn and Chrome endpoint recovery.

## Implemented behavior

1. Start one daemon per profile with `chrome-devtools daemon start-daemon --profile <name>`.
2. Keep one `chrome-devtools-mcp` process alive inside the daemon.
3. Route `chrome-devtools mcp forward-requests --profile <name> --session-id <id>`, `mcp run-batch --profile <name> --session-id <id> --steps <steps>`, and `mcp list-tools --profile <name>` through the daemon by default.
4. Route page-scoped tools through session-owned pages so `take_snapshot -> click` stays on the session page.
5. Keep `mcp forward-direct-requests` and `mcp list-direct-tools` as fallbacks for simple/manual debugging.

The daemon uses a Unix domain socket under `~/.cache/chrome-devtools/daemons/<profile>.sock` and a pid file next to it. The profile-level lock under `~/.cache/chrome-devtools/locks` is held for the daemon lifetime, so direct fallback MCP commands do not run concurrently with the profile daemon.

## Session ownership

Sessions are minted, listed, and dropped over the daemon control protocol:

```text
chrome-devtools session create-session --profile <name>
chrome-devtools session list-sessions [--profile <name>]
chrome-devtools session close-session --profile <name> --session-id <id>
```

`mcp forward-requests` and `mcp run-batch` require `--session-id <id>`. The CLI sends `__chrome_devtools_daemon__:bind session=<id>` as the first line on its daemon connection. The daemon validates the session, waits for the profile bind slot, marks the session owned for the lifetime of that connection, and returns `bound=<id>` after the bind is active. JSON-RPC tool calls on a bound connection refresh the session's `last_used_at` timestamp; on disconnect, the daemon releases ownership and updates `last_used_at` one more time.

A session records:

- session id (`sess-<16 hex chars>`);
- created timestamp;
- last-used timestamp;
- `owned` flag (whether a client connection currently holds it).

Sessions live in-memory on the daemon. A reaper thread wakes up every 60 seconds and drops sessions whose `last_used_at` is more than 2 hours old (24 hours if the session owns no tab) and that are not currently owned. The registry remembers the last 256 removed sessions with their reason, so an `unknown session` error names the cause. When an expired or closed session owns a daemon-created page, the daemon closes that page while preserving Chrome's last tab rule. Sessions are also dropped when the daemon stops (`daemon stop-daemon` or process exit).

## Daemon control protocol

Each client connection sends a line beginning with `__chrome_devtools_daemon__:` and receives one or more newline-terminated response lines:

| Command                              | Response (per session)                                  |
|--------------------------------------|---------------------------------------------------------|
| `status`                             | `daemon=ready version=<ver> sessions=<n> ...`           |
| `stop [force]`                       | `daemon=stopping` or `error=<message>`                  |
| `ensure_chrome`                      | `chrome=ready port=<port>` or `error=<message>`         |
| `session_create`                     | `session=<id> created=<ts> last_used=<ts> owned=false ...` or `error=<message>` |
| `session_list`                       | one line per session in the same format                 |
| `session_page session=<id>`          | `session=<id> page=<id>`                                |
| `session_close session=<id>`         | `closed=<id>` or `error=<message>`                      |
| `session_attach session=<id> page=<id>` | `session=<id> page=<id>` or `error=<message>`        |
| `bind session=<id> [pid=<pid>]`      | `bound=<id>` or `error=<message>`                       |

After a successful `bind`, the daemon stays in JSON-RPC forwarding mode on that connection: each JSON-RPC line is forwarded to the long-lived `chrome-devtools-mcp` child, and matching responses are streamed back.

Control commands use independent daemon client connections and only take the session registry mutex. They respond while clients are bound. MCP forwarding goes through one multiplexed connection that owns the MCP stdin/stdout pair and sends the requests of all sessions concurrently (see `docs/tab-parallel-sessions.md` "Execution model"). The router rewrites each client JSON-RPC id to a daemon-local numeric id, restores the original id in the response, injects the session page id for page-scoped tools, and rewrites snapshot uids to session uid tokens. The daemon records slow control and forward latency diagnostics and exposes recent maxima in `daemon get-daemon-status`. A per-request MCP timeout returns an error to the client, then the router probes MCP with a short request. Probe success keeps sessions alive. Probe failure, MCP process exit, or Chrome DevTools endpoint failure respawns MCP, clears in-memory sessions, closes daemon-created pages that remain visible through the new MCP runtime, and records the event in daemon health. `chrome-devtools-mcp` keeps growing while it watches long-lived tabs, and running out of heap drops every session, so on Linux the reaper thread also replaces an MCP process whose resident plus swapped memory reached `CHROME_DEVTOOLS_MCP_RECYCLE_MB`. It does so only while no request is in flight and no session owns a tab: MCP page ids do not survive the replacement. Sessions without a tab stay, but `select_page`, `close_page` with a `pageId` and `session_attach` refuse them until `list_pages` or `new_page` shows the new ids, so an id from the old process cannot select another tab. Daemon health records it as `event=recycle`, apart from the `event=respawn` failures. The respawn relaunches Chrome when it is gone, on the default display (an on-demand sellaite desktop on Linux with sellaite), so a Chrome the user closed comes back on the next request. `session_create` runs this self-heal through the router before it mints the session when the recorded Chrome port does not answer, so the new session is not dropped by the respawn on its first request. The `ensure_chrome` control command runs the same self-heal and answers with the Chrome port; `profile new-tab` uses it. See `docs/display-modes.md`.

## JavaScript dialogs

When the daemon assigns a tab to a session it also opens a second CDP connection to that tab, enables `Page`, and keeps a thread reading events. A `Page.javascriptDialogOpening` event is answered right away with `Page.handleJavaScriptDialog`: accepted for `alert` and `beforeunload`, dismissed for `confirm` and `prompt`. Each decision is logged as `dialog_handled`.

The connection has to exist before the dialog opens. Chrome's PageHandler keeps a pending dialog per client, so a connection that was not subscribed at that moment gets `-32602 No dialog is showing` and cannot close it. That is why a daemon-native `handle_dialog` tool on its own does not work, and why the watcher is tied to the tab's lifetime instead.

The watcher is dropped when the session moves to another tab, when the page is cleared, and when the session is removed. Failing to attach is logged as `dialog_watch_failed` and does not fail the tool call that triggered the assignment.

## Future direction

- Lock modes (`read`, `write`, `exclusive`) and origin-scoped locking for mutating operations.
- Commands must not rely on Chrome's active tab.

## Non-goals (still)

- No Chrome extension yet.
- No attempt to bypass website access controls, CAPTCHA, or login prompts.
- No BrowserContext-level isolation between sessions. Sessions route page-scoped tools to a session page; they share cookies and profile storage.
- No parallel writes to the same website/account.
- No implicit active-tab operations for automation flows.

## Operational rule for agents

For any action sequence that uses snapshot `uid` values, keep all related MCP calls in the same session. The daemon assigns the session to a page, injects that page id for page-scoped tools, and returns session uid tokens. Use one `chrome-devtools mcp forward-requests` invocation, or chain the calls inside one `mcp run-batch` invocation.
