.PHONY: build rust contracts check test fmt

build: rust contracts

rust:
	cargo build --release

contracts:
	cd contracts && forge build

check:
	cargo fmt --check
	cargo clippy --all-targets --all-features -- -D warnings
	cd contracts && forge fmt --check

test:
	cargo test
	cd contracts && forge test

fmt:
	cargo fmt
	cd contracts && forge fmt
