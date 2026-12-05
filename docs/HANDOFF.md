# Agent handoff

Start here if you are picking up 3js-compiled in Claude Code, Cursor, Codex, or another agent when Devin is unavailable. The goal is to run the same three.js WebGPU game code on the web and in a native host, not to maintain a native fork of each game. Fetch `origin/main` before starting and refresh the status sections below when major milestones land.

## Architecture

Game JavaScript runs in V8 via `deno_core` inside the Rust host. The three.js `NativeBackend` or the host's browser-style WebGPU API records binary GPU commands in JS. The host hands the stream to the Rust executor, which decodes and replays it with `wgpu`. In windowed mode the game thread owns JS and SDL3 input, while the render thread replays commands, composites overlays, and presents.

| Path | Responsibility |
| --- | --- |
| [`crates/host`](../crates/host) | `threejsc-host` builds the `host` binary: JS lifecycle, platform ops, input, windowed presentation, and headless runs. |
| [`crates/gpu`](../crates/gpu) | `threejsc-gpu` decodes, validates, and replays the [GPU command stream](native-gpu-commands.md). |
| [`crates/audio`](../crates/audio) | `threejsc-audio` handles [Web Audio](native-audio.md), output, and recording. |
| [`packages/three-native`](../packages/three-native) | `@3js-compiled/three-native` contains the recording backend and [browser API shims](platform.md). |
| [`third_party`](../third_party) | Vendored `web-audio-api` crate and its patches. |
| [`tools`](../tools) | Bundling, shader checks, parity captures, and performance measurement. |
| [`examples`](../examples) | Runnable clear, scene, platform, Canvas 2D, and audio probes. |

## What is on main (as of 2026-12-03)

Verified at `c621225`:

- [#34](https://github.com/masontmorris/3js-compiled/pull/34) adds History/Location for local navigation; [#35](https://github.com/masontmorris/3js-compiled/pull/35) adds dedicated classic and module Workers.
- Canvas 2D gained paths in [#36](https://github.com/masontmorris/3js-compiled/pull/36) and dash/hit-test work in [#41](https://github.com/masontmorris/3js-compiled/pull/41). [#43](https://github.com/masontmorris/3js-compiled/pull/43) lays out and composites DOM/CSS overlays and routes pointer input. This is not a full browser layout engine.
- [#42](https://github.com/masontmorris/3js-compiled/pull/42) negotiates cross-platform `wgpu` surfaces; Windows/DX12 is the main desktop target. [#44](https://github.com/masontmorris/3js-compiled/pull/44) exposes the host adapter through `navigator.gpu` and implements the `webgpu` canvas context. [#45](https://github.com/masontmorris/3js-compiled/pull/45) adds offscreen GPU capture and headless startup/error handling.
- Host hardening: [#37](https://github.com/masontmorris/3js-compiled/pull/37) confines local loads to the content root, [#38](https://github.com/masontmorris/3js-compiled/pull/38) bounds shutdown, [#39](https://github.com/masontmorris/3js-compiled/pull/39) caps GPU command streams, and [#40](https://github.com/masontmorris/3js-compiled/pull/40) makes diagnostic files opt-in.
- [#46](https://github.com/masontmorris/3js-compiled/pull/46) adds HTML entry loading, the CSS cascade, `Option`, and `HTMLSelectElement`.
- [#48](https://github.com/masontmorris/3js-compiled/pull/48) skips painting overlay subtrees with `opacity: 0` and implements `Element.prototype.getClientRects()`. It returns a list with one `DOMRect` for an element with a layout box, or an empty list when there is no box.
- [#50](https://github.com/masontmorris/3js-compiled/pull/50) adds Linux system-font lookup via Fontconfig, CSS `var()` resolution, and responsive overlay layout with `fr` grid tracks and `aspect-ratio`.
- [#52](https://github.com/masontmorris/3js-compiled/pull/52) resolves root-relative runtime URLs against the content root for `fetch()`, images, and navigation.
- [#53](https://github.com/masontmorris/3js-compiled/pull/53) paints DOM overlay `<img>` elements and CSS `background-image`.
- [#54](https://github.com/masontmorris/3js-compiled/pull/54) reuses unchanged overlay frames, indexes CSS rules, and implements `Element.prototype.scrollIntoView()`.

## Build, run, and test

Run from the repo root with pinned Rust 1.99.1 and Node.js 24. `npm ci` also applies the three.js patch. See the [build guide](build.md) for prerequisites and pinned V8 archive verification, and the [testing guide](testing.md) for scripted input, GPU leases, and capture/parity tooling.

**Windows.** Load the MSVC Build Tools environment with the Windows SDK and **C++ ATL**. The `wgpu` static DXC dependency (`mach-dxcompiler-rs`) needs `atls.lib`; CMake, LLVM (`LIBCLANG_PATH`), and NASM are also needed.

```powershell
npm ci
cargo build --locked --workspace
target\debug\host.exe --entry examples/clear.js
npm run build:scenes
target\debug\host.exe --entry examples/scenes/index.js --scene basic-cube
cargo fmt --all --check
cargo clippy --locked --workspace -- -D warnings
cargo test --locked --workspace
npm test
```

For an optimized host, run `cargo build --locked --release -p threejsc-host --bin host`. If you set `CARGO_TARGET_DIR`, use the binary there instead of under `target`.

**Linux (headless).** Use the Unix console feature to build without X11/Wayland development headers. Install the native prerequisites in [build.md](build.md), including ALSA and udev headers for audio. For offscreen GPU capture, install a Vulkan driver (CI uses Mesa lavapipe). System-font text uses Fontconfig (`fc-match` and `fc-pattern`) and installed fonts. Fonts loaded through `FontFace` do not need Fontconfig.

```sh
npm ci
cargo build --locked --workspace --features sdl3/build-from-source-unix-console
cargo clippy --locked --workspace --features sdl3/build-from-source-unix-console -- -D warnings
cargo test --locked --workspace --features sdl3/build-from-source-unix-console && npm test
target/debug/host --entry examples/clear.js --headless 257 --dump-clear-colors colors.jsonl
target/debug/host --entry examples/clear.js --headless 4 --capture frame.png --capture-frame 2
```

- `--entry <path>` is required. The content root defaults to the entry directory, not the working directory. For shared imports/assets, pass `--content-root <dir>` with the narrowest directory containing the entry and dependencies; traversal and symlinks cannot escape it.
- Root-relative URLs such as `/assets/icon.png` start at the content root for HTML entry scripts and stylesheets, `fetch()`, images, and Location and History URL arguments. Relative URLs still start at the page directory. Explicit `file:` URLs and Windows drive-qualified paths are not rebased. History also accepts the exact current `location.pathname` with a new query or fragment. None can escape the content root.
- For Vite apps deployed under a sub-path, rebuild with `--base=./` for native use, or set a content root whose directory layout matches the app's root-relative URLs.
- Plain `--headless <frames>` opens neither a window nor a GPU device. `navigator.gpu` exists but `requestAdapter()` returns `null`; stock three.js may then try WebGL2, which the host does not provide. Add `--capture <file>` (one PNG) or `--record <dir>` (all frames) to enable offscreen GPU execution. `--capture-frame <index>` is zero-based and defaults to the last requested frame. `--startup-timeout <ms>` controls the headless startup budget (default 30 seconds); uncaught JS errors or a stalled entry without activity produce a nonzero exit.
- Add `--log <file>` for host diagnostics and `--frames-csv <file>` for windowed timing. Neither file is created by default. Windowed runs log a `host version ...` line after the display interval line and again after each resize, and headless runs log it at startup. The line names the package version, the git commit, the entry and the window size.
- With `--log`, look for `frame stats:` about every five seconds and at exit. Each block gives its frame count, FPS from frame-start intervals, and wall-clock p50/p95/max in milliseconds. The first frame has no interval; stages that did not run contribute zero. The JS row includes timers, rAF, observers and event-loop work, excluding host pacing sleeps. Overlay bridge/upload combines exporting pixels to the host and writing the HUD texture. The GPU encode/submit row includes decode, replay and host renderer work; acquire, present and explicit GPU waits/readbacks are separate. These are host timings, not GPU execution timestamps. `frame` measures from host frame start through rendering, while `frame_interval` measures start to start. Game and render threads can overlap, so the rows and their percentiles do not add up to the frame interval. Headless runs have no surface acquire or present, and only render through wgpu with capture/record enabled.

## Live Driftline status (reported as of 2026-12-03)

With #48, [`bborbe/driftline`](https://github.com/bborbe/driftline) renders a non-black 3D scene with stock `THREE.WebGPURenderer` on lavapipe; DX12 scene rendering was also reported. `Element.prototype.getClientRects()` is implemented.

[#50](https://github.com/masontmorris/3js-compiled/pull/50) shows the Driftline campaign menu with readable text on Mesa lavapipe. The live 3D start menu now also captures with track thumbnails on lavapipe; Windows menu presentation was not verified.

The DOM overlay paints PNG, JPEG, and WebP images from the content root, data URLs, and blob URLs. It also paints a single CSS `url(...)` background per element, with `object-fit` for image elements and `background-size` for backgrounds. Relative URLs in linked stylesheets resolve against the stylesheet. Canvas 2D can export PNG pixels to a data URL or blob for use as an image source. The overlay does not implement CSS gradients or multiple background layers.

Overlay reuse and selector indexing reduced median host-thread CPU time per frame from 40.5 to 6.1 ms in the menu and from 37.9 to 29.7 ms in the race on Linux lavapipe; laptop DX12 performance is unverified. Remaining race hotspots include selector matching and computed style, JavaScript (~14 ms), and overlay paint (~6 ms). Separately, cross-document navigation via `location.assign` took about 3.4 s to the first rendered race frame, with 46 render pipelines recreated.

Cross-document navigation replaces the JS realm and its WebGPU objects. The native executor is rebuilt on the existing native device and queue. A release, headless lavapipe baseline at `4b3dba2` measured the following wall-clock medians over three runs per route. The same-track route also used `location.assign`, not an in-document transition. “Other” is the remainder of assignment-to-render time after timed shader and pipeline creations, calculated per run.

| Route | Click → render (ms) | Assign → render (ms) | Shader creates (count / ms) | Render pipeline creates (count / ms) | Compute pipeline creates (count / ms) | Other (ms) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Crossover → Tower | 4092 | 3740 | 52 / 65 | 46 / 365 | 0 / 0 | 3279 |
| Crossover → Crossover | 3325 | 2883 | 50 / 63 | 44 / 354 | 0 / 0 | 2468 |

An out-of-tree shader/render pipeline cache prototype hit 45 shaders and 9 render pipelines on Tower and 44 shaders and 19 render pipelines on Crossover. In three interleaved control/candidate runs per route, assignment-to-render medians were **3623 → 3539 ms** on Tower and **3001 → 2820 ms** on Crossover. The ranges overlapped and each route had a slower candidate run than its paired control, so the cache was not kept. These software Vulkan measurements do not establish DX12 compilation cost or a laptop speedup. wgpu 30's built-in `PipelineCache` is Vulkan-only and cannot bound the size of an individual cache; it does not address the DX12 case. For a hardware follow-up, time the same routes with native creation counts and times on DX12 before choosing a cache design.

The follow-up at `4495371` repeated both routes three times on release headless lavapipe. Assignment → first destination race render was **3950 ms** (3460–6155) on Tower and **3398 ms** (3008–4588) on Crossover. After subtracting timed native shader and pipeline creation per run, “other” was **3482 ms** (3024–4949) and **2952 ms** (2556–4099), respectively. These are host wall-clock medians, not CPU shares; nested stages overlap their parents and independently calculated medians need not sum.

| Post-assignment stage (ms) | Crossover → Tower | Crossover → Crossover |
| --- | ---: | ---: |
| Native renderer excluding timed shader/pipeline creation, uploads and offscreen waits | 1236 | 876 |
| JS frame callbacks | 1204 | 1360 |
| JS event-loop turns and module/asset continuations | 658 | 622 |
| Explicit offscreen GPU waits | 43 | 41 |
| Platform shims | 17.9 | 18.5 |
| GPU buffer/texture queue writes | 15 | 14 |
| New isolate/context startup | 6.9 | 7.0 |
| Old realm destruction and worker shutdown | 4 | 5 |
| Entry synchronous evaluation | 4.2 | 4.4 |
| Host bootstrap script | 0.7 | 0.7 |

The first host rAF arrived after 330/346 ms (Tower/same-track), or 139/148 ms measured from the end of old-realm teardown. The app reported its race scene ready after 897/873 ms. The biggest JS turn took 1170/1325 ms. No audio decodes were observed, and explicit host timer waits were below 0.01 ms. The source app's fade precedes assignment and is outside these numbers. The trace does not separately attribute all V8 idle samples to waits or tasks.

**Module evidence.** The host used V8's inspector CPU profiler to capture only the navigation window (one sample profile per route), rather than the Node `--cpu-prof` wrapper. Its top named scripts by sampled self time were:

| Rank | Tower script and sampled ms | Crossover script and sampled ms |
| --- | --- | --- |
| 1 | app bundle 1297 | app bundle 1430 |
| 2 | commands.js 53.1 | commands.js 63.6 |
| 3 | dom.js 32.7 | dom.js 31.1 |
| 4 | canvas2d.js 25.9 | webgpu.js 29.6 |
| 5 | 01_core.js 25.6 | canvas2d.js 20.6 |
| 6 | webgpu.js 18.2 | overlay-layout.js 16.3 |
| 7 | overlay-layout.js 9.6 | images.js 10.8 |
| 8 | images.js 8.6 | 01_core.js 10.4 |
| 9 | index.js 5.9 | css-values.js 7.5 |
| 10 | css-values.js 4.0 | canvas-path.js 5.4 |

This is execution attribution through the first race render, not a compile/eval table. The file-module fetch medians were 0.404/0.396 ms for the app bundle, 0.049/0.048 ms for the pace worker, and 0.041/0.042 ms for the race entry. V8 function-event logs captured initial per-script parse events (e.g. destination dom.js 3.046/3.017 ms and source Tower app-bundle parse 89.738 ms), but did not capture the destination app-bundle parse event. Its destination compile and evaluation costs are therefore not isolated. Measuring dynamic import settlement alone would include top-level asynchronous work.

The ten largest captured destination parse events, from one V8 log per route (ms; not total compilation):

| Rank | Tower script and parse ms | Crossover script and parse ms |
| --- | --- | --- |
| 1 | dom.js 3.046 | dom.js 3.017 |
| 2 | canvas2d.js 1.736 | canvas2d.js 1.723 |
| 3 | webgpu.js 1.690 | webgpu.js 1.698 |
| 4 | audio.js 1.544 | audio.js 1.522 |
| 5 | images.js 1.156 | images.js 1.172 |
| 6 | 01_core.js 1.104 | 01_core.js 1.107 |
| 7 | index.js 0.942 | events.js 1.020 |
| 8 | events.js 0.887 | index.js 0.973 |
| 9 | dom-methods.js 0.634 | commands.js 0.580 |
| 10 | overlay-layout.js 0.623 | overlay-layout.js 0.525 |

**Assets.** Image-decode request spans covered 338/282 ms, and file reads covered 113/121 ms after merging overlaps within each category. In a second trace, the sum of the five instrumented image worker decodes was 23.3 ms on each route (median of its three controls), much smaller than request elapsed time. The elapsed difference includes dispatch and when JS could resume; it is not a decoded-cache savings estimate.

| Resource / stage | Tower median (ms) | Crossover median (ms) |
| --- | ---: | ---: |
| Race GLB fetch | 28.7 | 31.9 |
| Environment HDR fetch (different file per route) | 28.4 | 30.0 |
| Grass JPEG fetch | 12.6 | 12.5 |
| Grass JPEG native decode request | 51.4 | 56.5 |
| Colormap PNG fetch | 5.8 | 5.1 |
| 512×512, 12,371-byte image decode request (grouped by size, not URL) | 6.5 | 6.0 |
| Race GLB parse completion (one detailed run per route, four matched requests) | 15.3 | 9.1 |

GLTF parse-to-callback time includes dependent work; some parses lacked a matched completion in the window. Individual texture decode and upload were not correlated to URLs. Native replay measurements include texture/view work and submit, not just uploads. The local artifact index is `~/work/perf/nav-other-report.tsv`; `nav-other-baseline-*.log`, `nav-other-detail-*.log`, `nav-other-profile-*.json` and `isolate-*-nav-other-v8-*.v8log` in that directory hold the raw traces.

**Hypotheses and hillclimb.**

1. Repeated system font resolution is a generic Canvas2D target on Linux: the pilot skipped 24 of 27 destination font lookups (roughly 260–350 ms of lookup wall time in the first pair). A follow-up compared the same instrumented release binary with a bounded Fontconfig result cache scoped to a single document (control) or a window (candidate), without sharing JS/font-face objects. Three interleaved control/candidate runs per route yielded **3549 → 3422 ms** on Tower and **3077 → 3006 ms** on Crossover. The ranges overlapped, one Tower pair regressed, and one same-track candidate took 6545 ms. The cache was reverted; no runtime code or new tests are retained.
2. Profile initial native texture/view creation and queue submission on hardware before trying to smooth scheduling: native replay was a large measured bucket on lavapipe, but the host timer probe did not find a comparable intentional post-assignment delay.
3. Measure full destination V8 compile time before trying source-keyed code caching. Fetch is too small to justify a module I/O optimization, and code caching cannot bypass evaluating a new realm. Decoded asset reuse is lower priority here: measured image worker work was far smaller than its asynchronous request time.

Round 2 used a fresh merged-main reference and measured host-thread CPU time, excluding GPU wait. Each p50/p95 pair below is the median of three release runs on Linux lavapipe (111 warm menu frames or 107 warm Crossover race frames per run, no driving input or ghosts, low quality, bloom off, DPR 0.5). The initial baseline and the start of the later interleaved row-copy trial are separate measurements, not interchangeable references.

| Build / comparison | Race p50/p95 (ms) | Menu p50/p95 (ms) |
| --- | ---: | ---: |
| Merged-main baseline | 31.500 / 38.107 | 5.541 / 39.692 |
| Cheaper CSS property reads and literal values | 30.148 / 36.850 | 6.584 / 36.305 |
| CSS build, interleaved row-copy control | 28.993 / 48.174 | 5.815 / 34.474 |
| CSS plus WebGPU external-image row copies, interleaved | 28.301 / 33.345 | 6.172 / 35.251 |

The CSS change cut race layout p50 from 9.163 to 7.502 ms without caching selector results across mutations. In a separate interleaved menu check, the apparent standalone menu regression did not reproduce (control 6.454/39.675 vs CSS 5.806/35.426 ms). The WebGPU change copies matching RGBA/alpha rows in bulk without changing cropping, flipping, ownership, or the conversion path. It lowered CPU p50 in all three paired race runs and reduced race JS p50 from 14.007 to 13.421 ms. Menu ranges overlapped and race p95 was noisy. The bounded repaint prototype was reverted: deterministic menu capture and 102 race HUD comparisons matched full repaint exactly, but all compared race frames took the full path and race paint p50 was unchanged (6.130 vs 6.134 ms). No partial upload was added. Warm race frames did not create bind groups, buffers, or pipelines. These measurements do not establish an FPS gain on DX12.

To reproduce, build Driftline with `VITE_BASE=./ make build`. For the capture only, insert an inline module before the app module in `dist/index.html` that calls `history.replaceState(null, '', '?quality=low&bloom=0')` and sets `devicePixelRatio = 0.5`. Run the host with `--entry <driftline>/dist/index.html --content-root <driftline>/dist --headless 24 --capture driftline.png` and select the lavapipe ICD with `VK_DRIVER_FILES`. The image regression `headless_captures_dom_images_and_css_backgrounds` checks final capture pixels on lavapipe and WARP in CI.

### Round 3: overlay layout and JavaScript attribution

On merged main (`952dc5b`), race host-thread CPU time was **28.884/33.541 ms** p50/p95: JS callbacks 13.403/16.165 ms, overlay style/layout 7.461/7.950 ms, and paint 6.136/6.936 ms. Menu total was 6.084/35.113 ms. Elapsed-weighted V8 samples attributed roughly 50% of JS callbacks to Driftline, 18% to Three.js, 12% to the WebGPU recorder/backend, and 20% to other platform/native calls. Applying those weights to the callback median gives about 6.76, 2.38, 1.63, and 2.64 ms respectively, not separately measured component medians. Recorder self samples were highest in `commands.js:append`.

| Paired comparison | Race p50/p95 (ms) | Menu p50/p95 (ms) |
| --- | ---: | ---: |
| Merged-main control for style reuse | 28.975 / 32.187 | 5.732 / 38.294 |
| Reuse computed styles across text updates | 27.951 / 47.873 | 5.771 / 30.220 |
| Style reuse remeasured as text-cache control | 28.070 / 45.931 | 5.447 / 29.517 |
| Style reuse plus bounded text-width cache | 27.491 / 46.319 | 5.359 / 28.838 |
| Style and text caches remeasured as recorder control | 27.303 / 46.794 | 5.466 / 30.204 |
| Style and text caches plus recorder-owned payloads | 26.486 / 30.390 | 5.148 / 26.919 |

Each comparison interleaved three release runs per build on Linux lavapipe with four worker threads, using the same warm workloads as round 2. All runs rendered the expected frames with zero app maps or errors. The paired controls are separate measurements, not interchangeable baselines. Style reuse lowered race layout p50 from 7.429 to 6.409 ms; text-width caching lowered it from 6.333 to 5.445 ms against its own control. The recorder skips a second copy of internally allocated payloads and still snapshots inputs to public `append`; race JS p50 fell from 13.687 to 13.182 ms. Race total p50 ranges were disjoint in all three comparisons; menu ranges overlapped. Race p95 varied considerably and regressed in the style-cache trial. This is not a DX12 FPS measurement.

All three builds matched the deterministic menu reference (`AE=0`) and the main-branch HUD painter on every checked race frame (116 for style reuse, 125 each with text caching and the recorder change). Early style and text trials used stale embedded JavaScript and were discarded. No paint change was kept: the profile pointed to rectangle fills, but did not isolate a cheaper path with equivalent fractional coverage, alpha blending and clipping. Reproduction and decision records are in `~/work/perf/ROUND3-BASELINE.md` and `~/work/perf/decision.tsv`.

### Round 5: large-window overlay paint

Mason's DX12 log showed periods associated with the maximized race window in his account at **87–89 ms overlay paint** and **6.2 ms bridge/upload** p50, versus **8–11 ms paint** in some periods associated with a smaller window. The log does not record window dimensions or exact resize times, so those size associations come from Mason's account rather than a verified correlation to each timing window. The following are Linux lavapipe release measurements from host base `6f68b88` and Driftline `efeedc5`, not DX12 FPS. The production headless command fixes its size at 1280×720; the out-of-tree probe distinguished physical target size from the CSS viewport and supplied DPR. Rows below are medians of the per-run medians of post-startup `--log` window p50s (wall milliseconds, not pooled frame percentiles).

| Physical size / DPR | Workload | Build | Paint | Bridge + upload | Total frame |
| --- | --- | --- | ---: | ---: | ---: |
| 640×360 / 1 | Race | Baseline | 12.61 | 0.34 | 583.84 |
| 640×360 / 1 | Menu | Baseline | 0.00 | 0.00 | 178.70 |
| 640×360 / 1 | Race | Cropped rasterization, one paired run | 3.22 | 0.36 | 291.96 |
| 2560×1440 / 1.25 | Race | Paired control | 88.37 | 2.56 | 2574.57 |
| 2560×1440 / 1.25 | Race | Cropped solid-color rasterization | 13.65 | 2.96 | 2516.00 |
| 2560×1440 / 1.25 | Menu | Paired control | 0.00 | 0.00 | 1667.61 |
| 2560×1440 / 1.25 | Menu | Cropped solid-color rasterization | 0.00 | 0.00 | 1275.57 |
| 3840×2160 / 1.5 | Race | Baseline | 216.68 | 9.07 | 2929.43 |
| 3840×2160 / 1.5 | Menu | Baseline | 0.00 | 0.00 | 2882.10 |

The 2560×1440 trial used three interleaved runs per build and workload. Race paint ranges did not overlap (86.37–161.38 ms versus 13.49–18.26 ms); total-frame and menu total ranges overlapped. Software GPU replay dominated the whole frame. Zero menu medians mean the overlay was cached for most sampled frames, not that repaint work was free. Concurrent CPU work increased spread; the data support a paint improvement, not a repeatable FPS gain or an upload improvement. The 640×360 row is one control/candidate pair, each with 24 requested frames; its values are the last post-startup log-window p50 from that run, not an N=3 benchmark. The candidate was **3.219 / 0.356 / 291.961 ms** (paint/upload/total), and control was **6.888 / 0.405 / 315.695 ms**. Earlier preliminary summary values from different window selection were superseded.

For scale context, the 640×360 race baseline paint was 7.11, 12.61 and 13.21 ms across its three runs (median **12.61 ms**); bridge/upload was 0.30–0.36 ms (median **0.34 ms**). At 3840×2160 / DPR 1.5, race paint was 208.22–342.90 ms (median **216.68 ms**) and bridge/upload 7.29–10.23 ms (median **9.07 ms**). Pixel area is 24× larger there. At 640×360, whole-frame medians were 366–607 ms, and at 2560×1440 they were 1,801–2,800 ms. Those anomalously large totals reflect CPU contention/software GPU replay and are not application frame-rate estimates.

Separate diagnostic runs at 640×360 and 3840×2160 (DPR 1.5 at the larger size) showed rectangle fills rising from **5.00 to 270.14 ms** per painted race frame, versus **0.09 to 4.79 ms** for reset and **3.28 to 10.01 ms** for text (27 painted frames per size with text; instrumentation and contention affect the timings). No overlay image-pattern draws were observed in those frames. The overlay borrows its premultiplied canvas buffer without an unpremultiply or readback. However, each non-fast-path rectangle called vello with the whole canvas as both scene and destination; its source-over rasterizer unpacked and packed even untouched rows. The candidate restricts the canvas slice to the rows touched by solid-color rectangles whose global alpha is 1; the color's own alpha may still be fractional and is blended by vello. It preserves vello's device-coordinate precision before rebasing. The randomized Rust test now replays commands on 37×31, 640×360 and 2560×1440 surfaces, including fractional 1.25/1.5 scales, large y coordinates, partial rows, offscreen and degenerate rectangles. Deterministic menu captures with cropped versus full rectangle rasterization had AE=0 at 640×360 and 2560×1440 (`round5-menu-ae.txt`). For deterministic race parity, the out-of-tree probe replayed the actual race paint commands and compared each candidate draw with an identical full-rasterizer reference for two headless frames at each size; both runs reached `ROUND5_BEGIN` and had no assertion, panic or GPU-error output (`round5-race-parity-{640x360,2560x1440}.console`). This command-level comparison avoids relying on nondeterministic frame timing, but is not a long race-frame capture.

This is **not** retained overlay dirty-rectangle repaint. A separate probe observed the previous prototype's animation gate true on all 17 sampled race paints; effect flags were also present on paint items. The animation gate alone made the bounded branch unreachable in those frames. This does not establish that removing that gate would be sufficient or pixel-correct. Neither retained bounded overlay repaint nor partial texture upload was implemented in this round; the compositor still uploads whole changed overlays. Logs and the headless probe harness are under `~/work/perf/round5-*`.

## Xbox Series X GDKX status (reported as of 2026-12-03)

Blocked on Microsoft Partner Center company business vetting / D-U-N-S. The public PC GDK lacks the console extensions. Free Xbox Dev Mode/UWP is possible, but skip throwaway UWP packaging unless Mason explicitly needs it.

After access clears, follow the [clear-probe plan](testing.md#embedded-clear-probe): deploy Microsoft's loose-file `SimpleDeviceAndSwapChain` sample first, then test a minimal `deno_core` console title with default JIT policy and `--jitless`. Next drive `requestAnimationFrame` and `setClearColor` through a thin D3D12.x presenter. The milestones are unchanged `examples/clear.js`, then a small three.js scene. Desktop success does not validate the console.

## Next steps and working conventions

1. **Optimize active race-frame CPU time.** Profile the race after startup, then compare before/after host-thread CPU time under matching conditions: same scene, render settings, and backend.
2. **Build reusable platform support.** Validate #46 against representative builds, then close demonstrated gaps in navigation, Workers, Canvas 2D, and the DOM/UI bridge where browser comparisons justify them. Prefer generic, extensible runtime improvements that help the next app too; don't put Driftline-specific exceptions in the host.
3. **Resume console bring-up after access is cleared.** Keep the probe, presenter, and scene steps separate so each failure narrows the cause.

Use Mason's `pstack` discipline: reproduce first, keep runtime evidence, compare before/after performance under matching conditions, and keep diffs and commits focused. Use briefing-style PR descriptions that state the change, the verification, and what is still unproven. [`plan.md`](plan.md) describes the original engineering program and points to Mason's local pstack skills; use current code and CI for runnable commands.

[CI](../.github/workflows/ci.yml) runs on PRs and pushes to main. The Windows `rust` job runs formatting, Clippy, Rust tests (including standalone audio), WARP replay and offscreen capture, and a release-build smoke check. The Windows `js` job runs `npm test` and the WGSL gate (`npm run check`, using naga and Windows SDK DXC). `linux-headless` builds, lints, and tests with the console feature, including software Vulkan overlay and offscreen capture checks. `clear-probe` and `clear-probe-windows` check the probe's dependencies and test it on their respective platforms. CI's software GPU checks do not replace a hardware run. Merge only after a clean Devin Review and green CI; an out-of-credits Capy result is not a blocker.
