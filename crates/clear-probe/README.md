# Clear probe

This standalone workspace package exercises a synchronous JavaScript-to-Rust callback and runs the embedded `examples/clear.js` in V8 without the desktop host, loose script files, or a graphics device.

From the workspace root:

```sh
cargo run --locked -p threejsc-clear-probe
cargo run --locked -p threejsc-clear-probe -- --jitless
cargo test --locked -p threejsc-clear-probe
bash crates/clear-probe/check-dependencies.sh
```

Both invocations print `Rust callback received 42`. For the clear sequence, run with `--clear-js --frames 257` after Cargo's `--`, optionally adding `--jitless`. The tests launch separate processes and pass `--print-v8-flags` to check V8's effective JIT setting after initialization. See [testing.md](../../docs/testing.md#embedded-clear-probe) for the test and hardware gates.
