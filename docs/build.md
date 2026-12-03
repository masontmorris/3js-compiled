# Build the host

## Windows

Install Rust 1.99.1, MSVC Build Tools with the Windows SDK and the C++ ATL component, CMake, LLVM, and NASM. Static DXC links against ATL. The SDL3 bindings build and link SDL3 from source. The build does not need an SDL installation.

Load `vcvars64.bat` into the shell environment. Add the Cargo, LLVM `bin`, and NASM directories to `PATH`. Set `LIBCLANG_PATH` to LLVM's `bin` directory. Set `CARGO_TARGET_DIR` to `C:\3jsc\target` and clear `CARGO_BUILD_BUILD_DIR`. Set `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_RELEASE_DEBUG=0` to reduce build size.

```powershell
cargo build -p threejsc-host
```

Run `host --entry examples/clear.js` to open a window that changes color on each animation frame. Close the window to exit. On the shared Windows machine, use the GPU lease in [testing](testing.md).

## Linux (headless only)

The Linux CI job uses Ubuntu 24.04, the Rust toolchain pinned in `rust-toolchain.toml`, and Node.js 24. This build supports headless runs, not opening a window or presenting frames on Linux. SDL's console build feature avoids the need for X11 or Wayland development libraries, but host audio still requires ALSA and udev development libraries.

```sh
sudo apt-get update
sudo apt-get install -y --no-install-recommends build-essential pkg-config cmake clang libclang-dev libasound2-dev libudev-dev nasm
rustup toolchain install
npm ci
export CARGO_PROFILE_DEV_DEBUG=0
cargo build --locked --workspace --features sdl3/build-from-source-unix-console
cargo clippy --locked --workspace --features sdl3/build-from-source-unix-console -- -D warnings
cargo test --locked --workspace --features sdl3/build-from-source-unix-console
npm test
```

To run an entry without a display or GPU, use `target/debug/host --headless 3 --entry examples/clear.js`. This runs the JavaScript but does not present frames. As on Windows, hosted CI skips the two [scheduler-sensitive timing tests](testing.md#continuous-integration).
