# 3js-compiled

3js-compiled runs three.js WebGPU games as native desktop programs while keeping the same game code buildable for the web.

## How it works

Game JavaScript runs in V8 (`deno_core`) inside the Rust `host` binary. three.js keeps its `WebGPURenderer`, paired with `packages/three-native`, which records WebGPU operations into a binary command stream replayed by `crates/gpu` (`wgpu`, targeting DirectX 12 on Windows). The host also provides browser platform shims (`window`, `document`, input, timers, `localStorage`, `fetch`, Canvas 2D, and Web Audio via `crates/audio`).

## Workspace layout

- `crates/host`: Native desktop and headless runtime (`host` binary).
- `crates/gpu`: `wgpu` command-stream decoder and replayer (`threejsc-gpu`).
- `crates/audio`: Web Audio engine and recorder (`threejsc-audio`).
- `crates/clear-probe`: Minimal standalone V8 probe that exercises JS-to-Rust callbacks and embedded `examples/clear.js` without SDL, loose scripts, or a GPU (`threejsc-clear-probe`).
- `packages/three-native`: `NativeBackend` for three.js and browser platform shims.
- `examples/`: Runnable examples (`examples/clear.js`, `examples/scenes`, `examples/canvas2d`, `examples/audio`, `examples/platform`).
- `docs/`: Build, testing, platform, audio, and GPU command specifications.
- `spikes/`: Earlier design experiments and measurements (`spikes/README.md`).

Taking over with another coding agent? Start with [docs/HANDOFF.md](docs/HANDOFF.md).

## Build

Requires the Rust toolchain pinned in `rust-toolchain.toml` (`1.99.1`) and Node.js 24 (`npm ci` installs JS dependencies and patches three.js). See [docs/build.md](docs/build.md) for full prerequisites and pinned `rusty_v8` archive verification.

### Windows (full host)

With MSVC Build Tools (Windows SDK + C++ ATL), CMake, LLVM (`LIBCLANG_PATH`), and NASM installed:

```powershell
npm ci
cargo build --locked --workspace
```

For an optimized binary:

```powershell
cargo build --locked --release -p threejsc-host --bin host
```

### Linux (headless only)

Linux builds support headless execution and tests without X11/Wayland development headers (ALSA and udev headers are still required for audio):

```sh
sudo apt-get install -y --no-install-recommends build-essential pkg-config cmake clang libclang-dev libasound2-dev libudev-dev nasm
npm ci
cargo build --locked --workspace --features sdl3/build-from-source-unix-console
```

## Run

### Host

Windowed (Windows):

```powershell
target\debug\host.exe --entry examples/clear.js
npm run build:scenes
target\debug\host.exe --entry examples/scenes/index.js --scene basic-cube
```

Headless (Windows or Linux, no window or GPU):

```sh
target/debug/host --entry examples/clear.js --headless 257 --dump-clear-colors colors.jsonl
```

Diagnostic files are opt-in: pass `--log <file>` to write the host log (for example `host.log`) and `--frames-csv <file>` to write per-frame timing rows in windowed runs (for example `frames.csv`). Other common flags include `--script <path>`, `--record <dir>`, `--vsync on|off`, `--jitless`, and `--print-v8-flags`. See [docs/testing.md](docs/testing.md) for scripted runs and capture tools.

`host --entry <file>` allows JavaScript module imports, local asset reads, and local navigation within the entry file's directory. Files outside that directory are denied, including through symlinks. For trusted development setups that share assets across directories, pass `--content-root <dir>` to choose a containing directory for the entry and its dependencies. Choose the narrowest directory that contains the files your application needs. See [docs/build.md](docs/build.md) for more.

### Clear probe

Run the standalone V8 probe from the workspace root (see [crates/clear-probe/README.md](crates/clear-probe/README.md)):

```sh
cargo run --locked -p threejsc-clear-probe
cargo run --locked -p threejsc-clear-probe -- --jitless
cargo run --locked -p threejsc-clear-probe -- --clear-js --frames 257
```

## Test

### Windows

```powershell
cargo fmt --all --check
cargo clippy --locked --workspace -- -D warnings
cargo test --locked --workspace
npm test
```

Additional checks:

- `cargo test --locked -p threejsc-gpu --lib --test replay -- --ignored --test-threads 1` (with `WGPU_BACKEND=dx12`): replays recorded scenes and fuzz streams on WARP.
- `npm run check`: runs the WGSL gate (`naga` + Windows SDK `dxc`).
- `bash crates/clear-probe/check-dependencies.sh x86_64-pc-windows-msvc` and `cargo test --locked -p threejsc-clear-probe`.

### Linux (headless)

```sh
cargo clippy --locked --workspace --features sdl3/build-from-source-unix-console -- -D warnings
cargo test --locked --workspace --features sdl3/build-from-source-unix-console
npm test
bash crates/clear-probe/check-dependencies.sh x86_64-unknown-linux-gnu
cargo test --locked -p threejsc-clear-probe
```

See [docs/testing.md](docs/testing.md) for GPU-leased hardware tests, parity tools, and CI skips.

## License

You can use this project under either of these licenses, at your option:

- Apache License, Version 2.0 (`LICENSE-APACHE`)
- MIT license (`LICENSE-MIT`)

The spike crates in `spikes/host` and `spikes/xproc` contain code adapted from [wgpu-graft](https://github.com/mark-ik/wgpu-graft). Those crates are under the Mozilla Public License 2.0, as their `Cargo.toml` files state.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in this project, as defined in the Apache-2.0 license, is dual licensed as above, without any additional terms or conditions.
