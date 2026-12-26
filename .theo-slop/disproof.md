# Stage 2 independent disproof

Pinned commit `cf3cd3d24347bcee42d92def3fef7386b4523ce3` on base `29109f0cd7a56432d233a5a914d112381713fcc0`.

**13 survived, 5 disproved, 0 vetoed.** Counts cover S01-S18 in audit.json. Separate leads add two verified stress wins and one rejected CI proposal. Disproved includes proposals that fail the evidence or low-churn threshold.

Cargo.toml declares one binary and main.rs exposes no library. Checked api-surface.before.txt and in-tree callers. Preserve CLI, exit codes, environment, output, control protocol, tool schemas and session semantics. No source, test or workflow changes.

No finding shortens a victim sleep. Protect the sleep 5 child in src/tests/daemon.rs:423, fake MCP hangs and slow replies, delayed WebSocket fragments, polling, concurrency timing and batch sleep_ms.

Linux, Rust 1.100.1. With both proxy exclusion variables set as in S01, cargo test --locked passed 158 unit, 82 daemon, 1 stdin and 11 profile tests. Repeated both 10wh.md optimized benchmarks with prototype first, one warm-up and 12 timed pairs each. Ratios compare original to prototype for these inputs only.

WORKFLOW_ACTIONS_LOCK_NEEDED: no

## Audit findings

### S01 Fixture proxy interference (survived)

tests/daemon/real_chrome.rs:51-65,299-310

Default cargo test --locked --test daemon real_chrome:: failed after 10 s looking for #name in iframe#cross. Setting both NO_PROXY and no_proxy to localhost,127.0.0.1,crossorigin.test passed in 1.73 s. Resolver mapping alone does not bypass a proxy. Scope any bypass to the test browser and keep distinct hosts, site isolation and input assertions.

### S02 Late reference validation (survived)

src/batch.rs:172-175,249-317,347-352 and src/cli.rs:636-651

With a temporary Unix socket acknowledging bind and initialize, the real CLI sent take_snapshot (id 2) and received success before the second tool with Args {"x":{"$ref":1}} produced exit 252 and empty Steps. validate_steps misses the recursive type check. Prevent partial effects while retaining the error envelope, output-file behavior and exit code. Only singleton reference objects in tool arguments qualify. Preserve multi-key objects and null for unknown paths (src/tests/batch.rs).

### S03 Recovery policy (disproved)

src/cli.rs:514-529 and src/router/control.rs:38-41,62-76

A mock ready daemon with sessions=1 active_sessions=0 and no reachable Chrome received stop force from profile new-tab. Normal stop counts all sessions. README.md:126, src/router/runtime.rs:158-169 and tests/daemon/recovery.rs:86-105 explicitly allow losing sessions during failed-endpoint recovery. This does not establish a defect for idle sessions. Missing status also defaults to zero, but no live owned-session loss was demonstrated. Retain the active guard.

### S04 Vacuous width check (survived)

src/output.rs:276-280

Zero or one line produces no adjacent pairs. A single border or an equal-width table missing the body passes. The property test in src/tests/properties.rs:289-304 checks structure, not retention of this particular multiline value. Assert both body fragments and closed borders while retaining display-width checks.

### S05 Clock-dependent touch test (survived)

src/tests/session.rs:141-148

SessionRegistry::touch writes SystemTime::now() synchronously (src/router/session.rs:212-215). Set the entry to a stale timestamp as the next test does and compare against that value. Removes a fixed 5 ms wait without a child process or scheduler dependency.

### S06 Port lookup alias (survived)

src/daemon.rs:155-159,171-173

Both functions are crate-local. current_port adds no validation or caching. Keep that widely used name, move the read and parse there and redirect the other read_runtime_port call at daemon.rs:850. Preserve the nonzero u16 check.

### S07 Forwarding shim (survived)

src/router/tabs.rs:109-115

All nine route.rs sites pass an MCP connection, line and timeout unchanged. McpConnection::forward is crate-visible at src/mcp.rs:521. The shim has no policy or conversion. Keep mcp_call, which chooses a timeout.

### S08 Unused text override (survived)

src/output.rs:16-19,46-53 and src/cli.rs:299

The binary's private output module has six Response constructions across cli.rs, output.rs and tests/properties.rs. All specify None and none mutate it. Only the Some arm and its internal storage are dead. Keep --output text, recursive formatting, file output and JSON/table behavior.

### S09 Impossible split failure (survived)

src/batch.rs:372-376

Rust str::split with a dot yields an initial segment even for an empty path or leading dot. Only the first None arm is unreachable. Keep empty labels, first matching label, numeric indexing and null on lookup failure.

### S10 Discarded mutable borrow (survived)

src/tests/cdp.rs:515,538

read_exact mutates h before returning the array. The loop only indexes head and discards &mut head. Both that borrow and the outer mut are redundant. Keep the mutable buffer and EOF handling.

### S11 Case label (disproved)

src/tests/daemon.rs:309-313

The comment completes the numbered bind failure, PID failure and success cases. It helps separate assertions on cleanup from assertions on published state. Deleting one heading is cosmetic.

### S12 Repeated response writes (survived)

src/router/client.rs:196-206,218-225,235-245,266-274

Disabled, unbound, native and forwarded paths duplicate bytes, newline, flush and identical DaemonError::Client mapping. Only the single-line write is interchangeable. Retain notification suppression, upload logging and touch after the native loop versus per forwarded line (tests/daemon/connections.rs and disabled_tools.rs).

### S13 Page projections (disproved)

src/router/tabs.rs:124-178

Only a short field path overlaps. Selected-page callers in route.rs:281 and tabs.rs:414 need an optional ID. List and reconciliation at tabs.rs:193,240 need vectors with distinct URL handling. No divergent schema or incorrect result established. A shared accessor is optional.

### S14 Evaluation parsing (disproved)

src/cdp/script.rs:103-111,128-136

Both branches check the same CDP fields, but native/run.rs:261 routes two distinct contracts. Function evaluation returns a string by value. Script evaluation handles primitives, object IDs and group release. The shared checks are correct and extraction alone has no demonstrated benefit.

### S15 Temporary files (disproved)

src/config.rs:131-169,192-238

Runtime PID and port writes replace by rename. Config creation syncs and tries an exclusive hard link with AlreadyExists handling (src/tests/config.rs:203). Nonces are separate and errors and cleanup differ. Mode 0600 and create_new are required in both. Combining setup has no demonstrated correctness or timing gain.

### S16 Repeated frame decoding (survived)

src/tests/cdp.rs:198-222,521-537,705-722

Three independent copies decode lengths 126 and 127, read the four-byte mask and XOR the payload. Only the payload decoder after header acceptance is identical. Preserve the mask assertion used by ping/pong tests, EOF exits and the frame traversal loop's early close break. Keep test decoding independent of production.

### S17 Duplicate tool envelope (survived)

tests/daemon/client.rs:41-59,119-137

Both helpers call json_roundtrip with identical tools/call JSON. A u64 converts losslessly to Value. Delegate the numeric helper while retaining both signatures and arbitrary IDs, including the string ID in upload_file.rs:435 and malformed argument cases in pages.rs:219.

### S18 Unneeded daemon startup (survived)

tests/daemon/batch.rs:125-158

Ran both exact file:// inputs with sess-bogus in a fresh HOME without a socket. Each exited 252 with the asserted diagnostic (sleep_ms step type and missing Type with Name, Args). parse_steps validates before execute_batch can ensure or bind a daemon. Omit only those two starts. Keep the 254 bind-error and successful integration paths.

## Separate performance and CI leads

### P01 Batch path traversal (survived)

10wh.md and src/batch.rs:372-398

Median 1063.07x, minimum 1045.62x. 256 short-leaf reads beside a 1 MiB sibling. Borrow through traversal and clone only the final value. Whole-entry, large-leaf and missing-path equality checks passed. No claim for large returned leaves.

### P02 Snapshot UID collection (survived)

10wh.md and src/router/rewrite.rs:60-89,183-189,248-260

Median 72.22x, minimum 38.17x. 12,000 lines yielded the same 10,000 ordered IDs. Keep the vector and use one membership set across structured and text fields per response, accounting for existing entries. The timed prototype starts empty. Retain scanner exclusions in src/tests/protocol.rs:309-338 and session epoch handling. Extra space scales with distinct IDs.

### CI01 Release dependency reuse (disproved)

ci-wins.md and .github/workflows/release.yml:26-79

The check job bumps the manifest and lockfile before lint. The local 13.87 s versus 5.29 s pair omits restore, validation, invalidation and cache misses. The separate CI cache does not prove a release hit or a net 1.5x win. Keep workflow and publishing gates unchanged.
