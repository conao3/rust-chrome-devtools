# Tab-parallel session design

## Goal

Several sessions stay active on the same Chrome profile at once. Each session keeps its own tab and snapshot uid namespace, and works through that tab instead of Chrome's selected page.

## Chrome DevTools MCP facts

The daemon runs `chrome-devtools-mcp` 1.17.0 from the Nix package (`nix/chrome-devtools-mcp.nix`); the compiled server is under `out/Default/gen/src/` of the npm package.

`--pageIdRouting` exposes `pageId` on page-scoped tools and routes a call by that page ID: `ToolHandler.js` resolves the page with `context.getPageById(pageId)` instead of `context.getSelectedMcpPage()`. `tools/list` shows the schema: every tool that runs on a page (`click`, `fill`, `navigate_page`, `take_snapshot`, `list_console_messages`, `evaluate_script`, ...) has a `pageId` argument. `close_page` and `select_page` also take `pageId`, as the page to act on.

`McpContext.js` keeps one global `#selectedPage`. `newPage(background, isolatedContextName)` creates a Puppeteer page, refreshes the page snapshot, and calls `selectPage(newPage)`. `select_page` also mutates the same selected page. MCP registers every new page target on `targetcreated` with a numeric page id.

`McpPage` stores `textSnapshot` per page. `getElementByUid(uid)` looks up the uid in that page's latest snapshot. With page id routing, the page id chooses the `McpPage`, and the uid lookup stays page-local.

`utils/TaskRunner.js` runs every tool call on a queue chosen by the tool's `concurrency`: `page` tools on the queue of their page (calls on different pages run at the same time), `none` tools outside every queue, and every other tool on the context queue, which waits for all page queues. Calls start in arrival order, and a waiting call holds back later related calls. A cancelled call that is already running keeps its queue until it settles.

## Direction

Run the daemon-owned MCP process with `--pageIdRouting`.

```text
Agent A session=sess-a -> daemon router -> MCP tools/call pageId=1 -> Chrome tab 1
Agent B session=sess-b -> daemon router -> MCP tools/call pageId=2 -> Chrome tab 2
Agent C session=sess-c -> daemon router -> MCP tools/call pageId=3 -> Chrome tab 3
```

The daemon owns the mapping from session id to page id. Clients keep using `chrome-devtools mcp forward-requests --session-id <id>` and `mcp run-batch --session-id <id>`; the daemon injects `pageId` internally.

The router becomes the session adapter:

- allocate or attach a page for the session;
- inject the session's `pageId` into page-scoped tool calls;
- translate session uid tokens to raw MCP uids;
- rewrite snapshot responses so returned uids are session-scoped;
- treat upstream selected page text as diagnostic state.

## Session page ownership

Extend `SessionState` with page ownership fields:

```text
page_id=<mcp page id or empty>
page_created_by_daemon=<true|false>
page_url=<last observed url or empty>
target_id=<cdp target id or empty>
snapshot_epoch=<u64>
```

`page_id` is the MCP page id, which `McpContext.createPagesSnapshot()` re-issues from `#nextPageId++`, so it shifts when other tabs open or close. `target_id` is the CDP target id from `/json`, which stays the same for the life of the tab. Daemon-native tools resolve their connection through `target_id` and treat `page_url` as diagnostic state.

The daemon learns the target id whenever a session gets a page. When chrome-devtools-mcp offers `page_id_for_target` (the Nix build adds it), `ensure_session_page` opens the tab itself with `Target.createTarget {background: true}`, so the target id is known from the start, and asks MCP for the page id of that target. The tool reads MCP's page registry outside every task queue, and the daemon waits for neither the tab turn nor a whole-browser call. A tab MCP has not registered within 5 seconds is closed, and the daemon falls back to `new_page`. Otherwise `ensure_session_page` and `new_page` diff the `/json` page target ids around the `new_page` call. When the diff does not name exactly one new tab, and for `select_page` and `session attach`, the daemon pins the MCP page to its target: if exactly one target carries the url MCP reports it is that one, otherwise the daemon places a one-time marker (`window.__cdt_pin`) on the MCP page through `evaluate_script` and reads which target carries it. Tabs that share a url and tabs whose url changed after the page was selected are therefore both told apart.

`connect_page_client` connects only to the pinned target and never falls back to another one. A missing target returns `session page target <id> is gone; create a new session`. A page that cannot be pinned fails the native tool with `could not tell which tab is the session page`. Falling back to `targets.first()` sends input to whatever tab happens to be first, which on a shared profile is another agent's page.

A session can get a page in 3 ways.

1. Lazy allocation: the session's first tool call opens `about:blank` as a background tab, records its page id, then applies the original tool call to that page.
2. Explicit creation: a client `new_page` call opens a background tab with the requested URL and records the returned page id for that session.
3. Explicit attachment: a daemon control command records an existing page id for the session.

Page allocation uses Chrome's default browser context. `isolatedContext` is reserved for an explicit separate storage context request. The daemon's session isolation is page-id based, so regular profile extensions stay available in session tabs.

`new_page` defaults to `background=true` in session-routed mode; a client may pass `background=false`. `select_page` forwards the client's `bringToFront`, so a client can make the session page the active tab of its window. Routing still uses the session page id.

## Router behavior

The router already owns the MCP stdin/stdout pair and rewrites JSON-RPC ids. Tab-parallel sessions extend that same point.

For each `tools/call` request, the router looks at `params.name`:

| Tool kind | Router behavior |
|-----------|-----------------|
| Page-scoped tool (its `tools/list` schema has `pageId`, other than `close_page` and `select_page`) | Ensure the session has a page, insert `params.arguments.pageId=<session page id>`, translate uid fields, then forward. |
| `evaluate_script` | Run in the daemon over CDP on the session's tab; with uid `args`, forward to MCP like a page-scoped tool. |
| `new_page` | Open a default-context page, record the new page id for the session, and return the updated page list. |
| `select_page` | Update the daemon's session-to-page mapping. The upstream selected page is left as diagnostic state. |
| `list_pages` | Return page data with the daemon's session page marked as the session target. |
| `close_page` | Close the caller session's page, or the page of an explicit `pageId`. A page that belongs to another session is refused at the router with an `isError: true` result. A page belongs to the session that opened it; a page no session opened belongs to every session that selected it. `close_page_quiet` follows the same rule. |
| Extension and profile-level tools | Run under an explicit policy because they target profile-level state. |

The router should keep `tools/list` client-friendly. If the daemon starts MCP with `--pageIdRouting`, upstream `tools/list` marks `pageId` as required on many tools. The daemon should remove `pageId` from the schema it returns to clients and keep `pageId` injection as an internal detail.

## UID namespace

Raw MCP uids are scoped by `McpPage.textSnapshot`, but clients only see strings. The daemon should make that scope explicit.

When a response contains snapshot uids, the router rewrites them into session uid tokens:

```text
u:<session-short-id>:<snapshot-epoch>:<raw-uid>
```

The session registry stores the reverse map:

```text
session uid token -> page id, snapshot epoch, raw uid
```

When a later tool call contains uid parameters, the router translates each session uid token back to the raw uid and injects the owning page id. The translation accepts only tokens owned by the calling session and current session page.

The router translates these uid-bearing fields:

- `uid`;
- `from_uid`;
- `to_uid`;
- `elements[].uid`;
- `args[]` for `evaluate_script`.

Each `take_snapshot` response replaces the session's uid map for that page. Tool calls that return a fresh snapshot through `includeSnapshot` apply the same rewrite.

Unknown, stale, or cross-session uid tokens return a daemon error before forwarding to MCP. That keeps wrong-page actions from reaching Chrome.

## Selected page policy

The daemon treats MCP's selected page as global MCP state. Session routing uses the daemon's `session -> pageId` map instead.

Page-scoped tool calls always get `pageId`. `select_page` becomes a session assignment operation. `list_pages` reports the session page as the active target for the caller.

Upstream MCP can still mutate `#selectedPage` during `new_page` and raw `select_page`. That mutation is harmless for routed calls because page-scoped calls bypass `getSelectedMcpPage()`.

A daemon debug mode can expose both values:

```text
upstream_selected_page=<id>
session_page=<id>
```

Regular client output should present the session page as the selected page so agent prompts stay simple.

## Execution model

Multiple daemon client connections can be bound to different sessions at the same time. The session registry uses per-session ownership.

The daemon sends the requests of all sessions to the single MCP process at the same time over one multiplexed connection (`src/mcp.rs`). A gate mirrors MCP's task queues, reading each tool's queue from `nix/mcp-tool-queues.json`, so a request's timeout counts from when MCP starts it. Page tools of different sessions therefore run in parallel, and whole-browser tools wait for the running page calls, as they do inside MCP. Daemon-native tools run over CDP on the session's tab and never enter MCP's queues.

## Page lifecycle

A session-owned page is idle-managed with the session.

- When the session expires, pages created by the daemon are closed when Chrome has another tab.
- Pages attached from an existing tab stay open when the session expires.
- `session close-session` closes daemon-created pages when they are idle. The daemon answers once the session is dropped and the page close has taken its tab turn, so the command does not wait for a long tool call of another session, and tab operations requested after the answer see the page closed.
- `daemon stop-daemon` keeps Chrome ownership behavior unchanged: stopping the daemon ends in-memory sessions and leaves Chrome cleanup to existing profile/daemon commands.

The page close policy should preserve the last browser tab rule used by MCP's `close_page`: the last open page remains open.

## Control protocol additions

Implemented daemon control commands for session page state:

| Command | Response |
|---------|----------|
| `session_page session=<id>` | `session=<id> page=<id>` |
| `session_attach session=<id> page=<id>` | `session=<id> page=<id>` or `error=<message>` |

The `session_list` and `session_create` lines include `page=<id>`, `page_created_by_daemon=<bool>`, `page_url=<encoded-url>`, `target_id=<encoded-target>`, and `snapshot_epoch=<u64>`.

## Implementation phases

### Phase 1: MCP page id routing

Implemented. The daemon starts MCP with `--pageIdRouting` and `--experimentalStructuredContent`, strips `pageId` from `tools/list` schemas for page-scoped tools, injects `pageId`, and tracks each session's page and CDP target id.

Acceptance checks:

- 2 sessions can bind at the same time.
- Each session can `new_page`, `take_snapshot`, and `click` on its own tab.
- `list_pages` called from each session marks that session's page as the target.
- `select_page` in one session changes that session's target page.

### Phase 2: UID token rewriting

Implemented. Snapshot uids are rewritten to session uid tokens, and uid-bearing request fields are translated before forwarding.

Acceptance checks:

- A uid token from session A is rejected in session B.
- A uid token from an older snapshot epoch is rejected after a newer snapshot replaces it.
- `evaluate_script` element args follow the same mapping as `click` and `fill`.

### Phase 3: lifecycle and fairness

Implemented. Session close and expiry clean up daemon-created pages, attached pages stay open, and daemon status reports active sessions, session pages, and MCP requests in flight.

Acceptance checks:

- A daemon-created page is closed when its session expires.
- An attached page stays open when its session expires.
- `daemon get-daemon-status` reports active sessions, page ids, and MCP requests in flight (`McpRequestsInFlight`).

## Resolved design choices

- `tools/list` schema rewriting (`pageId` removal on page-scoped tools, daemon-native tool injection, and `disabled_tools` filtering) is enabled by default on the daemon.
- `--experimentalStructuredContent` is enabled on the daemon-owned MCP process so page lists and structured tool results are parsed reliably.
- Long-running or profile-disruptive tools (`take_screenshot`, `wait_for`, `lighthouse_audit`, `take_heapsnapshot`, `performance_*`, `screencast_*`, `resize_page`, `open_devtools`, `reveal_in_devtools`) are hidden by default via `disabled_tools` with CDP-native replacements, while remaining heavy tools (`take_snapshot`) use `CHROME_DEVTOOLS_MCP_HEAVY_REQUEST_TIMEOUT_SECS`.

## Open questions

- Whether a single session should eventually own multiple pages instead of `new_page` replacing the session's active page binding.
- Whether profile-level tools should require an exclusive profile lock mode.

## Operational rule for agents

Each parallel agent owns one session id. The daemon assigns that session to one tab and injects `pageId` for page-scoped tools.

Agents should treat snapshot uid tokens as session-local. A token returned in one session belongs to that session's tab and latest snapshot epoch.
