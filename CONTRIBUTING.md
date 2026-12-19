# Contributing

Start with a focused change and a regression test. Use synthetic data, English documentation and the checked-in Cargo.lock. Run the following in the crate directory.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
cargo build --locked --release
```

For changes to the HTTP contract, run the isolated kernel test described in the README. Include commands, operating system, kernel version and outcomes with your pull request. Keep performance claims tied to a reproducible workload. See [SECURITY.md](SECURITY.md) for private reporting.
