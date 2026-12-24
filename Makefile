.PHONY: fmt
fmt:
	cargo fmt --all

.PHONY: fmt-check
fmt-check:
	cargo fmt --all -- --check

.PHONY: lint
lint:
	cargo clippy --locked --all-targets -- -D warnings

.PHONY: test
test:
	cargo test --locked

.PHONY: check
check: fmt-check lint test

.PHONY: proofs
proofs:
	cd proofs && lake build --wfail
