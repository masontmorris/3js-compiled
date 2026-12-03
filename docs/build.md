# Build the host

## Windows

Install Rust 1.99.1, MSVC Build Tools with the Windows SDK and the C++ ATL component, CMake, LLVM, and NASM. Static DXC links against ATL. The SDL3 bindings build and link SDL3 from source. The build does not need an SDL installation.

Load `vcvars64.bat` into the shell environment. Add the Cargo, LLVM `bin`, and NASM directories to `PATH`. Set `LIBCLANG_PATH` to LLVM's `bin` directory. Set `CARGO_TARGET_DIR` to `C:\3jsc\target` and clear `CARGO_BUILD_BUILD_DIR`. Set `CARGO_PROFILE_DEV_DEBUG=0` and `CARGO_PROFILE_RELEASE_DEBUG=0` to reduce build size.

```powershell
cargo build --locked -p threejsc-host
```

## Embedded V8 archive

`Cargo.lock` pins the Rust `v8` crate to **150.4.0**. The Cargo checksum covers the crate, not the static library its build script downloads. By default that script selects an asset from [denoland/rusty_v8 v150.4.0](https://github.com/denoland/rusty_v8/releases/tag/v150.4.0) by target, V8 build profile, and enabled V8 features. The host enables `simdutf` through `deno_core`. The build script's `.sum` file records the URL, not a cryptographic digest.

| Target | Release asset | SHA-256 of the compressed asset |
| --- | --- | --- |
| x86_64-pc-windows-msvc | `rusty_v8_simdutf_release_x86_64-pc-windows-msvc.lib.gz` | `f231f82cbacb9aefe6d9af57e6df2e8959a40e001f79306485133e3c075b98f0` |
| x86_64-unknown-linux-gnu | `librusty_v8_simdutf_release_x86_64-unknown-linux-gnu.a.gz` | `f48762ca10d1f1fc605a441c5ae430ec8ce1e9e80f14d78fbc42cb878c30b476` |

`RUSTY_V8_MIRROR` changes the release base but preserves the version and asset naming. `RUSTY_V8_ARCHIVE` takes precedence for the archive and accepts an exact URL or local path. For a verified build, download the matching `.gz`, compare it with the pinned SHA-256 (`Get-FileHash -Algorithm SHA256` on Windows, `sha256sum` on Linux), and set `RUSTY_V8_ARCHIVE` to its absolute local path before running Cargo. Do not set `V8_FROM_SOURCE` for this profile.

The Windows Rust CI job caches the compressed asset by release, filename, and digest, verifies it even on cache hits, then passes the verified local file to Cargo. When updating V8, check the resolved features with `cargo tree --locked -e features -i v8`, verify the new upstream assets, and update the pins in this document and the Windows Rust job together.

## Host V8 runtime policy

The host uses V8's default JIT policy unless started with `--jitless`. The option applies V8's `--jitless` flag before deno_core creates its first runtime. The policy is process-wide, applies to both windowed and headless runs, and cannot be changed after startup. Use `--print-v8-flags` to inspect the effective flags:

```powershell
host --entry examples/clear.js --headless 3 --jitless --print-v8-flags
```

This exercises the host's JavaScript frame callbacks without opening a window or using the GPU. It is not a WebAssembly compatibility or Xbox/GDKX support check.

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

## Content root

When an entry shares modules or assets with another directory, pass `--content-root <dir>`
to set the permitted directory explicitly. Otherwise the entry's directory is used, regardless
of the working directory. For example, when exploring the platform demo's cross-directory
assets from the repository root, run `host --entry examples/platform/index.js --content-root .`.
Relative values for `--entry` and `--content-root` resolve against the working directory.
