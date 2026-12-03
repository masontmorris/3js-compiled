use crate::frame_stats::{RenderTimes, measure};
use anyhow::{Context, Result, bail};
use sdl3::video::Window;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use threejsc_gpu::{GPU_TIMEOUT, map_buffer, wait_for_gpu};
use threejsc_host::overlay::{Compositor, OverlayFrame};
use wgpu::rwh::{DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle};

const CANVAS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// One frame the game thread recorded, handed to the render thread.
pub struct Frame {
    pub index: u64,
    pub generation: u64,
    pub started: Instant,
    /// A zero dimension means the window cannot present; still replay the frame's commands.
    pub size: (u32, u32),
    pub clear: [f64; 4],
    /// The streams the page submitted for this frame, in order.
    pub commands: Vec<Vec<u8>>,
    pub captures: Vec<PathBuf>,
    pub overlay: Option<OverlayFrame>,
    pub measure: bool,
}
pub struct Rendered {
    pub index: u64,
    pub generation: u64,
    pub replay: Option<Result<Vec<threejsc_gpu::Response>, threejsc_gpu::DecodeError>>,
    /// Render-thread time for the frame, excluding the wait to acquire a surface texture.
    pub cpu: Duration,
    /// From the frame's start on the game thread until the render thread finishes it.
    pub latency: Duration,
    /// When the surface texture was acquired, if acquiring it waited for the display to take a
    /// frame: a display refresh.
    pub refresh: Option<Instant>,
    /// When acquiring the presented texture began and ended; equal on a skipped frame.
    pub acquire: (Instant, Instant),
    pub times: Option<RenderTimes>,
}

/// The window's raw handles, from which the render thread makes a surface for a new device.
#[derive(Clone, Copy, Debug)]
struct WindowHandles {
    display: wgpu::rwh::RawDisplayHandle,
    window: wgpu::rwh::RawWindowHandle,
}
// SAFETY: SDL keeps the window and display alive until the render thread and its wgpu instance
// exit. Only wgpu uses the handles, and Metal surfaces are created on the main thread.
unsafe impl Send for WindowHandles {}
unsafe impl Sync for WindowHandles {}

enum TargetOutput {
    Window {
        surface: wgpu::Surface<'static>,
        instance: wgpu::Instance,
        handles: WindowHandles,
        config: wgpu::SurfaceConfiguration,
    },
    Offscreen {
        texture: wgpu::Texture,
        format: wgpu::TextureFormat,
        size: (u32, u32),
    },
}

/// The presentation target and its device. The main thread creates it (from a window or offscreen),
/// and the renderer owns it.
pub struct Target {
    output: TargetOutput,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    health: DeviceHealth,
    queue: wgpu::Queue,
}
/// Lives on the render thread, because wgpu error scopes belong to the thread that pushes them.
pub struct Renderer {
    window: Presenter,
    adapter: wgpu::Adapter,
    queue: wgpu::Queue,
    executor: threejsc_gpu::Executor,
    gpu_frame_limits: threejsc_gpu::FrameLimits,
    generation: u64,
    /// The canvas the game draws into, at the size of its drawing buffer. A frame that acquires it
    /// starts from transparent black, and other frames keep the last image, as a browser canvas does.
    game: wgpu::Texture,
    /// Whether the game has drawn since the host started.
    drawn: bool,
}
/// The output target (window surface or offscreen texture) and what draws the canvas into it.
struct Presenter {
    output: TargetOutput,
    device: wgpu::Device,
    health: DeviceHealth,
    /// Draws `scaled` over the whole output.
    stretch: wgpu::RenderPipeline,
    /// A copy of `game` and its bilinear bind group for `stretch`, kept while `game` keeps its
    /// size. `game` has a canvas's usages, which exclude sampling.
    scaled: Option<(wgpu::Texture, wgpu::BindGroup)>,
    overlay: Option<Compositor>,
}
enum ShownTexture {
    Surface(wgpu::SurfaceTexture),
    Offscreen(wgpu::Texture),
}
/// A frame's output texture, and the buffer that receives a copy of it for the frame's captures.
struct Shown {
    target: ShownTexture,
    acquire_wait: Duration,
    acquired: Instant,
    capture: Option<wgpu::Buffer>,
}
impl Shown {
    fn texture(&self) -> &wgpu::Texture {
        match &self.target {
            ShownTexture::Surface(surface) => &surface.texture,
            ShownTexture::Offscreen(texture) => texture,
        }
    }
}

struct DeviceHealth(Arc<OnceLock<(wgpu::DeviceLostReason, String)>>);
impl DeviceHealth {
    fn watch(device: &wgpu::Device) -> Self {
        let loss = Arc::new(OnceLock::new());
        let notified = loss.clone();
        device.set_device_lost_callback(move |reason, message| {
            let _ = notified.set((reason, message));
        });
        Self(loss)
    }

    fn check(&self) -> Result<()> {
        if let Some((reason, message)) = self.0.get() {
            bail!("GPU device lost ({reason:?}): {message}");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceRecovery {
    Reconfigure,
    Recreate,
}

enum SurfaceAttempt<T> {
    Ready(T),
    Skip,
    Recover(SurfaceRecovery),
}

fn surface_attempt(
    texture: wgpu::CurrentSurfaceTexture,
    started: Instant,
) -> Result<SurfaceAttempt<Shown>> {
    use wgpu::CurrentSurfaceTexture::*;
    Ok(match texture {
        Success(surface) | Suboptimal(surface) => {
            let acquired = Instant::now();
            SurfaceAttempt::Ready(Shown {
                target: ShownTexture::Surface(surface),
                acquire_wait: acquired - started,
                acquired,
                capture: None,
            })
        }
        Timeout | Occluded => SurfaceAttempt::Skip,
        Outdated => SurfaceAttempt::Recover(SurfaceRecovery::Reconfigure),
        Lost => SurfaceAttempt::Recover(SurfaceRecovery::Recreate),
        Validation => bail!("surface texture acquisition failed validation"),
    })
}

fn acquire_with_recovery<S, T>(
    state: &mut S,
    mut acquire: impl FnMut(&mut S) -> Result<SurfaceAttempt<T>>,
    mut recover: impl FnMut(&mut S, SurfaceRecovery) -> Result<()>,
) -> Result<Option<T>> {
    const MAX_RECOVERIES: usize = 2;
    let mut remaining = MAX_RECOVERIES;
    loop {
        match acquire(state)? {
            SurfaceAttempt::Ready(texture) => return Ok(Some(texture)),
            SurfaceAttempt::Skip => return Ok(None),
            SurfaceAttempt::Recover(recovery) if remaining > 0 => {
                remaining -= 1;
                recover(state, recovery)
                    .with_context(|| format!("surface recovery ({recovery:?})"))?;
            }
            SurfaceAttempt::Recover(recovery) => {
                bail!(
                    "surface still requires {recovery:?} after {MAX_RECOVERIES} recovery attempts"
                );
            }
        }
    }
}

fn checked_surface<T>(device: &wgpu::Device, operation: impl FnOnce() -> T) -> Result<T> {
    let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
    let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
    let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let result = operation();
    let memory = pollster::block_on(memory.pop());
    let internal = pollster::block_on(internal.pop());
    let validation = pollster::block_on(validation.pop());
    if let Some(error) = memory.or(internal).or(validation) {
        return Err(error.into());
    }
    Ok(result)
}

impl HasDisplayHandle for WindowHandles {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(unsafe { DisplayHandle::borrow_raw(self.display) })
    }
}

impl WindowHandles {
    fn new(window: &Window) -> Result<Self> {
        #[cfg(all(unix, not(target_vendor = "apple"), not(target_os = "android")))]
        {
            let driver = window.subsystem().current_video_driver();
            if !matches!(driver, "x11" | "wayland") {
                bail!("SDL video driver {driver:?} does not expose a supported window handle");
            }
        }
        Ok(Self {
            display: window.display_handle()?.as_raw(),
            window: window.window_handle()?.as_raw(),
        })
    }

    fn target(self) -> wgpu::SurfaceTargetUnsafe {
        wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(self.display),
            raw_window_handle: self.window,
        }
    }
}

fn backend_order(os: &str) -> &'static [wgpu::Backend] {
    use wgpu::Backend::*;
    match os {
        "windows" => &[Dx12, Vulkan, Gl],
        "macos" | "ios" => &[Metal],
        _ => &[Vulkan, Gl],
    }
}

fn surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    use wgpu::TextureFormat::*;
    [CANVAS_FORMAT, Rgba8Unorm, Bgra8UnormSrgb, Rgba8UnormSrgb]
        .into_iter()
        .find(|format| formats.contains(format))
}

fn present_mode(modes: &[wgpu::PresentMode], vsync: bool) -> wgpu::PresentMode {
    use wgpu::PresentMode::*;
    if vsync {
        Fifo
    } else {
        [Immediate, Mailbox]
            .into_iter()
            .find(|mode| modes.contains(mode))
            .unwrap_or(Fifo)
    }
}

fn surface_config(
    caps: wgpu::SurfaceCapabilities,
    (width, height): (u32, u32),
    vsync: bool,
) -> Option<wgpu::SurfaceConfiguration> {
    let format = surface_format(&caps.formats)?;
    Some(wgpu::SurfaceConfiguration {
        usage: caps.usages
            & (wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::COPY_DST),
        format,
        width: width.max(1),
        height: height.max(1),
        present_mode: present_mode(&caps.present_modes, vsync),
        desired_maximum_frame_latency: 2,
        alpha_mode: *caps.alpha_modes.first()?,
        view_formats: format
            .is_srgb()
            .then(|| format.remove_srgb_suffix())
            .into_iter()
            .collect(),
        color_space: wgpu::SurfaceColorSpace::Auto,
    })
}

fn offscreen_adapter_rank(
    order: &[wgpu::Backend],
    backend: wgpu::Backend,
    device_type: wgpu::DeviceType,
    name: &str,
) -> Option<(bool, usize, u8)> {
    let backend_rank = order.iter().position(|candidate| *candidate == backend)?;
    let software = matches!(device_type, wgpu::DeviceType::Cpu);
    let virtual_name = name.to_ascii_lowercase().contains("virtual");
    let device_rank = match device_type {
        wgpu::DeviceType::DiscreteGpu if !virtual_name => 0,
        wgpu::DeviceType::IntegratedGpu if !virtual_name => 1,
        wgpu::DeviceType::Other if backend == wgpu::Backend::Gl && !virtual_name => 2,
        wgpu::DeviceType::VirtualGpu
        | wgpu::DeviceType::DiscreteGpu
        | wgpu::DeviceType::IntegratedGpu => 3,
        wgpu::DeviceType::Cpu => 4,
        wgpu::DeviceType::Other => 5,
    };
    Some((software, backend_rank, device_rank))
}

fn offscreen_texture(
    device: &wgpu::Device,
    (width, height): (u32, u32),
    format: wgpu::TextureFormat,
) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("offscreen target"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

impl Target {
    pub async fn new_offscreen(size: (u32, u32)) -> Result<(Self, String)> {
        let order = backend_order(std::env::consts::OS);
        let backends = order
            .iter()
            .copied()
            .map(wgpu::Backends::from)
            .fold(wgpu::Backends::empty(), |all, backend| all | backend);
        let backends = backends.with_env() & backends & wgpu::Instance::enabled_backend_features();
        if backends.is_empty() {
            bail!("no enabled wgpu backend matches the platform and WGPU_BACKEND");
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let mut adapters: Vec<_> = instance
            .enumerate_adapters(backends)
            .await
            .into_iter()
            .filter_map(|adapter| {
                let info = adapter.get_info();
                let rank =
                    offscreen_adapter_rank(order, info.backend, info.device_type, &info.name)?;
                Some((rank, info, adapter))
            })
            .collect();
        adapters.sort_by_key(|(rank, _, _)| *rank);
        let size = (size.0.max(1), size.1.max(1));
        let mut last_error = None;
        for (_, info, adapter) in adapters {
            let opened = async {
                let (device, queue) = adapter
                    .request_device(&wgpu::DeviceDescriptor {
                        label: Some("threejsc-headless"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default(),
                        experimental_features: wgpu::ExperimentalFeatures::disabled(),
                        memory_hints: wgpu::MemoryHints::Performance,
                        trace: wgpu::Trace::Off,
                    })
                    .await
                    .context("request the offscreen device")?;
                let health = DeviceHealth::watch(&device);
                let texture =
                    checked_surface(&device, || offscreen_texture(&device, size, CANVAS_FORMAT));
                health.check()?;
                let texture = texture.context("create the offscreen target texture")?;
                Ok::<_, anyhow::Error>((device, queue, health, texture))
            }
            .await;
            let (device, queue, health, texture) = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    last_error = Some(error.context(format!("{} ({:?})", info.name, info.backend)));
                    continue;
                }
            };
            let description = format!(
                "adapter: {} ({:?}, {:?}), maxTextureDimension2D {}",
                info.name,
                info.backend,
                info.device_type,
                adapter.limits().max_texture_dimension_2d
            );
            return Ok((
                Self {
                    output: TargetOutput::Offscreen {
                        texture,
                        format: CANVAS_FORMAT,
                        size,
                    },
                    adapter,
                    device,
                    health,
                    queue,
                },
                description,
            ));
        }
        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("no adapter in {backends:?} supports offscreen rendering")
        }))
    }

    pub async fn new(window: &Window, vsync: bool) -> Result<(Self, String)> {
        let handles = WindowHandles::new(window).context("get SDL window and display handles")?;
        let order = backend_order(std::env::consts::OS);
        let backends = order
            .iter()
            .copied()
            .map(wgpu::Backends::from)
            .fold(wgpu::Backends::empty(), |all, backend| all | backend);
        let backends = backends.with_env() & backends & wgpu::Instance::enabled_backend_features();
        if backends.is_empty() {
            bail!("no enabled wgpu backend matches the platform and WGPU_BACKEND");
        }
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_with_display_handle(Box::new(handles))
        });
        let surface = unsafe { instance.create_surface_unsafe(handles.target())? };
        let size = window.size_in_pixels();
        let mut adapters: Vec<_> = instance
            .enumerate_adapters(backends)
            .await
            .into_iter()
            .filter_map(|adapter| {
                let info = adapter.get_info();
                let device_rank = match info.device_type {
                    wgpu::DeviceType::DiscreteGpu => 0,
                    wgpu::DeviceType::IntegratedGpu => 1,
                    wgpu::DeviceType::Other if info.backend == wgpu::Backend::Gl => 2,
                    _ => return None,
                };
                if info.name.to_ascii_lowercase().contains("virtual") {
                    return None;
                }
                let backend_rank = order.iter().position(|backend| *backend == info.backend)?;
                let config = surface_config(surface.get_capabilities(&adapter), size, vsync)?;
                let refresh_capped = !vsync && config.present_mode == wgpu::PresentMode::Fifo;
                Some((
                    (refresh_capped, backend_rank, device_rank),
                    info,
                    adapter,
                    config,
                ))
            })
            .collect();
        adapters.sort_by_key(|(rank, _, _, _)| *rank);
        let mut last_error = None;
        for ((refresh_capped, _, _), info, adapter, config) in adapters {
            let opened = async {
                let (device, queue) = adapter
                    .request_device(&wgpu::DeviceDescriptor {
                        label: Some("threejsc"),
                        // WebGPU's defaults, as a browser's device has until the game asks for more.
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default(),
                        experimental_features: wgpu::ExperimentalFeatures::disabled(),
                        memory_hints: wgpu::MemoryHints::Performance,
                        trace: wgpu::Trace::Off,
                    })
                    .await
                    .context("request the window device")?;
                let health = DeviceHealth::watch(&device);
                let configured = checked_surface(&device, || surface.configure(&device, &config));
                health.check()?;
                configured.context("configure the window surface")?;
                Ok::<_, anyhow::Error>((device, queue, health))
            }
            .await;
            let (device, queue, health) = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    last_error = Some(error.context(format!("{} ({:?})", info.name, info.backend)));
                    continue;
                }
            };
            let mut description = format!(
                "adapter: {} ({:?}, {:?}), maxTextureDimension2D {}",
                info.name,
                info.backend,
                info.device_type,
                adapter.limits().max_texture_dimension_2d
            );
            if refresh_capped {
                description.push_str(
                    "\nwarning: uncapped mode is unavailable on this surface; presentation will use vsync",
                );
            }
            return Ok((
                Self {
                    output: TargetOutput::Window {
                        surface,
                        instance,
                        handles,
                        config,
                    },
                    adapter,
                    device,
                    health,
                    queue,
                },
                description,
            ));
        }
        Err(last_error.unwrap_or_else(|| {
            anyhow::anyhow!("no hardware adapter in {backends:?} supports an 8-bit window surface")
        }))
    }
}
impl Target {
    /// The limits a device requested from this adapter can have.
    pub fn adapter_limits(&self) -> wgpu::Limits {
        self.adapter.limits()
    }

    /// The features a device requested from this adapter can have.
    pub fn adapter_features(&self) -> wgpu::Features {
        self.adapter.features()
    }
}
impl Renderer {
    pub fn new(target: Target, gpu_frame_limits: threejsc_gpu::FrameLimits) -> Result<Self> {
        let (size, format) = match &target.output {
            TargetOutput::Window { config, .. } => ((config.width, config.height), config.format),
            TargetOutput::Offscreen { size, format, .. } => (*size, *format),
        };
        let resources = checked_surface(&target.device, || {
            (
                game_texture(&target.device, size),
                stretch_pipeline(&target.device, format),
            )
        });
        target.health.check()?;
        let (game, stretch) = resources.context("create the rendering resources")?;
        Ok(Self {
            executor: threejsc_gpu::Executor::with_adapter(
                target.adapter.clone(),
                target.device.clone(),
                target.queue.clone(),
            ),
            gpu_frame_limits,
            adapter: target.adapter,
            generation: 0,
            game,
            drawn: false,
            window: Presenter {
                output: target.output,
                stretch,
                scaled: None,
                overlay: None,
                device: target.device,
                health: target.health,
            },
            queue: target.queue,
        })
    }
    /// Replays `frame` into the game texture and presents it in a surface texture at the frame's
    /// size, as a browser shows a canvas whose CSS size fills the window: copied when the sizes
    /// match and scaled with bilinear filtering otherwise. A frame whose commands do not acquire
    /// the surface keeps the last image the game drew. Until the game first draws, the window
    /// shows the frame's clear color. The commands that show the canvas go to the queue with the
    /// frame's last submission when the executor can take them.
    pub fn frame(&mut self, frame: Frame) -> Result<Rendered> {
        let started = Instant::now();
        let mut times = frame.measure.then(RenderTimes::default);
        self.window.health.check()?;
        if frame.generation != self.generation {
            self.executor = threejsc_gpu::Executor::with_adapter(
                self.adapter.clone(),
                self.window.device.clone(),
                self.queue.clone(),
            );
            self.generation = frame.generation;
            self.drawn = false;
        }
        let drawable = frame.size.0 != 0 && frame.size.1 != 0;
        if drawable {
            self.window.resize(frame.size, times.as_mut())?;
        }
        let mut acquired = None;
        let mut trailer_error = None;
        let replay = (!frame.commands.is_empty()).then(|| {
            let streams: Vec<&[u8]> = frame.commands.iter().map(Vec::as_slice).collect();
            let (window, drawn) = (&mut self.window, self.drawn);
            let queue = &self.queue;
            let mut trailer = |canvas: &wgpu::Texture, used: bool| {
                if !drawable {
                    return None;
                }
                let shown = acquired
                    .insert(window.acquire(times.as_mut()))
                    .as_mut()
                    .ok()?
                    .as_mut()?;
                let device = window.device.clone();
                match checked_surface(&device, || {
                    window.encode(shown, canvas, drawn || used, queue, &frame, times.as_mut())
                }) {
                    Ok((commands, buffer)) => {
                        shown.capture = buffer;
                        Some(commands)
                    }
                    Err(error) => {
                        trailer_error = Some(error);
                        None
                    }
                }
            };
            self.executor.measure_maps(frame.measure);
            let result = self.executor.replay_then_with_limits(
                &streams,
                Some(&mut self.game),
                Some(&mut trailer),
                self.gpu_frame_limits,
            );
            if let Some(times) = &mut times {
                times.wait += self.executor.map_time();
            }
            result
        });
        self.window.health.check()?;
        if let Some(error) = trailer_error {
            return Err(error).context("encode the host frame");
        }
        if replay.is_some() && self.executor.took_device() {
            self.window.adopt(self.executor.device(), times.as_mut())?;
            self.queue = self.executor.queue().clone();
        }
        self.drawn |= matches!(replay, Some(Ok(_))) && self.executor.surface_used();
        let acquired_in_replay = acquired.is_some();
        let shown = match acquired {
            Some(shown) => shown?,
            None if drawable => self.window.acquire(times.as_mut())?,
            None => None,
        };
        let mut capture_io = Duration::ZERO;
        let (refresh, acquire, acquire_wait) = if let Some(mut shown) = shown {
            if !(acquired_in_replay && self.executor.trailed()) {
                let device = self.window.device.clone();
                let submitted = checked_surface(&device, || {
                    let (commands, buffer) = self.window.encode(
                        &shown,
                        &self.game,
                        self.drawn,
                        &self.queue,
                        &frame,
                        times.as_mut(),
                    );
                    self.queue.submit([commands]);
                    buffer
                });
                self.window.health.check()?;
                shown.capture = submitted.context("submit the host frame")?;
            }
            if let Some(buffer) = &shown.capture {
                let captures: Vec<_> = frame.captures.iter().map(PathBuf::as_path).collect();
                let saved = self.window.save(
                    buffer,
                    &captures,
                    times
                        .as_mut()
                        .map(|times| (&mut times.wait, &mut capture_io)),
                );
                self.window.health.check()?;
                saved?;
            }
            match shown.target {
                ShownTexture::Surface(surface) => {
                    // wgpu exposes transient surface statuses on acquire, not on Queue::present.
                    let presented = measure(times.as_mut().map(|times| &mut times.present), || {
                        checked_surface(&self.window.device, || self.queue.present(surface))
                    });
                    self.window.health.check()?;
                    presented.context("present the window surface")?;
                }
                ShownTexture::Offscreen(_) => {
                    // Without a swapchain, wait for each non-captured frame so tight headless
                    // loops cannot queue an unbounded backlog on software adapters like WARP.
                    if shown.capture.is_none() {
                        measure(times.as_mut().map(|times| &mut times.wait), || {
                            wait_for_gpu(&self.window.device, Instant::now() + GPU_TIMEOUT)
                        })
                        .context("finish the offscreen frame")?;
                    }
                }
            }
            (
                (shown.acquire_wait >= Duration::from_micros(250)).then_some(shown.acquired),
                (shown.acquired - shown.acquire_wait, shown.acquired),
                shown.acquire_wait,
            )
        } else {
            let now = Instant::now();
            (None, (now, now), Duration::ZERO)
        };
        let elapsed = started.elapsed();
        if let Some(times) = &mut times {
            times.gpu = elapsed.saturating_sub(
                times.acquire + times.present + times.upload + times.wait + capture_io,
            );
        }
        Ok(Rendered {
            index: frame.index,
            generation: frame.generation,
            replay,
            cpu: elapsed - acquire_wait,
            latency: frame.started.elapsed(),
            refresh,
            acquire,
            times,
        })
    }

    pub fn shutdown(&mut self) -> Result<()> {
        let deadline = Instant::now() + GPU_TIMEOUT;
        let window = self
            .window
            .drain(deadline, None)
            .context("drain the window device");
        if self.executor.device() == &self.window.device {
            return window;
        }
        let executor =
            wait_for_gpu(self.executor.device(), deadline).context("drain the replay device");
        window.and(executor)
    }
}
impl Presenter {
    fn format(&self) -> wgpu::TextureFormat {
        match &self.output {
            TargetOutput::Window { config, .. } => config.format,
            TargetOutput::Offscreen { format, .. } => *format,
        }
    }

    fn size(&self) -> (u32, u32) {
        match &self.output {
            TargetOutput::Window { config, .. } => (config.width, config.height),
            TargetOutput::Offscreen { size, .. } => *size,
        }
    }

    fn view_formats(&self) -> &[wgpu::TextureFormat] {
        match &self.output {
            TargetOutput::Window { config, .. } => &config.view_formats,
            TargetOutput::Offscreen { .. } => &[],
        }
    }

    /// Draws the output with `device` from now on, which the game's `requestDevice()` replaced.
    /// wgpu resizes a configured swap chain in place, and the old one belongs to the old device's
    /// queue, so the new device gets a new surface. DXGI allows one swap chain per window, and the
    /// old surface's lasts while the old device's finished submissions hold its textures, which
    /// only a poll of that device frees, so the old device finishes its work first.
    fn adopt(&mut self, device: &wgpu::Device, mut times: Option<&mut RenderTimes>) -> Result<()> {
        self.drain(
            Instant::now() + GPU_TIMEOUT,
            times.as_deref_mut().map(|times| &mut times.wait),
        )
        .context("drain the previous device before adoption")?;
        if let TargetOutput::Window {
            surface,
            instance,
            handles,
            ..
        } = &mut self.output
            && !matches!(
                handles.window,
                wgpu::rwh::RawWindowHandle::AppKit(_) | wgpu::rwh::RawWindowHandle::UiKit(_)
            )
        {
            *surface = unsafe { instance.create_surface_unsafe(handles.target())? };
        }
        self.device = device.clone();
        self.health = DeviceHealth::watch(device);
        let format = self.format();
        let stretch = checked_surface(device, || stretch_pipeline(device, format));
        self.health.check()?;
        self.stretch = stretch.context("create the stretch pipeline on the new device")?;
        self.scaled = None;
        self.overlay = None;
        match &mut self.output {
            TargetOutput::Window { .. } => self
                .configure(times.map(|times| &mut times.wait))
                .context("adopt the new window device"),
            TargetOutput::Offscreen {
                texture,
                format,
                size,
            } => {
                let next = checked_surface(&self.device, || {
                    offscreen_texture(&self.device, *size, *format)
                });
                self.health.check()?;
                *texture = next.context("recreate the offscreen target on the new device")?;
                Ok(())
            }
        }
    }

    fn replace_surface(&mut self, wait: Option<&mut Duration>) -> Result<()> {
        self.drain(Instant::now() + GPU_TIMEOUT, wait)
            .context("drain the previous window surface")?;
        if let TargetOutput::Window {
            surface,
            instance,
            handles,
            ..
        } = &mut self.output
            && !matches!(
                handles.window,
                wgpu::rwh::RawWindowHandle::AppKit(_) | wgpu::rwh::RawWindowHandle::UiKit(_)
            )
        {
            *surface = unsafe { instance.create_surface_unsafe(handles.target())? };
        }
        Ok(())
    }

    fn drain(&self, deadline: Instant, wait: Option<&mut Duration>) -> Result<()> {
        self.health.check()?;
        let drained = measure(wait, || wait_for_gpu(&self.device, deadline));
        self.health.check()?;
        Ok(drained?)
    }

    fn configure(&self, wait: Option<&mut Duration>) -> Result<()> {
        let TargetOutput::Window {
            surface, config, ..
        } = &self.output
        else {
            return Ok(());
        };
        self.drain(Instant::now() + GPU_TIMEOUT, wait)
            .context("drain the window before configuring its surface")?;
        let configured = checked_surface(&self.device, || surface.configure(&self.device, config));
        self.health.check()?;
        configured.context("configure the window surface")
    }

    fn resize(
        &mut self,
        (width, height): (u32, u32),
        times: Option<&mut RenderTimes>,
    ) -> Result<()> {
        match &mut self.output {
            TargetOutput::Window { config, .. } => {
                if width != config.width || height != config.height {
                    config.width = width;
                    config.height = height;
                    self.configure(times.map(|times| &mut times.wait))
                        .context("resize the window surface")?;
                }
            }
            TargetOutput::Offscreen {
                texture,
                format,
                size,
            } => {
                if (width, height) != *size {
                    *size = (width, height);
                    let next = checked_surface(&self.device, || {
                        offscreen_texture(&self.device, *size, *format)
                    });
                    self.health.check()?;
                    *texture = next.context("resize the offscreen target")?;
                }
            }
        }
        Ok(())
    }

    fn acquire(&mut self, times: Option<&mut RenderTimes>) -> Result<Option<Shown>> {
        if let TargetOutput::Offscreen { texture, .. } = &self.output {
            return Ok(Some(Shown {
                target: ShownTexture::Offscreen(texture.clone()),
                acquire_wait: Duration::ZERO,
                acquired: Instant::now(),
                capture: None,
            }));
        }
        let (mut acquire, mut wait) = match times {
            Some(times) => (Some(&mut times.acquire), Some(&mut times.wait)),
            None => (None, None),
        };
        acquire_with_recovery(
            self,
            |window| {
                let TargetOutput::Window { surface, .. } = &window.output else {
                    unreachable!("offscreen targets return before recovery")
                };
                let started = Instant::now();
                let texture = measure(acquire.as_deref_mut(), || {
                    checked_surface(&window.device, || surface.get_current_texture())
                });
                window.health.check()?;
                surface_attempt(
                    texture.context("acquire the window surface texture")?,
                    started,
                )
            },
            |window, recovery| {
                if recovery == SurfaceRecovery::Recreate {
                    window.replace_surface(wait.as_deref_mut())?;
                }
                window.configure(wait.as_deref_mut())
            },
        )
    }
    /// Encodes showing `canvas` in the frame's output texture, or the clear color while the game
    /// has not drawn, and a copy of the result into a new buffer when `capture` is set.
    fn encode(
        &mut self,
        shown: &Shown,
        canvas: &wgpu::Texture,
        drawn: bool,
        queue: &wgpu::Queue,
        frame: &Frame,
        times: Option<&mut RenderTimes>,
    ) -> (wgpu::CommandBuffer, Option<wgpu::Buffer>) {
        let target = shown.texture();
        let (width, height) = self.size();
        let format = self.format();
        let capture = !frame.captures.is_empty();
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame"),
            });
        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let capture_texture = (capture && !target.usage().contains(wgpu::TextureUsages::COPY_SRC))
            .then(|| {
                self.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("capture image"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: target.format(),
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: self.view_formats(),
                })
            });
        let destinations = std::iter::once(target).chain(capture_texture.as_ref());
        if !drawn {
            let [r, g, b, a] = frame.clear;
            let [r, g, b] = if target.format().is_srgb() {
                [r, g, b].map(srgb_to_linear)
            } else {
                [r, g, b]
            };
            for dest in destinations.clone() {
                let view = dest.create_view(&Default::default());
                window_pass(&mut encoder, &view, wgpu::Color { r, g, b, a });
            }
        } else if canvas.size() == size
            && canvas.format() == target.format()
            && target.usage().contains(wgpu::TextureUsages::COPY_DST)
            && capture_texture.is_none()
        {
            encoder.copy_texture_to_texture(canvas.as_image_copy(), target.as_image_copy(), size);
        } else {
            if self
                .scaled
                .as_ref()
                .is_none_or(|(copy, _)| copy.size() != canvas.size())
            {
                self.scaled = Some(scaled(&self.device, &self.stretch, canvas));
            }
            let (copy, group) = self.scaled.as_ref().expect("scaled matches the canvas");
            encoder.copy_texture_to_texture(
                canvas.as_image_copy(),
                copy.as_image_copy(),
                canvas.size(),
            );
            for dest in destinations.clone() {
                let view = dest.create_view(&Default::default());
                let mut pass = window_pass(&mut encoder, &view, wgpu::Color::TRANSPARENT);
                pass.set_pipeline(&self.stretch);
                pass.set_bind_group(0, group, &[]);
                pass.draw(0..3, 0..1);
            }
        }
        if let Some(overlay) = &frame.overlay {
            self.overlay
                .get_or_insert_with(|| Compositor::new(&self.device, format))
                .encode(
                    &self.device,
                    queue,
                    &mut encoder,
                    destinations,
                    overlay,
                    times.map(|times| &mut times.upload),
                );
        }
        let capture = capture.then(|| {
            let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("capture"),
                size: u64::from(self.stride()) * u64::from(height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: capture_texture.as_ref().unwrap_or(target),
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(self.stride()),
                        rows_per_image: Some(height),
                    },
                },
                size,
            );
            buffer
        });
        (encoder.finish(), capture)
    }
    fn stride(&self) -> u32 {
        let (width, _) = self.size();
        (width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT
    }
    /// Writes the captured image in `buffer`, which a submission has filled, to each capture path.
    fn save(
        &self,
        buffer: &wgpu::Buffer,
        captures: &[&Path],
        times: Option<(&mut Duration, &mut Duration)>,
    ) -> Result<()> {
        let started = times.is_some().then(Instant::now);
        let (width, height) = self.size();
        let stride = self.stride();
        let slice = buffer.slice(..);
        map_buffer(
            &self.device,
            slice,
            wgpu::MapMode::Read,
            Instant::now() + GPU_TIMEOUT,
        )
        .context("map the capture buffer")?;
        let data = slice.get_mapped_range().inspect_err(|_| buffer.unmap())?;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        let bgra = self.format().remove_srgb_suffix() == CANVAS_FORMAT;
        for row in data.chunks(stride as usize).take(height as usize) {
            for pixel in row[..(width * 4) as usize].as_chunks::<4>().0 {
                rgba.extend_from_slice(&if bgra {
                    [pixel[2], pixel[1], pixel[0], pixel[3]]
                } else {
                    *pixel
                });
            }
        }
        drop(data);
        buffer.unmap();
        let io_started = if let Some(started) = started {
            let now = Instant::now();
            Some((now, now.duration_since(started)))
        } else {
            None
        };
        for path in captures {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            image::save_buffer(path, &rgba, width, height, image::ColorType::Rgba8)?;
        }
        if let Some(((wait, io), (started, readback))) = times.zip(io_started) {
            *wait += readback;
            *io += started.elapsed();
        }
        Ok(())
    }
}

fn srgb_to_linear(channel: f64) -> f64 {
    if channel <= 0.04045 {
        channel / 12.92
    } else {
        ((channel + 0.055) / 1.055).powf(2.4)
    }
}

/// A render pass over the window that starts from `clear`.
fn window_pass<'a>(
    encoder: &'a mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    clear: wgpu::Color,
) -> wgpu::RenderPass<'a> {
    encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("window"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(clear),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    })
}

fn stretch_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::include_wgsl!("stretch.wgsl"));
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("stretch"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: wgpu::PipelineCompilationOptions {
                constants: &[("decode_srgb", if format.is_srgb() { 1.0 } else { 0.0 })],
                ..Default::default()
            },
            targets: &[Some(format.into())],
        }),
        multiview_mask: None,
        cache: None,
    })
}

/// A texture with `game`'s size and format that `stretch` samples with bilinear filtering, as a
/// browser scales a canvas, and its bind group.
fn scaled(
    device: &wgpu::Device,
    stretch: &wgpu::RenderPipeline,
    game: &wgpu::Texture,
) -> (wgpu::Texture, wgpu::BindGroup) {
    let copy = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("scaled"),
        size: game.size(),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: game.format(),
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("scaled"),
        layout: &stretch.get_bind_group_layout(0),
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    &copy.create_view(&Default::default()),
                ),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });
    (copy, group)
}

/// A texture with the initial size and the format and usages a stream sees on the canvas.
fn game_texture(device: &wgpu::Device, (width, height): (u32, u32)) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some("game"),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: CANVAS_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_preferences_are_platform_specific() {
        use wgpu::Backend::*;
        assert_eq!(backend_order("windows"), &[Dx12, Vulkan, Gl]);
        assert_eq!(backend_order("linux"), &[Vulkan, Gl]);
        assert_eq!(backend_order("macos"), &[Metal]);
    }

    #[test]
    fn offscreen_adapter_rank_prefers_hardware_then_platform_software() {
        let linux = backend_order("linux");
        let discrete = offscreen_adapter_rank(
            linux,
            wgpu::Backend::Vulkan,
            wgpu::DeviceType::DiscreteGpu,
            "RTX",
        );
        let integrated = offscreen_adapter_rank(
            linux,
            wgpu::Backend::Vulkan,
            wgpu::DeviceType::IntegratedGpu,
            "Intel",
        );
        let lavapipe = offscreen_adapter_rank(
            linux,
            wgpu::Backend::Vulkan,
            wgpu::DeviceType::Cpu,
            "llvmpipe",
        );
        let gl_cpu =
            offscreen_adapter_rank(linux, wgpu::Backend::Gl, wgpu::DeviceType::Cpu, "llvmpipe");
        assert!(discrete < integrated);
        assert!(integrated < lavapipe);
        assert!(lavapipe < gl_cpu);
        assert_eq!(
            offscreen_adapter_rank(linux, wgpu::Backend::Dx12, wgpu::DeviceType::Cpu, "WARP"),
            None
        );
    }

    #[test]
    fn surface_formats_prefer_the_canvas_then_other_8_bit_formats() {
        use wgpu::TextureFormat::*;
        assert_eq!(surface_format(&[Rgba8Unorm, Bgra8Unorm]), Some(Bgra8Unorm));
        assert_eq!(
            surface_format(&[Bgra8UnormSrgb, Rgba8Unorm]),
            Some(Rgba8Unorm)
        );
        assert_eq!(surface_format(&[Rgba8UnormSrgb]), Some(Rgba8UnormSrgb));
        assert_eq!(surface_format(&[Rgba16Float]), None);
    }

    #[test]
    fn surface_with_no_copy_usages_can_still_present() {
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        let caps = wgpu::SurfaceCapabilities {
            formats: vec![wgpu::TextureFormat::Rgba8Unorm],
            present_modes: vec![wgpu::PresentMode::Fifo],
            usages: usage,
            ..Default::default()
        };
        let config = surface_config(caps, (0, 720), false).unwrap();
        assert_eq!(config.usage, usage);
        assert_eq!(config.format, wgpu::TextureFormat::Rgba8Unorm);
        assert_eq!((config.width, config.height), (1, 720));
        assert_eq!(config.present_mode, wgpu::PresentMode::Fifo);
    }

    #[test]
    fn no_vsync_prefers_immediate_then_mailbox_then_fifo() {
        use wgpu::PresentMode::*;
        assert_eq!(present_mode(&[Fifo, Mailbox, Immediate], false), Immediate);
        assert_eq!(present_mode(&[Fifo, Mailbox], false), Mailbox);
        assert_eq!(present_mode(&[Fifo], false), Fifo);
        assert_eq!(present_mode(&[Fifo, Mailbox, Immediate], true), Fifo);
    }

    #[test]
    fn acquisition_statuses_skip_recover_or_fail() {
        use wgpu::CurrentSurfaceTexture::*;
        let started = Instant::now();
        for status in [Timeout, Occluded] {
            assert!(matches!(
                surface_attempt(status, started),
                Ok(SurfaceAttempt::Skip)
            ));
        }
        assert!(matches!(
            surface_attempt(Outdated, started),
            Ok(SurfaceAttempt::Recover(SurfaceRecovery::Reconfigure))
        ));
        assert!(matches!(
            surface_attempt(Lost, started),
            Ok(SurfaceAttempt::Recover(SurfaceRecovery::Recreate))
        ));
        assert!(surface_attempt(Validation, started).is_err());
    }

    #[test]
    fn recovery_retries_only_when_the_surface_needs_it() -> Result<()> {
        use SurfaceRecovery::{Reconfigure, Recreate};
        for (end, expected) in [
            (SurfaceAttempt::Ready(7), Some(7)),
            (SurfaceAttempt::Skip, None),
        ] {
            let mut attempts = [
                SurfaceAttempt::Recover(Reconfigure),
                SurfaceAttempt::Recover(Recreate),
                end,
            ]
            .into_iter();
            let mut recovery = Vec::new();
            let shown = acquire_with_recovery(
                &mut recovery,
                |_| {
                    Ok(attempts
                        .next()
                        .expect("must not acquire after success or skip"))
                },
                |recovery, action| {
                    recovery.push(action);
                    Ok(())
                },
            )?;
            assert_eq!(shown, expected);
            assert_eq!(recovery, [Reconfigure, Recreate]);
        }
        Ok(())
    }

    #[test]
    fn repeated_loss_stops_after_two_repairs() {
        let mut steps = (0, 0);
        let result = acquire_with_recovery::<_, ()>(
            &mut steps,
            |(attempts, _)| {
                *attempts += 1;
                Ok(SurfaceAttempt::Recover(SurfaceRecovery::Recreate))
            },
            |(_, repairs), _| {
                *repairs += 1;
                Ok(())
            },
        );
        assert_eq!(steps, (3, 2));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("after 2 recovery attempts")
        );
    }

    #[test]
    fn a_failed_repair_keeps_its_diagnostic() {
        let result = acquire_with_recovery::<_, ()>(
            &mut (),
            |_| Ok(SurfaceAttempt::Recover(SurfaceRecovery::Reconfigure)),
            |_, _| bail!("out of memory"),
        );
        assert_eq!(
            format!("{:#}", result.unwrap_err()),
            "surface recovery (Reconfigure): out of memory"
        );
    }
}
