use crate::frame_stats::GameTimes;
use anyhow::{Context, Result};
use deno_core::{
    JsBuffer, JsRuntime, ModuleSpecifier, OpState, RuntimeOptions, ToJsBuffer, extension, op2,
    serde_v8, v8,
};
use deno_error::JsErrorBox;
use std::{
    cell::RefCell,
    collections::HashMap,
    fs::File,
    future::Future,
    io::Write,
    path::PathBuf,
    pin::Pin,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};
use threejsc_clear_probe::{ClearColor, FRAME_CALLBACKS, clear_ext};
use threejsc_gpu::{DecodeError, FrameBudget, FrameLimits};
use threejsc_host::audio::{Audio, Recording};
use threejsc_host::platform::content_root::ContentRoot;
use threejsc_host::worker::{FRAME_TIMEOUT, SHUTDOWN_TIMEOUT, join_until};
use threejsc_host::{canvas2d, overlay, platform, web_worker};

pub type Log = Rc<RefCell<Option<File>>>;
struct State {
    commands: Option<Vec<u8>>,
    // A stream the page submitted outside a frame's callbacks, at its top level, from an event or from a timer, which
    // runs before the frame's own stream, as a browser's queue runs a page's work in the order the page submits it.
    carried: Option<Vec<u8>>,
    gpu_budget: FrameBudget,
    gpu_failure: Option<GpuFailure>,
    readbacks: HashMap<u32, Vec<u8>>,
    start: Instant,
    log: Log,
    frame_times: Option<(GameTimes, Duration)>,
    render: Option<Arc<RenderProgress>>,
    navigation: Option<Navigation>,
    raf_pending: bool,
    uncaught_errors: Vec<String>,
}

struct GpuFailure {
    error: DecodeError,
    notified: bool,
}

impl State {
    fn fail_gpu(&mut self, error: DecodeError) {
        if self.gpu_failure.is_none() {
            self.gpu_failure = Some(GpuFailure {
                error,
                notified: false,
            });
            self.carried = None;
            self.commands = None;
        }
    }
}

struct Navigation {
    source: ModuleSpecifier,
    href: ModuleSpecifier,
    data: Box<[u8]>,
}

#[derive(serde::Serialize)]
struct NavigationData {
    history: ToJsBuffer,
    storage: ToJsBuffer,
}

#[op2(fast)]
fn op_navigate(
    state: &mut OpState,
    #[string] source: &str,
    #[string] href: &str,
    #[buffer] data: &[u8],
) -> Result<(), JsErrorBox> {
    let parse = |value| ModuleSpecifier::parse(value).map_err(JsErrorBox::from_err);
    let source = parse(source)?;
    let href = parse(href)?;
    let path = source
        .to_file_path()
        .map_err(|()| JsErrorBox::type_error("Location navigation requires a local module URL"))?;
    let path = state
        .borrow::<ContentRoot>()
        .check(&path)
        .map_err(|error| JsErrorBox::type_error(format!("Cannot navigate to {source}: {error}")))?;
    if !path.is_file() {
        return Err(JsErrorBox::type_error(format!(
            "No local entry module at {source}"
        )));
    }
    state.borrow_mut::<State>().navigation = Some(Navigation {
        source,
        href,
        data: data.into(),
    });
    Ok(())
}

#[op2]
#[serde]
fn op_navigation_data(state: &mut OpState) -> Option<NavigationData> {
    state.try_take::<NavigationData>()
}

/// How many frames the game thread has handed to the render thread, and how many it has
/// rendered. The next frame is due once the render thread has caught up, as a browser's rendering
/// opportunity comes once its compositor is ready. `refreshed` is when the render thread last
/// waited for the display to take a frame, a display refresh, in nanoseconds after `epoch`, or 0.
pub struct RenderProgress {
    pub submitted: AtomicU64,
    finished: AtomicU64,
    refreshed: AtomicU64,
    epoch: Instant,
    // What a game thread waiting in `op_wait` wakes for, rung by the render thread when it finishes
    // a frame and by `alarm` at a timer's deadline.
    wake: std::sync::Mutex<Wake>,
    signal: std::sync::Condvar,
}

/// The deadline a game thread waiting for the render thread has set, if any, and whether it came.
#[derive(Default)]
struct Wake {
    deadline: Option<Instant>,
    rung: bool,
    stopped: bool,
}

/// Rings the deadline that `op_wait` sets: sleeps until it, as `op_wait` sleeps without a render
/// thread, and wakes the game thread. A condition variable's own timeout wakes several ms late on
/// Windows, so the game thread normally wakes from this or from the render thread instead.
fn alarm(progress: &RenderProgress) {
    loop {
        let deadline = {
            let mut wake = progress.wake();
            while !wake.stopped && (wake.deadline.is_none() || wake.rung) {
                wake = progress
                    .signal
                    .wait(wake)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            if wake.stopped {
                return;
            }
            wake.deadline
        };
        let Some(deadline) = deadline else {
            continue;
        };
        loop {
            let now = Instant::now();
            if now >= deadline || progress.wake().deadline != Some(deadline) {
                break;
            }
            let left = deadline - now;
            if left > std::time::Duration::from_millis(1) {
                std::thread::sleep(
                    (left - std::time::Duration::from_millis(1))
                        .min(std::time::Duration::from_micros(250)),
                );
            } else {
                std::thread::yield_now();
            }
        }
        let mut wake = progress.wake();
        if wake.deadline == Some(deadline) && Instant::now() >= deadline {
            wake.rung = true;
            progress.signal.notify_all();
        }
    }
}

struct TimerAlarm {
    progress: Arc<RenderProgress>,
    thread: Option<JoinHandle<()>>,
}

impl TimerAlarm {
    fn start(progress: Arc<RenderProgress>) -> Result<Self> {
        progress.wake().stopped = false;
        let alarm_progress = progress.clone();
        let thread = std::thread::Builder::new()
            .name("timer alarm".into())
            .spawn(move || alarm(&alarm_progress))
            .context("start the timer alarm")?;
        Ok(Self {
            progress,
            thread: Some(thread),
        })
    }

    fn close(&mut self) -> Result<()> {
        {
            let mut wake = self.progress.wake();
            wake.stopped = true;
            wake.deadline = None;
            self.progress.signal.notify_all();
        }
        let mut thread = self.thread.take();
        join_until(
            &mut thread,
            Instant::now() + SHUTDOWN_TIMEOUT,
            "timer alarm",
        )?;
        Ok(())
    }
}

impl Drop for TimerAlarm {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            eprintln!("{error:#}");
        }
    }
}

impl Default for RenderProgress {
    fn default() -> Self {
        Self {
            submitted: AtomicU64::default(),
            finished: AtomicU64::default(),
            refreshed: AtomicU64::default(),
            epoch: Instant::now(),
            wake: std::sync::Mutex::default(),
            signal: std::sync::Condvar::new(),
        }
    }
}

impl RenderProgress {
    /// Counts a frame the render thread has finished and wakes a game thread waiting for it.
    pub fn finish(&self) {
        let _wake = self.wake();
        self.finished.fetch_add(1, Ordering::Release);
        self.signal.notify_all();
    }
    fn wake(&self) -> std::sync::MutexGuard<'_, Wake> {
        self.wake
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// When the display last took a frame that the render thread waited for, on the page's clock
    /// that starts at `start`, or None.
    fn refreshed(&self, start: Instant) -> Option<f64> {
        let nanos = self.refreshed.load(Ordering::Acquire);
        (nanos > 0).then(|| {
            let at = self.epoch + std::time::Duration::from_nanos(nanos);
            match at.checked_duration_since(start) {
                Some(after) => after.as_secs_f64() * 1000.0,
                None => -(start - at).as_secs_f64() * 1000.0,
            }
        })
    }
    /// Records that the display took a frame at `at`, which the render thread waited for.
    pub fn refreshed_at(&self, at: Instant) {
        let nanos =
            u64::try_from(at.saturating_duration_since(self.epoch).as_nanos()).unwrap_or(u64::MAX);
        self.refreshed.store(nanos.max(1), Ordering::Release);
    }
    fn caught_up(&self) -> bool {
        self.finished.load(Ordering::Acquire) >= self.submitted.load(Ordering::Acquire)
    }
}

/// The render thread's state: 0 when the host has none, as in `run_paced`, `run_cycled` and
/// `--headless`; 1 while it renders a frame; 2 once it has rendered every frame handed to it.
#[op2(fast)]
fn op_render_state(state: &mut OpState) -> u8 {
    state
        .borrow::<State>()
        .render
        .as_ref()
        .map_or(0, |render| if render.caught_up() { 2 } else { 1 })
}

/// The latest display refresh the render thread waited for, in ms on the page's clock, or NaN if
/// it has waited for none, as with vsync off or no render thread.
#[op2(fast)]
fn op_refreshed(state: &mut OpState) -> f64 {
    let state = state.borrow::<State>();
    state
        .render
        .as_ref()
        .and_then(|render| render.refreshed(state.start))
        .unwrap_or(f64::NAN)
}

/// Sleeps until `until` ms on the page's clock or, with `render`, until the render thread has
/// caught up, whichever comes first, and returns true. A host with no render thread, as in the
/// unit tests, returns false at once.
#[op2(fast)]
fn op_wait(state: &mut OpState, until: f64, render: bool) -> bool {
    let state = state.borrow_mut::<State>();
    let started = state.frame_times.is_some().then(Instant::now);
    let waited = wait(state, until, render);
    if let Some(started) = started
        && let Some((_, wait)) = &mut state.frame_times
    {
        *wait += started.elapsed();
    }
    waited
}

fn wait(state: &State, until: f64, render: bool) -> bool {
    let Some(progress) = state.render.as_ref() else {
        return false;
    };
    if render {
        // Waits for the render thread to ring when it finishes a frame, as a wait on its result
        // would, or for `alarm` to ring at `until`, rather than polling in sleeps, which wake late
        // on Windows: the game thread then begins the next frame as soon as the render thread is
        // done.
        let fallback = Instant::now() + FRAME_TIMEOUT;
        let deadline = Duration::try_from_secs_f64(until / 1000.0)
            .ok()
            .and_then(|delay| state.start.checked_add(delay))
            .unwrap_or(fallback)
            .min(fallback);
        let mut wake = progress.wake();
        wake.deadline = Some(deadline);
        wake.rung = false;
        progress.signal.notify_all();
        while !progress.caught_up() && !wake.rung && !wake.stopped {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            wake = progress
                .signal
                .wait_timeout(wake, left)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
        wake.deadline = None;
        return deadline != fallback || progress.caught_up();
    }
    let until =
        until.min(state.start.elapsed().as_secs_f64() * 1000.0 + FRAME_TIMEOUT.as_millis() as f64);
    loop {
        let left = until - state.start.elapsed().as_secs_f64() * 1000.0;
        if left <= 0.0 {
            return true;
        }
        // A sleep can overrun by a millisecond or more, which would make a 5 ms interval miss
        // its point, so the last millisecond yields instead.
        if left > 1.0 {
            std::thread::sleep(std::time::Duration::from_secs_f64(
                (left - 1.0).min(0.25) / 1000.0,
            ));
        } else {
            std::thread::yield_now();
        }
    }
}

#[op2(fast)]
fn op_gpu_submit(state: &mut OpState, #[buffer] bytes: &[u8]) -> Result<(), JsErrorBox> {
    let state = state.borrow_mut::<State>();
    if let Some(failure) = &state.gpu_failure {
        return Err(JsErrorBox::generic(failure.error.to_string()));
    }
    if state.commands.is_some() {
        return Err(JsErrorBox::generic(
            "Only one GPU command stream is allowed per frame",
        ));
    }
    let copy = state.gpu_budget.add_stream(bytes).and_then(|()| {
        let mut commands = Vec::new();
        commands
            .try_reserve_exact(bytes.len())
            .map_err(|_| DecodeError::Allocation)?;
        commands.extend_from_slice(bytes);
        Ok(commands)
    });
    match copy {
        Ok(commands) => {
            state.commands = Some(commands);
            Ok(())
        }
        Err(error) => {
            if fatal_gpu_error(error) {
                state.fail_gpu(error);
            }
            Err(JsErrorBox::generic(error.to_string()))
        }
    }
}
/// Moves the stream submitted since the last frame, before its callbacks, ahead of the stream they submit.
#[op2(fast)]
fn op_gpu_carry(state: &mut OpState) {
    let state = state.borrow_mut::<State>();
    state.carried = state.commands.take();
}
#[op2(fast)]
fn op_gpu_submitted(state: &mut OpState) -> bool {
    let state = state.borrow::<State>();
    state.commands.is_some() || state.gpu_failure.is_some()
}

pub fn fatal_gpu_error(error: DecodeError) -> bool {
    matches!(
        error,
        DecodeError::ByteLimit { .. } | DecodeError::RecordLimit { .. } | DecodeError::Allocation
    )
}
/// Never completes, so the runtime always has work pending and does not report an entry module
/// that awaits frames or timers as stalled.
#[op2]
async fn op_host_alive() {
    std::future::pending::<()>().await
}
#[op2]
#[arraybuffer]
fn op_gpu_readback(state: &mut OpState, request: u32) -> Vec<u8> {
    state
        .borrow_mut::<State>()
        .readbacks
        .remove(&request)
        .unwrap_or_default()
}
#[op2(fast)]
fn op_now(state: &mut OpState) -> f64 {
    state.borrow::<State>().start.elapsed().as_secs_f64() * 1000.0
}
#[op2(fast)]
fn op_frame_overlay_times(state: &mut OpState, layout: f64, paint: f64, bridge: f64) {
    if let Some((times, _)) = &mut state.borrow_mut::<State>().frame_times {
        let duration = |ms| Duration::try_from_secs_f64(ms / 1000.0).unwrap_or_default();
        times.layout = duration(layout);
        times.paint = duration(paint);
        times.bridge = duration(bridge);
    }
}
#[op2(fast)]
fn op_log(state: &mut OpState, #[string] message: &str) {
    let state = state.borrow::<State>();
    if let Some(file) = state.log.borrow_mut().as_mut() {
        let _ = writeln!(file, "{message}");
    }
    eprintln!("{message}");
}
const MAX_UNCAUGHT_ERRORS: usize = 64;

#[op2(fast)]
fn op_raf_pending(state: &mut OpState, pending: bool) {
    state.borrow_mut::<State>().raf_pending = pending;
}
#[op2(fast)]
fn op_uncaught_error(state: &mut OpState, #[string] message: &str) {
    let errors = &mut state.borrow_mut::<State>().uncaught_errors;
    if errors.len() < MAX_UNCAUGHT_ERRORS {
        errors.push(message.to_owned());
    }
}
extension!(
    host_ext,
    ops = [
        op_gpu_submit,
        op_gpu_carry,
        op_gpu_submitted,
        op_render_state,
        op_refreshed,
        op_wait,
        op_host_alive,
        op_gpu_readback,
        op_now,
        op_frame_overlay_times,
        op_log,
        op_navigate,
        op_navigation_data,
        op_raf_pending,
        op_uncaught_error
    ]
);

/// The entry module's evaluation, which frames keep polling while its top level awaits.
type Evaluation = Pin<Box<dyn Future<Output = Result<(), deno_core::error::CoreError>>>>;
pub struct Game<'a> {
    alarm: Option<TimerAlarm>,
    evaluation: Option<Evaluation>,
    js: JsRuntime,
    runtime: &'a tokio::runtime::Runtime,
    window: WindowState,
    generation: u64,
}

struct WindowState {
    content_root: ContentRoot,
    log: Log,
    frame_stats: bool,
    overlay_counter: overlay::OverlayCounter,
    storage: Option<Rc<platform::storage::Store>>,
    cookies: Option<Rc<platform::storage::Store>>,
    scene: Option<String>,
    size: (u32, u32),
    ratio: f64,
    screen: (u32, u32),
    recording: Rc<Recording>,
    limits: Option<wgpu::Limits>,
    features: Option<wgpu::Features>,
    gpu_frame_limits: FrameLimits,
    display_interval: Option<f64>,
    frame_pacing: Option<f64>,
    display_paces: bool,
    render: Option<Arc<RenderProgress>>,
}
/// What the page's platform shims start from: `location.hash`, the `localStorage` file, the window's device
/// pixel ratio and the screen size in CSS pixels. A page with no storage file keeps `localStorage` in memory.
pub struct Page {
    pub content_root: Option<PathBuf>,
    pub hash: String,
    pub storage: Option<PathBuf>,
    pub ratio: f64,
    pub screen: (u32, u32),
    pub gpu_frame_limits: FrameLimits,
    pub frame_stats: bool,
    pub audio: threejsc_host::audio::Options,
}
impl Default for Page {
    fn default() -> Self {
        Self {
            content_root: None,
            hash: String::new(),
            storage: None,
            ratio: 1.0,
            screen: (1920, 1080),
            gpu_frame_limits: FrameLimits::default(),
            frame_stats: false,
            // Tests render audio with no device, so they never play through the machine's speakers.
            audio: threejsc_host::audio::Options {
                device: Some("none".into()),
                csv: std::env::temp_dir().join("threejsc-test-audio.csv"),
                ..Default::default()
            },
        }
    }
}
impl<'a> Game<'a> {
    #[cfg(test)]
    pub fn new(
        entry: &str,
        log: Log,
        runtime: &'a tokio::runtime::Runtime,
        scene: Option<&str>,
        size: (u32, u32),
        adapter: Option<(&wgpu::Limits, wgpu::Features)>,
    ) -> Result<Self> {
        let page = Page {
            content_root: Some(PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))),
            ..Page::default()
        };
        Self::open(entry, log, runtime, scene, size, adapter, &page)
    }
    /// Starts `entry` in a window of `width` by `height` CSS pixels.
    pub fn open(
        entry: &str,
        log: Log,
        runtime: &'a tokio::runtime::Runtime,
        scene: Option<&str>,
        size: (u32, u32),
        adapter: Option<(&wgpu::Limits, wgpu::Features)>,
        page: &Page,
    ) -> Result<Self> {
        let source = deno_core::resolve_path(entry, &std::env::current_dir()?)?;
        let path = source
            .to_file_path()
            .map_err(|()| anyhow::anyhow!("Invalid entry module path: {entry}"))?;
        let dir = page
            .content_root
            .as_deref()
            .or_else(|| path.parent())
            .context("entry module has no containing directory")?;
        let content_root = ContentRoot::new(dir)
            .with_context(|| format!("Invalid content root {}", dir.display()))?;
        content_root
            .check(&path)
            .with_context(|| format!("Cannot load entry module {entry}"))?;
        let mut audio = page.audio.clone();
        let audio_log = Rc::clone(&log);
        audio.log = Some(Rc::new(move |message: String| {
            if let Some(file) = audio_log.borrow_mut().as_mut() {
                let _ = writeln!(file, "{message}");
            }
            eprintln!("{message}");
        }));
        let mut window = WindowState {
            content_root,
            frame_stats: page.frame_stats,
            overlay_counter: overlay::OverlayCounter::default(),
            log,
            storage: None,
            cookies: None,
            scene: scene.map(str::to_owned),
            size,
            ratio: page.ratio,
            screen: page.screen,
            recording: Rc::new(Recording::new(audio)),
            limits: adapter.map(|(limits, _)| limits.clone()),
            features: adapter.map(|(_, features)| features),
            gpu_frame_limits: page.gpu_frame_limits,
            display_interval: None,
            frame_pacing: None,
            display_paces: true,
            render: None,
        };
        let mut storage = Vec::new();
        let mut cookies = serde_json::json!([]);
        if let Some(path) = &page.storage {
            let cookies_path = platform::storage::cookies_path(path)?;
            let logger = |log: &Log| -> Result<_> {
                let file = log
                    .borrow()
                    .as_ref()
                    .map(File::try_clone)
                    .transpose()?
                    .map(Mutex::new);
                Ok(move |message: String| {
                    if let Some(file) = &file {
                        let _ =
                            writeln!(file.lock().expect("the log is not poisoned"), "{message}");
                    }
                    eprintln!("{message}");
                })
            };
            let (store, entries) =
                platform::storage::Store::open(path.clone(), logger(&window.log)?)?;
            window.storage = Some(Rc::new(store));
            storage = entries.into_iter().collect();
            let (store, entries) =
                platform::storage::Store::open(cookies_path, logger(&window.log)?)?;
            window.cookies = Some(Rc::new(store));
            if let Some(saved) = entries.get("cookies") {
                cookies = serde_json::from_str(saved).unwrap_or(cookies);
            }
        }
        let mut href = source.clone();
        href.set_fragment((!page.hash.is_empty()).then_some(page.hash.trim_start_matches('#')));
        let (js, evaluation) =
            Self::start_document(runtime, &window, &source, &href, storage, cookies, None)?;
        let mut game = Self {
            alarm: None,
            js,
            runtime,
            evaluation: Some(evaluation),
            window,
            generation: 0,
        };
        game.tick().context("load entry module")?;
        Ok(game)
    }

    fn start_document(
        runtime: &tokio::runtime::Runtime,
        window: &WindowState,
        source: &ModuleSpecifier,
        href: &ModuleSpecifier,
        storage: Vec<(String, String)>,
        cookies: serde_json::Value,
        navigation: Option<NavigationData>,
    ) -> Result<(JsRuntime, Evaluation)> {
        let _entered = runtime.enter();
        let loader = Rc::new(platform::Loader::new(window.content_root.clone()));
        let mut js = JsRuntime::try_new(RuntimeOptions {
            module_loader: Some(loader.clone()),
            extensions: vec![
                host_ext::init(),
                clear_ext::init(),
                platform::extension::init(),
                threejsc_host::audio::extension::init(),
                canvas2d::extension::init(),
                overlay::extension::init(),
                web_worker::main_ext::init(),
            ],
            ..Default::default()
        })
        .context("initialize the JavaScript runtime")?;
        js.op_state().borrow_mut().put(window.content_root.clone());
        if let Some(store) = &window.storage {
            js.op_state().borrow_mut().put(Rc::clone(store));
        }
        if let Some(store) = &window.cookies {
            js.op_state()
                .borrow_mut()
                .put(platform::Cookies(Rc::clone(store)));
        }
        if let Some(navigation) = navigation {
            js.op_state().borrow_mut().put(navigation);
        }
        js.op_state()
            .borrow_mut()
            .put(Audio::with_recording(Rc::clone(&window.recording)));
        js.op_state()
            .borrow_mut()
            .put(window.overlay_counter.clone());
        js.op_state().borrow_mut().put(State {
            commands: None,
            carried: None,
            gpu_budget: FrameBudget::new(window.gpu_frame_limits),
            gpu_failure: None,
            readbacks: HashMap::new(),
            start: Instant::now(),
            log: Rc::clone(&window.log),
            frame_times: None,
            render: window.render.clone(),
            navigation: None,
            raf_pending: false,
            uncaught_errors: Vec::new(),
        });
        js.op_state()
            .borrow_mut()
            .put(web_worker::Workers::default());
        js.execute_script("host:frame-callbacks", FRAME_CALLBACKS)?;
        js.execute_script("host:bootstrap", include_str!("bootstrap.js"))?;
        let scene = serde_json::to_string(&window.scene)?;
        // NativeBackend checks a device's requested limits and features against the adapter's, as requestDevice()
        // does.
        let limits = serde_json::to_string(&window.limits)?;
        let features = serde_json::to_string(&window.features.map(threejsc_gpu::webgpu_features))?;
        let (width, height) = window.size;
        let content_root = ModuleSpecifier::from_directory_path(window.content_root.directory())
            .map_err(|()| anyhow::anyhow!("Invalid content root URL"))?;
        let config = serde_json::json!({
            "href": href.as_str(),
            "contentRoot": content_root.as_str(),
            "storage": storage,
            "cookies": cookies,
            "ratio": window.ratio,
            "screen": [window.screen.0, window.screen.1],
            "frameStats": window.frame_stats,
            "cores": std::thread::available_parallelism().map_or(4, std::num::NonZero::get),
        });
        js.execute_script(
            "host:scene",
            format!(
                "globalThis.__sceneName = {scene}; globalThis.__gpuAdapterLimits = {limits}; globalThis.__gpuAdapterFeatures = {features}; globalThis.innerWidth = {width}; globalThis.innerHeight = {height}; globalThis.__hostConfig = {config};"
            ),
        )?;
        for (property, value) in [
            (
                "__framePacing",
                window.frame_pacing.map(|value| value.to_string()),
            ),
            (
                "__displayInterval",
                window.display_interval.map(|value| value.to_string()),
            ),
            ("__displayPaces", Some(window.display_paces.to_string())),
        ] {
            if let Some(value) = value {
                js.execute_script("host:window", format!("globalThis.{property} = {value};"))?;
            }
        }
        runtime
            .block_on(async {
                let id = js
                    .load_side_es_module(&ModuleSpecifier::parse(platform::ENTRY)?)
                    .await?;
                let evaluation = js.mod_evaluate(id);
                js.with_event_loop_future(Box::pin(evaluation), Default::default())
                    .await?;
                Ok::<_, anyhow::Error>(())
            })
            .context("install the platform shims")?;
        // As in a browser, frames and timers run while the module's top level awaits.
        let evaluation = runtime
            .block_on(async {
                let path = source
                    .to_file_path()
                    .map_err(|()| anyhow::anyhow!("Invalid entry module URL: {source}"))?;
                let id = if path.extension().is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
                }) {
                    let checked = window.content_root.check(&path)?;
                    let html = std::fs::read_to_string(&checked)
                        .with_context(|| format!("read HTML entry {}", checked.display()))?;
                    let markup = serde_json::to_string(html.trim_start_matches('\u{feff}'))?;
                    js.op_state().borrow_mut().put(platform::HtmlEntry {
                        source: source.clone(),
                        loader,
                    });
                    let code = format!(
                        "import {{ loadHtml }} from '{}'; await loadHtml({markup}, import.meta.url);",
                        platform::ENTRY
                    );
                    js.load_main_es_module_from_code(source, code).await?
                } else {
                    js.load_main_es_module(source).await?
                };
                let evaluation = js.mod_evaluate(id);
                js.execute_script(
                    "host:navigation",
                    "if (globalThis.__hostNavigationPopState) { setTimeout(globalThis.__hostNavigationPopState, 0); delete globalThis.__hostNavigationPopState; }",
                )?;
                Ok::<_, anyhow::Error>(evaluation)
            })
            .context("load entry module")?;
        Ok((js, Box::pin(evaluation)))
    }
    /// Tells the page's frames whether the display paces them, as with vsync on.
    pub fn set_display_paces(&mut self, on: bool) -> Result<()> {
        self.js
            .execute_script("host:paces", format!("globalThis.__displayPaces = {on};"))?;
        self.window.display_paces = on;
        Ok(())
    }
    /// Starts each frame no sooner than `ms` after the frame before began its callbacks, as on a
    /// display of that interval, for testing a slower display than the one at hand.
    pub fn set_frame_pacing(&mut self, ms: f64) -> Result<()> {
        self.js
            .execute_script("host:pacing", format!("globalThis.__framePacing = {ms};"))?;
        self.window.frame_pacing = Some(ms);
        Ok(())
    }
    /// Lets the frame's turn of timers end once the render thread has caught up with `render`.
    pub fn set_render_progress(&mut self, render: Arc<RenderProgress>) -> Result<()> {
        if let Some(mut alarm) = self.alarm.take() {
            alarm.close()?;
        }
        self.alarm = Some(TimerAlarm::start(render.clone())?);
        self.window.render = Some(render.clone());
        self.js.op_state().borrow_mut().borrow_mut::<State>().render = Some(render);
        Ok(())
    }
    /// Sets the display's refresh interval in ms, which ends a frame's turn of timers when no
    /// frame is rendering. An interval outside 24 to 360 Hz is clamped to that range, and one that
    /// is not a positive number, such as a display that reports no rate, gives 60 Hz.
    pub fn set_display_interval(&mut self, ms: f64) -> Result<()> {
        let ms = if ms.is_finite() && ms > 0.0 {
            ms.clamp(1000.0 / 360.0, 1000.0 / 24.0)
        } else {
            1000.0 / 60.0
        };
        self.js.execute_script(
            "host:display",
            format!("globalThis.__displayInterval = {ms};"),
        )?;
        self.window.display_interval = Some(ms);
        Ok(())
    }
    pub fn event(&mut self, event: &serde_json::Value) -> Result<()> {
        self.check_gpu_failure()?;
        let result = self
            .js
            .execute_script("host:event", format!("__hostDispatch({event})"));
        self.check_gpu_failure()?;
        result?;
        if event["type"] == "resize" {
            if let (Some(width), Some(height)) = (
                event["width"].as_u64().and_then(|n| u32::try_from(n).ok()),
                event["height"].as_u64().and_then(|n| u32::try_from(n).ok()),
            ) {
                self.window.size = (width, height);
            }
            if let Some(ratio) = event["ratio"].as_f64() {
                self.window.ratio = ratio;
            }
        }
        self.tick()
    }
    /// Dispatches a frame's GPU responses. A readback's bytes stay in the host until the
    /// `gpu-response` dispatch fetches them, so they cross into JavaScript as one ArrayBuffer.
    pub fn gpu_responses(
        &mut self,
        responses: Vec<serde_json::Value>,
        readbacks: HashMap<u32, Vec<u8>>,
    ) -> Result<()> {
        self.js
            .op_state()
            .borrow_mut()
            .borrow_mut::<State>()
            .readbacks = readbacks;
        self.event(&serde_json::json!({"type": "gpu-response", "responses": responses}))
    }
    /// When the page's clock, `performance.now()`, reads 0.
    pub fn clock_origin(&mut self) -> Instant {
        self.js.op_state().borrow().borrow::<State>().start
    }
    pub fn condition(&mut self, expression: &str) -> Result<bool> {
        let result = self
            .js
            .execute_script("host:condition", format!("Boolean(({expression}))"))?;
        Ok(result.open(self.js.v8_isolate()).is_true())
    }
    pub fn frame(&mut self) -> Result<[f64; 4]> {
        self.check_gpu_failure()?;
        self.navigate()?;
        self.check_gpu_failure()?;
        let started = self.window.frame_stats.then(|| {
            self.js
                .op_state()
                .borrow_mut()
                .borrow_mut::<State>()
                .frame_times = Some((GameTimes::default(), Duration::ZERO));
            Instant::now()
        });
        let result = self.js.execute_script("host:frame", "__hostFrame()");
        self.check_gpu_failure()?;
        result?;
        self.tick()?;
        if let Some(started) = started
            && let Some((times, wait)) = &mut self
                .js
                .op_state()
                .borrow_mut()
                .borrow_mut::<State>()
                .frame_times
        {
            times.js = started
                .elapsed()
                .saturating_sub(*wait + times.layout + times.paint + times.bridge);
            *wait = Duration::ZERO;
        }
        Ok(self.clear_color())
    }
    pub fn take_frame_times(&mut self) -> Option<GameTimes> {
        if !self.window.frame_stats {
            return None;
        }
        self.js
            .op_state()
            .borrow_mut()
            .borrow_mut::<State>()
            .frame_times
            .take()
            .map(|(times, _)| times)
    }
    pub fn take_overlay(&mut self) -> Option<overlay::OverlayFrame> {
        overlay::current(&self.js.op_state().borrow())
    }
    pub fn overlay_counter(&self) -> overlay::OverlayCounter {
        self.js
            .op_state()
            .borrow()
            .borrow::<overlay::OverlayCounter>()
            .clone()
    }
    pub fn prepare_overlay_capture(&mut self, timeout: Duration) -> Result<()> {
        let deadline = Instant::now() + timeout;
        loop {
            let wait = self
                .js
                .execute_script("host:overlay-images", "__hostWaitForOverlayImages()")?;
            if wait.open(self.js.v8_isolate()).is_null() {
                return Ok(());
            }
            let resolved = self.js.resolve(wait);
            let elapsed = self.runtime.block_on(async {
                match tokio::time::timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    self.js
                        .with_event_loop_promise(Box::pin(resolved), Default::default()),
                )
                .await
                {
                    Ok(result) => {
                        result?;
                        Ok::<_, anyhow::Error>(false)
                    }
                    Err(_) => Ok(true),
                }
            })?;
            let _ = self.take_overlay();
            self.js
                .execute_script("host:paint-overlay", "__hostPaintOverlay()")?;
            if elapsed || Instant::now() >= deadline {
                return Ok(());
            }
        }
    }
    fn clear_color(&self) -> [f64; 4] {
        self.js.op_state().borrow().borrow::<ClearColor>().rgba()
    }
    /// Whether the entry module's top level has finished.
    pub fn evaluated(&self) -> bool {
        self.evaluation.is_none()
            && self
                .js
                .op_state()
                .borrow()
                .borrow::<State>()
                .navigation
                .is_none()
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn raf_pending(&self) -> bool {
        self.js.op_state().borrow().borrow::<State>().raf_pending
    }
    pub fn take_uncaught_errors(&mut self) -> Vec<String> {
        std::mem::take(
            &mut self
                .js
                .op_state()
                .borrow_mut()
                .borrow_mut::<State>()
                .uncaught_errors,
        )
    }
    /// Runs timers as they fall due until the render thread has caught up. The host calls it
    /// after it takes a frame's commands and before it hands the frame to the render thread.
    pub fn idle(&mut self, timeout: Duration) -> Result<()> {
        self.check_gpu_failure()?;
        let started = self.window.frame_stats.then(Instant::now);
        let result = self.js.execute_script(
            "host:idle",
            format!("__hostIdle({})", timeout.as_secs_f64() * 1_000.0),
        );
        self.check_gpu_failure()?;
        result?;
        self.tick()?;
        if let Some(started) = started
            && let Some((times, wait)) = &mut self
                .js
                .op_state()
                .borrow_mut()
                .borrow_mut::<State>()
                .frame_times
        {
            times.js += started.elapsed().saturating_sub(*wait);
        }
        Ok(())
    }

    pub fn close(mut self) -> Result<()> {
        let alarm = self.alarm.take().map_or(Ok(()), |mut alarm| alarm.close());
        let workers = self.shutdown_workers();
        let audio = self
            .js
            .op_state()
            .borrow_mut()
            .borrow_mut::<Audio>()
            .close()
            .context("close the document's audio output");
        let recording = self
            .window
            .recording
            .close()
            .context("close the audio recording");
        let storage = self
            .window
            .storage
            .as_deref()
            .map_or(Ok(()), platform::storage::Store::close);
        let cookies = self
            .window
            .cookies
            .as_deref()
            .map_or(Ok(()), platform::storage::Store::close);
        alarm
            .and(workers)
            .and(audio)
            .and(recording)
            .and(storage)
            .and(cookies)
    }
    /// The streams the page submitted for this frame, in the order it submitted them.
    pub fn take_commands(&mut self) -> Vec<Vec<u8>> {
        let state = self.js.op_state();
        let mut state = state.borrow_mut();
        let state = state.borrow_mut::<State>();
        state.gpu_budget.reset();
        state
            .carried
            .take()
            .into_iter()
            .chain(state.commands.take())
            .collect()
    }
    pub fn fail_gpu(&mut self, error: DecodeError) -> Result<()> {
        self.js
            .op_state()
            .borrow_mut()
            .borrow_mut::<State>()
            .fail_gpu(error);
        self.check_gpu_failure()
    }
    fn check_gpu_failure(&mut self) -> Result<()> {
        let (error, notify) = {
            let state = self.js.op_state();
            let mut state = state.borrow_mut();
            let Some(failure) = &mut state.borrow_mut::<State>().gpu_failure else {
                return Ok(());
            };
            (
                failure.error,
                !std::mem::replace(&mut failure.notified, true),
            )
        };
        if notify {
            let message = serde_json::json!(error.to_string());
            let _ = self.js.execute_script(
                "host:gpu-failed",
                format!("globalThis.__gpuFrameFailed?.(new Error({message})); Deno.core.ops.op_run_microtasks();"),
            );
        }
        Err(error.into())
    }
    fn navigate(&mut self) -> Result<()> {
        let pending = self
            .js
            .op_state()
            .borrow_mut()
            .borrow_mut::<State>()
            .navigation
            .take();
        let Some(Navigation { source, href, data }) = pending else {
            return Ok(());
        };
        let destination = self.navigation_storage().and_then(|storage| {
            Self::start_document(
                self.runtime,
                &self.window,
                &source,
                &href,
                Vec::new(),
                serde_json::json!([]),
                Some(NavigationData {
                    history: data.into(),
                    storage,
                }),
            )
        });
        match destination {
            Ok((mut js, evaluation)) => {
                let carried_errors = self.take_uncaught_errors();
                // Both runtimes are on this thread. Leave the new isolate with no open scopes
                // so the old one is current while dropping it; then reenter the new one.
                unsafe { js.v8_isolate().exit() };
                self.evaluation = None;
                let shutdown = self.shutdown_workers();
                drop(std::mem::replace(&mut self.js, js));
                unsafe { self.js.v8_isolate().enter() };
                self.js
                    .op_state()
                    .borrow_mut()
                    .borrow_mut::<State>()
                    .uncaught_errors
                    .extend(carried_errors);
                self.evaluation = Some(evaluation);
                self.generation += 1;
                shutdown?;
            }
            Err(error) => {
                let message = format!("Navigation to {href} failed: {error:#}");
                if let Some(file) = self.window.log.borrow_mut().as_mut() {
                    let _ = writeln!(file, "{message}");
                }
                eprintln!("{message}");
                let op_state = self.js.op_state();
                let mut op_state = op_state.borrow_mut();
                let errors = &mut op_state.borrow_mut::<State>().uncaught_errors;
                if errors.len() < MAX_UNCAUGHT_ERRORS {
                    errors.push(message);
                }
            }
        }
        Ok(())
    }
    fn navigation_storage(&mut self) -> Result<ToJsBuffer> {
        let data = self
            .js
            .execute_script("host:navigation-storage", "__hostNavigationStorage()")?;
        deno_core::scope!(scope, &mut self.js);
        let data = v8::Local::new(scope, data);
        let storage: JsBuffer = serde_v8::from_v8(scope, data)?;
        Ok(storage.to_vec().into())
    }
    fn tick(&mut self) -> Result<()> {
        self.check_gpu_failure()?;
        let result = self.runtime.block_on(async {
            tokio::task::yield_now().await;
            std::future::poll_fn(|cx| {
                if let std::task::Poll::Ready(Err(error)) =
                    self.js.poll_event_loop(cx, Default::default())
                {
                    return std::task::Poll::Ready(Err(anyhow::Error::from(error)));
                }
                // An entry module whose evaluation fails ends the host, as a module that fails to
                // load does.
                if let Some(evaluation) = &mut self.evaluation
                    && let std::task::Poll::Ready(result) = evaluation.as_mut().poll(cx)
                {
                    self.evaluation = None;
                    return std::task::Poll::Ready(result.context("evaluate entry module"));
                }
                std::task::Poll::Ready(Ok(()))
            })
            .await
        });
        self.check_gpu_failure()?;
        result
    }
    fn shutdown_workers(&mut self) -> Result<()> {
        self.js
            .op_state()
            .borrow_mut()
            .borrow_mut::<web_worker::Workers>()
            .shutdown()
    }
}

impl Drop for Game<'_> {
    fn drop(&mut self) {
        if let Err(error) = self.shutdown_workers() {
            eprintln!("{error:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_alarm_joins_while_render_progress_is_still_owned() -> Result<()> {
        let progress = Arc::new(RenderProgress::default());
        let mut alarm = TimerAlarm::start(progress.clone())?;
        progress.wake().deadline = Some(Instant::now() + Duration::from_secs(60));
        progress.signal.notify_all();
        alarm.close()?;
        assert!(progress.wake().stopped);
        assert_eq!(Arc::strong_count(&progress), 2);
        Ok(())
    }

    /// Held by each test that measures frame and timer timing, so those tests busy-wait one at a
    /// time rather than starving each other of the CPU.
    static TIMING: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn timing() -> std::sync::MutexGuard<'static, ()> {
        TIMING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[test]
    fn promise_jobs_run_after_frames_and_events() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-jobs-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/jobs.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;

        game.frame()?;
        assert_eq!(game.frame()?, [0.0, 1.0, 0.0, 1.0]);
        game.event(&serde_json::json!({"type": "keydown"}))?;
        assert_eq!(game.clear_color(), [1.0, 0.0, 0.0, 1.0]);
        game.event(&serde_json::json!({"type": "keyup"}))?;
        assert_eq!(game.clear_color(), [0.0, 0.0, 1.0, 1.0]);
        game.event(&serde_json::json!({"type": "asyncop"}))?;
        let mut color = [0.0; 4];
        for _ in 0..4 {
            color = game.frame()?;
        }
        assert_eq!(color, [1.0, 1.0, 0.0, 1.0]);
        Ok(())
    }

    #[test]
    fn dom_overlay_rasterizes_a_hud_and_dispatches_host_clicks() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let log = Rc::new(RefCell::new(None));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay.js");
        let mut game = Game::new(entry, log, &runtime, None, (96, 72), None)?;
        let started = Instant::now();
        while !game.evaluated() {
            game.frame()?;
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "overlay fixture did not load"
            );
        }
        game.frame()?;
        let overlay = game.take_overlay().context("no HUD pixels")?;
        assert_eq!(overlay.dimensions(), (96, 72));
        let pixel = |x: usize, y: usize| {
            let start = (y * 96 + x) * 4;
            overlay.premultiplied_rgba()[start..start + 4].to_vec()
        };
        assert_eq!(pixel(7, 10), [0, 0, 0, 0]);
        assert_eq!(pixel(8, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(12, 12), [32, 64, 96, 255]);
        assert_eq!(pixel(15, 15), [0, 128, 0, 255]);
        assert_eq!(pixel(41, 15), [32, 64, 96, 255]);
        assert_eq!(pixel(67, 15), [0, 0, 255, 255]);
        assert_eq!(pixel(75, 44), [255, 255, 0, 255]);
        assert_eq!(pixel(90, 61), [128, 0, 0, 128]);
        assert!(
            (14..30).any(|y| (44..66).any(|x| pixel(x, y)[0] > 150)),
            "HUD text was not rasterized"
        );

        for (x, y) in [(46, 18), (2, 2)] {
            for kind in ["pointerdown", "pointerup"] {
                game.event(
                    &serde_json::json!({"type": kind, "clientX": x, "clientY": y, "button": 0}),
                )?;
            }
        }
        assert!(game.condition("overlayClicks.join(',') === 'button:2:true,canvas'")?);
        game.event(&serde_json::json!({"type": "resize", "width": 96, "height": 72, "ratio": 2}))?;
        game.frame()?;
        assert_eq!(
            game.take_overlay()
                .context("no HiDPI HUD pixels")?
                .dimensions(),
            (192, 144)
        );
        game.event(&serde_json::json!({"type": "hide-hud"}))?;
        game.frame()?;
        assert!(
            game.take_overlay().is_none(),
            "removed HUD must not leave stale pixels"
        );
        Ok(())
    }

    fn finish_entry(game: &mut Game<'_>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !game.evaluated() {
            anyhow::ensure!(Instant::now() < deadline, "HTML entry fixture did not load");
            game.frame()?;
            std::thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    #[test]
    fn a_timers_overlay_change_waits_for_the_next_frame() -> Result<()> {
        // The idle wait before the handover runs timers that fall due while the render thread draws
        // the frame before. A timer's DOM change must not join the overlay of the frame whose
        // callbacks have already run; it belongs to the next frame, with the commands it records.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let log = Rc::new(RefCell::new(None));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/overlay-timer.js");
        let mut game = Game::new(entry, log, &runtime, None, (32, 32), None)?;
        finish_entry(&mut game)?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let red = [255, 0, 0, 255];
        loop {
            game.frame()?;
            let overlay = game.take_overlay().context("no HUD pixels")?;
            if overlay.premultiplied_rgba()[..4] == red {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "the frame never painted the panel red"
            );
        }
        game.idle(Duration::from_millis(20))?;
        assert_eq!(
            &game
                .take_overlay()
                .context("no HUD pixels")?
                .premultiplied_rgba()[..4],
            &red,
            "a timer's DOM change joined the overlay of the frame whose callbacks had already run"
        );
        game.frame()?;
        assert_eq!(
            &game
                .take_overlay()
                .context("no HUD pixels")?
                .premultiplied_rgba()[..4],
            &[0, 128, 0, 255],
            "the timer's change should paint in the next frame"
        );
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn dom_overlay_paints_responsive_grid_and_system_font_text() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay-menu.html");
        let mut game = Game::new(
            entry,
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (240, 120),
            None,
        )?;
        finish_entry(&mut game)?;
        game.frame()?;
        let overlay = game.take_overlay().context("no menu pixels")?;
        let pixel = |x: usize, y: usize| {
            let i = (y * 240 + x) * 4;
            overlay.premultiplied_rgba()[i..i + 4].to_vec()
        };
        assert_eq!(pixel(128, 12), [16, 32, 48, 255]);
        assert_eq!(pixel(130, 12), [0, 0, 0, 0]);
        assert_eq!(pixel(20, 50), [255, 0, 0, 255]);
        assert_eq!(pixel(70, 50), [16, 32, 48, 255]);
        assert_eq!(pixel(75, 50), [0, 128, 0, 255]);
        assert_eq!(pixel(20, 67), [16, 32, 48, 255]);
        assert!(
            (18..42).any(|y| (50..90).any(|x| pixel(x, y)[1] > 160)),
            "expected styled system-font text pixels above the grid"
        );
        assert!((18..42).all(|y| (18..45).all(|x| pixel(x, y)[1] < 160)));
        Ok(())
    }

    fn overlay_pixels(game: &mut Game<'_>) -> Result<Vec<u8>> {
        game.frame()?;
        let overlay = game.take_overlay().context("the HUD painted no overlay")?;
        Ok(overlay.premultiplied_rgba().into_owned())
    }

    // Repaints the HUD in full through a resize away and back and requires `patch`, the pixels of the
    // frame before it, to equal that repaint. Returns what that frame submitted, as full and patched frame
    // counts. A frame submitted in full equals the repaint by construction, so a caller that needs a patch
    // must check the counts it gets back.
    fn assert_matches_full_repaint(
        game: &mut Game<'_>,
        patch: &[u8],
        width: u32,
        height: u32,
        step: usize,
    ) -> Result<[u64; 2]> {
        let submitted = game.overlay_counter().take();
        let size = width as usize * height as usize * 4;
        // A resize away and back repaints in full at the old size, which is a full repaint of the same
        // document.
        game.event(&serde_json::json!({"type": "resize", "width": width, "height": height + 1}))?;
        overlay_pixels(game)?;
        game.event(&serde_json::json!({"type": "resize", "width": width, "height": height}))?;
        let full = overlay_pixels(game)?;
        anyhow::ensure!(full.len() == size, "overlay is {} bytes", full.len());
        fn pixel(pixels: &[u8], at: usize) -> &[u8] {
            &pixels[at * 4..at * 4 + 4]
        }
        let differing = (0..size / 4)
            .filter(|at| pixel(patch, *at) != pixel(&full, *at))
            .map(|at| {
                (
                    at % width as usize,
                    at / width as usize,
                    pixel(patch, at).to_vec(),
                    pixel(&full, at).to_vec(),
                )
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(
            differing.is_empty(),
            "step {step}: {} pixels differ from a full repaint; each is x, y, patched, full: {:?}",
            differing.len(),
            &differing[..differing.len().min(8)]
        );
        game.overlay_counter().take();
        Ok(submitted)
    }

    #[test]
    fn dom_overlay_patches_match_a_full_repaint_of_the_same_hud() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay-patch.js");
        let mut game = Game::new(
            entry,
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (320, 200),
            None,
        )?;
        finish_entry(&mut game)?;
        overlay_pixels(&mut game)?;
        game.overlay_counter().take();
        let mut full = Vec::new();
        for step in 0..36 {
            game.event(&serde_json::json!({"type": "patch", "step": step}))?;
            let patch = overlay_pixels(&mut game)?;
            let submitted = assert_matches_full_repaint(&mut game, &patch, 320, 200, step)?;
            if submitted[0] > 0 {
                full.push(step);
            }
        }
        // Each mutation is a patch, except the two that change a `z-index`. Those mark every later item
        // as changed, so their changed area is past the share that repaints in full.
        anyhow::ensure!(full == [20, 22], "steps that repainted in full: {full:?}");
        // Patches fold into a new full image once they outgrow half of it, so a long run of them
        // crosses that fold.
        for step in 0..400 {
            game.event(&serde_json::json!({"type": "patch", "step": step}))?;
            let patch = overlay_pixels(&mut game)?;
            if step % 64 == 63 || step == 399 {
                assert_matches_full_repaint(&mut game, &patch, 320, 200, step)?;
            }
        }
        Ok(())
    }

    #[test]
    fn dom_overlay_scroll_clipped_gradient_and_image_match_a_full_repaint() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/dom-overlay-scroll-patch.js"
        );
        let mut game = Game::new(
            entry,
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (200, 120),
            None,
        )?;
        finish_entry(&mut game)?;
        game.prepare_overlay_capture(Duration::from_secs(10))?;
        overlay_pixels(&mut game)?;
        game.overlay_counter().take();
        // The indicator behind each scrollport changes colour, so the dirty rectangle crosses the
        // scrollport's fractional edge and only partly covers the scroll-clipped item. A patch must leave
        // that item's pixels a full repaint would, edges included.
        for step in 0..8 {
            game.event(&serde_json::json!({"type": "patch", "step": step}))?;
            let patch = overlay_pixels(&mut game)?;
            let submitted = assert_matches_full_repaint(&mut game, &patch, 200, 120, step)?;
            anyhow::ensure!(
                submitted == [0, 1],
                "step {step}: the HUD frame was submitted as {submitted:?} (full, patched)"
            );
        }
        Ok(())
    }

    #[test]
    fn dom_overlay_patches_through_a_declared_transition_and_a_scripted_animation() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/dom-overlay-animation.js"
        );
        let mut game = Game::new(
            entry,
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (320, 200),
            None,
        )?;
        finish_entry(&mut game)?;
        overlay_pixels(&mut game)?;
        game.overlay_counter().take();
        // A class change is where a browser starts the declared 120 ms transition. The timer keeps
        // changing while that transition would run and after it would end, and every frame must match a
        // full repaint.
        let started = Instant::now();
        for step in 0..=40 {
            if step > 0 {
                std::thread::sleep(Duration::from_millis(7));
                game.event(&serde_json::json!({"type": "tick", "step": step}))?;
            } else {
                game.event(&serde_json::json!({"type": "start"}))?;
            }
            let patch = overlay_pixels(&mut game)?;
            let submitted = assert_matches_full_repaint(&mut game, &patch, 320, 200, step)?;
            anyhow::ensure!(
                submitted == [0, 1],
                "step {step}: the HUD frame was submitted as {submitted:?} (full, patched)"
            );
        }
        anyhow::ensure!(
            started.elapsed() >= Duration::from_millis(240),
            "the frames took {} ms, so they did not run past the declared 120 ms transition",
            started.elapsed().as_millis()
        );
        // A script then moves the lamp on 30 animation frames. The first frame after the event that starts
        // it runs the first callback, so frames 0 to 29 are patches. Once the script stops, no frame submits
        // an overlay, although the lamp still declares an infinite animation.
        game.event(&serde_json::json!({"type": "animate"}))?;
        let mut submitted = Vec::new();
        for _ in 0..60 {
            overlay_pixels(&mut game)?;
            submitted.push(game.overlay_counter().take());
        }
        anyhow::ensure!(
            submitted.iter().all(|frames| frames[0] == 0),
            "a frame repainted in full: {submitted:?}"
        );
        let patched: Vec<usize> = submitted
            .iter()
            .enumerate()
            .filter(|(_, frames)| **frames == [0, 1])
            .map(|(index, _)| index)
            .collect();
        anyhow::ensure!(
            patched == (0..30).collect::<Vec<_>>(),
            "the lamp's 30 moving frames must be the first 30 patches; full, patched per frame: {submitted:?}"
        );
        Ok(())
    }

    #[test]
    fn html_entry_and_inline_styles_paint_identical_overlays() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let paint_and_click = |entry: &str, html: bool| -> Result<_> {
            let mut game = Game::new(
                entry,
                Rc::new(RefCell::new(None)),
                &runtime,
                None,
                (96, 72),
                None,
            )?;
            finish_entry(&mut game)?;
            game.frame()?;
            let overlay = game.take_overlay().context("no HUD pixels")?;
            if html {
                assert!(game.condition(
                    "location.href === document.URL && location.pathname.endsWith('/dom-overlay.html') &&
                      document.documentElement.getAttribute('lang') === 'en' &&
                      document.head.getAttribute('data-test') === 'overlay' &&
                      document.body.getAttribute('data-test') === 'hud' &&
                      document.title === 'Overlay & HTML' &&
                      htmlScriptOrder.join(',') === 'inline:start,inline:end,external:start,external:end,last'"
                )?);
                assert!(game.condition(
                    "htmlLifecycle.join(',') === 'loading,loading,document:DOMContentLoaded:interactive:true:last,window:DOMContentLoaded:interactive:true,window:load:complete:true'"
                )?);
            } else {
                assert!(game.condition("document.readyState === 'complete'")?);
            }
            for (x, y) in [(46, 18), (2, 2)] {
                for kind in ["pointerdown", "pointerup"] {
                    game.event(
                        &serde_json::json!({"type": kind, "clientX": x, "clientY": y, "button": 0}),
                    )?;
                }
            }
            assert!(game.condition("overlayClicks.join(',') === 'button:2:true,canvas'")?);
            game.close()?;
            Ok(overlay)
        };
        let inline = paint_and_click(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay.js"),
            false,
        )?;
        let html = paint_and_click(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay.html"),
            true,
        )?;
        assert_eq!(html.dimensions(), inline.dimensions());
        assert!(
            html.premultiplied_rgba() == inline.premultiplied_rgba(),
            "stylesheet and inline overlays differ"
        );
        Ok(())
    }

    #[test]
    fn html_entry_confines_linked_stylesheets_and_loads_links_added_by_scripts() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/html-entry/confined.htm"
        );
        for (content_root, color) in [
            (None, "green"),
            (
                Some(PathBuf::from(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures"
                ))),
                "white",
            ),
        ] {
            let page = Page {
                content_root,
                ..Page::default()
            };
            let mut game = Game::open(
                entry,
                Rc::new(RefCell::new(None)),
                &runtime,
                None,
                (96, 72),
                None,
                &page,
            )?;
            finish_entry(&mut game)?;
            assert!(game.condition(&format!(
                "initialColor === '{color}' && dynamicColor === 'navy' &&
                  removedColor === 'red' && stylesheetEvents === 'load,error'"
            ))?);
            game.close()?;
        }
        Ok(())
    }

    #[test]
    fn html_entry_resolves_root_relative_assets_inside_the_content_root() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/html-entry");
        let page = Page {
            content_root: Some(PathBuf::from(root)),
            ..Page::default()
        };
        let mut game = Game::open(
            &format!("{root}/nested/root-relative.html"),
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (96, 72),
            None,
            &page,
        )?;
        finish_entry(&mut game)?;
        assert!(game.condition(
            "globalThis.rootRelativeColors === 'navy,green' && globalThis.rootRelativeLinkEvent === 'load'"
        )?);
        game.close()?;
        Ok(())
    }

    /// Runs `entry` in `scene` until it turns the clear color green, for at most 10 seconds, and
    /// returns its log.
    fn run_until_green(name: &str, entry: &str, scene: Option<&str>) -> Result<String> {
        run_paced(name, entry, scene, std::time::Duration::from_millis(1))
    }

    #[test]
    fn workers_exchange_messages_and_errors_in_the_game_loop() -> Result<()> {
        run_until_green(
            "workers",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/workers.js"),
            None,
        )?;
        Ok(())
    }

    /// Runs `entry` a frame every `period`, as a display's refresh paces them, until it turns
    /// the clear colour green, and returns its log.
    fn run_paced(
        name: &str,
        entry: &str,
        scene: Option<&str>,
        period: std::time::Duration,
    ) -> Result<String> {
        run_cycled(name, entry, scene, &[period], None)
    }

    /// Runs `entry` with the gaps between frame starts taken from `periods` in turn, on a display
    /// whose refresh interval is `display` ms or else their mean, until it turns the clear colour
    /// green, and returns its log.
    fn run_cycled(
        name: &str,
        entry: &str,
        scene: Option<&str>,
        periods: &[std::time::Duration],
        display: Option<f64>,
    ) -> Result<String> {
        let _timing = timing();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-{name}-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let mut game = Game::new(entry, log, &runtime, scene, (1280, 720), None)?;
        let mean = periods.iter().sum::<std::time::Duration>() / periods.len() as u32;
        game.set_display_interval(display.unwrap_or(mean.as_secs_f64() * 1000.0))?;
        let started = Instant::now();
        let mut next = started;
        let mut periods = periods.iter().cycle();
        while game.frame()? != [0.0, 1.0, 0.0, 1.0] {
            assert!(
                started.elapsed().as_secs() < 10,
                "{name} never turned green"
            );
            next += *periods.next().expect("at least one period");
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        Ok(std::fs::read_to_string(log_path)?)
    }

    /// Runs `entry` as the host's loop does, until it turns the clear colour green, and returns
    /// its log. Each frame is handed to a render thread once the one before it is rendered. The
    /// render thread presents to a FIFO swapchain of a display that refreshes every `period`, with
    /// two images queued: a frame takes 0.5 ms to render, its present waits until the frame two
    /// before it is on screen, and each frame shows at the first refresh after the one before it.
    fn run_rendered(
        name: &str,
        entry: &str,
        scene: Option<&str>,
        period: std::time::Duration,
    ) -> Result<String> {
        let _timing = timing();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-{name}-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let mut game = Game::new(entry, log.clone(), &runtime, scene, (1280, 720), None)?;
        game.set_display_interval(period.as_secs_f64() * 1000.0)?;
        let progress = Arc::new(RenderProgress::default());
        game.set_render_progress(progress.clone())?;
        let started = Instant::now();
        // The display's refreshes are `started` and every `period` after it; tests that check
        // frames against them read where that is on the page's clock.
        let origin =
            started.saturating_duration_since(game.js.op_state().borrow().borrow::<State>().start);
        if let Some(file) = log.borrow_mut().as_mut() {
            writeln!(
                file,
                "R harness refresh origin ms: {:.3}",
                origin.as_secs_f64() * 1000.0
            )?;
        }
        let refresh_at = |at: Instant| {
            let ticks = (at - started).as_nanos().div_ceil(period.as_nanos());
            started + period * u32::try_from(ticks).expect("a short run")
        };
        let mut shown: Vec<Instant> = Vec::new();
        let mut rendering: Option<std::thread::JoinHandle<()>> = None;
        while game.frame()? != [0.0, 1.0, 0.0, 1.0] {
            assert!(
                started.elapsed().as_secs() < 10,
                "{name} never turned green"
            );
            game.idle(FRAME_TIMEOUT)?;
            if let Some(previous) = rendering.take() {
                previous.join().expect("the render thread finishes");
            }
            let mut finish = Instant::now() + std::time::Duration::from_micros(500);
            // The render job waits for a swapchain image only while two frames are queued, until
            // the refresh that shows the first of them.
            let mut refresh = None;
            if let Some(&two_before) = shown.len().checked_sub(2).and_then(|i| shown.get(i))
                && two_before > finish
            {
                finish = two_before;
                refresh = Some(two_before);
            }
            let earliest = shown
                .last()
                .map_or(finish, |&last| finish.max(last + period));
            shown.push(refresh_at(earliest));
            progress.submitted.fetch_add(1, Ordering::Release);
            let render = progress.clone();
            rendering = Some(std::thread::spawn(move || {
                std::thread::sleep(finish.saturating_duration_since(Instant::now()));
                if let Some(at) = refresh {
                    render.refreshed_at(at);
                }
                render.finish();
            }));
        }
        Ok(std::fs::read_to_string(log_path)?)
    }

    #[test]
    fn a_timer_backlog_runs_while_the_frame_before_renders() -> Result<()> {
        // Eight loops that yield through zero-delay timers and work 1 ms, while each frame
        // callback works 3 ms. Edge draws 211 frames in the window at 169 Hz, 7.08 ms apart, and
        // runs 4.1 loader ticks a frame (C:\3jsc\swarm\e3-r16v\lane-v\kit\out\edge\deadline-loaders),
        // where a turn that takes a whole 6 ms refresh before the frame callbacks runs 6 and draws
        // 165 frames. Other work on the PC stalls frames and ticks alike, so the check counts
        // the ticks between frames in the median frame the run got.
        let log = run_rendered(
            "timer-deadline-rendered-loaders",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-deadline.js"),
            Some("loaders"),
            std::time::Duration::from_millis(6),
        )?;
        let median: f64 = result(&log, "loaders median ticks between frames").parse()?;
        assert!(
            median <= 5.0,
            "{median} loader ticks in the median frame: {} in {} frames",
            result(&log, "loaders ticks in 1500 ms"),
            result(&log, "loaders frames inside the 1500 ms window")
        );
        Ok(())
    }

    #[test]
    fn heavy_frames_leave_loaders_their_share_of_each_frame() -> Result<()> {
        // Eight loops that yield through zero-delay timers and work 1 ms, while each frame
        // callback works 10 or 16 ms, so the render thread has caught up before each turn starts.
        // Edge runs a median of 4 loader ticks a frame, a mean of 3.8 to 4.0 and at most 8 or 9
        // (C:\3jsc\swarm\e3-r18\kit\out\superseded\f5351f3\edge\p1 and p2, game-slowload*), where a turn
        // that runs one timer once the frame is due gives 1. The checks count ticks in the frames
        // the run got, since other work on the PC stalls frames and ticks alike: at least 3 ticks
        // in the median frame, and a mean of no more than Edge's 8, so timers do not take the frames.
        for scene in ["slowload10", "slowload16"] {
            let log = run_rendered(
                &format!("timer-game-rendered-{scene}"),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-game.js"),
                Some(scene),
                std::time::Duration::from_millis(6),
            )?;
            let per_frame = result(&log, &format!("{scene} loader ticks per frame"));
            let stat = |name: &str| -> Result<f64> {
                let field = per_frame
                    .split(' ')
                    .find_map(|field| field.strip_prefix(&format!("{name}=")))
                    .with_context(|| format!("no {name} in {per_frame}"))?;
                Ok(field.parse()?)
            };
            let (median, mean) = (stat("p50")?, stat("mean")?);
            assert!(
                (3.0..=8.0).contains(&median) && mean <= 8.0,
                "{scene}: loader ticks per frame {per_frame}"
            );
        }
        Ok(())
    }

    #[test]
    fn an_interval_keeps_to_its_schedule() -> Result<()> {
        // A 16 ms setInterval that works 1.5 ms, beside 3 ms frame callbacks. Edge ticks 187
        // times in the 3 s window and its last tick runs 1.5 ms after its place on the
        // schedule (C:\3jsc\swarm\e3-r17v\lane-v\kit\out\edge\game-tick16).
        let log = run_rendered(
            "timer-game-rendered-tick16",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-game.js"),
            Some("tick16"),
            std::time::Duration::from_millis(6),
        )?;
        // A stall skips the periods it covers, as in Chrome, so the tick count follows the PC's
        // load. Keeping to the schedule shows in the last tick, which runs within a frame gap
        // and a period of its place, where an interval re-armed from its runs drifts 384 to 528
        // ms (round 17).
        let ticks: f64 = result(&log, "tick16 ticks").parse()?;
        let drift: f64 = result(&log, "tick16 drift of the last tick ms").parse()?;
        let gap: f64 = result(&log, "tick16 longest frame gap ms").parse()?;
        assert!(ticks >= 10.0, "{ticks} ticks");
        assert!(
            drift <= gap + 16.0,
            "the last tick ran {drift} ms after its place, with frames up to {gap} ms apart"
        );
        Ok(())
    }

    #[test]
    fn intervals_shorter_than_a_frame_keep_their_schedule() -> Result<()> {
        // A setInterval of 5 or 10 ms that works 0.3 ms, beside 3 ms frame callbacks. Edge runs
        // a 5 ms interval 596 to 599 times in 3 s and its last tick 0.5 to 6.3 ms behind
        // schedule (C:\3jsc\swarm\e3-r18v\lane-v\kit\out). Its timers do not depend on the
        // display, so the schedule is the reference at 166.7 Hz and at 60 Hz alike.
        let mut misses = Vec::new();
        for (scene, every, hz) in [
            ("step5", 5.0, 166.7),
            ("step5", 5.0, 60.0),
            ("step10", 10.0, 60.0),
        ] {
            let log = run_rendered(
                &format!("timer-patterns-rendered-{scene}-{hz}hz"),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-patterns.js"),
                Some(scene),
                std::time::Duration::from_secs_f64(1.0 / hz),
            )?;
            // A stall skips the schedule's points it covers, as in Chrome, so the check counts
            // ticks against the points in the frames no stall stretched, where a host that runs
            // the interval once a frame gets 0.89 and 0.33 of the points at
            // 166.7 and 60 Hz (534 and 195 ticks).
            let ticks: f64 = result(&log, &format!("{scene} ticks")).parse()?;
            let ratio: f64 = result(
                &log,
                &format!("{scene} ticks per scheduled tick in unstalled frames"),
            )
            .parse()?;
            if ticks > 3000.0 / every || !(0.95..=1.05).contains(&ratio) {
                misses.push(format!(
                    "{scene} at {hz} Hz: {ticks} ticks, {ratio} per scheduled tick, {} ms behind",
                    result(
                        &log,
                        &format!("{scene} behind schedule at the last tick ms")
                    )
                ));
            }
        }
        assert!(misses.is_empty(), "{}", misses.join("; "));
        Ok(())
    }

    #[test]
    fn a_late_frame_does_not_start_the_next_before_its_refresh() -> Result<()> {
        // Frame callbacks that work 3 ms, and 9 ms every 30th frame, at 169.9 Hz. Edge begins
        // frames on its display's refresh: after a late frame it begins the next at once, then
        // waits for the refresh, so no refresh begins two frames (C:\3jsc\swarm\e3-r18\kit\out\edge,
        // diag-1 to diag-3 and frame-pacing). A host that begins a frame whenever the render thread
        // is free runs frames ahead after each late one, 3.5 ms apart.
        let period = std::time::Duration::from_secs_f64(1.0 / 169.9);
        let log = run_rendered(
            "frame-pacing-rendered",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/frame-pacing.js"),
            None,
            period,
        )?;
        let first: f64 = result(&log, "frame start origin ms").parse()?;
        let origin: f64 = result(&log, "harness refresh origin ms").parse()?;
        let starts: Vec<f64> = result(&log, "frame starts")
            .split(' ')
            .skip(10)
            .map(|start| start.parse::<f64>().map(|start| start + first - origin))
            .collect::<Result<_, _>>()?;
        let period = period.as_secs_f64() * 1000.0;
        // Each start's refresh on the harness's own grid. A frame paced to a refresh begins on
        // it, so 0.05 ms covers the two clocks' rounding.
        let refreshes: Vec<i64> = starts
            .iter()
            .map(|start| ((start + 0.05) / period).floor() as i64)
            .collect();
        // Running ahead follows a late frame: the 9 ms frame is every 30th (index 29 mod 30 of all
        // the starts, 10 of which are skipped), and the frames after it begin early. Other work on
        // the PC can also delay a frame's timestamp past its refresh, at random frames, so only
        // the refreshes right after a 9 ms frame count.
        let doubled: Vec<String> = refreshes
            .windows(2)
            .zip(starts.windows(2))
            .enumerate()
            .filter(|(i, _)| [29, 0, 1, 2].contains(&((i + 10) % 30)))
            .map(|(_, pair)| pair)
            .filter(|(pair, _)| pair[0] == pair[1])
            .map(|(pair, at)| format!("refresh {} at {:.2} and {:.2}", pair[0], at[0], at[1]))
            .collect();
        assert!(
            doubled.is_empty(),
            "refreshes that began two frames: {}",
            doubled.join("; ")
        );
        Ok(())
    }

    /// Runs the frame-rate page with frames that each work `work` ms, behind render jobs that each
    /// take `render`, on a display of `display` ms that the render thread never waits for, so
    /// nothing records a refresh. `display_paces` says whether the display paces frames, as with
    /// vsync on. Returns the gap between frames, in ms after the first 20, that a quarter of the
    /// gaps are under: other work on the PC preempts some frames, which the faster ones are clear of.
    fn run_unpaced(
        work: &str,
        render: std::time::Duration,
        display: f64,
        display_paces: bool,
    ) -> Result<f64> {
        let _timing = timing();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path = std::env::temp_dir().join(format!(
            "threejsc-frame-rate-unpaced-{work}-{}.log",
            std::process::id()
        ));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/frame-rate.js");
        let mut game = Game::new(entry, log, &runtime, Some(work), (1280, 720), None)?;
        game.set_display_interval(display)?;
        game.set_display_paces(display_paces)?;
        let progress = Arc::new(RenderProgress::default());
        game.set_render_progress(progress.clone())?;
        let started = Instant::now();
        let mut rendering: Option<std::thread::JoinHandle<()>> = None;
        while game.frame()? != [0.0, 1.0, 0.0, 1.0] {
            assert!(
                started.elapsed().as_secs() < 10,
                "the page never turned green"
            );
            game.idle(FRAME_TIMEOUT)?;
            if let Some(previous) = rendering.take() {
                previous.join().expect("the render thread finishes");
            }
            progress.submitted.fetch_add(1, Ordering::Release);
            let progress = progress.clone();
            rendering = Some(std::thread::spawn(move || {
                let finish = Instant::now() + render;
                while Instant::now() < finish {
                    std::hint::spin_loop();
                }
                progress.finish();
            }));
        }
        let log = std::fs::read_to_string(log_path)?;
        let starts: Vec<f64> = result(&log, "frame starts")
            .split(' ')
            .map(str::parse)
            .collect::<Result<_, _>>()?;
        let mut gaps: Vec<f64> = starts
            .windows(2)
            .skip(20)
            .map(|pair| pair[1] - pair[0])
            .collect();
        gaps.sort_by(f64::total_cmp);
        Ok(gaps[gaps.len() / 4])
    }

    #[test]
    fn the_game_thread_wakes_as_the_render_thread_finishes() -> Result<()> {
        // With vsync off nothing paces frames, so a frame begins as soon as the render thread has
        // finished the one before. A host that polled for that in 0.25 ms sleeps woke 0.5 to 1 ms
        // late on Windows, and drew the 2,000-mesh scene at 791 fps where 9638647, blocking until
        // the render thread finished, drew 1,502 (C:\3jsc\swarm\e3-r18\kit\out\runs\perf). Here
        // each render job takes 0.5 ms and the page's frames do no work, so frames begin about
        // 0.5 ms apart, where a 0.25 ms sleep after the job puts even the fastest past 0.75.
        let quarter = run_unpaced(
            "0",
            std::time::Duration::from_micros(500),
            1000.0 / 60.0,
            false,
        )?;
        assert!(
            quarter <= 0.75,
            "a quarter of the frames under {quarter:.3} ms apart behind a 0.5 ms render job"
        );
        Ok(())
    }

    #[test]
    fn with_vsync_off_a_frame_runs_while_the_render_thread_draws_the_one_before() -> Result<()> {
        // The game thread records a frame while the render thread draws the one before, so with
        // nothing pacing frames they follow the slower of the two, as 9638647's did. A turn that
        // waited for the render thread before the frame callbacks makes them take turns: the
        // 2,000-mesh scene drew at 1,123 fps where 9638647 drew 1,491
        // (C:\3jsc\swarm\e3-r18\kit\out\runs\perf). Here each render job takes 2 ms and each frame
        // works 1 ms, so frames begin about 2 ms apart, not 3.
        let quarter = run_unpaced(
            "1",
            std::time::Duration::from_millis(2),
            1000.0 / 60.0,
            false,
        )?;
        assert!(
            quarter <= 2.5,
            "a quarter of the frames under {quarter:.3} ms apart: 1 ms of frame work and a 2 ms render job"
        );
        Ok(())
    }

    #[test]
    fn with_no_display_pacing_a_frame_runs_behind_a_long_render_job() -> Result<()> {
        // A display whose swap chain never blocks the render thread records no refresh. With
        // nothing pacing frames, each render job at 4 ms and each frame callback at 6 ms leaves
        // frames following the slower of the two, about 6 ms apart. A turn that waited for the
        // render thread first would take 6 + 4 = 10 ms.
        let quarter = run_unpaced(
            "6",
            std::time::Duration::from_millis(4),
            1000.0 / 170.0,
            false,
        )?;
        assert!(
            quarter <= 7.5,
            "a quarter of the frames under {quarter:.3} ms apart: 6 ms of frame work and a 4 ms render job"
        );
        Ok(())
    }

    #[test]
    fn before_the_first_refresh_a_frame_waits_for_the_display_interval() -> Result<()> {
        // A paced display records its first refresh only once the render thread waits for one.
        // Until then the first refresh after the frame before began is one display interval away,
        // so the next frame's callbacks wait for it rather than beginning at once while the render
        // thread is merely busy. The frame-rate page's first frame ran already, so the turn here
        // has no timer to run and returns as soon as the frame is due. The interval is long and the
        // floor is half of it, so a run that begins at once or that waits only for the 5 ms render
        // job fails, while a slow machine only adds to the wait rather than shrinking it below the
        // floor. The setter clamps to real display rates, so the long interval is set on the page
        // directly; the clamp has its own test.
        let _timing = timing();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log = Rc::new(RefCell::new(None));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/frame-rate.js");
        let mut game = Game::new(entry, log, &runtime, Some("0"), (1280, 720), None)?;
        game.js
            .execute_script("host:display", "globalThis.__displayInterval = 200;")?;
        game.set_display_paces(true)?;
        let progress = Arc::new(RenderProgress::default());
        game.set_render_progress(progress.clone())?;
        game.frame()?;
        progress.submitted.fetch_add(1, Ordering::Release);
        let render = progress.clone();
        let rendering = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(5));
            render.finish();
        });
        let started = Instant::now();
        game.frame()?;
        let elapsed = started.elapsed();
        rendering.join().expect("the render thread finishes");
        assert!(
            elapsed >= Duration::from_millis(100),
            "the frame's callbacks began after {elapsed:?} without waiting for the display interval"
        );
        Ok(())
    }

    #[test]
    fn a_forced_frame_rate_paces_frames_and_keeps_intervals_on_schedule() -> Result<()> {
        // THREEJSC_DISPLAY_HZ=60 on a faster display: the host paces frames to 60 Hz, and a 10 ms
        // interval still keeps its schedule of 300 ticks in 3 s.
        let _timing = timing();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path = std::env::temp_dir().join(format!(
            "threejsc-timer-patterns-paced-step10-{}.log",
            std::process::id()
        ));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-patterns.js");
        let mut game = Game::new(entry, log, &runtime, Some("step10"), (1280, 720), None)?;
        game.set_display_interval(1000.0 / 60.0)?;
        game.set_frame_pacing(1000.0 / 60.0)?;
        let progress = Arc::new(RenderProgress::default());
        game.set_render_progress(progress.clone())?;
        let started = Instant::now();
        while game.frame()? != [0.0, 1.0, 0.0, 1.0] {
            assert!(
                started.elapsed().as_secs() < 10,
                "step10 never turned green"
            );
            // A render thread that finishes each frame at once, as on a display much faster than
            // 60 Hz.
            game.idle(FRAME_TIMEOUT)?;
            progress.submitted.fetch_add(1, Ordering::Release);
            progress.finish();
        }
        let log = std::fs::read_to_string(log_path)?;
        // Other work on the PC stalls frames and ticks alike, so the checks are what a stall does
        // not move: no more frames than 60 Hz gives, none of the fastest tenth less than 60 Hz
        // apart, and a tick for each of the interval's points in the frames no stall stretched.
        let frames: f64 = result(&log, "step10 frames inside the window").parse()?;
        let interval: f64 = result(&log, "step10 tenth-percentile frame interval ms").parse()?;
        let ratio: f64 =
            result(&log, "step10 ticks per scheduled tick in unstalled frames").parse()?;
        assert!(frames <= 181.0, "{frames} frames in 3 s");
        assert!(
            interval >= 1000.0 / 60.0 - 0.5,
            "a tenth of the frames under {interval} ms apart"
        );
        assert!(
            (0.95..=1.05).contains(&ratio),
            "{ratio} ticks per scheduled tick, {} ticks in 3 s",
            result(&log, "step10 ticks")
        );
        Ok(())
    }

    #[test]
    fn overdue_frames_give_timers_their_share_on_average() -> Result<()> {
        // Four loaders that work 1 ms and await zero-delay timers, every tenth an 8 ms one, while
        // each frame callback works a seeded 2 to 14 ms, so the render thread has usually caught
        // up before a turn begins. Edge runs 3.4 loader steps a frame and draws 257 to 261
        // frames in 3 s (C:\3jsc\swarm\e3-r18v\lane-v\SUMMARY.md).
        let log = run_rendered(
            "timer-patterns-rendered-awaitload",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-patterns.js"),
            Some("awaitload"),
            std::time::Duration::from_micros(5917),
        )?;
        // The scenario table holds the host to 97 percent of Edge's frames on the GPU. Here
        // other work on the PC stalls frames and steps alike, so the check counts the steps in
        // the frames no stall stretched: no more than 3.7, where Edge's are 3.4 and a turn that
        // gives timers its whole share plus the timer running when it ends gives 3.9.
        let steps: f64 = result(&log, "awaitload steps per unstalled frame").parse()?;
        assert!(
            (1.0..=3.7).contains(&steps),
            "{steps} steps per unstalled frame, {} frames, steps per frame {}",
            result(&log, "awaitload frames inside the window"),
            result(&log, "awaitload steps per frame")
        );
        Ok(())
    }

    #[test]
    fn timers_run_between_frames_in_edges_order() -> Result<()> {
        // Edge's results for the same page, from C:\3jsc\swarm\e3-r13\kit\out\edge\timers-default.
        let log = run_until_green(
            "timers",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timers.js"),
            None,
        )?;
        for line in [
            "R order: rafA rafA.promise rafA.microtask rafB rafB.promise t1 t2 args(a,b) throws t3 t3.promise t4 t3.nested t3.nested.nested raf-from-timer",
            "R a timer ran inside a frame callback: false",
            "R a 30 ms timer runs no sooner than 30 ms: true",
            "R equal deadlines run in the order they were set: first,second",
            "R an interval cleared on its third run ran: 3",
            "R queueMicrotask is a function: function",
            "R setInterval returns a number: number",
        ] {
            assert!(log.contains(line), "{line}\n{log}");
        }
        assert!(
            log.contains("a timer callback throws"),
            "a timer's error is reported and frames go on\n{log}"
        );
        Ok(())
    }

    /// The timer page's log, a frame every 6 ms. Lane T's host ran this page a frame every
    /// 5.9 ms (median), and headless Edge's order puts its frames 4 to 8 ms apart: frame 10 comes
    /// after the 20 ms interval's first run and before its second.
    fn timer_rules(scene: &str) -> Result<String> {
        run_paced(
            &format!("timer-rules-{scene}"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-rules.js"),
            Some(scene),
            std::time::Duration::from_millis(6),
        )
    }

    /// Whether a line of gaps, each tick's from the tick before from the second tick on, clamps from tick
    /// `first`: every gap from there on is at least 3.5 ms, as HTML's 4 ms clamp makes it, and at most one
    /// before it is, which a stall of the PC may fall in. A clamp at another level fails either way.
    fn clamps_from(gaps: &str, first: usize) -> bool {
        let gaps: Vec<f64> = gaps.split(' ').filter_map(|gap| gap.parse().ok()).collect();
        let (before, after) = gaps.split_at((first - 2).min(gaps.len()));
        !after.is_empty()
            && after.iter().all(|&gap| gap >= 3.5)
            && before.iter().filter(|&&gap| gap >= 3.5).count() <= 1
    }

    /// The `R <name>: <value>` result `name` that `log` holds.
    fn result<'a>(log: &'a str, name: &str) -> &'a str {
        let prefix = format!("R {name}: ");
        log.lines()
            .find_map(|line| line.strip_prefix(&prefix))
            .unwrap_or_else(|| panic!("no result {name}\n{log}"))
    }

    #[test]
    fn timer_rules_match_edges_order_conversions_and_error_event() -> Result<()> {
        // Edge's results for the same page, from
        // C:\3jsc\swarm\e3-r14v\lane-t\out\edge\timers-default\console.txt.
        let log = timer_rules("default")?;
        // The 20 ms interval that frame 10 clears with clearTimeout runs as often as 20 ms
        // periods pass before frame 10, once in Edge, and other work on the PC changes how many
        // pass, so the order leaves its runs out and checks that none comes after the clear.
        let order = result(&log, "order");
        let events: Vec<&str> = order.split(' ').collect();
        let cleared = events.iter().position(|&event| event == "frame10");
        assert!(
            events.iter().enumerate().all(|(i, event)| {
                !event.starts_with("crossInterval") || cleared.is_some_and(|at| i < at)
            }),
            "the interval ran after clearTimeout cleared it: {order}"
        );
        let fixed: Vec<&str> = events
            .into_iter()
            .filter(|event| !event.starts_with("crossInterval"))
            .collect();
        assert_eq!(
            fixed.join(" "),
            "rafA rafA.promise rafA.microtask rafB rafB.promise d0 e1 e2 e3 args(1,x,null,undefined) \
             string-handler throws iv1(p) fromPromise fromRafB iv2(p) iv3(p) raf-from-rafA \
             frame10 never-early-1 never-early-4 never-early-16 never-early-30 never-early-100",
            "a pending timer cleared by its id as a string never runs"
        );
        assert_eq!(result(&log, "timing order"), "d1 d4 d16");
        assert_eq!(result(&log, "early"), "none");
        // Levels 2 to 6 of a zero-delay chain run in one turn and level 7 waits at least 4 ms,
        // as in Edge. Level 1, set in a frame callback, runs at the next frame's turn, where Edge
        // runs it as soon as the frame ends: one frame later at most. A stall of the PC can fall
        // inside one of levels 2 to 6, so one of them may wait longer.
        let gaps: Vec<(u32, f64)> = result(&log, "chain gaps")
            .split(' ')
            .map(|item| {
                let (level, gap) = item.split_once(':').unwrap();
                (level.parse().unwrap(), gap.parse().unwrap())
            })
            .collect();
        assert!(
            gaps.iter().all(|&(level, gap)| level < 7 || gap >= 3.5),
            "a chain level past 6 waited less than 3.5 ms: {gaps:?}"
        );
        assert!(
            gaps.iter()
                .filter(|&&(level, gap)| (2..7).contains(&level) && gap >= 3.5)
                .count()
                <= 1,
            "chain levels 2 to 6 waited: {gaps:?}"
        );
        // A 10 ms interval keeps to its schedule, as in Edge: its sixth run comes 50 ms after its
        // first, give or take their lateness, and a gap after a late run is short, as Edge's
        // gaps of 8.6 to 11.4 ms show. Here timers run at frame turns 6 ms apart, so either run
        // can be a frame late, and a stall makes a run later, or skips the periods it covers, by
        // no more than that gap's own excess. An interval re-armed from its runs adds every
        // run's lateness instead: gaps of 12 ms come to 60.
        let gaps: Vec<f64> = result(&log, "10 ms interval gaps")
            .split(' ')
            .map(|gap| gap.parse::<f64>().unwrap())
            .collect();
        let total: f64 = gaps.iter().sum();
        let worst = gaps
            .iter()
            .map(|gap| (gap - 10.0).abs())
            .fold(0.0, f64::max);
        assert!(
            (total - 50.0).abs() <= 6.0 + worst,
            "five 10 ms gaps took {total} ms: {gaps:?}"
        );
        assert_eq!(result(&log, "window error events"), "1");
        // WebIDL converts a delay to a long: Infinity, 2^31, -5 and NaN wait 0 ms, and 2^32 + 5
        // waits 5 ms, so all seven run.
        let odd = result(&log, "odd delays that ran within 900 ms");
        let names: Vec<_> = odd
            .split(' ')
            .map(|item| item.split('@').next().unwrap())
            .collect();
        for name in ["Infinity", "2^31", "2^32+5", "-5", "'7'", "NaN", "4.9"] {
            assert!(names.contains(&name), "{name} never ran: {odd}");
        }
        Ok(())
    }

    #[test]
    fn busy_timers_leave_frames_their_rate_as_in_edge() -> Result<()> {
        // Edge runs the busy timer once a frame, 124 ticks in 125 frames, and the two busy
        // intervals each once a frame, 249 ticks in 125 frames.
        for (scene, ticks_per_frame) in [("busy", 1), ("busy2", 2)] {
            let log = timer_rules(scene)?;
            let ticks: usize = result(&log, &format!("{scene} timer ticks in 1500 ms")).parse()?;
            let frames: usize =
                result(&log, &format!("{scene} frames inside the 1500 ms window")).parse()?;
            assert!(
                frames + 2 >= ticks / ticks_per_frame,
                "{scene}: {frames} frames for {ticks} ticks"
            );
        }
        Ok(())
    }

    /// The attack page's log, a frame every 6 ms as for the timer page.
    fn timer_attack(scene: &str) -> Result<String> {
        run_paced(
            &format!("timer-attack-{scene}"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-attack.js"),
            Some(scene),
            std::time::Duration::from_millis(6),
        )
    }

    #[test]
    fn timers_from_promise_jobs_keep_their_nesting_and_leave_frames_their_rate() -> Result<()> {
        // Edge draws 253 or 254 frames in each window and clamps from tick 7, from
        // C:\3jsc\swarm\e3-r15v\lane-v\kit\out\edge\attack-*\console.txt.
        for scene in ["promise0", "promisethen", "microtask"] {
            let log = timer_attack(scene)?;
            let frames: usize =
                result(&log, &format!("{scene} frames inside the 1500 ms window")).parse()?;
            assert!(frames >= 150, "{scene}: {frames} frames in 1.5 s");
            let gaps = result(&log, &format!("{scene} first tick gaps"));
            assert!(clamps_from(gaps, 7), "{scene}: gaps {gaps}");
        }
        // The chain from a frame callback is left to the GPU runs: its first timer waits for the next frame's turn,
        // which this test's 6 ms sleep after each frame turns into a clamp-sized gap.
        let log = timer_attack("deep")?;
        for (chain, level) in [("timer", 7), ("then", 2)] {
            let gaps = result(&log, &format!("{chain} chain gaps"));
            assert!(clamps_from(gaps, level), "{chain} chain: gaps {gaps}");
        }
        // An interval keeps to its schedule, so after a late run its next point can come at once,
        // as in Chrome, and one gap can be near 0. Its clamp shows in the mean gap from level 2,
        // which an unclamped zero-delay interval keeps near 0.
        let gaps = result(&log, "interval chain gaps");
        let after: Vec<f64> = gaps.split(' ').filter_map(|gap| gap.parse().ok()).collect();
        let mean = after.iter().sum::<f64>() / after.len().max(1) as f64;
        assert!(mean >= 3.5, "interval chain: gaps {gaps}");
        Ok(())
    }

    #[test]
    fn a_turn_of_timers_ends_when_the_next_frame_is_due() -> Result<()> {
        // 63 zero-delay timers that each work 1 ms would hold a frame back 63 ms in one turn. A
        // turn ends a 6 ms refresh after it began, so no more than 8 run between two frames,
        // however other work on the PC stalls the run.
        let log = timer_attack("fanout")?;
        let most: f64 = result(&log, "fanout most ticks between frames").parse()?;
        assert!(
            most <= 8.0,
            "{most} of the 1 ms timers ran between two frames"
        );
        assert_eq!(result(&log, "fanout ticks in 1500 ms"), "63");
        Ok(())
    }

    /// The deadline page's log, a frame every 6 ms.
    fn timer_deadline(scene: &str) -> Result<String> {
        run_paced(
            &format!("timer-deadline-{scene}"),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-deadline.js"),
            Some(scene),
            std::time::Duration::from_millis(6),
        )
    }

    #[test]
    fn thousands_of_due_timers_drain_within_twice_edges_time_at_the_frame_rate() -> Result<()> {
        // Edge runs 10,000 zero-delay timers set at once in 39 ms and 100,000 in 340 ms, at its
        // frame rate (C:\3jsc\swarm\e3-r16v\lane-v\kit\out\edge\deadline-many*).
        for (scene, edge_ms) in [("many10k", 39.0), ("many100k", 340.0)] {
            let log = timer_deadline(scene)?;
            let done = result(&log, &format!("{scene} ms until every timer ran"));
            let ms: f64 = done
                .parse()
                .map_err(|_| anyhow::anyhow!("{scene}: {done}"))?;
            assert!(
                ms <= 2.0 * edge_ms,
                "{scene}: every timer ran after {ms} ms"
            );
            let interval: f64 = result(&log, &format!("{scene} mean frame interval ms")).parse()?;
            assert!(interval <= 7.5, "{scene}: frames {interval} ms apart");
        }
        Ok(())
    }

    #[test]
    fn a_turn_keeps_its_zero_delay_timers_when_frames_arrive_unevenly() -> Result<()> {
        // The host's game thread starts some frames 0.5 ms after the last, when it catches up
        // after a late one (C:\3jsc\swarm\e3-r15\kit\out\runs\head\attack-rearm0\frames.csv).
        // Those starts must not cut a turn short: Edge runs a zero-delay chain's first 6 ticks
        // together and clamps from tick 7.
        let periods = [
            std::time::Duration::from_micros(500),
            std::time::Duration::from_micros(11_500),
        ];
        for scene in ["rearm0", "promise0"] {
            let log = run_cycled(
                &format!("timer-attack-uneven-{scene}"),
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-attack.js"),
                Some(scene),
                &periods,
                None,
            )?;
            let gaps = result(&log, &format!("{scene} first tick gaps"));
            assert!(clamps_from(gaps, 7), "{scene}: gaps {gaps}");
        }
        Ok(())
    }

    #[test]
    fn a_display_interval_out_of_range_is_clamped_to_24_to_360_hz() -> Result<()> {
        // A display that reports 1 Hz would let one turn run for a second: 63 zero-delay timers
        // that each work 1 ms would hold one frame back 63 ms. At the 24 Hz floor a turn ends
        // after 41.7 ms.
        let log = run_cycled(
            "timer-attack-1hz-fanout",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-attack.js"),
            Some("fanout"),
            &[std::time::Duration::from_millis(6)],
            Some(1000.0),
        )?;
        let gap: f64 = result(&log, "fanout longest frame gap ms").parse()?;
        assert!(gap < 52.0, "a frame waited {gap} ms");
        Ok(())
    }

    #[test]
    fn errors_report_and_dom_exceptions_take_edges_shape() -> Result<()> {
        // Edge's lines, from C:\3jsc\swarm\e3-r15v\lane-v\kit\out\edge\attack-cancel and domex-domex.
        let log = timer_attack("cancel")?;
        for (index, line) in [
            "timer, listener cancels: ErrorEvent type=error message=\"Uncaught Error: lane-v timer throws, canceled\" errorIsThrown=true cancelable=true filename=string lineno=number",
            "rAF, listener cancels: ErrorEvent type=error message=\"Uncaught Error: lane-v rAF throws, canceled\" errorIsThrown=true cancelable=true filename=string lineno=number",
            "timer, onerror returns true: onerror args=string,string,number,number,true",
            "timer, listener throws: ErrorEvent type=error message=\"Uncaught Error: lane-v timer throws, not canceled\" errorIsThrown=true cancelable=true filename=string lineno=number",
        ]
        .iter()
        .enumerate()
        {
            assert_eq!(result(&log, &format!("event {index}")), *line);
        }
        let log = timer_attack("domex")?;
        assert_eq!(
            result(&log, "domex"),
            "name=OperationError ownName=false code=0 abort=20 default=Error/0 tag=[object DOMException] string=OperationError: m instanceofError=true"
        );
        Ok(())
    }

    #[test]
    fn frames_and_timers_run_while_the_entry_module_awaits() -> Result<()> {
        run_until_green(
            "top-level-await",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/top-level-await.js"),
            None,
        )?;
        Ok(())
    }

    #[test]
    fn a_timer_due_at_a_frame_and_its_callbacks_each_submit_a_stream() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-timer-submit-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/timer-submit.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        let mut frames = Vec::new();
        for _ in 0..6 {
            game.frame()?;
            let streams: Vec<u32> = game
                .take_commands()
                .iter()
                .map(|stream| threejsc_gpu::decode(stream).unwrap().frame)
                .collect();
            if !streams.is_empty() {
                frames.push(streams);
            }
        }
        let output = std::fs::read_to_string(&log_path)?;
        assert_eq!(frames, [vec![1, 2], vec![3, 4]], "{output}");
        assert!(!output.contains("failed"), "{output}");
        Ok(())
    }

    #[test]
    fn oversized_gpu_frames_drop_queued_work_and_fail_the_game_even_if_caught() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let dir = tempfile::tempdir()?;
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/counter.js");
        for (gpu_frame_limits, message) in [
            (
                FrameLimits {
                    bytes: 28,
                    records: 2,
                },
                "GPU command stream exceeds the per-frame byte limit of 28 bytes (56 bytes)",
            ),
            (
                FrameLimits {
                    bytes: 56,
                    records: 1,
                },
                "GPU command stream exceeds the per-frame record limit of 1 records (2 records)",
            ),
        ] {
            let log = Rc::new(RefCell::new(Some(File::create(
                dir.path().join("gpu-frame.log"),
            )?)));
            let page = Page {
                gpu_frame_limits,
                ..Page::default()
            };
            let mut game = Game::open(entry, log, &runtime, None, (1280, 720), None, &page)?;
            game.js.execute_script(
                "test:gpu-cap",
                format!(
                    "const stream = new Uint8Array(28);
                    stream.set([51, 74, 83, 67]);
                    const view = new DataView(stream.buffer);
                    view.setUint16(4, {}, true);
                    view.setUint32(8, stream.length, true);
                    view.setUint32(16, 1, true);
                    view.setUint16(20, 26, true);
                    submitGpuCommands(stream);
                    globalThis.__gpuFrameFailed = error => {{ globalThis.gpuFailure = error.message; }};
                    globalThis.__gpuFrameEnd = () => {{
                        try {{ submitGpuCommands(stream); }}
                        catch (error) {{ globalThis.caught = error.message; }}
                    }};",
                    threejsc_gpu::VERSION,
                ),
            )?;
            let error = game.frame().unwrap_err();
            assert!(error.downcast_ref::<DecodeError>().is_some());
            assert_eq!(error.to_string(), message);
            assert!(game.take_commands().is_empty());
            let quoted = serde_json::json!(message);
            assert!(game.condition(&format!("caught === {quoted} && gpuFailure === caught"))?);
            assert!(game.condition(
                "(() => { try { submitGpuCommands(stream); } catch (error) { return error.message === gpuFailure; } })()"
            )?);
            assert_eq!(game.frame().unwrap_err().to_string(), message);
            assert!(game.take_commands().is_empty());
        }
        Ok(())
    }

    #[test]
    fn bootstrap_provides_window_size_self_and_utf8_decoding() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-globals-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/globals.js");
        let mut game = Game::new(entry, log, &runtime, None, (640, 360), None)?;
        assert_eq!(game.frame()?, [1.0, 1.0, 1.0, 1.0]);
        game.event(&serde_json::json!({"type": "resize", "width": 800, "height": 600}))?;
        assert_eq!(game.frame()?, [0.0, 0.0, 0.0, 0.5]);
        Ok(())
    }

    #[test]
    fn readbacks_reach_javascript_as_array_buffers() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-readback-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/readback.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        let started = Instant::now();
        game.gpu_responses(
            vec![serde_json::json!({"type": "readback", "request": 5})],
            HashMap::from([(5, vec![7; 1280 * 720 * 4])]),
        )?;
        println!("1280x720 readback dispatch took {:?}", started.elapsed());
        assert_eq!(game.clear_color(), [0.0, 1.0, 0.0, 1.0]);
        assert!(
            game.js
                .op_state()
                .borrow()
                .borrow::<State>()
                .readbacks
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn stock_three_webgpu_detects_the_adapter_and_submits_frames() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/standard-webgpu.js");
        let mut game = Game::new(
            entry,
            Default::default(),
            &runtime,
            None,
            (64, 32),
            Some((&wgpu::Limits::default(), wgpu::Features::empty())),
        )?;
        let mut draws = 0;
        let deadline = Instant::now() + Duration::from_secs(10);
        while !game.condition("globalThis.webgpuRendered")? {
            anyhow::ensure!(Instant::now() < deadline, "three.js did not render twice");
            game.frame()?;
            for stream in game.take_commands() {
                let records = threejsc_gpu::decode(&stream)?.records;
                if records.iter().any(|record| record.opcode == 30) {
                    assert!(records.iter().any(|record| record.opcode == 26));
                    draws += 1;
                }
            }
        }
        assert_eq!(draws, 2);
        Ok(())
    }

    #[test]
    fn example_scenes_load_and_submit_frames() -> Result<()> {
        // Its scene build loads every core for seconds, so it waits for the real-time tests.
        let _timing = timing();
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let built = std::process::Command::new("node")
            .current_dir(root)
            .arg("tools/scenes/build.mjs")
            .status()?;
        assert!(built.success(), "scene bundle build failed");
        let names = std::fs::read_to_string(format!("{root}/examples/scenes/src/names.js"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        for scene in names.split('\'').skip(1).step_by(2) {
            let log_path = std::env::temp_dir()
                .join(format!("threejsc-scene-{scene}-{}.log", std::process::id()));
            let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
            let entry = format!("{root}/examples/scenes/index.js");
            let mut game = Game::new(&entry, log, &runtime, Some(scene), (1280, 720), None)?;
            let mut submitted = 0;
            for _ in 0..4 {
                game.frame()?;
                submitted += usize::from(!game.take_commands().is_empty());
            }
            let output = std::fs::read_to_string(&log_path)?;
            assert_eq!(submitted, 4, "{scene}: {output}");
            assert!(!output.contains("Error"), "{scene}: {output}");
        }
        Ok(())
    }

    #[test]
    fn pending_ops_do_not_block_frames_and_resume_when_ready() -> Result<()> {
        use std::{
            cell::Cell,
            task::{Poll, Waker},
        };

        struct ReadGate {
            ready: Cell<bool>,
            waker: RefCell<Option<Waker>>,
        }
        impl deno_core::Resource for ReadGate {
            fn read(self: Rc<Self>, _limit: usize) -> deno_core::AsyncResult<deno_core::BufView> {
                Box::pin(std::future::poll_fn(move |cx| {
                    if self.ready.get() {
                        Poll::Ready(Ok(Vec::new().into()))
                    } else {
                        *self.waker.borrow_mut() = Some(cx.waker().clone());
                        Poll::Pending
                    }
                }))
            }
        }

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-ops-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/jobs.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        let gate = Rc::new(ReadGate {
            ready: Cell::new(false),
            waker: RefCell::new(None),
        });
        let rid = game
            .js
            .op_state()
            .borrow_mut()
            .resource_table
            .add_rc(gate.clone());
        game.js.execute_script("test:pending", format!(
            "requestAnimationFrame(() => Deno.core.read({rid}, new Uint8Array(1)).then(() => setClearColor(1, 0, 1)))"
        ))?;
        game.frame()?;
        game.frame()?;
        assert!(gate.waker.borrow().is_some());
        gate.ready.set(true);
        gate.waker.borrow_mut().take().unwrap().wake();
        let mut color = [0.0; 4];
        for _ in 0..4 {
            color = game.frame()?;
        }
        assert_eq!(color, [1.0, 0.0, 1.0, 1.0]);
        Ok(())
    }

    /// Runs `tests/platform.js` until its checks finish, injects input, and returns its log.
    fn run_platform(
        runtime: &tokio::runtime::Runtime,
        storage: &std::path::Path,
        run: u32,
    ) -> Result<String> {
        let log_path = std::env::temp_dir().join(format!(
            "threejsc-platform-{}-{run}.log",
            std::process::id()
        ));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/platform.js");
        let page = Page {
            hash: "debug".into(),
            storage: Some(storage.to_owned()),
            ..Page::default()
        };
        let mut game = Game::open(entry, log, runtime, None, (1280, 720), None, &page)?;
        let started = Instant::now();
        while game
            .js
            .execute_script("host:poll", "typeof globalThis.__report === 'function'")?
            .open(game.js.v8_isolate())
            .is_false()
        {
            assert!(
                started.elapsed().as_secs() < 10,
                "the platform checks never finished"
            );
            game.frame()?;
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for fact in [
            serde_json::json!({"type": "keydown", "code": "KeyW", "key": "w", "repeat": false}),
            serde_json::json!({"type": "pointermove", "clientX": 12.5, "clientY": 30, "button": 0}),
            serde_json::json!({"type": "pointerdown", "clientX": 12.5, "clientY": 30, "button": 0}),
            serde_json::json!({"type": "pointerup", "clientX": 12.5, "clientY": 30, "button": 0}),
            serde_json::json!({"type": "resize", "width": 1000, "height": 600, "ratio": 1}),
            serde_json::json!({"type": "gamepads", "pads": [{"index": 0, "id": "pad", "buttons": vec![1.0; 17], "axes": vec![0.0; 4]}]}),
        ] {
            game.event(&fact)?;
        }
        game.js
            .execute_script("host:report", "globalThis.__report()")?;
        assert_eq!(game.frame()?, [0.0, 1.0, 0.0, 1.0]);
        drop(game);
        Ok(std::fs::read_to_string(log_path)?)
    }

    #[test]
    fn local_storage_cannot_use_the_cookie_file() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("cookies.json");
        let saved = b"{}";
        std::fs::write(&path, saved)?;

        let Err(error) = run_platform(&runtime, &path, 0) else {
            anyhow::bail!("opened localStorage using the cookie file");
        };
        assert_eq!(
            error.to_string(),
            format!(
                "localStorage path is reserved for cookies: {}",
                path.display()
            )
        );
        assert_eq!(std::fs::read(&path)?, saved);
        assert!(!dir.path().join("cookies.json.lock").exists());
        Ok(())
    }

    #[test]
    fn overlay_counter_follows_document_navigation() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/dom-overlay-patch.js");
        let mut game = Game::new(
            entry,
            Rc::new(RefCell::new(None)),
            &runtime,
            None,
            (320, 200),
            None,
        )?;
        finish_entry(&mut game)?;
        game.frame()?;
        let stats = game.overlay_counter();
        stats.take();
        game.js
            .execute_script("test:navigate", "location.assign(location.href)")?;
        game.frame()?;
        finish_entry(&mut game)?;
        game.overlay_counter().take();
        game.js.execute_script("test:overlay", r#"
            Deno.core.ops.op_overlay_frame(2, 2, new Uint8Array(16));
            Deno.core.ops.op_overlay_patches(2, 2, new Uint32Array([0, 0, 1, 1]), new Uint8Array(16));
        "#)?;
        assert_eq!(stats.take(), [1, 1]);
        Ok(())
    }

    #[test]
    fn navigation_reloads_local_modules_and_restores_session_history() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let dir = std::env::temp_dir().join(format!("threejsc-navigation-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let log_path = dir.join("navigation.log");
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let page = Page {
            storage: Some(dir.join("localStorage.json")),
            audio: threejsc_host::audio::Options {
                device: Some("none".into()),
                out: Some(dir.join("audio.wav")),
                csv: dir.join("audio.csv"),
                ..Default::default()
            },
            ..Page::default()
        };
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/navigation.js");
        let mut game = Game::open(entry, log, &runtime, None, (1280, 720), None, &page)?;
        game.event(
            &serde_json::json!({"type": "resize", "width": 1024, "height": 640, "ratio": 2}),
        )?;
        let started = Instant::now();
        while game.frame()? != [0.0, 1.0, 0.0, 1.0] {
            assert!(
                started.elapsed().as_secs() < 10,
                "navigation did not resume rendering: {}",
                std::fs::read_to_string(&log_path)?
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(game.generation(), 5);
        let started = Instant::now();
        for wav in ["audio.wav", "audio-2.wav"] {
            let path = dir.join(wav);
            loop {
                if let Ok(bytes) = std::fs::read(&path)
                    && bytes.len() > 68
                    && bytes[4..8] == ((bytes.len() - 8) as u32).to_le_bytes()
                {
                    break;
                }
                assert!(
                    started.elapsed().as_secs() < 10,
                    "{wav} did not finalize while the window was still open"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        drop(game);
        let audio = std::fs::read_to_string(&page.audio.csv)?;
        for (context, wav) in [("1,", "audio.wav"), ("2,", "audio-2.wav")] {
            assert!(
                audio.lines().any(|line| line.starts_with(context)),
                "{audio}"
            );
            assert!(std::fs::metadata(dir.join(wav))?.len() > 44);
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn platform_shims_fetch_decode_dispatch_and_keep_storage_across_a_restart() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let dir =
            std::env::temp_dir().join(format!("threejsc-platform-storage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let storage = dir.join("localStorage.json");
        let first = run_platform(&runtime, &storage, 1)?;
        for (name, value) in [
            ("canvas fills the window", "true"),
            ("location", "file: #debug true"),
            ("matchMedia", "true false false"),
            ("navigator", "Win32 true 8"),
            ("localStorage runs", "1"),
            ("key order", "c,a,b"),
            ("cookie before", "\"\""),
            ("crypto", "true true"),
            ("fetch", "image/png 124"),
            ("createImageBitmap", "7x5"),
            ("image", "7x5 true"),
            ("missing file", "404 false"),
            ("broken image", "InvalidStateError"),
            (
                "events",
                "body:KeyW:87 window:w:true pointerdown:canvas:12.5 click:canvas resize:1000x600:false media:false gamepad:pad",
            ),
        ] {
            assert_eq!(result(&first, name), value, "{name}");
        }
        assert_eq!(
            first
                .matches("DOM method not implemented: HTMLCanvasElement.requestFullscreen")
                .count(),
            1,
            "{first}"
        );
        let second = run_platform(&runtime, &storage, 2)?;
        assert_eq!(result(&second, "localStorage runs"), "2");
        assert_eq!(result(&second, "key order"), "c,a,b", "{second}");
        assert_eq!(result(&second, "cookie before"), "\"visits=1\"");
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn threes_loaders_fetch_files_with_an_abort_signal() -> Result<()> {
        let log = run_until_green(
            "loaders",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/loaders.js"),
            None,
        )?;
        assert_eq!(result(&log, "json"), r#"{"ok":true,"name":"e5"}"#);
        assert_eq!(result(&log, "arraybuffer"), "124");
        assert_eq!(result(&log, "bitmap"), "7x5");
        assert_eq!(result(&log, "missing"), "Error 404");
        Ok(())
    }

    #[test]
    fn promise_jobs_run_after_each_input_listener() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-jobs-listener-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/listener-jobs.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        game.event(
            &serde_json::json!({"type": "keydown", "code": "KeyA", "key": "a", "repeat": false}),
        )?;
        game.event(
            &serde_json::json!({"type": "pointerdown", "clientX": 5, "clientY": 5, "button": 0}),
        )?;
        game.event(
            &serde_json::json!({"type": "pointerup", "clientX": 5, "clientY": 5, "button": 0}),
        )?;
        game.js
            .execute_script("host:report", "globalThis.__report()")?;
        let log = std::fs::read_to_string(log_path)?;
        // Edge's orders, from C:jsc\swarm\e5-v1\lane-a2\edge.log.
        assert_eq!(
            result(&log, "jobs-key"),
            "keydown-A|keydown-A-job|keydown-B"
        );
        assert_eq!(
            result(&log, "jobs-pointer"),
            "pointerdown|pointerdown-job|mousedown|pointerup|pointerup-job|mouseup"
        );
        Ok(())
    }

    #[test]
    fn wasm_streams_and_unhandled_rejections_keep_the_host_running_as_in_edge() -> Result<()> {
        let log = run_until_green(
            "engine-gaps",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/engine-gaps.js"),
            None,
        )?;
        assert_eq!(result(&log, "instantiateStreaming"), "module,instance true");
        assert_eq!(result(&log, "compileStreaming"), "true");
        assert_eq!(
            result(&log, "wrong type"),
            "TypeError TypeError: Failed to execute 'compile' on 'WebAssembly': Incorrect response MIME type. Expected 'application/wasm'."
        );
        assert_eq!(result(&log, "bad bytes"), "CompileError");
        assert_eq!(
            result(&log, "rejections"),
            "PromiseRejectionEvent unhandledrejection Error: not handled true true true | PromiseRejectionEvent unhandledrejection Error: prevented true true true"
        );
        assert_eq!(result(&log, "frames after the rejections"), "10");
        assert_eq!(
            log.matches("Uncaught (in promise) Error: not handled")
                .count(),
            1,
            "{log}"
        );
        assert!(
            !log.contains("Uncaught (in promise) Error: prevented"),
            "{log}"
        );
        Ok(())
    }

    #[test]
    fn fragments_observers_exceptions_and_namespaced_attributes_match_edge() -> Result<()> {
        let log = run_until_green(
            "observers",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/observers.js"),
            None,
        )?;
        assert_eq!(result(&log, "fields that differ"), "0", "{log}");
        assert!(!log.contains("Uncaught"), "{log}");
        Ok(())
    }
    // Runs `script` in the page and answers whether it returned true.
    fn holds(game: &mut Game, script: String) -> Result<bool> {
        Ok(game
            .js
            .execute_script("host:check", script)?
            .open(game.js.v8_isolate())
            .is_true())
    }

    fn batched(game: &Game) -> (u64, u64) {
        game.js
            .op_state()
            .borrow()
            .borrow::<threejsc_host::audio::Audio>()
            .batched()
    }

    #[test]
    fn audio_changes_made_in_a_frame_reach_the_engine_in_one_call_before_it_ends() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-audio-batch-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/audio-batch.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        // The page builds its graph, then changes it in each frame's callback with no other audio call.
        game.frame()?;
        for _ in 0..5 {
            let (batches, commands) = batched(&game);
            game.frame()?;
            let (after, applied) = batched(&game);
            assert_eq!(after - batches, 1, "one call per frame");
            assert!(
                holds(
                    &mut game,
                    format!("globalThis.__made === {} && __made > 0", applied - commands)
                )?,
                "every change the frame made reached the engine by its end: {}",
                std::fs::read_to_string(&log_path)?
            );
        }
        Ok(())
    }

    #[test]
    fn the_engine_lets_go_of_nodes_and_buffers_the_page_drops() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-audio-release-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/audio-release.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        game.frame()?;
        let held = |game: &Game| {
            game.js
                .op_state()
                .borrow()
                .borrow::<threejsc_host::audio::Audio>()
                .held()
        };
        let before = held(&game);
        holds(&mut game, "__churn(); true".into())?;
        game.frame()?;
        assert!(held(&game) >= before + 300, "the churn made 300 handles");
        // The started sources go once they have played and their ended events have reached the page.
        let started = Instant::now();
        while held(&game) >= before + 30 && started.elapsed() < std::time::Duration::from_secs(10) {
            game.js.v8_isolate().low_memory_notification();
            game.frame()?;
        }
        assert!(
            held(&game) < before + 30,
            "the engine holds {} handles, from {before}: {}",
            held(&game),
            std::fs::read_to_string(&log_path)?
        );
        Ok(())
    }

    #[test]
    fn audio_current_time_is_the_engines_and_advances_by_render_quantum() -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let log_path =
            std::env::temp_dir().join(format!("threejsc-audio-time-{}.log", std::process::id()));
        let log = Rc::new(RefCell::new(Some(File::create(&log_path)?)));
        let entry = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/audio-time.js");
        let mut game = Game::new(entry, log, &runtime, None, (1280, 720), None)?;
        game.frame()?;
        holds(&mut game, "globalThis.__times = []; true".into())?;
        // Frames run until the context has played 0.3 s, which a loaded runner may take far longer than that to do.
        let started = Instant::now();
        while !holds(
            &mut game,
            "__times.length > 10 && __times.at(-1) > 0.3 && new Set(__times).size > 10".into(),
        )? {
            assert!(
                started.elapsed() < std::time::Duration::from_secs(20),
                "currentTime advanced while the context ran: {}",
                std::fs::read_to_string(&log_path)?
            );
            game.frame()?;
            // The page's reading, then the engine's: the engine's is the same or a few quanta later, with room for a
            // shared runner that preempts the test between the two reads.
            holds(&mut game, "__times.push(__time()); true".into())?;
            let engine = game
                .js
                .op_state()
                .borrow()
                .borrow::<threejsc_host::audio::Audio>()
                .current_time(1);
            assert!(
                holds(
                    &mut game,
                    format!(
                        "{{ const t = __times.at(-1), e = {engine}, q = t * __rate / 128, r = Math.round(q);
                        const ok = Math.abs(q - r) < 1e-6 && t <= e && e - t < 0.25 && (__times.length < 2 || t >= __times.at(-2));
                        if (!ok) console.log(`currentTime ${{t}} engine ${{e}} quanta ${{q}}`);
                        ok }}"
                    )
                )?,
                "{}",
                std::fs::read_to_string(&log_path)?
            );
            std::thread::sleep(std::time::Duration::from_millis(4));
        }
        Ok(())
    }
}
