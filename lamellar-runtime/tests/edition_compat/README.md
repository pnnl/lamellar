# Downstream edition compatibility

This standalone workspace compiles the same macro fixture as Rust editions 2021
and 2024, independently of the runtime package's own edition. It covers active
message data/implementations, typed AM groups (unit, value and returned-AM
results), local and POD messages, custom array operations, and reduction inventory
registration. Its unit tests do not construct a world or launch processes.
The fixture declares `zerocopy` and `async-std` directly because the existing POD
and array-operation expansions require them in downstream crates.

From `lamellar-runtime/`:

```bash
cargo test --profile release-dev --manifest-path tests/edition_compat/Cargo.toml --workspace --lib
```

Run from that directory (or pass its `.cargo/config.toml` explicitly) so the normal
scratch `build-dir` configuration applies. Default features are disabled: these
checks exercise macro expansion without requiring native network or launcher
libraries.
