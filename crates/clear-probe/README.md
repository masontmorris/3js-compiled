# Clear probe: callback smoke

This standalone workspace package exercises a synchronous JavaScript-to-Rust callback in embedded V8 without the desktop host, files, or a graphics device. It does not yet run `examples/clear.js`.

From the workspace root:

```sh
cargo run --locked -p threejsc-clear-probe
cargo run --locked -p threejsc-clear-probe -- --jitless
cargo test --locked -p threejsc-clear-probe
bash crates/clear-probe/check-dependencies.sh
```

Both invocations print `Rust callback received 42`. The tests launch separate processes and pass `--print-v8-flags` to check V8's effective JIT setting after initialization. This is a desktop smoke test, not a GDKX compatibility check.
