default:
    @just --list

install:
    pnpm install

# Checks the Rust crate the way CI would.
check:
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked
