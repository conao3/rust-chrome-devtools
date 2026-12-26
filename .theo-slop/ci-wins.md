# CI execution time

One measured opportunity. WORKFLOW_ACTIONS_LOCK_NEEDED: no

## Release check dependency reuse

The release check job starts with an empty Cargo target and runs lint after the version bump. In this Linux VM, with registry sources available offline, a cold lint took 13.869206068 s. Retaining dependencies and clearing only chrome-devtools gave 5.289747096 s. The observed difference is 8.579458972 execution seconds, excluding queue time. This single pair measures gross local savings. A release runner must also pay for cache transfer and may invalidate dependencies. The test loop shared the CPU.

Reproduce in a fresh temporary target with Rust 1.100.1 and a populated registry. Time each make command with a monotonic clock.

```sh
export CARGO_NET_OFFLINE=true CARGO_TARGET_DIR="$(mktemp -d)"
make lint
cargo clean -p chrome-devtools
make lint
```

Consider restoring trusted default-branch Linux dependency artifacts in the read-only release check before lint. Key on toolchain, platform and pre-bump lockfile. Require transfer and validation below the measured saving. Keep publishing credentials and the publish job isolated. No workflow changes.

## Coverage

- ci.yml cancels superseded PR runs, caps both jobs and caches the Cargo registry, Git DB and target. The Nix job lacks an explicit persistent store cache. Flake checks include proofs and formatting. The package build exercises packaging and its own tests. The commands cover different outputs.
- ci-macos.yml has concurrency, a timeout, a Cargo cache and binary tests only.
- bump-chrome-devtools-mcp.yml has concurrency and a timeout. Nix installation is unconditional, while package builds depend on a changed pin. No explicit store cache.
- release.yml serializes releases and sets job timeouts. Keep crate verification and publication gates. No workflow forces single-job Nix builds or compiles extra CI tools from source.
- Nix is unavailable in the VM. No Nix or hosted-runner timing is inferred.
