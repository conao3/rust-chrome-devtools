# AGENTS.md

Guidelines for coding agents working on `chrome-devtools`.

## Development Environment and Verification

Rust, Clippy, rustfmt, Lean 4, Node.js, and the patched `chrome-devtools-mcp` package are provided by the Nix flake. Do not assume `cargo` is installed globally.

Run the full check suite inside `nix develop`:

```sh
nix develop -c make check
```

Individual targets in `Makefile`:

- `nix develop -c make fmt`: format all Rust sources (`rustfmt.toml` sets `style_edition = "2024"` even though `Cargo.toml` uses `edition = "2021"`).
- `nix develop -c make fmt-check`: verify formatting without modifying files.
- `nix develop -c make lint`: run `cargo clippy --locked --all-targets -- -D warnings`.
- `nix develop -c make test`: run unit tests (`src/tests/`, module tests) and integration tests (`tests/daemon/`, `tests/*.rs`).
- `nix develop -c make proofs`: check the Lean 4 proofs in `proofs/` (not part of `make check`; `nix flake check` runs them).

`nix build --no-link .#default` runs the unit tests, and on Linux the integration tests, in the build sandbox. CI runs `make check` on Linux, `cargo test --bins` on macOS, and `nix flake check` with both Nix packages.

Integration tests wait with the polling helpers of `tests/daemon/harness.rs` (`wait_until`, `wait_for`, `assert_stays`), not with a fixed `sleep`.

On shared hosts, cap build and test parallelism:

```sh
nice -n 10 env CARGO_BUILD_JOBS=2 RUST_TEST_THREADS=2 nix develop --max-jobs 1 --cores 2 --command make check
```

Caveat for packaging checks: running `cargo publish --dry-run` alters `target/` fingerprints; run `cargo clean -p chrome-devtools` afterwards before resuming normal `cargo test` runs.

## Architecture Overview

- `src/main.rs`, `src/cli.rs`, `src/grammar.rs`, `src/output.rs`, `src/error.rs`: AWS CLI-style command grammar (`--flag` / `--no-flag`, `file://` parameter loading), PascalCase JSON / text / table output rendering, and exit codes (`0`, `252` parameter or configuration, `254` target, `255` other). Functions outside the daemon return the typed `error::Error`, which decides the exit code; `Parameter`, `Target` or `Other` is chosen where the error arises.
- `src/config.rs`, `src/lock.rs`, `src/profile_diagnostics.rs`: `~/.config/chrome-devtools/config.toml` parser, atomic runtime file helpers (`0700` dirs, `0600` files), PID-reuse-resistant profile locks, and offline `profile doctor` inspection.
- `src/display.rs`, `src/daemon.rs`: Chrome launch target resolution (configured `wayland_display`, on-demand `sellaite` desktop supervisor, or `host` display), per-profile Unix socket daemon lifecycle, and `.health` tracking.
- `src/router/`, `src/mcp.rs`, `src/tool_filter.rs`: client connections (`client.rs`), request routing (`route.rs`), session registry and page ownership (`session.rs`), tab lifecycle (`tabs.rs`), MCP process (`runtime.rs`), daemon-native tools (`native/`), `u:<session>:<epoch>:<uid>` snapshot token isolation, local queue `Gate` mirroring `chrome-devtools-mcp` task queues, `disabled_tools` filtering, and daemon control protocol (`control.rs`).
- `src/cdp/`, `src/frame.rs`: zero-dependency RFC 6455 CDP WebSocket client (`ws.rs`), page operations (`page.rs`, `input.rs`, `script.rs`), background `DialogWatcher` (`dialog.rs`), `>>>` same-origin and cross-origin iframe traversal, and daemon-native CDP tools (`evaluate_script`, `navigate_page`, `goto`, `screenshot_quiet`, `wait_for_js`, `click_selector`, `click_text`, `list_clickables`, `click_at`, `dispatch_key`, `type_into`, `set_file_input`, `print_pdf_quiet`, `close_page_quiet`).
- `src/batch.rs`: sequential `mcp run-batch` runner with `$ref` step output substitution and navigation context-loss handling.
- `proofs/`: Lean 4 models of the queue `Gate`, the session registry's uid and epoch isolation, `encode_new_target_url`, and the control line fields. Update the model when the Rust function it names changes.

## `chrome-devtools-mcp` Pin and Tool Queue Synchronization

The `chrome-devtools-mcp` version pin lives in three places and is guarded by a unit test (`mcp_version_pin_stays_synchronized_across_daemon_nix_and_skill_docs`):

1. `src/daemon.rs` (`DEFAULT_MCP_VERSION`)
2. `nix/chrome-devtools-mcp.nix` (`version` and tarball `hash`)
3. `SKILL.md` (`pinned to <version> (the Nix package`)

`src/mcp.rs` embeds `nix/mcp-tool-queues.json` to mirror upstream page vs whole-browser tool queues. When bumping `chrome-devtools-mcp`, regenerate `nix/mcp-tool-queues.json` with `node nix/mcp-tool-queues.mjs <unpacked-package-dir>` and verify with `nix build --no-link .#chrome-devtools-mcp .#default`.

## Documentation and Style Hygiene

- Keep `README.md`, `SKILL.md`, and `docs/` synchronized whenever CLI subcommands (`src/cli.rs`), daemon control fields (`src/router/control.rs`), or `CHROME_DEVTOOLS_*` environment variables change.
- Keep direct Cargo dependencies minimal.
- Do not introduce middle dots (`U+30FB`, `U+00B7`) or em dashes (`U+2014`) in code comments or documentation.
