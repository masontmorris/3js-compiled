mod frame_stats;
mod game;
mod renderer;

use anyhow::{Context, Result, bail};
use frame_stats::{FrameStats, GameTimes, RenderTimes};
use game::{Game, Log, Page, RenderProgress, fatal_gpu_error};
use renderer::{Frame, Rendered, Renderer, Target};
use sdl3::event::Event;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    io::{BufWriter, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use threejsc_gpu::FrameLimits;
use threejsc_host::{
    platform::{events as input, gamepads::Gamepads},
    script::{PointerAction, Step},
    worker::{SHUTDOWN_TIMEOUT, Worker},
};

struct RenderThread {
    worker: Worker<Frame, Rendered>,
    window: Option<Arc<sdl3::video::WindowContext>>,
}

impl Drop for RenderThread {
    fn drop(&mut self) {
        if let Err(error) = self.worker.close() {
            eprintln!("{error:#}");
        }
        if self.worker.has_thread() {
            // SDL must destroy the window on this thread, but wgpu can still be using its raw
            // handles after a driver stall. In that case let process exit reclaim the window.
            std::mem::forget(self.window.take());
        }
    }
}

/// The refresh interval in ms of the display the window is on, or 0 when SDL reports no rate.
fn display_interval(window: &sdl3::video::Window) -> f64 {
    window
        .get_display()
        .and_then(|display| display.get_mode())
        .map_or(0.0, |mode| 1000.0 / f64::from(mode.refresh_rate))
}

#[derive(Clone, Copy, Default)]
enum JitPolicy {
    #[default]
    Default,
    Jitless,
}

impl JitPolicy {
    fn apply(self, print_flags: bool) {
        let flags = match (self, print_flags) {
            (Self::Default, false) => return,
            (Self::Default, true) => "--print-flag-values",
            (Self::Jitless, false) => "--jitless",
            (Self::Jitless, true) => "--jitless --print-flag-values",
        };
        deno_core::v8::V8::set_flags_from_string(flags);
    }
}

struct Options {
    entry: String,
    content_root: Option<PathBuf>,
    scene: Option<String>,
    script: Option<PathBuf>,
    record: Option<PathBuf>,
    log: Option<PathBuf>,
    frames_csv: Option<PathBuf>,
    storage: Option<PathBuf>,
    hash: String,
    vsync: bool,
    audio_device: Option<String>,
    audio_out: Option<PathBuf>,
    jit: JitPolicy,
    print_v8_flags: bool,
    /// Runs the entry module with no window until its top level finishes or enters an interactive
    /// loop, then this many frames.
    headless: Option<u32>,
    dump_clear_colors: Option<PathBuf>,
    capture: Option<PathBuf>,
    capture_frame: Option<u32>,
    startup_timeout: Duration,
}
fn options() -> Result<Options> {
    parse_options(std::env::args().skip(1))
}
fn parse_options(args: impl IntoIterator<Item = String>) -> Result<Options> {
    let mut args = args.into_iter();
    let mut entry = None;
    let mut content_root = None;
    let mut scene = None;
    let mut script = None;
    let mut record = None;
    let mut log = None;
    let mut frames_csv = None;
    let mut storage = None;
    let mut hash = String::new();
    let mut vsync = true;
    let mut audio_device = None;
    let mut audio_out = None;
    let mut jit = JitPolicy::default();
    let mut print_v8_flags = false;
    let mut headless = None;
    let mut dump_clear_colors = None;
    let mut capture = None;
    let mut capture_frame = None;
    let mut startup_timeout = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--entry" => entry = Some(args.next().context("--entry needs a path")?),
            "--content-root" => {
                content_root = Some(
                    args.next()
                        .context("--content-root needs a directory")?
                        .into(),
                );
            }
            "--scene" => scene = Some(args.next().context("--scene needs a name")?),
            "--storage" => storage = Some(args.next().context("--storage needs a file")?.into()),
            "--hash" => hash = args.next().context("--hash needs a fragment")?,
            "--script" => script = Some(args.next().context("--script needs a path")?.into()),
            "--record" => record = Some(args.next().context("--record needs a directory")?.into()),
            "--log" => log = Some(args.next().context("--log needs a file")?.into()),
            "--frames-csv" => {
                frames_csv = Some(args.next().context("--frames-csv needs a file")?.into());
            }
            "--vsync" => {
                vsync = match args.next().as_deref() {
                    Some("on") => true,
                    Some("off") => false,
                    _ => bail!("--vsync needs on or off"),
                }
            }
            "--novsync" => vsync = false,
            "--jitless" => jit = JitPolicy::Jitless,
            "--print-v8-flags" => print_v8_flags = true,
            "--audio-device" => {
                audio_device = Some(args.next().context("--audio-device needs a device name")?);
            }
            "--audio-out" => {
                audio_out = Some(args.next().context("--audio-out needs a .wav path")?.into());
            }
            "--headless" => {
                headless = Some(
                    args.next()
                        .context("--headless needs a frame count")?
                        .parse()?,
                )
            }
            "--dump-clear-colors" => {
                dump_clear_colors = Some(
                    args.next()
                        .context("--dump-clear-colors needs a file")?
                        .into(),
                );
            }
            "--capture" => {
                capture = Some(args.next().context("--capture needs a file")?.into());
            }
            "--capture-frame" => {
                capture_frame = Some(
                    args.next()
                        .context("--capture-frame needs a frame index")?
                        .parse()?,
                );
            }
            "--startup-timeout" => {
                let ms: std::num::NonZeroU64 = args
                    .next()
                    .context("--startup-timeout needs a duration in milliseconds")?
                    .parse()
                    .context("--startup-timeout must be a positive integer (milliseconds)")?;
                startup_timeout = Some(Duration::from_millis(ms.get()));
            }
            _ => bail!("unknown argument: {arg}"),
        }
    }
    let entry: String = entry.context("--entry is required")?;
    if dump_clear_colors.is_some() && headless.is_none() {
        bail!("--dump-clear-colors requires --headless");
    }
    if capture.is_some() && headless.is_none() {
        bail!("--capture requires --headless");
    }
    if capture_frame.is_some() && capture.is_none() {
        bail!("--capture-frame requires --capture");
    }
    if startup_timeout.is_some() && headless.is_none() {
        bail!("--startup-timeout requires --headless");
    }
    if let (Some(frames), Some(_)) = (headless, &capture) {
        if frames == 0 {
            bail!("--capture requires --headless with at least 1 frame");
        }
        if let Some(frame) = capture_frame
            && frame >= frames
        {
            bail!(
                "--capture-frame {frame} is out of range for --headless {frames} (expected 0..{frames})"
            );
        }
    }
    if frames_csv.is_some() && headless.is_some() {
        bail!("--frames-csv is not supported with --headless");
    }
    let storage = storage.or_else(|| {
        std::env::var_os("LOCALAPPDATA").map(|home| {
            threejsc_host::platform::storage::default_path(Path::new(&entry), Path::new(&home))
        })
    });
    Ok(Options {
        entry,
        content_root,
        scene,
        script,
        record,
        log,
        frames_csv,
        storage,
        hash,
        vsync,
        audio_device,
        audio_out,
        jit,
        print_v8_flags,
        headless,
        dump_clear_colors,
        capture,
        capture_frame,
        startup_timeout: startup_timeout.unwrap_or(Duration::from_secs(30)),
    })
}
fn open_log(path: Option<&Path>) -> Result<Log> {
    let file = path
        .map(|path| File::create(path).with_context(|| format!("create {}", path.display())))
        .transpose()?;
    Ok(Rc::new(RefCell::new(file)))
}
fn log(log: &Log, message: &str) -> Result<()> {
    if let Some(file) = log.borrow_mut().as_mut() {
        writeln!(file, "{message}")?;
    }
    println!("{message}");
    Ok(())
}
/// A pointer input fact at (`x`, `y`) in CSS pixels.
fn pointer(
    action: PointerAction,
    x: f64,
    y: f64,
    button: i16,
    clicks: u8,
    modifiers: &Value,
) -> Value {
    let mut fact = json!({"type": match action { PointerAction::Move => "pointermove", PointerAction::Down => "pointerdown", PointerAction::Up => "pointerup" }, "clientX": x, "clientY": y, "button": button, "clicks": clicks});
    input::merge(&mut fact, modifiers);
    fact
}
/// The window's device pixel ratio and its size in CSS pixels, as Edge rounds them.
fn css_size(window: &sdl3::video::Window) -> (f64, (u32, u32)) {
    css_pixels(window.size_in_pixels(), window.display_scale())
}
/// The device pixel ratio for display scale `scale`, and a size of `pixels` in CSS pixels.
fn css_pixels((width, height): (u32, u32), scale: f32) -> (f64, (u32, u32)) {
    let ratio = f64::from(scale).max(0.25);
    let css = |pixels: u32| ((f64::from(pixels) / ratio).round() as u32).max(1);
    (ratio, (css(width), css(height)))
}
/// The line that names the build and the window it runs: package version, short git commit, entry
/// as given, quoted and escaped, the pixel size, and the device pixel ratio and CSS size, or
/// `headless` for the fixed headless size.
fn host_line(
    version: &str,
    commit: &str,
    entry: &str,
    (width, height): (u32, u32),
    view: Option<(f64, (u32, u32))>,
) -> String {
    // Debug escaping keeps a quote or backslash in the entry unambiguous.
    let mut line =
        format!("host version {version} ({commit}) entry {entry:?} pixels {width}x{height}");
    match view {
        Some((ratio, (css_width, css_height))) => {
            // The ratio arrives as an f32, so printing it as one keeps values like 1.1 short.
            line.push_str(&format!(
                " ratio {} css {css_width}x{css_height}",
                ratio as f32
            ));
        }
        None => line.push_str(" headless"),
    }
    line
}
/// CSS pixels per window coordinate, for a window of `pixel_density` pixels per coordinate at device pixel ratio
/// `ratio`.
fn css_scale(pixel_density: f32, ratio: f64) -> f64 {
    f64::from(pixel_density) / ratio
}
/// The GPUErrorFilter name of an error's filter.
fn filter_name(filter: wgpu::ErrorFilter) -> &'static str {
    match filter {
        wgpu::ErrorFilter::Validation => "validation",
        wgpu::ErrorFilter::OutOfMemory => "out-of-memory",
        wgpu::ErrorFilter::Internal => "internal",
    }
}
/// Sends the coalesced pointer motion and wheel facts.
fn flush(game: &mut Game<'_>, moved: &mut Option<Value>, wheel: &mut Option<Value>) -> Result<()> {
    for fact in [moved.take(), wheel.take()].into_iter().flatten() {
        game.event(&fact)?;
    }
    Ok(())
}
/// The game thread's share of a frame whose render-thread result has not arrived yet.
struct Row {
    cpu: Duration,
    interval: Duration,
    handed: Instant,
    times: Option<(Instant, GameTimes)>,
}
/// Logs `replay`'s errors and dispatches its responses to JavaScript.
fn dispatch_gpu_responses(
    game: &mut Game<'_>,
    log_file: &Log,
    frame_index: u64,
    generation: u64,
    replay: Option<Result<Vec<threejsc_gpu::Response>, threejsc_gpu::DecodeError>>,
) -> Result<()> {
    let mut readbacks = HashMap::new();
    let responses = match replay {
        None => Vec::new(),
        Some(Ok(responses)) => {
            let mut values = Vec::with_capacity(responses.len());
            for response in responses {
                values.push(match response {
                    threejsc_gpu::Response::Compilation { request, message } => json!({"type": "compilation", "request": request, "message": message}),
                    threejsc_gpu::Response::Readback { request, bytes } => {
                        readbacks.insert(request, bytes);
                        json!({"type": "readback", "request": request})
                    }
                    threejsc_gpu::Response::Scope { request, error } => {
                        let (filter, message) = error.map_or((None, None), |(filter, message)| (Some(filter_name(filter)), Some(message)));
                        json!({"type": "scope", "request": request, "filter": filter, "message": message})
                    }
                    threejsc_gpu::Response::Error { frame, command, request, label, filter, message } => {
                        let request_text = request.map_or("none".into(), |request| request.to_string());
                        log(log_file, &format!("GPU error: frame {frame}, command {command}, label {}, request {request_text}: {message}", label.as_deref().unwrap_or("none")))?;
                        json!({"type": "error", "frame": frame, "command": command, "request": request, "label": label, "filter": filter_name(filter), "message": message})
                    }
                });
            }
            values
        }
        Some(Err(error)) if fatal_gpu_error(error) => return game.fail_gpu(error),
        Some(Err(error)) => {
            log(
                log_file,
                &format!("GPU stream rejected in host frame {frame_index}: {error}"),
            )?;
            vec![json!({"type": "error", "message": error.to_string()})]
        }
    };
    if !responses.is_empty() && generation == game.generation() {
        game.gpu_responses(responses, readbacks)?;
    }
    Ok(())
}

/// Logs `rendered`'s errors, dispatches its responses to JavaScript, and writes its CSV row.
fn finish(
    game: &mut Game<'_>,
    log_file: &Log,
    csv: Option<&mut BufWriter<File>>,
    row: Row,
    rendered: Rendered,
    clock: Instant,
    stats: Option<&mut FrameStats>,
) -> Result<()> {
    if let Some(((started, game), render)) = row.times.zip(rendered.times)
        && let Some(stats) = stats
    {
        stats.record(started, rendered.latency, game, render)?;
    }
    dispatch_gpu_responses(
        game,
        log_file,
        rendered.index,
        rendered.generation,
        rendered.replay,
    )?;
    if let Some(csv) = csv {
        let ms = |duration: Duration| duration.as_secs_f64() * 1000.0;
        let at = |instant: Instant| ms(instant.saturating_duration_since(clock));
        writeln!(
            csv,
            "{},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4},{:.4}",
            rendered.index,
            ms(row.cpu),
            ms(row.interval),
            ms(rendered.cpu),
            ms(rendered.latency),
            at(row.handed),
            at(rendered.acquire.0),
            at(rendered.acquire.1)
        )?;
    }
    Ok(())
}

const HEADLESS_SIZE: (u32, u32) = (1280, 720);

fn check_uncaught_errors(game: &mut Game<'_>) -> Result<()> {
    let errors = game.take_uncaught_errors();
    if !errors.is_empty() {
        bail!("uncaught JavaScript error:\n{}", errors.join("\n"));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn render_headless_frame(
    game: &mut Game<'_>,
    renderer: Option<&mut Renderer>,
    log_file: &Log,
    index: u64,
    clear: [f64; 4],
    overlay: Option<threejsc_host::overlay::OverlayFrame>,
    commands: Vec<Vec<u8>>,
    captures: Vec<PathBuf>,
    started: Option<Instant>,
) -> Result<RenderTimes> {
    if let Some(renderer) = renderer {
        let rendered = renderer.frame(Frame {
            index,
            generation: game.generation(),
            started: started.unwrap_or_else(Instant::now),
            size: HEADLESS_SIZE,
            clear,
            commands,
            captures,
            overlay,
            measure: started.is_some(),
        })?;
        dispatch_gpu_responses(
            game,
            log_file,
            rendered.index,
            rendered.generation,
            rendered.replay,
        )?;
        Ok(rendered.times.unwrap_or_default())
    } else {
        Ok(RenderTimes::default())
    }
}

/// Runs the entry module with no window until its top level finishes (or enters an interactive
/// loop/menu waiting for input), then runs `frames` more frames. Enables offscreen wgpu rendering
/// when `--capture` or `--record` is set, and fails non-zero on uncaught JS errors or a hung
/// entry module.
fn headless(
    options: &Options,
    frames: u32,
    log_file: &Log,
    runtime: &tokio::runtime::Runtime,
    gpu_frame_limits: FrameLimits,
) -> Result<()> {
    let _entered = runtime.enter();
    let use_gpu = options.capture.is_some() || options.record.is_some();
    let (mut renderer, adapter_info) = if use_gpu {
        let (target, adapter) = pollster::block_on(Target::new_offscreen(HEADLESS_SIZE))?;
        log(log_file, &adapter)?;
        let info = (target.adapter_limits(), target.adapter_features());
        let renderer = Renderer::new(target, gpu_frame_limits)?;
        (Some(renderer), Some(info))
    } else {
        (None, None)
    };
    log(
        log_file,
        &host_line(
            env!("CARGO_PKG_VERSION"),
            env!("THREEJSC_GIT_HASH"),
            &options.entry,
            HEADLESS_SIZE,
            None,
        ),
    )?;
    let page = Page {
        content_root: options.content_root.clone(),
        hash: options.hash.clone(),
        gpu_frame_limits,
        frame_stats: options.log.is_some(),
        ..Page::default()
    };
    let mut game = Game::open(
        &options.entry,
        log_file.clone(),
        runtime,
        options.scene.as_deref(),
        HEADLESS_SIZE,
        adapter_info
            .as_ref()
            .map(|(limits, features)| (limits, *features)),
        &page,
    )?;
    check_uncaught_errors(&mut game)?;
    let start = Instant::now();
    let mut saw_activity = false;
    let mut gpu_frame = 0u64;
    let mut stats = FrameStats::new(log_file);
    while !game.evaluated() {
        let started = stats.as_ref().map(|_| Instant::now());
        let clear = game.frame()?;
        let times = game.take_frame_times();
        let overlay = game.take_overlay();
        let commands = game.take_commands();
        saw_activity |= game.raf_pending() || overlay.is_some() || !commands.is_empty();
        let render = render_headless_frame(
            &mut game,
            renderer.as_mut(),
            log_file,
            gpu_frame,
            clear,
            overlay,
            commands,
            Vec::new(),
            started,
        )?;
        if let Some(((started, game), stats)) = started.zip(times).zip(stats.as_mut()) {
            stats.record(started, started.elapsed(), game, render)?;
        }
        gpu_frame += 1;
        check_uncaught_errors(&mut game)?;
        if game.evaluated() {
            break;
        }
        if start.elapsed() >= options.startup_timeout {
            if saw_activity {
                log(
                    log_file,
                    "entry module is running an interactive loop; continuing headless frames",
                )?;
                break;
            }
            bail!(
                "the entry module did not finish within {} ms (no active rAF loop, GPU commands, or UI overlay)",
                options.startup_timeout.as_millis()
            );
        }
        if renderer.is_none() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let mut colors = options
        .dump_clear_colors
        .as_ref()
        .map(|path| File::create(path).with_context(|| format!("create {}", path.display())))
        .transpose()?
        .map(BufWriter::new);
    let capture_target = options
        .capture
        .as_ref()
        .map(|path| (options.capture_frame.unwrap_or(frames - 1), path));
    for frame in 0..frames {
        let started = stats.as_ref().map(|_| Instant::now());
        let clear = game.frame()?;
        let times = game.take_frame_times();
        let commands = game.take_commands();
        let captures = capture_target
            .filter(|(target_frame, _)| *target_frame == frame)
            .map(|(_, path)| path.clone())
            .into_iter()
            .chain(
                options
                    .record
                    .as_ref()
                    .map(|dir| dir.join(format!("{frame:06}.png"))),
            )
            .collect::<Vec<_>>();
        if !captures.is_empty() {
            game.prepare_overlay_capture(options.startup_timeout)?;
        }
        let overlay = game.take_overlay();
        let render = render_headless_frame(
            &mut game,
            renderer.as_mut(),
            log_file,
            gpu_frame,
            clear,
            overlay,
            commands,
            captures,
            started,
        )?;
        if let Some(((started, game), stats)) = started.zip(times).zip(stats.as_mut()) {
            stats.record(started, started.elapsed(), game, render)?;
        }
        gpu_frame += 1;
        check_uncaught_errors(&mut game)?;
        if let Some(colors) = &mut colors {
            serde_json::to_writer(&mut *colors, &clear)?;
            writeln!(colors)?;
        }
    }
    if let Some(mut colors) = colors {
        colors.flush()?;
    }
    if let Some(stats) = &mut stats {
        stats.flush()?;
    }
    if let Some(mut renderer) = renderer {
        renderer.shutdown()?;
    }
    game.close()
}

fn gpu_frame_limits() -> Result<FrameLimits> {
    fn limit(name: &str, default: usize) -> Result<usize> {
        match std::env::var(name) {
            Ok(value) => value
                .parse::<std::num::NonZeroUsize>()
                .map(|value| value.get())
                .with_context(|| format!("{name} must be a positive integer")),
            Err(std::env::VarError::NotPresent) => Ok(default),
            Err(error) => Err(error).with_context(|| format!("read {name}")),
        }
    }
    let defaults = FrameLimits::default();
    Ok(FrameLimits {
        bytes: limit("THREEJSC_GPU_FRAME_MAX_BYTES", defaults.bytes)?,
        records: limit("THREEJSC_GPU_FRAME_MAX_RECORDS", defaults.records)?,
    })
}

fn main() -> Result<()> {
    let options = options()?;
    let gpu_frame_limits = gpu_frame_limits()?;
    options.jit.apply(options.print_v8_flags);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = run_mode(&options, &runtime, gpu_frame_limits);
    runtime.shutdown_timeout(SHUTDOWN_TIMEOUT);
    result
}

fn run_mode(
    options: &Options,
    runtime: &tokio::runtime::Runtime,
    gpu_frame_limits: FrameLimits,
) -> Result<()> {
    if let Some(dir) = &options.record {
        std::fs::create_dir_all(dir)?;
        if std::fs::read_dir(dir)?.next().is_some() {
            bail!("record directory must be empty: {}", dir.display());
        }
    }
    if let Some(frames) = options.headless {
        let log_file = open_log(options.log.as_deref())?;
        return headless(options, frames, &log_file, runtime, gpu_frame_limits).inspect_err(
            |error| {
                let _ = log(&log_file, &format!("host failed: {error:#}"));
            },
        );
    }
    let steps = if let Some(path) = &options.script {
        threejsc_host::script::parse(
            &std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?,
        )?
    } else {
        Vec::new()
    };
    let log_file = open_log(options.log.as_deref())?;
    run(options, &steps, &log_file, runtime, gpu_frame_limits).inspect_err(|error| {
        let _ = log(&log_file, &format!("host failed: {error:#}"));
    })
}
fn run(
    options: &Options,
    steps: &[Step],
    log_file: &Log,
    runtime: &tokio::runtime::Runtime,
    gpu_frame_limits: FrameLimits,
) -> Result<()> {
    let mut csv = options
        .frames_csv
        .as_ref()
        .map(|path| File::create(path).with_context(|| format!("create {}", path.display())))
        .transpose()?
        .map(BufWriter::new);
    if let Some(csv) = &mut csv {
        writeln!(
            csv,
            "frame,cpu_ms,interval_ms,render_cpu_ms,latency_ms,handed_at_ms,acquire_start_at_ms,acquired_at_ms"
        )?;
    }
    let _entered = runtime.enter();
    // Gamepads keep reporting while the window is in the background, as Edge reads them while the page is visible.
    sdl3::hint::set("SDL_JOYSTICK_ALLOW_BACKGROUND_EVENTS", "1");
    let sdl = sdl3::init().map_err(anyhow::Error::msg)?;
    let video = sdl.video().map_err(anyhow::Error::msg)?;
    let mut window = video
        .window("threejsc", 1280, 720)
        .resizable()
        .position_centered()
        .build()?;
    let (target, adapter) = pollster::block_on(Target::new(&window, options.vsync))?;
    log(log_file, &adapter)?;
    let (width, height) = window.size_in_pixels();
    let mut size = (width.max(1), height.max(1));
    let (mut ratio, css) = css_size(&window);
    let screen = window
        .get_display()
        .and_then(|display| display.get_mode())
        .map_or((1920, 1080), |mode| (mode.w as u32, mode.h as u32));
    let page = Page {
        content_root: options.content_root.clone(),
        hash: options.hash.clone(),
        storage: options.storage.clone(),
        ratio,
        screen: (
            (f64::from(screen.0) / ratio) as u32,
            (f64::from(screen.1) / ratio) as u32,
        ),
        gpu_frame_limits,
        frame_stats: options.log.is_some(),
        audio: threejsc_host::audio::Options {
            device: options.audio_device.clone(),
            out: options.audio_out.clone(),
            csv: PathBuf::from("audio.csv"),
            log: None,
        },
    };
    let mut game = Game::open(
        &options.entry,
        log_file.clone(),
        runtime,
        options.scene.as_deref(),
        css,
        Some((&target.adapter_limits(), target.adapter_features())),
        &page,
    )?;
    let mut gamepads = Gamepads::new(
        sdl.gamepad().map_err(anyhow::Error::msg)?,
        sdl.joystick().map_err(anyhow::Error::msg)?,
    );
    let mut scripted = sdl3::keyboard::Mod::NOMOD;
    // A display rate forced for testing, as at 60 Hz on a faster display (docs/testing.md): the
    // host paces frames to it and ignores the display's own rate.
    let forced = std::env::var("THREEJSC_DISPLAY_HZ")
        .ok()
        .and_then(|hz| hz.parse::<f64>().ok())
        .filter(|hz| *hz > 0.0)
        .map(|hz| 1000.0 / hz);
    let interval = forced.unwrap_or_else(|| display_interval(&window));
    log(log_file, &format!("display interval {interval:.4} ms"))?;
    log(
        log_file,
        &host_line(
            env!("CARGO_PKG_VERSION"),
            env!("THREEJSC_GIT_HASH"),
            &options.entry,
            size,
            Some((ratio, css)),
        ),
    )?;
    game.set_display_interval(interval)?;
    game.set_vsync(options.vsync)?;
    if let Some(ms) = forced {
        game.set_frame_pacing(ms)?;
    }
    let clock = game.clock_origin();
    let progress = Arc::new(RenderProgress::default());
    game.set_render_progress(progress.clone())?;
    let initializing = progress.clone();
    let rendering = progress.clone();
    // With vsync off the swap chain presents at once, so an acquire that waits does so for the
    // GPU, not for a display refresh, and paces nothing.
    let vsync = options.vsync;
    let worker = Worker::spawn_with_shutdown(
        "render",
        move || Renderer::new(target, gpu_frame_limits).inspect_err(|_| initializing.finish()),
        move |renderer, frame| {
            let rendered = renderer.frame(frame);
            if let Some(at) = rendered.as_ref().ok().and_then(|rendered| rendered.refresh)
                && vsync
            {
                rendering.refreshed_at(at);
            }
            rendering.finish();
            rendered
        },
        Renderer::shutdown,
    )?;
    let mut render = RenderThread {
        worker,
        window: Some(window.context()),
    };
    let mut events = sdl.event_pump().map_err(anyhow::Error::msg)?;
    let mut index = 0;
    let mut wait = 0u64;
    let mut false_evaluations = 0u64;
    let mut frame = 0u64;
    let mut last = Instant::now();
    let mut row = None;
    let mut stats = FrameStats::new(log_file);
    'running: loop {
        let started = Instant::now();
        let scale = css_scale(window.pixel_density(), ratio);
        let keyboard = sdl.keyboard();
        // Motion and wheel events coalesce within a poll, as Edge aligns them to frames, and go out before any
        // other input, so discrete events keep their order.
        let mut moved: Option<Value> = None;
        let mut wheel: Option<Value> = None;
        for event in events.poll_iter() {
            let modifiers = input::modifiers(keyboard.mod_state());
            if !matches!(event, Event::MouseMotion { .. } | Event::MouseWheel { .. }) {
                flush(&mut game, &mut moved, &mut wheel)?;
            }
            match event {
                Event::Quit { .. }
                | Event::Window {
                    win_event: sdl3::event::WindowEvent::CloseRequested,
                    ..
                } => break 'running,
                // The window moved to another display, or a display's mode changed.
                Event::Window {
                    win_event: sdl3::event::WindowEvent::DisplayChanged(_),
                    ..
                }
                | Event::Display { .. } => {
                    if forced.is_none() {
                        game.set_display_interval(display_interval(&window))?
                    }
                }
                Event::Window {
                    win_event: sdl3::event::WindowEvent::FocusGained,
                    ..
                } => game.event(&json!({"type": "focus", "focused": true}))?,
                Event::Window {
                    win_event: sdl3::event::WindowEvent::FocusLost,
                    ..
                } => game.event(&json!({"type": "focus", "focused": false}))?,
                Event::Window {
                    win_event: sdl3::event::WindowEvent::MouseLeave,
                    ..
                } => game.event(&json!({"type": "pointerleave"}))?,
                Event::KeyDown {
                    scancode: Some(code),
                    keymod,
                    repeat,
                    ..
                } => game.event(&input::keyboard(
                    input::scancode_code(code),
                    true,
                    repeat,
                    keymod,
                ))?,
                Event::KeyUp {
                    scancode: Some(code),
                    keymod,
                    repeat,
                    ..
                } => game.event(&input::keyboard(
                    input::scancode_code(code),
                    false,
                    repeat,
                    keymod,
                ))?,
                Event::MouseMotion { x, y, .. } => {
                    moved = Some(pointer(
                        PointerAction::Move,
                        f64::from(x) * scale,
                        f64::from(y) * scale,
                        0,
                        0,
                        &modifiers,
                    ));
                }
                Event::MouseButtonDown {
                    x,
                    y,
                    mouse_btn,
                    clicks,
                    ..
                } => game.event(&pointer(
                    PointerAction::Down,
                    f64::from(x) * scale,
                    f64::from(y) * scale,
                    input::mouse_button(mouse_btn),
                    clicks,
                    &modifiers,
                ))?,
                Event::MouseButtonUp {
                    x,
                    y,
                    mouse_btn,
                    clicks,
                    ..
                } => game.event(&pointer(
                    PointerAction::Up,
                    f64::from(x) * scale,
                    f64::from(y) * scale,
                    input::mouse_button(mouse_btn),
                    clicks,
                    &modifiers,
                ))?,
                Event::MouseWheel {
                    x,
                    y,
                    mouse_x,
                    mouse_y,
                    ..
                } => {
                    let (x, y) = input::wheel(x, y);
                    let sum = |key: &str| {
                        wheel
                            .as_ref()
                            .and_then(|fact| fact[key].as_f64())
                            .unwrap_or(0.0)
                    };
                    let mut fact = json!({"type": "wheel", "deltaX": sum("deltaX") + x, "deltaY": sum("deltaY") + y, "clientX": f64::from(mouse_x) * scale, "clientY": f64::from(mouse_y) * scale});
                    input::merge(&mut fact, &modifiers);
                    wheel = Some(fact);
                }
                Event::GamepadAdded { which, .. } => gamepads.added(which.raw())?,
                Event::GamepadRemoved { which, .. } => gamepads.removed(which.raw()),
                _ => {}
            }
        }
        flush(&mut game, &mut moved, &mut wheel)?;
        let mut capture = None;
        if wait == 0 {
            while let Some(step) = steps.get(index) {
                index += 1;
                let modifiers = input::modifiers(scripted);
                match step {
                    Step::Wait { frames } if *frames > 0 => {
                        wait = *frames;
                        break;
                    }
                    Step::Wait { .. } => {}
                    Step::WaitFor {
                        expression,
                        timeout_frames,
                    } => {
                        if game.condition(expression)? {
                            false_evaluations = 0;
                        } else {
                            false_evaluations += 1;
                            if false_evaluations >= *timeout_frames {
                                bail!(
                                    "condition still false after {timeout_frames} evaluations: {expression}"
                                );
                            }
                            index -= 1;
                            break;
                        }
                    }
                    Step::Key { code, down, repeat } => {
                        scripted = input::scripted_modifiers(scripted, code, *down);
                        game.event(&input::keyboard(code, *down, *repeat, scripted))?;
                    }
                    Step::Pointer {
                        action,
                        x,
                        y,
                        button,
                    } => {
                        game.event(&pointer(*action, *x, *y, i16::from(*button), 1, &modifiers))?
                    }
                    Step::Wheel { x, y } => {
                        let mut fact = json!({"type":"wheel", "deltaX":x, "deltaY":y});
                        input::merge(&mut fact, &modifiers);
                        game.event(&fact)?;
                    }
                    Step::Gamepad {
                        button,
                        down,
                        index,
                    } => gamepads.press(*index, *button, *down)?,
                    Step::GamepadAxis { axis, value, index } => {
                        gamepads.tilt(*index, *axis, *value)?
                    }
                    Step::Focus { focused } => {
                        game.event(&json!({"type": "focus", "focused": focused}))?
                    }
                    Step::Resize { width, height } => {
                        if *width == 0 || *height == 0 {
                            bail!("resize dimensions must be nonzero");
                        }
                        window.set_size(*width, *height)?;
                    }
                    Step::Capture { path } => {
                        capture = Some(path.clone());
                        break;
                    }
                    Step::Close => break 'running,
                }
            }
        }
        if let Some(fact) = gamepads.snapshot() {
            game.event(&fact)?;
        }
        let (width, height) = window.size_in_pixels();
        let drawable = !window.is_minimized() && width > 0 && height > 0;
        if drawable && (width, height) != size {
            size = (width, height);
            let (new_ratio, (css_width, css_height)) = css_size(&window);
            ratio = new_ratio;
            log(
                log_file,
                &host_line(
                    env!("CARGO_PKG_VERSION"),
                    env!("THREEJSC_GIT_HASH"),
                    &options.entry,
                    size,
                    Some((ratio, (css_width, css_height))),
                ),
            )?;
            game.event(&json!({"type": "resize", "width": css_width, "height": css_height, "ratio": ratio}))?;
        }
        let generation = game.generation();
        let clear = game.frame()?;
        if game.generation() != generation {
            gamepads.reset_snapshot();
        }
        let captures = capture
            .into_iter()
            .chain(
                options
                    .record
                    .as_ref()
                    .map(|dir| dir.join(format!("{frame:06}.png"))),
            )
            .collect();
        // The game thread waits for the render thread here, so timers that fall due meanwhile run as
        // they do, and the wait counts as waiting for the render thread, not as the frame's work.
        let commands = game.take_commands();
        let submitted = Instant::now();
        game.idle(render.worker.job_time_left())?;
        let times = game.take_frame_times().map(|times| (started, times));
        let rendered = render.worker.submit(Frame {
            overlay: game.take_overlay(),
            index: frame,
            generation: game.generation(),
            started,
            size: if drawable { size } else { (0, 0) },
            clear,
            commands,
            captures,
            measure: times.is_some(),
        })?;
        let handed = Instant::now();
        progress.submitted.fetch_add(1, Ordering::Release);
        let render_wait = submitted.elapsed();
        if let Some(rendered) = rendered {
            let row = row.take().expect("a rendered frame has a game-thread row");
            finish(
                &mut game,
                log_file,
                csv.as_mut(),
                row,
                rendered,
                clock,
                stats.as_mut(),
            )?;
        }
        row = Some(Row {
            cpu: started.elapsed() - render_wait,
            interval: started.duration_since(last),
            handed,
            times,
        });
        last = started;
        frame += 1;
        wait = wait.saturating_sub(1);
    }
    if let Some(rendered) = render.worker.close()? {
        let row = row.take().expect("a rendered frame has a game-thread row");
        finish(
            &mut game,
            log_file,
            csv.as_mut(),
            row,
            rendered,
            clock,
            stats.as_mut(),
        )?;
    }
    if let Some(stats) = &mut stats {
        stats.flush()?;
    }
    game.close()?;
    if let Some(csv) = &mut csv {
        csv.flush()?;
    }
    log(log_file, &format!("closed after {frame} frames"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_display_scale_of_one_and_a_half_divides_pixels_into_css_pixels() {
        // Office's display scale. Edge's window of 1920x1080 pixels there is 1280x720 CSS pixels at a device pixel
        // ratio of 1.5, and the pointer at window pixel (300, 150) is at client (200, 100).
        assert_eq!(css_pixels((1920, 1080), 1.5), (1.5, (1280, 720)));
        assert_eq!(css_pixels((1280, 720), 1.0), (1.0, (1280, 720)));
        assert_eq!(
            css_pixels((1, 1), 1.5),
            (1.5, (1, 1)),
            "a window keeps at least one CSS pixel"
        );
        let scale = css_scale(1.0, 1.5);
        assert_eq!((300.0 * scale, 150.0 * scale), (200.0, 100.0));
        assert_eq!(
            css_scale(2.0, 2.0),
            1.0,
            "a window whose coordinates are points has a pixel density"
        );
    }

    #[test]
    fn a_host_line_names_the_build_the_entry_and_the_window() {
        assert_eq!(
            host_line(
                "0.1.0",
                "abc1234",
                "examples/input.js",
                (1280, 720),
                Some((1.25, (1024, 576)))
            ),
            "host version 0.1.0 (abc1234) entry \"examples/input.js\" pixels 1280x720 ratio 1.25 css 1024x576"
        );
        assert_eq!(
            host_line("0.1.0", "unknown", "examples/clear.js", (1280, 720), None),
            "host version 0.1.0 (unknown) entry \"examples/clear.js\" pixels 1280x720 headless"
        );
        assert_eq!(
            host_line(
                "0.1.0",
                "abc1234",
                "examples/my scene.js",
                (1280, 720),
                None
            ),
            "host version 0.1.0 (abc1234) entry \"examples/my scene.js\" pixels 1280x720 headless"
        );
        assert_eq!(
            host_line(
                "0.1.0",
                "abc1234",
                "examples/clear.js",
                (1920, 1080),
                Some((1.5, (1280, 720)))
            ),
            "host version 0.1.0 (abc1234) entry \"examples/clear.js\" pixels 1920x1080 ratio 1.5 css 1280x720"
        );
        assert_eq!(
            host_line(
                "0.1.0",
                "abc1234",
                "examples/clear.js",
                (1100, 770),
                Some((f64::from(1.1f32), (1000, 700)))
            ),
            "host version 0.1.0 (abc1234) entry \"examples/clear.js\" pixels 1100x770 ratio 1.1 css 1000x700"
        );
        assert_eq!(
            host_line("0.1.0", "abc1234", "examples/we\"ird.js", (1280, 720), None),
            "host version 0.1.0 (abc1234) entry \"examples/we\\\"ird.js\" pixels 1280x720 headless"
        );
    }

    #[test]
    fn options_leave_log_and_frames_csv_unset_by_default() -> Result<()> {
        let parsed = parse_options(["--entry", "examples/clear.js"].map(String::from))?;
        assert!(parsed.log.is_none());
        assert!(parsed.frames_csv.is_none());
        Ok(())
    }

    #[test]
    fn options_parse_log_and_frames_csv_paths() -> Result<()> {
        let parsed = parse_options(
            [
                "--entry",
                "examples/clear.js",
                "--log",
                "out/host.log",
                "--frames-csv",
                "out/frames.csv",
            ]
            .map(String::from),
        )?;
        assert_eq!(parsed.log, Some(PathBuf::from("out/host.log")));
        assert_eq!(parsed.frames_csv, Some(PathBuf::from("out/frames.csv")));
        Ok(())
    }

    #[test]
    fn options_reject_frames_csv_in_headless_mode() {
        let err = parse_options(
            [
                "--entry",
                "examples/clear.js",
                "--headless",
                "1",
                "--frames-csv",
                "frames.csv",
            ]
            .map(String::from),
        )
        .err()
        .expect("frames-csv should be rejected in headless mode");
        assert!(
            err.to_string()
                .contains("--frames-csv is not supported with --headless"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn options_parse_headless_capture_and_startup_timeout() -> Result<()> {
        let parsed = parse_options(
            [
                "--entry",
                "examples/clear.js",
                "--headless",
                "4",
                "--capture",
                "out/frame.png",
                "--capture-frame",
                "2",
                "--startup-timeout",
                "1500",
            ]
            .map(String::from),
        )?;
        assert_eq!(parsed.headless, Some(4));
        assert_eq!(parsed.capture, Some(PathBuf::from("out/frame.png")));
        assert_eq!(parsed.capture_frame, Some(2));
        assert_eq!(parsed.startup_timeout, Duration::from_millis(1500));
        Ok(())
    }

    #[test]
    fn options_reject_invalid_headless_capture_flags() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["--entry", "a.js", "--capture", "out.png"],
                "--capture requires --headless",
            ),
            (
                &["--entry", "a.js", "--headless", "2", "--capture-frame", "1"],
                "--capture-frame requires --capture",
            ),
            (
                &["--entry", "a.js", "--headless", "0", "--capture", "out.png"],
                "--capture requires --headless with at least 1 frame",
            ),
            (
                &[
                    "--entry",
                    "a.js",
                    "--headless",
                    "3",
                    "--capture",
                    "out.png",
                    "--capture-frame",
                    "3",
                ],
                "--capture-frame 3 is out of range for --headless 3",
            ),
            (
                &["--entry", "a.js", "--startup-timeout", "500"],
                "--startup-timeout requires --headless",
            ),
            (
                &[
                    "--entry",
                    "a.js",
                    "--headless",
                    "1",
                    "--startup-timeout",
                    "0",
                ],
                "--startup-timeout must be a positive integer",
            ),
        ];
        for (args, expected) in cases {
            let err = parse_options(args.iter().copied().map(String::from))
                .err()
                .unwrap_or_else(|| panic!("expected error for {args:?}"));
            assert!(
                err.to_string().contains(expected),
                "for {args:?}, expected {expected:?}, got {err}"
            );
        }
    }
}
