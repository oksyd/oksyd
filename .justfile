_default:
    @just --list

patch:
  cargo release patch --no-publish --execute

publish:
  cargo publish --locked

ci:
    cargo fmt --all -- --check
    cargo clippy --all-targets --all-features -- -D warnings
    cargo nextest run --all-targets --all-features
