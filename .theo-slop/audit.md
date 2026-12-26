# Stage 1 audit

Base `29109f0cd7a56432d233a5a914d112381713fcc0`. 18 findings. Full-file automated scan of all tracked files under src, tests, proofs and nix, plus Makefile and flake.nix. Manual review of flagged sections and callers. Checks cover test bodies, assertion patterns, wrapper bodies, repeated blocks, comments, unused paths and sleep sites. Stage 1 candidates require independent verification.

The coverage table in audit.json includes 86 files and 252 Rust tests. No unconditionally passing test established. Preserve child-process waits in cancellation tests, the delayed WebSocket fragment that crosses a poll timeout, bounded polling, concurrency fixtures and user-requested batch delays.

The default environment has one consistent Chromium failure across ten runs (median 23.326 s). All 252 tests pass with the local fixture proxy exclusion in baseline.json. The first finding is reproduced. The remaining findings are static review candidates.

## S01 Test environment

tests/daemon/real_chrome.rs:51-65,299-310

The fixture maps crossorigin.test to loopback but Chromium inherits proxy settings. The cross-frame input lookup times out under the VM defaults. Compare the local exclusion command in baseline.json. Keep real cross-origin coverage.

## S02 Batch validation

src/batch.rs:172-175,249-317,347-352 and src/cli.rs:636-651

A non-string $ref passes validation. A valid first tool can run before a second step with Args {"x":{"$ref":1}} fails resolution. The error branch emits empty Steps even though the first call ran. Check reference types before executing any step or preserve completed results.

## S03 Session handling

src/cli.rs:514-529 and src/router/control.rs:38-41,62-76

The new-tab recovery path checks ActiveSessions (owned bindings), defaults missing data to zero, then forces a stop. An idle unbound session counts in Sessions and would block normal stop. Exercise recovery with one unbound session and verify whether discarding it is intended.

## S04 Weak assertion

src/output.rs:276-280

The wide-character test accepts empty or one-line output because windows(2).all has no pairs. Check the expected body and use the existing closed-block assertion. Unequal widths can fail this test, so retain it.

## S05 Fixed delay

src/tests/session.rs:141-148

The touch test waits 5 ms for wall time to advance. Backdate last_used_at as the adjacent expiry test does and check that touch advances it.

## S06 Redundant wrapper

src/daemon.rs:155-159,171-173

current_port forwards unchanged to read_runtime_port. Both names have callers. Check that one name covers both uses.

## S07 Redundant wrapper

src/router/tabs.rs:109-115

forward_line only calls mcp.forward with the same arguments and result. Check route.rs callers against direct method calls.

## S08 Unused branch

src/output.rs:16-19,46-53 and src/cli.rs:299

Response.text is None at every construction site, including tests. The custom text override has no caller in this binary.

## S09 Unreachable branch

src/batch.rs:372-376

str::split on a dot always yields a first part, even for the empty string. The initial None return cannot run. Preserve the distinct missing-label return.

## S10 No-op

src/tests/cdp.rs:515,538

The only mutable use of head is a discarded mutable borrow. Check that an immutable binding suffices.

## S11 Repeated comment

src/tests/daemon.rs:309-313

The comment stating both operations succeed repeats the ok_socket and ok_pid setup and unwrap. The preceding failure cases document cleanup obligations and are useful.

## S12 Duplicate logic

src/router/client.rs:196-206,218-225,235-245,266-274

Four response paths write bytes, newline and flush with the same client error mapping. Share only the write operation. Session touch timing differs.

## S13 Duplicate logic

src/router/tabs.rs:124-178

Three page readers walk result.structuredContent.pages. Share the array lookup while retaining the different empty and selection semantics.

## S14 Duplicate logic

src/cdp/script.rs:103-111,128-136

Both evaluation formats repeat result extraction, exception mapping and remote object lookup. Preserve the separate returnByValue and release behavior.

## S15 Duplicate logic

src/config.rs:131-169,192-238

Two writers repeat nonce naming and exclusive mode-0600 temporary file setup. Keep replacement by rename separate from create-if-absent publication and sync.

## S16 Duplicate logic

src/tests/cdp.rs:198-222,521-537,705-722

Multiple client frame readers duplicate extended length and mask decoding. Preserve EOF and close handling and the independent mask assertion.

## S17 Duplicate logic

tests/daemon/client.rs:41-59,119-137

tool_call and raw_tool_call build the same JSON-RPC envelope. The numeric helper can delegate with a converted id while preserving arbitrary JSON ids.

## S18 Redundant setup

tests/daemon/batch.rs:125-158

Two invalid-step tests launch a daemon even though parse_steps rejects the input before execute_batch. Verify both diagnostics with the daemon stopped. Keep the valid and bind-error integration cases.
