use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::{FrameLimits, GPU_TIMEOUT, decode_frame, map_buffer};

fn timed_map(
    device: &wgpu::Device,
    slice: wgpu::BufferSlice<'_>,
    mode: wgpu::MapMode,
    deadline: Instant,
    time: &mut Option<Duration>,
) -> Result<(), crate::wait::WaitError> {
    let started = time.is_some().then(Instant::now);
    let result = map_buffer(device, slice, mode, deadline);
    if let Some((time, started)) = time.as_mut().zip(started) {
        *time += started.elapsed();
    }
    result
}

struct Buffer {
    raw: wgpu::Buffer,
    size: u64,
    /// The usages the stream created the buffer with. `raw` can have more, as `hidden_usages` says.
    usage: wgpu::BufferUsages,
    destroyed: bool,
    /// Whether the buffer is mapped, at creation or by `MAP_BUFFER`, and its unmap has not reached the executor.
    mapped: bool,
}

/// The usages a buffer created with `usage` gets beyond it. Where a timestamp tick is not a nanosecond, a resolve
/// converts its timestamps in place in its destination through a storage binding. wgpu validates the usages `raw` has,
/// so a bind group checks that such a buffer has a binding usage of its own. One that the stream gave `UNIFORM` and
/// not `STORAGE` can still bind as storage there, where Edge raises an error.
fn hidden_usages(usage: wgpu::BufferUsages, converts: bool) -> wgpu::BufferUsages {
    if converts && usage.contains(wgpu::BufferUsages::QUERY_RESOLVE) {
        wgpu::BufferUsages::STORAGE
    } else {
        wgpu::BufferUsages::empty()
    }
}

struct QuerySet {
    raw: wgpu::QuerySet,
    count: u32,
    destroyed: bool,
}

/// Converts resolved timestamps from the adapter's ticks to the nanoseconds WebGPU gives, in place, by multiplying
/// each by `multiplier / 2^shift` in 16-bit limbs, as Dawn does.
struct TimestampConversion {
    pipeline: wgpu::ComputePipeline,
    multiplier: u32,
    shift: u32,
}

const TIMESTAMP_CONVERSION: &str = "
struct Params { count: u32, multiplier: u32, shift: u32, unused: u32 }
@group(0) @binding(0) var<storage, read_write> times: array<vec2u>;
@group(0) @binding(1) var<uniform> params: Params;
@compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3u) {
    if (id.x >= params.count) { return; }
    let time = times[id.x];
    var limbs = array<u32, 5>(time.x & 0xffffu, time.x >> 16u, time.y & 0xffffu, time.y >> 16u, 0u);
    var carry = 0u;
    for (var i = 0u; i < 4u; i++) {
        let value = limbs[i] * params.multiplier + carry;
        limbs[i] = value & 0xffffu;
        carry = value >> 16u;
    }
    limbs[4] = carry;
    for (var i = 0u; i < 4u; i++) {
        limbs[i] = (limbs[i] >> params.shift) | ((limbs[i + 1u] << (16u - params.shift)) & 0xffffu);
    }
    times[id.x] = vec2u(limbs[0] | (limbs[1] << 16u), limbs[2] | (limbs[3] << 16u));
}";

/// The `CREATE_BUFFER` usage bit that creates the buffer mapped, as `mappedAtCreation` does, until
/// its `UNMAP_BUFFER`.
const MAPPED_AT_CREATION: u32 = 1 << 31;

struct Texture {
    raw: wgpu::Texture,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    layers: u32,
    mips: u32,
    samples: u32,
    usage: wgpu::TextureUsages,
    destroyed: bool,
}

/// A bind group and the buffers and textures it binds, which a pass that sets it uses.
struct BindGroup {
    raw: wgpu::BindGroup,
    buffers: Vec<u32>,
    textures: Vec<u32>,
}

/// How an encoder command uses a buffer or texture, from best to worst. A command that uses
/// several is as bad as its worst one.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Use {
    Live,
    /// Destroyed in this replay. wgpu keeps its memory to the end of the replay, so the command
    /// still encodes and validates, as in WebGPU, and the submit that holds it fails.
    Destroyed,
    /// Destroyed in an earlier replay, so the executor no longer has it and wgpu cannot encode the
    /// command. The stream names only handles that JavaScript created, so a missing one is freed.
    Freed,
    /// Invalid due to a previous error.
    Invalid,
}

/// Why the commands of the open render pass are ignored, as WebGPU ignores an invalid pass's.
enum Ignored {
    /// The pass is invalid, so its end raises this error and makes its encoder invalid.
    Invalid(String),
    /// The pass uses a freed buffer or texture. Its submit fails, so nothing in the pass would run.
    Freed,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Response {
    /// A shader's compilation message, or `None` when it compiled.
    Compilation {
        request: u32,
        message: Option<String>,
    },
    Readback {
        request: u32,
        bytes: Vec<u8>,
    },
    /// The first error that a popped error scope captured, or `None`.
    Scope {
        request: u32,
        error: Option<(wgpu::ErrorFilter, String)>,
    },
    /// An error that no error scope captured, or a readback's error when `request` names it.
    Error {
        frame: u32,
        command: usize,
        request: Option<u32>,
        label: Option<String>,
        filter: wgpu::ErrorFilter,
        message: String,
    },
}

/// An open error scope, which captures the first error of its filter that no inner scope does.
struct ErrorScope {
    filter: wgpu::ErrorFilter,
    error: Option<String>,
}

/// What the queue has done to this frame's surface. A browser gives each frame a transparent black
/// canvas texture, so the first use clears it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SurfaceClear {
    /// The frame acquired the surface and nothing that clears or writes it has reached the queue.
    Needed,
    /// The open encoder holds a pass that clears the surface.
    Encoded,
    /// The queue has cleared or written the surface, or the frame did not acquire it.
    Done,
}

/// Encodes host work that reads the canvas after a frame, such as showing it in the window. It
/// receives the canvas and whether the frame acquired it, and returns `None` when it cannot encode.
pub type Trailer<'a> = &'a mut dyn FnMut(&wgpu::Texture, bool) -> Option<wgpu::CommandBuffer>;

impl TimestampConversion {
    fn new(device: &wgpu::Device, period: f32) -> Self {
        let scaled = |shift: u32| (f64::from(period) * f64::from(1u32 << shift)).round();
        let shift = (0..=16)
            .rev()
            .find(|&shift| scaled(shift) < 65536.0)
            .unwrap_or(0);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("timestamp conversion"),
            source: wgpu::ShaderSource::Wgsl(TIMESTAMP_CONVERSION.into()),
        });
        Self {
            pipeline: device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some("timestamp conversion"),
                layout: None,
                module: &module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            }),
            multiplier: scaled(shift).min(65535.0) as u32,
            shift,
        }
    }

    /// Encodes the conversion of the `count` timestamps at `offset` in `buffer`, which has storage usage.
    fn encode(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        buffer: &wgpu::Buffer,
        offset: u64,
        count: u32,
    ) -> Result<(), String> {
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("timestamp conversion"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: true,
        });
        params
            .get_mapped_range_mut(..)
            .map_err(|error| error.to_string())?
            .copy_from_slice(
                &[count, self.multiplier, self.shift, 0]
                    .map(u32::to_le_bytes)
                    .concat(),
            );
        params.unmap();
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("timestamp conversion"),
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset,
                        size: std::num::NonZeroU64::new(u64::from(count) * 8),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
        Ok(())
    }
}

/// The most bytes of buffer writes a batch stages, unless the device's buffers can hold less. A write that would take
/// it past its limit sends the batch first, and a larger one goes to the queue alone.
const BATCH_BYTES: usize = 1 << 22;

/// Queue work that the executor holds back and sends in one `queue.submit`, in the order WebGPU's queue runs it. wgpu
/// runs a `queue.write_buffer` before the whole of the next submit, so the batch stages its writes in its own upload
/// and copies them between its command buffers.
struct Batch {
    /// The most bytes the batch stages: `BATCH_BYTES`, or the device's `max_buffer_size` when that is smaller, since
    /// the upload is one buffer.
    limit: usize,
    bytes: Vec<u8>,
    /// Each write's destination, its offset there, and its bytes' range in `bytes`.
    writes: Vec<(wgpu::Buffer, u64, std::ops::Range<u64>)>,
    /// Each command buffer, after the number of writes before it.
    commands: Vec<(usize, wgpu::CommandBuffer)>,
}

impl Batch {
    fn new(device: &wgpu::Device) -> Self {
        let max = usize::try_from(device.limits().max_buffer_size).unwrap_or(usize::MAX);
        Self {
            limit: BATCH_BYTES.min(max),
            bytes: Vec::new(),
            writes: Vec::new(),
            commands: Vec::new(),
        }
    }

    fn is_empty(&self) -> bool {
        self.writes.is_empty() && self.commands.is_empty()
    }

    fn command(&mut self, commands: wgpu::CommandBuffer) {
        self.commands.push((self.writes.len(), commands));
    }

    fn write(&mut self, buffer: &wgpu::Buffer, offset: u64, bytes: &[u8]) {
        let start = self.bytes.len() as u64;
        self.bytes.extend_from_slice(bytes);
        self.writes
            .push((buffer.clone(), offset, start..self.bytes.len() as u64));
    }

    /// The batch's command buffers in queue order, each after a copy of the writes before it from one upload. When the
    /// upload can't be created, as when the device is out of memory or lost, the batch's work is dropped.
    fn take(&mut self, device: &wgpu::Device) -> Result<Vec<wgpu::CommandBuffer>, String> {
        let upload = if self.bytes.is_empty() {
            None
        } else {
            let upload = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("buffer writes"),
                size: self.bytes.len() as u64,
                // With `MAP_WRITE`, wgpu maps the upload itself rather than a staging copy of it.
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            });
            let filled = upload
                .get_mapped_range_mut(..)
                .map(|mut range| range.copy_from_slice(&self.bytes));
            if let Err(error) = filled {
                self.clear();
                return Err(error.to_string());
            }
            upload.unmap();
            Some(upload)
        };
        let mut sent = Vec::with_capacity(2 * self.commands.len() + 1);
        let mut copied = 0;
        let mut copy = |sent: &mut Vec<wgpu::CommandBuffer>, writes: usize| {
            if let Some(upload) = upload.as_ref().filter(|_| writes > copied) {
                let mut encoder = device.create_command_encoder(&Default::default());
                for (buffer, offset, bytes) in &self.writes[copied..writes] {
                    encoder.copy_buffer_to_buffer(
                        upload,
                        bytes.start,
                        buffer,
                        *offset,
                        bytes.end - bytes.start,
                    );
                }
                sent.push(encoder.finish());
                copied = writes;
            }
        };
        for (writes, commands) in self.commands.drain(..) {
            copy(&mut sent, writes);
            sent.push(commands);
        }
        copy(&mut sent, self.writes.len());
        self.clear();
        Ok(sent)
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.writes.clear();
        self.commands.clear();
    }
}

/// The queue calls an executor made, which tests bound.
#[cfg(test)]
#[derive(Default)]
struct QueueCalls {
    submits: std::cell::Cell<usize>,
    writes: std::cell::Cell<usize>,
}

#[cfg(test)]
impl QueueCalls {
    fn submit(&self) {
        self.submits.set(self.submits.get() + 1);
    }

    fn write(&self) {
        self.writes.set(self.writes.get() + 1);
    }

    fn take(&self) -> (usize, usize) {
        (self.submits.take(), self.writes.take())
    }
}

/// The resources that stream handles name. As in WebGPU, a create that fails validation leaves an
/// invalid object, here `None`: using it raises an error, and destroying it raises nothing.
pub struct Executor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    /// The adapter that a `REQUEST_DEVICE` with other limits or features takes a new device from.
    adapter: Option<wgpu::Adapter>,
    buffers: HashMap<u32, Option<Buffer>>,
    shaders: HashMap<u32, Option<wgpu::ShaderModule>>,
    textures: HashMap<u32, Option<Texture>>,
    /// Each view's texture and the view.
    views: HashMap<u32, (u32, Option<wgpu::TextureView>)>,
    samplers: HashMap<u32, Option<wgpu::Sampler>>,
    bind_group_layouts: HashMap<u32, Option<wgpu::BindGroupLayout>>,
    bind_groups: HashMap<u32, Option<BindGroup>>,
    pipeline_layouts: HashMap<u32, Option<wgpu::PipelineLayout>>,
    render_pipelines: HashMap<u32, Option<wgpu::RenderPipeline>>,
    compute_pipelines: HashMap<u32, Option<wgpu::ComputePipeline>>,
    query_sets: HashMap<u32, Option<QuerySet>>,
    /// The device's timestamp conversion, made at its first resolve where a tick is not a nanosecond.
    conversion: Option<TimestampConversion>,
    /// Each render bundle's validity. A pass copies a bundle's commands when it executes it.
    render_bundles: HashMap<u32, Option<()>>,
    labels: HashMap<u32, String>,
    frame: u32,
    pipeline: Option<u32>,
    pass_view: Option<u32>,
    /// The vertex slots that the pass bound to an empty range, which wgpu cannot bind.
    empty_vertex_slots: u64,
    /// Whether the pass bound its index buffer to an empty range.
    empty_index: bool,
    encoder: Option<wgpu::CommandEncoder>,
    render_pass: Option<wgpu::RenderPass<'static>>,
    compute_pass: Option<wgpu::ComputePass<'static>>,
    /// Whether the open pass, valid or ignored, is a compute pass.
    computing: bool,
    render_pass_scope: Option<wgpu::ErrorScopeGuard>,
    /// Why the open render pass's commands are ignored, if they are.
    ignored_pass: Option<Ignored>,
    /// Whether the open encoder holds an invalid pass, so that nothing in it runs and its submit
    /// fails, as WebGPU rejects an invalid command buffer.
    invalid_encoder: bool,
    /// The kind of the first destroyed buffer or texture that the open encoder uses, whose submit
    /// raises one error and runs nothing, as in WebGPU.
    destroyed_use: Option<&'static str>,
    /// The buffers and textures destroyed in this replay, which wgpu frees at its end.
    destroyed: Vec<u32>,
    /// Whether this replay took a new device, whose canvas the host's window must adopt.
    new_device: bool,
    map_time: Option<Duration>,
    /// Whether the canvas was configured after the last acquire. Edge's first acquire after a
    /// configure raises its size error twice when it cannot create the canvas texture.
    configured: bool,
    /// The canvas texture that `ACQUIRE_SURFACE` bound in this frame, which replaces the shown
    /// canvas at the end of the replay unless a resize discards it first.
    surface: Option<wgpu::Texture>,
    /// The canvas texture that a configure in this frame expired, which an acquire of its size
    /// later in the frame takes back with what the frame drew, as Edge does.
    expired: Option<wgpu::Texture>,
    /// The canvas the host shows, as the replay started.
    shown: Option<wgpu::Texture>,
    /// What replaces the shown canvas at the end of the replay: the bound canvas texture, or a
    /// transparent one after a configure, an unconfigure, or an acquire that has no texture.
    next: Option<wgpu::Texture>,
    /// The canvas texture that the last frame replaced or a resize discarded, which the next
    /// acquire of its size reuses, so frames alternate between two textures.
    spare: Option<wgpu::Texture>,
    surface_handles: Vec<u32>,
    surface_used: bool,
    trailed: bool,
    surface_clear: SurfaceClear,
    /// The errors a command raises besides its result, by filter: wgpu's errors outside the
    /// executor's own error scopes, and the further errors WebGPU raises for the command.
    uncaptured: Arc<Mutex<Vec<(wgpu::ErrorFilter, String)>>>,
    /// The stream's open error scopes, innermost last. They outlast a frame, as in WebGPU.
    scopes: Vec<ErrorScope>,
    /// The queue work since the last `queue.submit`, which reaches the queue by the end of the replay.
    batch: Batch,
    /// How many buffers are mapped. While one is, wgpu fails a submit that uses it, so each submit goes to the queue at
    /// once and fails alone, as in WebGPU.
    mapped_buffers: usize,
    #[cfg(test)]
    calls: QueueCalls,
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}
fn size(bytes: &[u8], expected: usize) -> Result<(), String> {
    if bytes.len() != expected {
        return Err(format!(
            "expected {expected} payload bytes, got {}",
            bytes.len()
        ));
    }
    Ok(())
}

/// The slice of `buffer` that a pass binds, or `None` for an empty range, which WebGPU binds and
/// wgpu cannot.
fn buffer_slice(
    buffer: &Buffer,
    offset: u64,
    size: u64,
    usage: wgpu::BufferUsages,
) -> Result<Option<wgpu::BufferSlice<'_>>, String> {
    if !buffer.usage.contains(usage) || offset > buffer.size {
        return Err("invalid render buffer range".into());
    }
    let end = if size == 0 {
        buffer.size
    } else {
        offset
            .checked_add(size)
            .ok_or("invalid render buffer range")?
    };
    if end > buffer.size {
        return Err("invalid render buffer range".into());
    }
    Ok((end > offset).then(|| buffer.raw.slice(offset..end)))
}

/// The entry a command names: an unknown handle is an error in the stream, and `None` is an
/// invalid object.
fn entry<'a, T>(
    table: &'a HashMap<u32, Option<T>>,
    handle: u32,
    kind: &str,
) -> Result<Option<&'a T>, String> {
    table
        .get(&handle)
        .map(Option::as_ref)
        .ok_or_else(|| format!("unknown {kind} handle"))
}

/// The valid object a command names, as WebGPU raises an error for a use of an invalid one.
fn valid<'a, T>(
    table: &'a HashMap<u32, Option<T>>,
    handle: u32,
    kind: &str,
) -> Result<&'a T, String> {
    entry(table, handle, kind)?.ok_or_else(|| invalid(kind))
}

fn invalid(kind: &str) -> String {
    format!("the {kind} is invalid due to a previous error")
}

/// Stores a create's result under its handle: the object, or an invalid object with the create's
/// error.
fn keep<T>(
    table: &mut HashMap<u32, Option<T>>,
    handle: u32,
    result: Result<T, String>,
) -> Result<Option<Response>, String> {
    let (object, result) = match result {
        Ok(object) => (Some(object), Ok(None)),
        Err(error) => (None, Err(error)),
    };
    table.insert(handle, object);
    result
}

/// The texture side of a copy: its handle, mip and origin from word `first` on.
fn copy_image<'a>(
    textures: &'a HashMap<u32, Option<Texture>>,
    payload: &[u8],
    first: usize,
) -> Result<wgpu::TexelCopyTextureInfo<'a>, String> {
    let word = |index: usize| u32_at(payload, index * 4);
    Ok(wgpu::TexelCopyTextureInfo {
        texture: &valid(textures, word(first), "texture")?.raw,
        mip_level: word(first + 1),
        origin: wgpu::Origin3d {
            x: word(first + 2),
            y: word(first + 3),
            z: word(first + 4),
        },
        aspect: wgpu::TextureAspect::All,
    })
}

/// A pass's timestamp writes from `at` in `payload`: the query set handle and the two indexes, or `None`.
fn timestamp_writes(payload: &[u8], at: usize) -> Option<(u32, Option<u32>, Option<u32>)> {
    let index = |offset| Some(u32_at(payload, at + offset)).filter(|index| *index != u32::MAX);
    let set = u32_at(payload, at);
    (set != 0).then(|| (set, index(4), index(8)))
}

/// How a command uses the buffer or texture `handle` names in `table`.
fn usage<T>(table: &HashMap<u32, Option<T>>, handle: u32, destroyed: impl Fn(&T) -> bool) -> Use {
    match table.get(&handle) {
        None => Use::Freed,
        Some(None) => Use::Invalid,
        Some(Some(object)) if destroyed(object) => Use::Destroyed,
        Some(Some(_)) => Use::Live,
    }
}

fn report_uncaptured(
    device: &wgpu::Device,
    uncaptured: &Arc<Mutex<Vec<(wgpu::ErrorFilter, String)>>>,
) {
    let errors = uncaptured.clone();
    device.on_uncaptured_error(Arc::new(move |error| {
        let filter = match error {
            wgpu::Error::OutOfMemory { .. } => wgpu::ErrorFilter::OutOfMemory,
            wgpu::Error::Validation { .. } => wgpu::ErrorFilter::Validation,
            wgpu::Error::Internal { .. } => wgpu::ErrorFilter::Internal,
        };
        errors.lock().unwrap().push((filter, error.to_string()));
    }));
}

/// The active render pass, or `None` inside an ignored pass.
fn active<'a>(
    pass: &'a mut Option<wgpu::RenderPass<'static>>,
    invalid: &Option<Ignored>,
) -> Result<Option<&'a mut wgpu::RenderPass<'static>>, String> {
    match pass {
        Some(pass) => Ok(Some(pass)),
        None if invalid.is_some() => Ok(None),
        None => Err("no active render pass".into()),
    }
}

impl Executor {
    /// Replaces the device's uncaptured-error handler, whose default panics, so that a stream
    /// can only produce error responses.
    pub fn new(device: wgpu::Device, queue: wgpu::Queue) -> Self {
        let uncaptured = Arc::new(Mutex::new(Vec::new()));
        report_uncaptured(&device, &uncaptured);
        let batch = Batch::new(&device);
        Self {
            device,
            queue,
            adapter: None,
            buffers: HashMap::new(),
            shaders: HashMap::new(),
            textures: HashMap::new(),
            views: HashMap::new(),
            samplers: HashMap::new(),
            bind_group_layouts: HashMap::new(),
            bind_groups: HashMap::new(),
            pipeline_layouts: HashMap::new(),
            render_pipelines: HashMap::new(),
            compute_pipelines: HashMap::new(),
            query_sets: HashMap::new(),
            conversion: None,
            render_bundles: HashMap::new(),
            labels: HashMap::new(),
            frame: 0,
            pipeline: None,
            pass_view: None,
            empty_vertex_slots: 0,
            empty_index: false,
            encoder: None,
            render_pass: None,
            compute_pass: None,
            computing: false,
            render_pass_scope: None,
            ignored_pass: None,
            invalid_encoder: false,
            destroyed_use: None,
            destroyed: Vec::new(),
            new_device: false,
            map_time: None,
            configured: false,
            surface: None,
            expired: None,
            shown: None,
            next: None,
            spare: None,
            surface_handles: Vec::new(),
            surface_used: false,
            trailed: false,
            surface_clear: SurfaceClear::Done,
            uncaptured,
            scopes: Vec::new(),
            batch,
            mapped_buffers: 0,
            #[cfg(test)]
            calls: QueueCalls::default(),
        }
    }

    /// An executor whose `REQUEST_DEVICE` records can take a new device from `adapter`, as each
    /// `requestDevice()` in a browser does, when they ask for other limits or features.
    pub fn with_adapter(adapter: wgpu::Adapter, device: wgpu::Device, queue: wgpu::Queue) -> Self {
        Self {
            adapter: Some(adapter),
            ..Self::new(device, queue)
        }
    }

    /// The device the executor replays on. A `REQUEST_DEVICE` can replace it, and the host draws
    /// the canvas with it.
    pub fn device(&self) -> &wgpu::Device {
        &self.device
    }

    pub fn queue(&self) -> &wgpu::Queue {
        &self.queue
    }

    /// Whether the last replay took a new device, on which the host must draw the canvas.
    pub fn took_device(&self) -> bool {
        self.new_device
    }

    fn handle_used(&self, handle: u32) -> bool {
        handle == 0
            || self.buffers.contains_key(&handle)
            || self.shaders.contains_key(&handle)
            || self.textures.contains_key(&handle)
            || self.views.contains_key(&handle)
            || self.samplers.contains_key(&handle)
            || self.bind_group_layouts.contains_key(&handle)
            || self.bind_groups.contains_key(&handle)
            || self.pipeline_layouts.contains_key(&handle)
            || self.render_pipelines.contains_key(&handle)
            || self.compute_pipelines.contains_key(&handle)
            || self.query_sets.contains_key(&handle)
            || self.render_bundles.contains_key(&handle)
    }

    /// Whether a render or compute pass is open, valid or ignored.
    fn pass_open(&self) -> bool {
        self.render_pass.is_some() || self.compute_pass.is_some() || self.ignored_pass.is_some()
    }

    /// The handle whose label names the resource a command creates, uses, or draws with.
    fn subject(&self, opcode: u16, payload: &[u8]) -> Option<u32> {
        let at = |offset: usize| (payload.len() >= offset + 4).then(|| u32_at(payload, offset));
        match opcode {
            16 | 17 | 18 | 27 | 28 | 56 => at(4),
            14 if at(0) == Some(0) => payload.len().checked_sub(44).and_then(at),
            14 => at(8),
            23 | 24 | 51 | 52 => self.pipeline,
            25 | 26 => self.pass_view,
            34 | 35 | 37 | 43..=47 | 50 | 53 => None,
            _ => at(0),
        }
    }

    fn label(&self, handle: Option<u32>) -> Option<String> {
        handle.and_then(|handle| self.labels.get(&handle).cloned())
    }

    fn set_label(&mut self, handle: u32, label: &str) {
        if label.is_empty() {
            self.labels.remove(&handle);
        } else {
            self.labels.insert(handle, label.to_owned());
        }
    }

    /// Replays one frame. `canvas` is the texture that `ACQUIRE_SURFACE` binds for this frame only.
    /// An acquire at another size replaces it with a texture of that size, as a browser replaces a
    /// resized canvas's drawing buffer.
    pub fn replay(
        &mut self,
        frame: &[u8],
        canvas: Option<&mut wgpu::Texture>,
    ) -> Result<Vec<Response>, crate::DecodeError> {
        self.replay_then(&[frame], canvas, None)
    }

    /// Replays one frame like `replay`, from the streams the page submitted in it, in order. An
    /// error names its own stream's frame and the command's index in that stream. When the last
    /// stream ends with `SUBMIT` and the canvas needs no clear after it, `trailer`'s commands go to
    /// the queue in that submission, which saves the host a submission per frame. `trailed` says
    /// whether they reached the queue.
    pub fn replay_then(
        &mut self,
        streams: &[&[u8]],
        canvas: Option<&mut wgpu::Texture>,
        trailer: Option<Trailer<'_>>,
    ) -> Result<Vec<Response>, crate::DecodeError> {
        self.replay_then_with_limits(streams, canvas, trailer, FrameLimits::default())
    }

    /// Replays one frame with explicit limits on its total encoded bytes and records.
    pub fn replay_then_with_limits(
        &mut self,
        streams: &[&[u8]],
        canvas: Option<&mut wgpu::Texture>,
        mut trailer: Option<Trailer<'_>>,
        limits: FrameLimits,
    ) -> Result<Vec<Response>, crate::DecodeError> {
        self.trailed = false;
        self.new_device = false;
        let streams = decode_frame(streams, limits)?;
        self.shown = canvas.as_deref().cloned();
        self.surface = None;
        self.next = None;
        self.surface_used = false;
        let deadline = Instant::now() + GPU_TIMEOUT;
        let mut responses = Vec::new();
        for (index, stream) in streams.iter().enumerate() {
            let records = &stream.records;
            let last = index + 1 == streams.len();
            self.frame = stream.frame;
            for (command, record) in records.iter().enumerate() {
                let subject = self.subject(record.opcode, record.payload);
                let before = self.label(subject);
                let result = if record.opcode == 26 && last && command + 1 == records.len() {
                    self.submit(record.payload, trailer.take())
                } else {
                    self.execute(record.opcode, record.payload, deadline)
                };
                let uncaptured = std::mem::take(&mut *self.uncaptured.lock().unwrap());
                let (response, error) = match result {
                    Ok(response) => (response, None),
                    Err(error) => (None, Some((wgpu::ErrorFilter::Validation, error))),
                };
                responses.extend(response);
                let label = self.label(subject).or(before);
                // A readback's errors reject its request. A map's reject its request and raise a
                // validation error too, as `mapAsync()` does.
                let request = (matches!(record.opcode, 27 | 28 | 56) && record.payload.len() >= 4)
                    .then(|| u32_at(record.payload, 0));
                for (filter, message) in error.into_iter().chain(uncaptured) {
                    if record.opcode == 56 {
                        self.raise(
                            &mut responses,
                            command,
                            label.clone(),
                            filter,
                            message.clone(),
                        );
                    }
                    match request {
                        Some(_) => responses.push(Response::Error {
                            frame: self.frame,
                            command,
                            request,
                            label: label.clone(),
                            filter,
                            message,
                        }),
                        None => self.raise(&mut responses, command, label.clone(), filter, message),
                    }
                }
                // A create keeps its label for its error and drops it when the create left no resource.
                if let Some(handle) = subject.filter(|handle| !self.handle_used(*handle)) {
                    self.labels.remove(&handle);
                }
            }
        }
        self.clear_unwritten_surface();
        if self.pass_open() || self.invalid_encoder || self.encoder.is_some() {
            self.render_pass = None;
            self.compute_pass = None;
            self.computing = false;
            self.render_pass_scope = None;
            self.ignored_pass = None;
            self.invalid_encoder = false;
            self.encoder = None;
            self.raise(
                &mut responses,
                streams.last().map_or(0, |stream| stream.records.len()),
                None,
                wgpu::ErrorFilter::Validation,
                "incomplete command submission".into(),
            );
        }
        if !self.flush() {
            self.trailed = false;
        }
        let unsent = std::mem::take(&mut *self.uncaptured.lock().unwrap());
        for (filter, message) in unsent {
            let command = streams.last().map_or(0, |stream| stream.records.len());
            self.raise(&mut responses, command, None, filter, message);
        }
        self.destroyed_use = None;
        for handle in std::mem::take(&mut self.destroyed) {
            if let Some(Some(buffer)) = self.buffers.remove(&handle) {
                self.mapped_buffers -= usize::from(buffer.mapped);
                buffer.raw.destroy();
            }
            if let Some(Some(texture)) = self.textures.remove(&handle) {
                texture.raw.destroy();
            }
            self.query_sets.remove(&handle);
            self.views.retain(|_, (parent, _)| *parent != handle);
        }
        for handle in std::mem::take(&mut self.surface_handles) {
            self.textures.remove(&handle);
            self.views.retain(|_, (parent, _)| *parent != handle);
        }
        self.pipeline = None;
        self.pass_view = None;
        if let Some(expired) = self.expired.take() {
            self.spare = Some(expired);
        }
        if let Some(surface) = self.surface.take() {
            self.next = Some(surface);
        }
        self.surface_used = self.next.is_some();
        if let (Some(canvas), Some(next)) = (canvas, self.next.take()) {
            self.spare = Some(std::mem::replace(canvas, next));
        }
        if self.new_device {
            self.spare = None;
        }
        self.shown = None;
        Ok(responses)
    }

    /// Raises an error as WebGPU does: the innermost open scope of its filter captures it and keeps
    /// it when it is that scope's first, and an error that no scope captures is a response, as it
    /// raises its own uncapturederror.
    fn raise(
        &mut self,
        responses: &mut Vec<Response>,
        command: usize,
        label: Option<String>,
        filter: wgpu::ErrorFilter,
        message: String,
    ) {
        match self
            .scopes
            .iter_mut()
            .rev()
            .find(|scope| scope.filter == filter)
        {
            Some(scope) => {
                scope.error.get_or_insert(message);
            }
            None => responses.push(Response::Error {
                frame: self.frame,
                command,
                request: None,
                label,
                filter,
                message,
            }),
        }
    }

    /// Whether the last replay replaced the shown canvas: with the canvas texture it bound with
    /// `ACQUIRE_SURFACE`, or with a transparent one after `RESIZE_SURFACE` discarded it.
    pub fn surface_used(&self) -> bool {
        self.surface_used
    }

    /// Whether the last replay submitted its trailer's commands.
    pub fn trailed(&self) -> bool {
        self.trailed
    }

    pub fn measure_maps(&mut self, enabled: bool) {
        self.map_time = enabled.then_some(Duration::ZERO);
    }

    pub fn map_time(&self) -> Duration {
        self.map_time.unwrap_or_default()
    }

    fn submit(
        &mut self,
        payload: &[u8],
        trailer: Option<Trailer<'_>>,
    ) -> Result<Option<Response>, String> {
        size(payload, 0)?;
        if self.pass_open() {
            return Err("cannot submit an active pass".into());
        }
        let destroyed = self.destroyed_use.take();
        if std::mem::take(&mut self.invalid_encoder) {
            self.encoder = None;
            self.encoder_dropped(false);
            return Err("the command buffer is invalid due to a previous error".into());
        }
        // wgpu validates an encoder's commands when it finishes, where WebGPU raises their first
        // error, and the submit raises one more.
        let commands = match self.encoder.take() {
            Some(encoder) => {
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let commands = encoder.finish();
                if let Some(error) = pollster::block_on(scope.pop()) {
                    self.encoder_dropped(false);
                    self.uncaptured.lock().unwrap().push((
                        wgpu::ErrorFilter::Validation,
                        "the command buffer is invalid due to a previous error".into(),
                    ));
                    return Err(error.to_string());
                }
                Some(commands)
            }
            None => None,
        };
        let encoded = commands.is_some();
        if let Some(kind) = destroyed {
            if encoded {
                self.encoder_dropped(false);
            }
            return Err(format!("a destroyed {kind} is used in a submit"));
        }
        let trailer =
            trailer.filter(|_| self.surface_clear != SurfaceClear::Needed && !self.new_device);
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let canvas = self.surface.as_ref().or(self.next.as_ref());
        let trailing = match (trailer, canvas.or(self.shown.as_ref())) {
            (Some(trailer), Some(shown)) => trailer(shown, canvas.is_some()),
            _ => None,
        };
        let trailed = trailing.is_some();
        // Inside a replay wgpu fails the submit of valid command buffers only for a mapped buffer, because the
        // executor destroys buffers and textures at the replay's end. Without one, the batch takes the submit, and the
        // trailer's own errors are the only ones it can raise.
        if self.mapped_buffers == 0 {
            if let Some(error) = pollster::block_on(scope.pop()) {
                if encoded {
                    self.encoder_dropped(false);
                }
                return Err(error.to_string());
            }
            for commands in commands.into_iter().chain(trailing) {
                self.batch.command(commands);
            }
            if encoded {
                self.encoder_dropped(true);
            }
            self.trailed = trailed;
            return Ok(None);
        }
        self.flush();
        #[cfg(test)]
        self.calls.submit();
        self.queue.submit(commands.into_iter().chain(trailing));
        let error = pollster::block_on(scope.pop());
        if encoded {
            self.encoder_dropped(error.is_none());
        }
        self.trailed = trailed && error.is_none();
        error.map_or(Ok(None), |error| Err(error.to_string()))
    }

    fn buffer_use(&self, handle: u32) -> Use {
        usage(&self.buffers, handle, |buffer| buffer.destroyed)
    }

    fn texture_use(&self, handle: u32) -> Use {
        usage(&self.textures, handle, |texture| texture.destroyed)
    }

    fn query_set_use(&self, handle: u32) -> Use {
        usage(&self.query_sets, handle, |set| set.destroyed)
    }

    /// Whether resolved timestamps need converting to nanoseconds, because a tick is not one.
    fn converts(&self) -> bool {
        self.device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
            && self.queue.get_timestamp_period() != 1.0
    }

    fn conversion(&mut self) -> &TimestampConversion {
        let period = self.queue.get_timestamp_period();
        let device = &self.device;
        self.conversion
            .get_or_insert_with(|| TimestampConversion::new(device, period))
    }

    /// The worst use among the buffers and textures a command names, and its object's kind.
    fn worst_use(&self, buffers: &[u32], textures: &[u32]) -> (Use, &'static str) {
        let buffers = buffers
            .iter()
            .map(|&handle| (self.buffer_use(handle), "buffer"));
        let textures = textures
            .iter()
            .map(|&handle| (self.texture_use(handle), "texture"));
        buffers
            .chain(textures)
            .max_by_key(|(used, _)| *used)
            .unwrap_or((Use::Live, "buffer"))
    }

    /// Ignores the open pass, which uses a freed `kind` that wgpu cannot encode. The pass's
    /// submit fails, so nothing in it would run.
    fn free_pass(&mut self, kind: &'static str) {
        self.destroyed_use.get_or_insert(kind);
        drop(self.render_pass.take());
        drop(self.compute_pass.take());
        drop(self.render_pass_scope.take());
        self.ignored_pass = Some(Ignored::Freed);
    }

    fn is_surface(&self, texture: u32) -> bool {
        self.surface.as_ref().is_some_and(|surface| {
            self.textures
                .get(&texture)
                .and_then(Option::as_ref)
                .is_some_and(|texture| texture.raw == *surface)
        })
    }

    /// A canvas texture of the given size with the shown canvas's format and usages: the spare
    /// one when it has that size, or a new one.
    fn canvas_texture(&mut self, width: u32, height: u32) -> Result<wgpu::Texture, String> {
        let shown = self.shown.as_ref().ok_or("no surface for this frame")?;
        if let Some(spare) = self
            .spare
            .take()
            .filter(|spare| (spare.width(), spare.height()) == (width, height))
        {
            return Ok(spare);
        }
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let canvas = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("canvas"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: shown.format(),
            usage: shown.usage(),
            view_formats: &[],
        });
        match pollster::block_on(scope.pop()) {
            Some(error) => Err(error.to_string()),
            None => Ok(canvas),
        }
    }

    /// Runs a create inside a validation error scope, so that its error becomes the result.
    fn scoped<T>(&self, create: impl FnOnce() -> T) -> Result<T, String> {
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let object = create();
        match pollster::block_on(scope.pop()) {
            Some(error) => Err(error.to_string()),
            None => Ok(object),
        }
    }

    /// The bind group that `payload` describes from its layout handle on.
    fn bind_group(&self, payload: &[u8]) -> Result<BindGroup, String> {
        let layout = valid(
            &self.bind_group_layouts,
            u32_at(payload, 0),
            "bind group layout",
        )?;
        let mut entries = Vec::new();
        let (mut buffers, mut textures) = (Vec::new(), Vec::new());
        for entry in payload[8..].as_chunks::<28>().0 {
            let handle = u32_at(entry, 8);
            let offset = u64_at(entry, 12);
            let size = u64_at(entry, 20);
            let resource = match u32_at(entry, 4) {
                1 => {
                    buffers.push(handle);
                    let buffer = valid(&self.buffers, handle, "buffer")?;
                    if buffer.raw.usage() != buffer.usage
                        && !buffer
                            .usage
                            .intersects(wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE)
                    {
                        return Err("a bound buffer has neither UNIFORM nor STORAGE usage".into());
                    }
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &buffer.raw,
                        offset,
                        size: std::num::NonZeroU64::new(size),
                    })
                }
                2 if offset == 0 && size == 0 => {
                    wgpu::BindingResource::Sampler(valid(&self.samplers, handle, "sampler")?)
                }
                3 if offset == 0 && size == 0 => {
                    let (texture, view) = self
                        .views
                        .get(&handle)
                        .ok_or("unknown texture view handle")?;
                    textures.push(*texture);
                    wgpu::BindingResource::TextureView(
                        view.as_ref().ok_or_else(|| invalid("texture view"))?,
                    )
                }
                _ => return Err("invalid bind group resource".into()),
            };
            entries.push(wgpu::BindGroupEntry {
                binding: u32_at(entry, 0),
                resource,
            });
        }
        let raw = self.scoped(|| {
            self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout,
                entries: &entries,
            })
        })?;
        Ok(BindGroup {
            raw,
            buffers,
            textures,
        })
    }

    fn render_pipeline(
        &self,
        spec: &crate::pipeline::Pipeline,
    ) -> Result<wgpu::RenderPipeline, String> {
        let layout = match spec.layout {
            0 => None,
            handle => Some(valid(&self.pipeline_layouts, handle, "pipeline layout")?),
        };
        let shader = |handle| {
            entry(&self.shaders, handle, "shader")?
                .ok_or_else(|| format!("pipeline {} uses an invalid shader", spec.label))
        };
        let vertex = shader(spec.vertex.module)?;
        let fragment = match &spec.fragment {
            Some(stage) => Some(shader(stage.module)?),
            None => None,
        };
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let result = spec.create(&self.device, layout, vertex, fragment);
        match (result, pollster::block_on(scope.pop())) {
            (Ok(pipeline), None) => Ok(pipeline),
            (Err(error), _) => Err(format!("pipeline {}: {error}", spec.label)),
            (_, Some(error)) => Err(format!("pipeline {}: {error}", spec.label)),
        }
    }

    /// Whether an object a render bundle sets is valid: a pipeline, a bind group or a buffer. A
    /// destroyed buffer is valid, as in WebGPU, and one the executor no longer has was destroyed
    /// in an earlier replay.
    fn used_object(&self, handle: u32) -> bool {
        if let Some(pipeline) = self.render_pipelines.get(&handle) {
            pipeline.is_some()
        } else if let Some(group) = self.bind_groups.get(&handle) {
            group.is_some()
        } else {
            self.buffer_use(handle) != Use::Invalid
        }
    }

    /// The canvas texture for an acquire at a new size: the one a configure in this frame expired,
    /// with what the frame drew, or a new one that the frame's first use clears.
    fn acquire(&mut self, width: u32, height: u32) -> Result<wgpu::Texture, String> {
        let canvas = match self
            .expired
            .take()
            .filter(|expired| (expired.width(), expired.height()) == (width, height))
        {
            Some(expired) => expired,
            None => {
                let canvas = self.canvas_texture(width, height)?;
                self.surface_clear = SurfaceClear::Needed;
                canvas
            }
        };
        self.surface = Some(canvas.clone());
        Ok(canvas)
    }

    /// Gives the stream a device with the limits and features its `requestDevice()` asks for,
    /// which are WebGPU's defaults unless it asks for more, as a browser does. A request that the
    /// device meets exactly keeps it, and any other takes a new device from the adapter, on which
    /// the old device's objects do not exist.
    fn request_device(&mut self, payload: &[u8]) -> Result<Option<Response>, String> {
        #[derive(serde::Deserialize)]
        struct Request {
            features: Vec<String>,
            limits: wgpu::Limits,
        }
        // Each request starts a device, whose error scope stack starts empty.
        self.scopes.clear();
        let request: Request = serde_json::from_slice(payload)
            .map_err(|error| format!("invalid device request: {error}"))?;
        let mut features = wgpu::Features::empty();
        // Every wgpu device has WebGPU's core features and limits.
        for name in request
            .features
            .iter()
            .filter(|name| *name != "core-features-and-limits")
        {
            // WebGPU names features in kebab case, which wgpu parses.
            features |= name
                .parse::<wgpu::Features>()
                .map_err(|()| format!("unsupported device feature {name}"))?;
        }
        if self.device.features() == features && self.device.limits() == request.limits {
            return Ok(None);
        }
        self.flush();
        let adapter = self
            .adapter
            .as_ref()
            .ok_or("this device cannot change its limits or features")?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("threejsc"),
            required_features: features,
            required_limits: request.limits,
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::Performance,
            trace: wgpu::Trace::Off,
        }))
        .map_err(|error| error.to_string())?;
        report_uncaptured(&device, &self.uncaptured);
        self.render_pass = None;
        self.compute_pass = None;
        self.computing = false;
        self.render_pass_scope = None;
        self.encoder = None;
        self.ignored_pass = None;
        self.invalid_encoder = false;
        self.destroyed_use = None;
        self.destroyed.clear();
        self.batch = Batch::new(&device);
        self.device = device;
        self.queue = queue;
        self.buffers.clear();
        self.mapped_buffers = 0;
        self.shaders.clear();
        self.textures.clear();
        self.views.clear();
        self.samplers.clear();
        self.bind_group_layouts.clear();
        self.bind_groups.clear();
        self.pipeline_layouts.clear();
        self.render_pipelines.clear();
        self.compute_pipelines.clear();
        self.query_sets.clear();
        self.conversion = None;
        self.render_bundles.clear();
        self.labels.clear();
        self.surface = None;
        self.expired = None;
        self.spare = None;
        self.surface_clear = SurfaceClear::Done;
        self.new_device = true;
        if self.shown.is_some() {
            self.next = Some(self.transparent()?);
        }
        Ok(None)
    }

    /// Makes the open encoder invalid, as WebGPU does when an encoder command fails validation:
    /// nothing in it runs, its first error is raised, and its submit fails.
    fn invalidate_encoder(&mut self, error: String) -> Result<Option<Response>, String> {
        if std::mem::replace(&mut self.invalid_encoder, true) {
            Ok(None)
        } else {
            Err(error)
        }
    }

    /// Encodes a copy or a buffer clear, outside a render pass as WebGPU requires.
    fn copy(&mut self, opcode: u16, payload: &[u8]) -> Result<Option<Response>, String> {
        size(payload, [32, 20, 56, 56, 60][usize::from(opcode - 38)])?;
        if self.pass_open() {
            return Err("a copy cannot be encoded in a pass".into());
        }
        if self.invalid_encoder {
            return Ok(None);
        }
        let word = |index: usize| u32_at(payload, index * 4);
        let aspect = |value| match value {
            0 => Ok(wgpu::TextureAspect::All),
            1 => Ok(wgpu::TextureAspect::DepthOnly),
            2 => Ok(wgpu::TextureAspect::StencilOnly),
            _ => Err("invalid texture aspect".to_owned()),
        };
        let extent = |first: usize| wgpu::Extent3d {
            width: word(first),
            height: word(first + 1),
            depth_or_array_layers: word(first + 2),
        };
        let buffers: &[usize] = match opcode {
            38 => &[0, 3],
            39..=41 => &[0],
            _ => &[],
        };
        let textures: &[usize] = match opcode {
            40 | 41 => &[3],
            42 => &[0, 6],
            _ => &[],
        };
        let handles =
            |indices: &[usize]| indices.iter().map(|&index| word(index)).collect::<Vec<_>>();
        match self.worst_use(&handles(buffers), &handles(textures)) {
            (Use::Invalid, _) => {
                return self.invalidate_encoder(
                    "a copy uses an object that is invalid due to a previous error".into(),
                );
            }
            (Use::Freed, kind) => {
                self.destroyed_use.get_or_insert(kind);
                return Ok(None);
            }
            (Use::Destroyed, kind) => {
                self.destroyed_use.get_or_insert(kind);
            }
            (Use::Live, _) => {}
        }
        // A copy that reads or writes the canvas sees it transparent before the frame draws.
        if textures.iter().any(|&index| self.is_surface(word(index))) {
            self.clear_unwritten_surface();
        }
        let mut encoder = self
            .encoder
            .take()
            .unwrap_or_else(|| self.device.create_command_encoder(&Default::default()));
        let result = (|| -> Result<(), String> {
            match opcode {
                38 => encoder.copy_buffer_to_buffer(
                    &valid(&self.buffers, word(0), "buffer")?.raw,
                    u64_at(payload, 4),
                    &valid(&self.buffers, word(3), "buffer")?.raw,
                    u64_at(payload, 16),
                    u64_at(payload, 24),
                ),
                39 => encoder.clear_buffer(
                    &valid(&self.buffers, word(0), "buffer")?.raw,
                    u64_at(payload, 4),
                    Some(u64_at(payload, 12)),
                ),
                40 | 41 => {
                    let mut texture = copy_image(&self.textures, payload, 3)?;
                    texture.aspect = aspect(word(8))?;
                    let buffer = wgpu::TexelCopyBufferInfo {
                        buffer: &valid(&self.buffers, word(0), "buffer")?.raw,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: u64_at(payload, 48),
                            bytes_per_row: (word(1) != 0).then_some(word(1)),
                            rows_per_image: (word(2) != 0).then_some(word(2)),
                        },
                    };
                    if opcode == 40 {
                        encoder.copy_buffer_to_texture(buffer, texture, extent(9));
                    } else {
                        encoder.copy_texture_to_buffer(texture, buffer, extent(9));
                    }
                }
                _ => {
                    let mut source = copy_image(&self.textures, payload, 0)?;
                    let mut destination = copy_image(&self.textures, payload, 6)?;
                    source.aspect = aspect(word(5))?;
                    destination.aspect = aspect(word(11))?;
                    encoder.copy_texture_to_texture(source, destination, extent(12));
                }
            }
            Ok(())
        })();
        self.encoder = Some(encoder);
        result.map(|()| None)
    }

    /// A transparent canvas, which a browser shows for a canvas that has no texture to draw.
    fn transparent(&mut self) -> Result<wgpu::Texture, String> {
        let canvas = self.canvas_texture(1, 1)?;
        self.clear(&canvas);
        Ok(canvas)
    }

    /// Makes the open pass invalid, as WebGPU does when a pass command fails validation: the pass
    /// ignores its later commands and raises `error` when it ends.
    fn invalidate_pass(&mut self, error: String) {
        drop(self.render_pass.take());
        drop(self.compute_pass.take());
        drop(self.render_pass_scope.take());
        self.ignored_pass = Some(Ignored::Invalid(error));
    }

    fn clear_unwritten_surface(&mut self) {
        if std::mem::replace(&mut self.surface_clear, SurfaceClear::Done) == SurfaceClear::Done {
            return;
        }
        let surface = self.surface.clone().expect("an unwritten surface is bound");
        self.clear(&surface);
    }

    /// Clears `texture` to transparent black through the queue.
    fn clear(&mut self, texture: &wgpu::Texture) {
        let view = texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("canvas clear"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });
        self.batch.command(encoder.finish());
    }

    /// Sends the batch to the queue. An error goes to `uncaptured`, and the result says whether there was one. The
    /// executor's checks leave only one kind: an upload that can't be created.
    fn flush(&mut self) -> bool {
        if self.batch.is_empty() {
            return true;
        }
        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let error = match self.batch.take(&self.device) {
            Ok(commands) => {
                #[cfg(test)]
                self.calls.submit();
                self.queue.submit(commands);
                pollster::block_on(scope.pop()).map(|error| error.to_string())
            }
            // The upload's own error says why it failed, and the mapping's stands in when the scope caught none.
            Err(mapping) => {
                Some(pollster::block_on(scope.pop()).map_or(mapping, |error| error.to_string()))
            }
        };
        if let Some(error) = &error {
            self.uncaptured
                .lock()
                .unwrap()
                .push((wgpu::ErrorFilter::Validation, error.clone()));
        }
        error.is_none()
    }

    /// Records that the open encoder left, through the queue when `submitted`.
    fn encoder_dropped(&mut self, submitted: bool) {
        if self.surface_clear == SurfaceClear::Encoded {
            self.surface_clear = if submitted {
                SurfaceClear::Done
            } else {
                SurfaceClear::Needed
            };
        }
    }

    fn execute(
        &mut self,
        opcode: u16,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<Option<Response>, String> {
        match opcode {
            1 => {
                if payload.len() < 20 {
                    return Err("truncated buffer descriptor".into());
                }
                let handle = u32_at(payload, 0);
                let len = u64_at(payload, 4);
                if 20usize.checked_add(u32_at(payload, 16) as usize) != Some(payload.len()) {
                    return Err("invalid buffer label length".into());
                }
                if self.handle_used(handle) {
                    return Err("invalid or duplicate buffer handle".into());
                }
                let label =
                    std::str::from_utf8(&payload[20..]).map_err(|_| "invalid buffer label")?;
                self.set_label(handle, label);
                let supported = wgpu::BufferUsages::MAP_READ
                    | wgpu::BufferUsages::MAP_WRITE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::INDEX
                    | wgpu::BufferUsages::VERTEX
                    | wgpu::BufferUsages::UNIFORM
                    | wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::INDIRECT
                    | wgpu::BufferUsages::QUERY_RESOLVE;
                let mapped = u32_at(payload, 12) & MAPPED_AT_CREATION != 0;
                let buffer = match wgpu::BufferUsages::from_bits(
                    u32_at(payload, 12) & !MAPPED_AT_CREATION,
                ) {
                    _ if len > self.device.limits().max_buffer_size => {
                        Err("invalid buffer size".into())
                    }
                    Some(usage) if !usage.is_empty() && supported.contains(usage) => self
                        .scoped(|| {
                            self.device.create_buffer(&wgpu::BufferDescriptor {
                                label: Some(label),
                                size: len,
                                usage: usage | hidden_usages(usage, self.converts()),
                                mapped_at_creation: mapped,
                            })
                        })
                        .map(|raw| Buffer {
                            raw,
                            size: len,
                            usage,
                            destroyed: false,
                            mapped,
                        }),
                    _ => Err("unsupported buffer usage".into()),
                };
                self.mapped_buffers +=
                    usize::from(buffer.as_ref().is_ok_and(|buffer| buffer.mapped));
                keep(&mut self.buffers, handle, buffer)
            }
            2 => {
                if payload.len() < 12 {
                    return Err("truncated buffer write".into());
                }
                let handle = u32_at(payload, 0);
                let offset = u64_at(payload, 4);
                let bytes = &payload[12..];
                if matches!(self.buffer_use(handle), Use::Destroyed | Use::Freed) {
                    return Err("a destroyed buffer is written".into());
                }
                let buffer = valid(&self.buffers, handle, "buffer")?;
                if !buffer.usage.contains(wgpu::BufferUsages::COPY_DST)
                    || !offset.is_multiple_of(4)
                    || !bytes.len().is_multiple_of(4)
                    || offset
                        .checked_add(bytes.len() as u64)
                        .is_none_or(|end| end > buffer.size)
                {
                    return Err("invalid buffer write".into());
                }
                // wgpu raises the error for a write to a mapped buffer.
                if !buffer.mapped && bytes.len() <= self.batch.limit {
                    let raw = buffer.raw.clone();
                    if self.batch.bytes.len() + bytes.len() > self.batch.limit {
                        self.flush();
                    }
                    if !bytes.is_empty() {
                        self.batch.write(&raw, offset, bytes);
                    }
                    return Ok(None);
                }
                let raw = buffer.raw.clone();
                self.flush();
                #[cfg(test)]
                self.calls.write();
                self.queue.write_buffer(&raw, offset, bytes);
                Ok(None)
            }
            3 => {
                size(payload, 4)?;
                let handle = u32_at(payload, 0);
                // As in WebGPU, destroying an invalid buffer raises nothing.
                if let Some(buffer) = self
                    .buffers
                    .get_mut(&handle)
                    .ok_or("unknown buffer handle")?
                {
                    buffer.destroyed = true;
                }
                self.destroyed.push(handle);
                self.labels.remove(&handle);
                Ok(None)
            }
            27 => {
                size(payload, 24)?;
                let request = u32_at(payload, 0);
                let offset = u64_at(payload, 8);
                let len = u64_at(payload, 16);
                if self.buffer_use(u32_at(payload, 4)) == Use::Destroyed {
                    return Err("a destroyed buffer is read back".into());
                }
                let buffer = valid(&self.buffers, u32_at(payload, 4), "buffer")?;
                if request == 0
                    || !buffer.usage.contains(wgpu::BufferUsages::COPY_SRC)
                    || len == 0
                    || !offset.is_multiple_of(4)
                    || !len.is_multiple_of(4)
                    || offset.checked_add(len).is_none_or(|end| end > buffer.size)
                {
                    return Err("invalid buffer readback".into());
                }
                let raw = buffer.raw.clone();
                self.flush();
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: len,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut encoder = self.device.create_command_encoder(&Default::default());
                encoder.copy_buffer_to_buffer(&raw, offset, &staging, 0, len);
                #[cfg(test)]
                self.calls.submit();
                self.queue.submit([encoder.finish()]);
                if let Some(error) = pollster::block_on(scope.pop()) {
                    return Err(error.to_string());
                }
                let slice = staging.slice(..);
                timed_map(
                    &self.device,
                    slice,
                    wgpu::MapMode::Read,
                    deadline,
                    &mut self.map_time,
                )
                .map_err(|e| e.to_string())?;
                let data = slice
                    .get_mapped_range()
                    .map_err(|e| e.to_string())?
                    .to_vec();
                staging.unmap();
                Ok(Some(Response::Readback {
                    request,
                    bytes: data,
                }))
            }
            4 => {
                if payload.len() < 36 {
                    return Err("truncated texture descriptor".into());
                }
                let handle = u32_at(payload, 0);
                let width = u32_at(payload, 4);
                let height = u32_at(payload, 8);
                let layers = u32_at(payload, 12);
                let mips = u32_at(payload, 16);
                let samples = u32_at(payload, 20);
                let format_end = 36usize
                    .checked_add(u32_at(payload, 28) as usize)
                    .ok_or("invalid texture format length")?;
                if format_end.checked_add(u32_at(payload, 32) as usize) != Some(payload.len()) {
                    return Err("invalid texture format or label length".into());
                }
                if self.handle_used(handle) {
                    return Err("invalid or duplicate texture handle".into());
                }
                let label = std::str::from_utf8(&payload[format_end..])
                    .map_err(|_| "invalid texture label")?;
                self.set_label(handle, label);
                let name = String::from_utf8_lossy(&payload[36..format_end]);
                let format = serde_json::from_value(serde_json::Value::from(name.as_ref()))
                    .map_err(|_| format!("unsupported texture format {name}"));
                let usage = wgpu::TextureUsages::from_bits(u32_at(payload, 24))
                    .ok_or_else(|| "invalid texture usage".to_owned());
                let texture = format.and_then(|format| {
                    let usage = usage?;
                    let raw = self.scoped(|| {
                        self.device.create_texture(&wgpu::TextureDescriptor {
                            label: Some(label),
                            size: wgpu::Extent3d {
                                width,
                                height,
                                depth_or_array_layers: layers,
                            },
                            mip_level_count: mips,
                            sample_count: samples,
                            dimension: wgpu::TextureDimension::D2,
                            format,
                            usage,
                            view_formats: &[],
                        })
                    })?;
                    Ok(Texture {
                        raw,
                        format,
                        width,
                        height,
                        layers,
                        mips,
                        samples,
                        usage,
                        destroyed: false,
                    })
                });
                keep(&mut self.textures, handle, texture)
            }
            5 => {
                if payload.len() < 40 {
                    return Err("truncated texture write".into());
                }
                if matches!(
                    self.texture_use(u32_at(payload, 0)),
                    Use::Destroyed | Use::Freed
                ) {
                    return Err("a destroyed texture is written".into());
                }
                let texture = valid(&self.textures, u32_at(payload, 0), "texture")?;
                let mip_level = u32_at(payload, 4);
                let origin = wgpu::Origin3d {
                    x: u32_at(payload, 8),
                    y: u32_at(payload, 12),
                    z: u32_at(payload, 16),
                };
                let bytes_per_row = u32_at(payload, 20);
                let rows_per_image = u32_at(payload, 24);
                let extent = wgpu::Extent3d {
                    width: u32_at(payload, 28),
                    height: u32_at(payload, 32),
                    depth_or_array_layers: u32_at(payload, 36),
                };
                if !texture.usage.contains(wgpu::TextureUsages::COPY_DST) {
                    return Err("texture is not writable".into());
                }
                // wgpu runs the write before its next submit, so the batch goes first.
                self.flush();
                let texture = valid(&self.textures, u32_at(payload, 0), "texture")?;
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                self.queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture.raw,
                        mip_level,
                        origin,
                        aspect: wgpu::TextureAspect::All,
                    },
                    &payload[40..],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: (bytes_per_row != 0).then_some(bytes_per_row),
                        rows_per_image: (rows_per_image != 0).then_some(rows_per_image),
                    },
                    extent,
                );
                if let Some(error) = pollster::block_on(scope.pop()) {
                    return Err(error.to_string());
                }
                Ok(None)
            }
            6 => {
                size(payload, 4)?;
                if self.surface_handles.contains(&u32_at(payload, 0)) {
                    return Err(
                        "the surface texture belongs to the host and cannot be destroyed".into(),
                    );
                }
                let handle = u32_at(payload, 0);
                // As in WebGPU, destroying an invalid texture raises nothing.
                if let Some(texture) = self
                    .textures
                    .get_mut(&handle)
                    .ok_or("unknown texture handle")?
                {
                    texture.destroyed = true;
                }
                self.destroyed.push(handle);
                for (view, (parent, _)) in &self.views {
                    if *parent == handle {
                        self.labels.remove(view);
                    }
                }
                self.labels.remove(&handle);
                Ok(None)
            }
            7 => {
                size(payload, 36)?;
                let handle = u32_at(payload, 0);
                let parent = u32_at(payload, 4);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate view handle".into());
                }
                let texture = self.textures.get(&parent).ok_or("unknown texture handle")?;
                let dimension = match u32_at(payload, 24) {
                    0 => None,
                    1 => Some(wgpu::TextureViewDimension::D2),
                    2 => Some(wgpu::TextureViewDimension::D2Array),
                    3 => Some(wgpu::TextureViewDimension::Cube),
                    4 => Some(wgpu::TextureViewDimension::CubeArray),
                    _ => return Err("unsupported texture view dimension".into()),
                };
                let aspect = match u32_at(payload, 28) {
                    0 => wgpu::TextureAspect::All,
                    1 => wgpu::TextureAspect::DepthOnly,
                    2 => wgpu::TextureAspect::StencilOnly,
                    _ => return Err("unsupported texture view aspect".into()),
                };
                let usage_bits = u32_at(payload, 32);
                let usage = if usage_bits == 0 {
                    None
                } else {
                    Some(
                        wgpu::TextureUsages::from_bits(usage_bits)
                            .ok_or("invalid texture view usage")?,
                    )
                };
                let mips = u32_at(payload, 12);
                let layers = u32_at(payload, 20);
                let label = self.labels.get(&parent).cloned();
                let view = match texture {
                    None => Err(invalid("texture")),
                    Some(texture) => {
                        let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                        let view = texture.raw.create_view(&wgpu::TextureViewDescriptor {
                            label: label.as_deref(),
                            format: None,
                            dimension,
                            usage,
                            aspect,
                            base_mip_level: u32_at(payload, 8),
                            mip_level_count: (mips != 0).then_some(mips),
                            base_array_layer: u32_at(payload, 16),
                            array_layer_count: (layers != 0).then_some(layers),
                        });
                        match pollster::block_on(scope.pop()) {
                            Some(error) => Err(error.to_string()),
                            None => Ok(view),
                        }
                    }
                };
                if let Some(label) = label {
                    self.labels.insert(handle, label);
                }
                let (view, result) = match view {
                    Ok(view) => (Some(view), Ok(None)),
                    Err(error) => (None, Err(error)),
                };
                self.views.insert(handle, (parent, view));
                result
            }
            28 => {
                size(payload, 32)?;
                if self.is_surface(u32_at(payload, 4)) {
                    self.clear_unwritten_surface();
                }
                self.flush();
                let request = u32_at(payload, 0);
                if self.texture_use(u32_at(payload, 4)) == Use::Destroyed {
                    return Err("a destroyed texture is read back".into());
                }
                let texture = valid(&self.textures, u32_at(payload, 4), "texture")?;
                let mip = u32_at(payload, 8);
                let x = u32_at(payload, 12);
                let y = u32_at(payload, 16);
                let layer = u32_at(payload, 20);
                let width = u32_at(payload, 24);
                let height = u32_at(payload, 28);
                if request == 0
                    || mip >= texture.mips
                    || layer >= texture.layers
                    || width == 0
                    || height == 0
                    || texture.samples != 1
                    || !texture.usage.contains(wgpu::TextureUsages::COPY_SRC)
                {
                    return Err("invalid texture readback".into());
                }
                let mip_width = texture.width.checked_shr(mip).unwrap_or(0).max(1);
                let mip_height = texture.height.checked_shr(mip).unwrap_or(0).max(1);
                if x.checked_add(width).is_none_or(|end| end > mip_width)
                    || y.checked_add(height).is_none_or(|end| end > mip_height)
                {
                    return Err("texture readback exceeds bounds".into());
                }
                let aspect = if texture.format.has_depth_aspect() {
                    wgpu::TextureAspect::DepthOnly
                } else {
                    wgpu::TextureAspect::All
                };
                let texel = (texture.format.block_dimensions() == (1, 1))
                    .then(|| texture.format.block_copy_size(Some(aspect)))
                    .flatten()
                    .ok_or_else(|| format!("{:?} textures cannot be read back", texture.format))?;
                let row_bytes = width.checked_mul(texel).ok_or("texture row is too large")?;
                let stride = row_bytes
                    .checked_add(255)
                    .ok_or("texture row is too large")?
                    / 256
                    * 256;
                let len = u64::from(stride) * u64::from(height);
                if len > self.device.limits().max_buffer_size {
                    return Err("texture readback is too large".into());
                }
                // The scope keeps the copy's first error, which wgpu raises again at submit.
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let staging = self.device.create_buffer(&wgpu::BufferDescriptor {
                    label: None,
                    size: len,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                let mut encoder = self.device.create_command_encoder(&Default::default());
                encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture.raw,
                        mip_level: mip,
                        origin: wgpu::Origin3d { x, y, z: layer },
                        aspect,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &staging,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(stride),
                            rows_per_image: Some(height),
                        },
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                #[cfg(test)]
                self.calls.submit();
                self.queue.submit([encoder.finish()]);
                if let Some(error) = pollster::block_on(scope.pop()) {
                    return Err(error.to_string());
                }
                let slice = staging.slice(..);
                timed_map(
                    &self.device,
                    slice,
                    wgpu::MapMode::Read,
                    deadline,
                    &mut self.map_time,
                )
                .map_err(|e| e.to_string())?;
                let data = slice.get_mapped_range().map_err(|e| e.to_string())?;
                let mut bytes = Vec::with_capacity(row_bytes as usize * height as usize);
                for row in data.chunks(stride as usize) {
                    bytes.extend_from_slice(&row[..row_bytes as usize]);
                }
                drop(data);
                staging.unmap();
                Ok(Some(Response::Readback { request, bytes }))
            }
            8 => {
                size(payload, 44)?;
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate sampler handle".into());
                }
                let address = |value| match value {
                    0 => Ok(wgpu::AddressMode::ClampToEdge),
                    1 => Ok(wgpu::AddressMode::Repeat),
                    2 => Ok(wgpu::AddressMode::MirrorRepeat),
                    _ => Err("unsupported sampler address mode"),
                };
                let filter = |value| match value {
                    0 => Ok(wgpu::FilterMode::Nearest),
                    1 => Ok(wgpu::FilterMode::Linear),
                    _ => Err("unsupported sampler filter"),
                };
                let mipmap_filter = match u32_at(payload, 24) {
                    0 => wgpu::MipmapFilterMode::Nearest,
                    1 => wgpu::MipmapFilterMode::Linear,
                    _ => return Err("unsupported sampler mipmap filter".into()),
                };
                let compare = match u32_at(payload, 36) {
                    0 => None,
                    1 => Some(wgpu::CompareFunction::Never),
                    2 => Some(wgpu::CompareFunction::Less),
                    3 => Some(wgpu::CompareFunction::Equal),
                    4 => Some(wgpu::CompareFunction::LessEqual),
                    5 => Some(wgpu::CompareFunction::Greater),
                    6 => Some(wgpu::CompareFunction::NotEqual),
                    7 => Some(wgpu::CompareFunction::GreaterEqual),
                    8 => Some(wgpu::CompareFunction::Always),
                    _ => return Err("unsupported sampler comparison".into()),
                };
                let anisotropy_clamp =
                    u16::try_from(u32_at(payload, 40)).map_err(|_| "invalid sampler anisotropy")?;
                let descriptor = wgpu::SamplerDescriptor {
                    label: None,
                    address_mode_u: address(u32_at(payload, 4))?,
                    address_mode_v: address(u32_at(payload, 8))?,
                    address_mode_w: address(u32_at(payload, 12))?,
                    mag_filter: filter(u32_at(payload, 16))?,
                    min_filter: filter(u32_at(payload, 20))?,
                    mipmap_filter,
                    lod_min_clamp: f32::from_bits(u32_at(payload, 28)),
                    lod_max_clamp: f32::from_bits(u32_at(payload, 32)),
                    compare,
                    anisotropy_clamp,
                    border_color: None,
                };
                let sampler = self.scoped(|| self.device.create_sampler(&descriptor));
                keep(&mut self.samplers, handle, sampler)
            }
            9 => {
                if payload.len() < 16 {
                    return Err("truncated shader".into());
                }
                let handle = u32_at(payload, 0);
                let label_len = u32_at(payload, 4) as usize;
                let code_len = u32_at(payload, 8) as usize;
                let request = u32_at(payload, 12);
                let label_end = 16usize
                    .checked_add(label_len)
                    .ok_or("invalid shader length")?;
                let code_end = label_end
                    .checked_add(code_len)
                    .ok_or("invalid shader length")?;
                if code_end != payload.len() {
                    return Err("invalid shader length".into());
                }
                if self.handle_used(handle) {
                    return Err("invalid or duplicate shader handle".into());
                }
                let label = std::str::from_utf8(&payload[16..label_end])
                    .map_err(|_| "invalid shader label")?;
                let code = std::str::from_utf8(&payload[label_end..code_end])
                    .map_err(|_| "invalid shader source")?;
                self.set_label(handle, label);
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let shader = self
                    .device
                    .create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some(label),
                        source: wgpu::ShaderSource::Wgsl(code.into()),
                    });
                let message = pollster::block_on(scope.pop()).map(|error| {
                    // As in WebGPU, a shader that fails to compile raises its error as well as
                    // its compilation message.
                    let message = format!("shader {label}: {error}");
                    self.uncaptured
                        .lock()
                        .unwrap()
                        .push((wgpu::ErrorFilter::Validation, message.clone()));
                    message
                });
                self.shaders
                    .insert(handle, message.is_none().then_some(shader));
                Ok((request != 0).then_some(Response::Compilation { request, message }))
            }
            10 => {
                if payload.len() < 8 || !(payload.len() - 8).is_multiple_of(32) {
                    return Err("invalid bind group layout length".into());
                }
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate bind group layout handle".into());
                }
                if u32_at(payload, 4) as usize != (payload.len() - 8) / 32 {
                    return Err("invalid bind group layout count".into());
                }
                let mut entries = Vec::new();
                for entry in payload[8..].as_chunks::<32>().0 {
                    let visibility = wgpu::ShaderStages::from_bits(u32_at(entry, 4))
                        .ok_or("invalid shader visibility")?;
                    let kind = u32_at(entry, 8);
                    let option = u32_at(entry, 12);
                    let dimension = u32_at(entry, 16);
                    let flags = u32_at(entry, 20);
                    let min_size = u64_at(entry, 24);
                    let ty = match kind {
                        1 if dimension == 0 && flags <= 1 => wgpu::BindingType::Buffer {
                            ty: match option {
                                0 => wgpu::BufferBindingType::Uniform,
                                1 => wgpu::BufferBindingType::Storage { read_only: false },
                                2 => wgpu::BufferBindingType::Storage { read_only: true },
                                _ => return Err("invalid buffer binding type".into()),
                            },
                            has_dynamic_offset: flags != 0,
                            min_binding_size: std::num::NonZeroU64::new(min_size),
                        },
                        2 if dimension == 0 && flags == 0 && min_size == 0 => {
                            wgpu::BindingType::Sampler(match option {
                                0 => wgpu::SamplerBindingType::Filtering,
                                1 => wgpu::SamplerBindingType::NonFiltering,
                                2 => wgpu::SamplerBindingType::Comparison,
                                _ => return Err("invalid sampler binding type".into()),
                            })
                        }
                        3 if flags <= 1 && min_size == 0 => wgpu::BindingType::Texture {
                            sample_type: match option {
                                0 => wgpu::TextureSampleType::Float { filterable: true },
                                1 => wgpu::TextureSampleType::Float { filterable: false },
                                2 => wgpu::TextureSampleType::Depth,
                                3 => wgpu::TextureSampleType::Sint,
                                4 => wgpu::TextureSampleType::Uint,
                                _ => return Err("invalid texture sample type".into()),
                            },
                            view_dimension: match dimension {
                                0 => wgpu::TextureViewDimension::D1,
                                1 => wgpu::TextureViewDimension::D2,
                                2 => wgpu::TextureViewDimension::D2Array,
                                3 => wgpu::TextureViewDimension::Cube,
                                4 => wgpu::TextureViewDimension::CubeArray,
                                5 => wgpu::TextureViewDimension::D3,
                                _ => return Err("invalid binding view dimension".into()),
                            },
                            multisampled: flags != 0,
                        },
                        _ => return Err("invalid bind group layout entry".into()),
                    };
                    entries.push(wgpu::BindGroupLayoutEntry {
                        binding: u32_at(entry, 0),
                        visibility,
                        ty,
                        count: None,
                    });
                }
                let layout = self.scoped(|| {
                    self.device
                        .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                            label: None,
                            entries: &entries,
                        })
                });
                keep(&mut self.bind_group_layouts, handle, layout)
            }
            11 => {
                if payload.len() < 12 || !(payload.len() - 12).is_multiple_of(28) {
                    return Err("invalid bind group length".into());
                }
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate bind group handle".into());
                }
                if u32_at(payload, 8) as usize != (payload.len() - 12) / 28 {
                    return Err("invalid bind group count".into());
                }
                let group = self.bind_group(&payload[4..]);
                keep(&mut self.bind_groups, handle, group)
            }
            12 => {
                if payload.len() < 8 || !(payload.len() - 8).is_multiple_of(4) {
                    return Err("invalid pipeline layout length".into());
                }
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate pipeline layout handle".into());
                }
                if u32_at(payload, 4) as usize != (payload.len() - 8) / 4 {
                    return Err("invalid pipeline layout count".into());
                }
                let layout = payload[8..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|bytes| {
                        valid(
                            &self.bind_group_layouts,
                            u32::from_le_bytes(*bytes),
                            "bind group layout",
                        )
                        .map(Some)
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .and_then(|layouts| {
                        self.scoped(|| {
                            self.device
                                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                                    label: None,
                                    bind_group_layouts: &layouts,
                                    immediate_size: 0,
                                })
                        })
                    });
                keep(&mut self.pipeline_layouts, handle, layout)
            }
            13 => {
                if payload.len() < 5 {
                    return Err("invalid render pipeline length".into());
                }
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate render pipeline handle".into());
                }
                let spec: crate::pipeline::Pipeline = serde_json::from_slice(&payload[4..])
                    .map_err(|error| format!("invalid render pipeline descriptor: {error}"))?;
                self.set_label(handle, &spec.label);
                let pipeline = self.render_pipeline(&spec);
                keep(&mut self.render_pipelines, handle, pipeline)
            }
            14 => {
                if self.pass_open() {
                    return Err("a pass is already active".into());
                }
                if payload.len() < 48 || !(payload.len() - 48).is_multiple_of(52) {
                    return Err("invalid render pass length".into());
                }
                if u32_at(payload, 0) as usize != (payload.len() - 48) / 52 {
                    return Err("invalid color attachment count".into());
                }
                // A pass whose attachment is destroyed fails its submit, as in WebGPU.
                let mut attachments = Vec::new();
                for entry in payload[4..payload.len() - 44].as_chunks::<52>().0 {
                    let flags = u32_at(entry, 0);
                    attachments.extend((flags & 1 != 0).then(|| u32_at(entry, 4)));
                    attachments.extend((flags & 2 != 0).then(|| u32_at(entry, 8)));
                }
                attachments
                    .extend(Some(u32_at(payload, payload.len() - 44)).filter(|view| *view != 0));
                let timestamps = timestamp_writes(payload, payload.len() - 12);
                let used = attachments
                    .iter()
                    .map(|view| match self.views.get(view) {
                        None => (Use::Freed, "texture"),
                        Some((_, None)) => (Use::Invalid, "texture"),
                        Some((texture, Some(_))) => (self.texture_use(*texture), "texture"),
                    })
                    .chain(timestamps.map(|(set, ..)| (self.query_set_use(set), "query set")))
                    .max_by_key(|(used, _)| *used);
                let (used, kind) = used.unwrap_or((Use::Live, "texture"));
                if matches!(used, Use::Destroyed | Use::Freed) {
                    self.destroyed_use.get_or_insert(kind);
                }
                if used == Use::Freed {
                    self.pipeline = None;
                    self.pass_view = self.subject(14, payload);
                    self.ignored_pass = Some(Ignored::Freed);
                    return Ok(None);
                }
                let mut colors = Vec::new();
                let mut writes_surface = false;
                let mut invalid = false;
                for entry in payload[4..payload.len() - 44].as_chunks::<52>().0 {
                    let flags = u32_at(entry, 0);
                    if flags == 0 {
                        colors.push(None);
                        continue;
                    }
                    if flags != 1 && flags != 3 {
                        return Err("invalid color attachment flags".into());
                    }
                    let (parent, view) = self
                        .views
                        .get(&u32_at(entry, 4))
                        .ok_or("unknown color view handle")?;
                    invalid |= view.is_none();
                    let needs_clear = self.surface_clear == SurfaceClear::Needed;
                    let on_surface = needs_clear && self.is_surface(*parent);
                    let resolve_target = if flags & 2 != 0 {
                        let (parent, view) = self
                            .views
                            .get(&u32_at(entry, 8))
                            .ok_or("unknown resolve view handle")?;
                        invalid |= view.is_none();
                        writes_surface |= needs_clear && self.is_surface(*parent);
                        view.as_ref()
                    } else {
                        None
                    };
                    writes_surface |= on_surface;
                    let component = |offset| f64::from_bits(u64_at(entry, offset));
                    let clear = wgpu::Color {
                        r: component(20),
                        g: component(28),
                        b: component(36),
                        a: component(44),
                    };
                    if ![clear.r, clear.g, clear.b, clear.a]
                        .iter()
                        .all(|value| value.is_finite())
                    {
                        return Err("invalid clear color".into());
                    }
                    let load = match u32_at(entry, 12) {
                        0 if on_surface => wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        0 => wgpu::LoadOp::Load,
                        1 => wgpu::LoadOp::Clear(clear),
                        _ => return Err("invalid color load operation".into()),
                    };
                    let store = match u32_at(entry, 16) {
                        0 => wgpu::StoreOp::Discard,
                        1 => wgpu::StoreOp::Store,
                        _ => return Err("invalid color store operation".into()),
                    };
                    colors.push(view.as_ref().map(|view| wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target,
                        ops: wgpu::Operations { load, store },
                    }));
                }
                let depth_entry = &payload[payload.len() - 44..payload.len() - 12];
                let depth_view = u32_at(depth_entry, 0);
                let depth = if depth_view == 0 {
                    None
                } else {
                    let view = self
                        .views
                        .get(&depth_view)
                        .ok_or("unknown depth view handle")?
                        .1
                        .as_ref();
                    invalid |= view.is_none();
                    let flags = u32_at(depth_entry, 4);
                    if flags > 3 {
                        return Err("invalid depth attachment flags".into());
                    }
                    let depth_clear = f32::from_bits(u32_at(depth_entry, 16));
                    if !depth_clear.is_finite() {
                        return Err("invalid depth clear value".into());
                    }
                    let load = |value, clear| match value {
                        0 => Ok(wgpu::LoadOp::Load),
                        1 => Ok(wgpu::LoadOp::Clear(clear)),
                        _ => Err("invalid attachment load operation"),
                    };
                    let store = |value| match value {
                        0 => Ok(wgpu::StoreOp::Discard),
                        1 => Ok(wgpu::StoreOp::Store),
                        _ => Err("invalid attachment store operation"),
                    };
                    let depth_ops = if flags & 1 != 0 {
                        Some(wgpu::Operations {
                            load: load(u32_at(depth_entry, 8), depth_clear)?,
                            store: store(u32_at(depth_entry, 12))?,
                        })
                    } else {
                        None
                    };
                    let stencil_ops = if flags & 2 != 0 {
                        let stencil_load = match u32_at(depth_entry, 20) {
                            0 => wgpu::LoadOp::Load,
                            1 => wgpu::LoadOp::Clear(u32_at(depth_entry, 28)),
                            _ => return Err("invalid stencil load operation".into()),
                        };
                        Some(wgpu::Operations {
                            load: stencil_load,
                            store: store(u32_at(depth_entry, 24))?,
                        })
                    } else {
                        None
                    };
                    view.map(|view| wgpu::RenderPassDepthStencilAttachment {
                        view,
                        depth_ops,
                        stencil_ops,
                    })
                };
                self.pipeline = None;
                self.empty_vertex_slots = 0;
                self.empty_index = false;
                self.pass_view = self.subject(14, payload);
                if invalid || used == Use::Invalid {
                    self.ignored_pass = Some(Ignored::Invalid(if invalid {
                        "a render pass attachment is invalid due to a previous error".into()
                    } else {
                        "the query set is invalid due to a previous error".into()
                    }));
                    return Ok(None);
                }
                let timestamp_writes =
                    timestamps.map(|(set, begin, end)| wgpu::RenderPassTimestampWrites {
                        query_set: &self.query_sets[&set]
                            .as_ref()
                            .expect("a used query set")
                            .raw,
                        beginning_of_pass_write_index: begin,
                        end_of_pass_write_index: end,
                    });
                let encoder = self
                    .encoder
                    .get_or_insert_with(|| self.device.create_command_encoder(&Default::default()));
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let pass = encoder
                    .begin_render_pass(&wgpu::RenderPassDescriptor {
                        label: None,
                        color_attachments: &colors,
                        depth_stencil_attachment: depth,
                        timestamp_writes,
                        occlusion_query_set: None,
                        multiview_mask: None,
                    })
                    .forget_lifetime();
                self.render_pass_scope = Some(scope);
                if writes_surface {
                    self.surface_clear = SurfaceClear::Encoded;
                }
                self.render_pass = Some(pass);
                Ok(None)
            }
            15 if self.computing => {
                size(payload, 4)?;
                let pipeline = entry(
                    &self.compute_pipelines,
                    u32_at(payload, 0),
                    "compute pipeline",
                )?
                .cloned();
                let Some(pass) = self.compute_pass.as_mut() else {
                    return Ok(None);
                };
                let Some(pipeline) = pipeline else {
                    self.invalidate_pass(invalid("compute pipeline"));
                    return Ok(None);
                };
                pass.set_pipeline(&pipeline);
                self.pipeline = Some(u32_at(payload, 0));
                Ok(None)
            }
            15 => {
                size(payload, 4)?;
                let pipeline = entry(
                    &self.render_pipelines,
                    u32_at(payload, 0),
                    "render pipeline",
                )?
                .cloned();
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                let Some(pipeline) = pipeline else {
                    self.invalidate_pass(invalid("render pipeline"));
                    return Ok(None);
                };
                pass.set_pipeline(&pipeline);
                self.pipeline = Some(u32_at(payload, 0));
                Ok(None)
            }
            16 => {
                if payload.len() < 12
                    || !(payload.len() - 12).is_multiple_of(4)
                    || u32_at(payload, 8) as usize != (payload.len() - 12) / 4
                {
                    return Err("invalid bind group command".into());
                }
                let group =
                    entry(&self.bind_groups, u32_at(payload, 4), "bind group")?.map(|group| {
                        let used = self.worst_use(&group.buffers, &group.textures);
                        (group.raw.clone(), used)
                    });
                let offsets: Vec<_> = payload[12..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|value| u32::from_le_bytes(*value))
                    .collect();
                if self.computing {
                    if self.compute_pass.is_none() {
                        return Ok(None);
                    }
                } else if active(&mut self.render_pass, &self.ignored_pass)?.is_none() {
                    return Ok(None);
                }
                let Some((group, (used, kind))) = group else {
                    self.invalidate_pass(invalid("bind group"));
                    return Ok(None);
                };
                match used {
                    Use::Freed => {
                        self.free_pass(kind);
                        return Ok(None);
                    }
                    Use::Destroyed => {
                        self.destroyed_use.get_or_insert(kind);
                    }
                    Use::Live | Use::Invalid => {}
                }
                let index = u32_at(payload, 0);
                if let Some(pass) = &mut self.compute_pass {
                    pass.set_bind_group(index, &group, &offsets);
                } else if let Some(pass) = &mut self.render_pass {
                    pass.set_bind_group(index, &group, &offsets);
                }
                Ok(None)
            }
            17 | 18 => {
                size(payload, 24)?;
                let handle = u32_at(payload, 4);
                let used = self.buffer_use(handle);
                let buffer = self.buffers.get(&handle).and_then(Option::as_ref);
                let usage = if opcode == 17 {
                    wgpu::BufferUsages::VERTEX
                } else {
                    wgpu::BufferUsages::INDEX
                };
                let slice = buffer
                    .map(|buffer| {
                        buffer_slice(buffer, u64_at(payload, 8), u64_at(payload, 16), usage)
                    })
                    .transpose()?;
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                if used == Use::Freed {
                    self.free_pass("buffer");
                    return Ok(None);
                }
                let Some(slice) = slice else {
                    self.invalidate_pass(invalid("buffer"));
                    return Ok(None);
                };
                if used == Use::Destroyed {
                    self.destroyed_use.get_or_insert("buffer");
                }
                let slot = u32_at(payload, 0);
                if opcode == 17 {
                    let bit = 1u64.checked_shl(slot).ok_or("invalid vertex buffer slot")?;
                    if slice.is_some() {
                        self.empty_vertex_slots &= !bit;
                    } else {
                        self.empty_vertex_slots |= bit;
                    }
                    pass.set_vertex_buffer(slot, slice);
                } else {
                    let format = match slot {
                        0 => wgpu::IndexFormat::Uint16,
                        1 => wgpu::IndexFormat::Uint32,
                        _ => return Err("invalid index format".into()),
                    };
                    self.empty_index = slice.is_none();
                    if let Some(slice) = slice {
                        pass.set_index_buffer(slice, format);
                    }
                }
                Ok(None)
            }
            19 => {
                size(payload, 24)?;
                let values =
                    [0, 4, 8, 12, 16, 20].map(|offset| f32::from_bits(u32_at(payload, offset)));
                if !values.iter().all(|value| value.is_finite()) {
                    return Err("invalid viewport".into());
                }
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                pass.set_viewport(
                    values[0], values[1], values[2], values[3], values[4], values[5],
                );
                Ok(None)
            }
            20 => {
                size(payload, 16)?;
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                pass.set_scissor_rect(
                    u32_at(payload, 0),
                    u32_at(payload, 4),
                    u32_at(payload, 8),
                    u32_at(payload, 12),
                );
                Ok(None)
            }
            21 => {
                size(payload, 32)?;
                let values = [0, 8, 16, 24].map(|offset| f64::from_bits(u64_at(payload, offset)));
                if !values.iter().all(|value| value.is_finite()) {
                    return Err("invalid blend constant".into());
                }
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                pass.set_blend_constant(wgpu::Color {
                    r: values[0],
                    g: values[1],
                    b: values[2],
                    a: values[3],
                });
                Ok(None)
            }
            22 => {
                size(payload, 4)?;
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                pass.set_stencil_reference(u32_at(payload, 0));
                Ok(None)
            }
            23 | 24 => {
                size(payload, if opcode == 23 { 16 } else { 20 })?;
                let Some(pass) = active(&mut self.render_pass, &self.ignored_pass)? else {
                    return Ok(None);
                };
                if self.pipeline.is_none() {
                    return Err("no render pipeline set".into());
                }
                let first = u32_at(payload, 8);
                let end = first
                    .checked_add(u32_at(payload, 0))
                    .ok_or("draw range overflow")?;
                let first_instance = u32_at(payload, if opcode == 23 { 12 } else { 16 });
                let end_instance = first_instance
                    .checked_add(u32_at(payload, 4))
                    .ok_or("instance range overflow")?;
                // A draw of nothing that reads an empty binding is valid in WebGPU, and wgpu has no
                // binding to validate it against.
                let empty = self.empty_vertex_slots != 0 || (opcode == 24 && self.empty_index);
                if empty && (first == end || first_instance == end_instance) {
                    return Ok(None);
                }
                if opcode == 23 {
                    pass.draw(first..end, first_instance..end_instance);
                } else if self.empty_index {
                    self.invalidate_pass("the index range is out of the index buffer".into());
                } else {
                    pass.draw_indexed(
                        first..end,
                        u32_at(payload, 12) as i32,
                        first_instance..end_instance,
                    );
                }
                Ok(None)
            }
            25 => {
                size(payload, 0)?;
                if self.computing {
                    return Err("no active render pass".into());
                }
                // WebGPU reports an invalid pass once, when its encoder finishes, and the stream
                // records no finish, so the first invalid pass in an encoder reports as it ends.
                match self.ignored_pass.take() {
                    Some(Ignored::Invalid(error)) => {
                        return if std::mem::replace(&mut self.invalid_encoder, true) {
                            Ok(None)
                        } else {
                            Err(error)
                        };
                    }
                    Some(Ignored::Freed) => return Ok(None),
                    None => {}
                }
                drop(self.render_pass.take().ok_or("no active render pass")?);
                let scope = self
                    .render_pass_scope
                    .take()
                    .expect("active pass has an error scope");
                if let Some(error) = pollster::block_on(scope.pop()) {
                    self.encoder = None;
                    self.encoder_dropped(false);
                    // WebGPU rejects the command buffer of a pass that fails validation.
                    return if std::mem::replace(&mut self.invalid_encoder, true) {
                        Ok(None)
                    } else {
                        Err(error.to_string())
                    };
                }
                Ok(None)
            }
            30 => {
                size(payload, 12)?;
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate surface handle".into());
                }
                let (width, height) = (u32_at(payload, 4), u32_at(payload, 8));
                self.surface_handles.push(handle);
                let configured = std::mem::take(&mut self.configured);
                // A texture acquired before an acquire at another size keeps its handle but no
                // longer reaches the window, as a browser discards it on resize.
                let raw = match &self.surface {
                    Some(surface) if (surface.width(), surface.height()) == (width, height) => {
                        Ok(surface.clone())
                    }
                    _ if width == 0 || height == 0 => {
                        Err(format!("the canvas texture size {width}x{height} is empty"))
                    }
                    _ => self.acquire(width, height),
                };
                let raw = match raw {
                    Ok(raw) => raw,
                    // A canvas texture that cannot be created leaves an invalid texture and a
                    // canvas that shows nothing, and raises Edge's errors.
                    Err(error) => {
                        self.textures.insert(handle, None);
                        if let Some(discarded) = self.surface.take() {
                            self.spare = Some(discarded);
                        }
                        self.surface_clear = SurfaceClear::Done;
                        if self.shown.is_some() {
                            self.next = Some(self.transparent()?);
                        }
                        let mut uncaptured = self.uncaptured.lock().unwrap();
                        if configured {
                            uncaptured.push((wgpu::ErrorFilter::Validation, error.clone()));
                        }
                        uncaptured.push((
                            wgpu::ErrorFilter::Validation,
                            format!("could not create a canvas texture of size {width}x{height}"),
                        ));
                        return Err(error);
                    }
                };
                self.textures.insert(
                    handle,
                    Some(Texture {
                        format: raw.format(),
                        width: raw.width(),
                        height: raw.height(),
                        layers: 1,
                        mips: 1,
                        samples: 1,
                        usage: raw.usage(),
                        raw,
                        destroyed: false,
                    }),
                );
                Ok(None)
            }
            32 => {
                size(payload, 8)?;
                // As in Edge, a resize discards the canvas texture the frame acquired, and the
                // window keeps what it would have shown without it: its last image, or the
                // transparent canvas of a configure earlier in the frame.
                if let Some(discarded) = self.surface.take() {
                    self.spare = Some(discarded);
                    self.surface_clear = SurfaceClear::Done;
                }
                Ok(None)
            }
            33 | 34 => {
                size(payload, 0)?;
                // As in Edge, a configure or an unconfigure expires the frame's canvas texture and
                // leaves the canvas transparent until a texture acquired after it reaches the
                // window. An acquire later in the frame takes the expired texture back with what
                // the frame drew in it, as Edge does.
                self.configured = opcode == 33;
                if let Some(expired) = self.surface.take() {
                    self.surface_clear = SurfaceClear::Done;
                    if opcode == 33 {
                        self.expired = Some(expired);
                    } else {
                        self.spare = Some(expired);
                    }
                }
                if self.shown.is_some() {
                    self.next = Some(self.transparent()?);
                }
                Ok(None)
            }
            31 => {
                size(payload, 12)?;
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate bind group layout handle".into());
                }
                let index = u32_at(payload, 8);
                let layout = match self.compute_pipelines.get(&u32_at(payload, 4)) {
                    Some(pipeline) => pipeline
                        .as_ref()
                        .ok_or_else(|| invalid("compute pipeline"))
                        .and_then(|pipeline| self.scoped(|| pipeline.get_bind_group_layout(index))),
                    None => entry(
                        &self.render_pipelines,
                        u32_at(payload, 4),
                        "render pipeline",
                    )?
                    .ok_or_else(|| invalid("render pipeline"))
                    .and_then(|pipeline| self.scoped(|| pipeline.get_bind_group_layout(index))),
                };
                keep(&mut self.bind_group_layouts, handle, layout)
            }
            29 => {
                size(payload, 4)?;
                let handle = u32_at(payload, 0);
                if let Some(set) = self.query_sets.get_mut(&handle) {
                    if let Some(set) = set {
                        set.destroyed = true;
                    }
                    self.destroyed.push(handle);
                    self.labels.remove(&handle);
                    return Ok(None);
                }
                if self.shaders.remove(&handle).is_none()
                    && self.compute_pipelines.remove(&handle).is_none()
                    && self.views.remove(&handle).is_none()
                    && self.samplers.remove(&handle).is_none()
                    && self.bind_groups.remove(&handle).is_none()
                    && self.render_pipelines.remove(&handle).is_none()
                    && self.pipeline_layouts.remove(&handle).is_none()
                    && self.bind_group_layouts.remove(&handle).is_none()
                    && self.render_bundles.remove(&handle).is_none()
                {
                    return Err("unknown resource handle".into());
                }
                self.labels.remove(&handle);
                Ok(None)
            }
            35 => self.request_device(payload),
            36 => {
                if payload.len() < 8 || !(payload.len() - 8).is_multiple_of(4) {
                    return Err("invalid render bundle length".into());
                }
                let handle = u32_at(payload, 0);
                if self.handle_used(handle) {
                    return Err("invalid or duplicate render bundle handle".into());
                }
                if u32_at(payload, 4) as usize != (payload.len() - 8) / 4 {
                    return Err("invalid render bundle count".into());
                }
                // A bundle that sets an invalid object is invalid, as WebGPU's bundle encoder
                // fails to finish.
                let mut bundle = Ok(());
                for bytes in payload[8..].as_chunks::<4>().0 {
                    if !self.used_object(u32::from_le_bytes(*bytes)) {
                        bundle = Err(invalid("render bundle's object"));
                    }
                }
                keep(&mut self.render_bundles, handle, bundle)
            }
            37 => {
                if payload.len() < 4 || u32_at(payload, 0) as usize * 4 != payload.len() - 4 {
                    return Err("invalid render bundle list".into());
                }
                let mut valid = true;
                for bytes in payload[4..].as_chunks::<4>().0 {
                    let handle = u32::from_le_bytes(*bytes);
                    valid &= entry(&self.render_bundles, handle, "render bundle")?.is_some();
                }
                if active(&mut self.render_pass, &self.ignored_pass)?.is_some() && !valid {
                    self.invalidate_pass(invalid("render bundle"));
                }
                Ok(None)
            }
            38..=42 => self.copy(opcode, payload),
            43..=45 => {
                let label = std::str::from_utf8(payload).map_err(|_| "invalid debug label")?;
                if (opcode == 44) != label.is_empty() {
                    return Err("invalid debug command".into());
                }
                if self.ignored_pass.is_some() || (!self.pass_open() && self.invalid_encoder) {
                    return Ok(None);
                }
                if let Some(pass) = &mut self.render_pass {
                    match opcode {
                        43 => pass.push_debug_group(label),
                        44 => pass.pop_debug_group(),
                        _ => pass.insert_debug_marker(label),
                    }
                } else if let Some(pass) = &mut self.compute_pass {
                    match opcode {
                        43 => pass.push_debug_group(label),
                        44 => pass.pop_debug_group(),
                        _ => pass.insert_debug_marker(label),
                    }
                } else {
                    let encoder = self.encoder.get_or_insert_with(|| {
                        self.device.create_command_encoder(&Default::default())
                    });
                    match opcode {
                        43 => encoder.push_debug_group(label),
                        44 => encoder.pop_debug_group(),
                        _ => encoder.insert_debug_marker(label),
                    }
                }
                Ok(None)
            }
            26 => self.submit(payload, None),
            48 => {
                if payload.len() < 12 {
                    return Err("truncated buffer unmap".into());
                }
                let offset = u64_at(payload, 4);
                let bytes = &payload[12..];
                // As in WebGPU, the unmap of an invalid buffer, or of one that is not mapped because
                // its map failed or was cancelled, does nothing.
                let Some(buffer) = self
                    .buffers
                    .get_mut(&u32_at(payload, 0))
                    .ok_or("unknown buffer handle")?
                else {
                    return Ok(None);
                };
                if !buffer.mapped {
                    return Ok(None);
                }
                // A failed unmap leaves the buffer mapped, in wgpu and here.
                if !bytes.is_empty() {
                    let end = offset
                        .checked_add(bytes.len() as u64)
                        .filter(|end| *end <= buffer.size)
                        .ok_or("invalid buffer unmap")?;
                    buffer
                        .raw
                        .slice(offset..end)
                        .get_mapped_range_mut()
                        .map_err(|error| error.to_string())?
                        .copy_from_slice(bytes);
                }
                buffer.raw.unmap();
                buffer.mapped = false;
                self.mapped_buffers -= 1;
                Ok(None)
            }
            46 => {
                size(payload, 4)?;
                let filter = match u32_at(payload, 0) {
                    0 => wgpu::ErrorFilter::Validation,
                    1 => wgpu::ErrorFilter::OutOfMemory,
                    2 => wgpu::ErrorFilter::Internal,
                    _ => return Err("invalid error scope filter".into()),
                };
                self.scopes.push(ErrorScope {
                    filter,
                    error: None,
                });
                Ok(None)
            }
            47 => {
                size(payload, 4)?;
                let scope = self.scopes.pop().ok_or("no error scope to pop")?;
                Ok(Some(Response::Scope {
                    request: u32_at(payload, 0),
                    error: scope.error.map(|message| (scope.filter, message)),
                }))
            }
            49 => {
                if payload.len() < 20 {
                    return Err("truncated compute pipeline".into());
                }
                let handle = u32_at(payload, 0);
                let label_end = 20usize
                    .checked_add(u32_at(payload, 12) as usize)
                    .ok_or("invalid compute pipeline length")?;
                if label_end.checked_add(u32_at(payload, 16) as usize) != Some(payload.len()) {
                    return Err("invalid compute pipeline length".into());
                }
                if self.handle_used(handle) {
                    return Err("invalid or duplicate compute pipeline handle".into());
                }
                let label = std::str::from_utf8(&payload[20..label_end])
                    .map_err(|_| "invalid compute pipeline label")?;
                let entry_point = std::str::from_utf8(&payload[label_end..])
                    .map_err(|_| "invalid compute pipeline entry point")?;
                self.set_label(handle, label);
                let pipeline = (|| {
                    let layout = match u32_at(payload, 4) {
                        0 => None,
                        handle => Some(valid(&self.pipeline_layouts, handle, "pipeline layout")?),
                    };
                    let module = entry(&self.shaders, u32_at(payload, 8), "shader")?
                        .ok_or_else(|| format!("pipeline {label} uses an invalid shader"))?;
                    let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                    let pipeline =
                        self.device
                            .create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                                label: Some(label),
                                layout,
                                module,
                                entry_point: (!entry_point.is_empty()).then_some(entry_point),
                                compilation_options: Default::default(),
                                cache: None,
                            });
                    match pollster::block_on(scope.pop()) {
                        Some(error) => Err(format!("pipeline {label}: {error}")),
                        None => Ok(pipeline),
                    }
                })();
                keep(&mut self.compute_pipelines, handle, pipeline)
            }
            50 => {
                size(payload, 12)?;
                if self.pass_open() {
                    return Err("a pass is already active".into());
                }
                self.computing = true;
                self.pipeline = None;
                let timestamps = timestamp_writes(payload, 0);
                if let Some((set, ..)) = timestamps {
                    match self.query_set_use(set) {
                        Use::Freed => {
                            self.destroyed_use.get_or_insert("query set");
                            self.ignored_pass = Some(Ignored::Freed);
                            return Ok(None);
                        }
                        Use::Invalid => {
                            self.ignored_pass = Some(Ignored::Invalid(invalid("query set")));
                            return Ok(None);
                        }
                        Use::Destroyed => {
                            self.destroyed_use.get_or_insert("query set");
                        }
                        Use::Live => {}
                    }
                }
                let timestamp_writes =
                    timestamps.map(|(set, begin, end)| wgpu::ComputePassTimestampWrites {
                        query_set: &self.query_sets[&set]
                            .as_ref()
                            .expect("a used query set")
                            .raw,
                        beginning_of_pass_write_index: begin,
                        end_of_pass_write_index: end,
                    });
                let encoder = self
                    .encoder
                    .get_or_insert_with(|| self.device.create_command_encoder(&Default::default()));
                let scope = self.device.push_error_scope(wgpu::ErrorFilter::Validation);
                let pass = encoder
                    .begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: None,
                        timestamp_writes,
                    })
                    .forget_lifetime();
                self.render_pass_scope = Some(scope);
                self.compute_pass = Some(pass);
                Ok(None)
            }
            51 => {
                size(payload, 12)?;
                if !self.computing {
                    return Err("no active compute pass".into());
                }
                if let Some(pass) = &mut self.compute_pass {
                    pass.dispatch_workgroups(
                        u32_at(payload, 0),
                        u32_at(payload, 4),
                        u32_at(payload, 8),
                    );
                }
                Ok(None)
            }
            52 => {
                size(payload, 12)?;
                if !self.computing {
                    return Err("no active compute pass".into());
                }
                if self.compute_pass.is_none() {
                    return Ok(None);
                }
                let handle = u32_at(payload, 0);
                match self.buffer_use(handle) {
                    Use::Freed => {
                        self.free_pass("buffer");
                        return Ok(None);
                    }
                    Use::Invalid => {
                        self.invalidate_pass(invalid("buffer"));
                        return Ok(None);
                    }
                    Use::Destroyed => {
                        self.destroyed_use.get_or_insert("buffer");
                    }
                    Use::Live => {}
                }
                let buffer = &self.buffers[&handle].as_ref().expect("a live buffer").raw;
                self.compute_pass
                    .as_mut()
                    .expect("an active compute pass")
                    .dispatch_workgroups_indirect(buffer, u64_at(payload, 4));
                Ok(None)
            }
            53 => {
                size(payload, 0)?;
                if !std::mem::take(&mut self.computing) {
                    return Err("no active compute pass".into());
                }
                match self.ignored_pass.take() {
                    Some(Ignored::Invalid(error)) => {
                        return if std::mem::replace(&mut self.invalid_encoder, true) {
                            Ok(None)
                        } else {
                            Err(error)
                        };
                    }
                    Some(Ignored::Freed) => return Ok(None),
                    None => {}
                }
                drop(self.compute_pass.take().ok_or("no active compute pass")?);
                let scope = self
                    .render_pass_scope
                    .take()
                    .expect("active pass has an error scope");
                if let Some(error) = pollster::block_on(scope.pop()) {
                    self.encoder = None;
                    self.encoder_dropped(false);
                    return if std::mem::replace(&mut self.invalid_encoder, true) {
                        Ok(None)
                    } else {
                        Err(error.to_string())
                    };
                }
                Ok(None)
            }
            54 => {
                if payload.len() < 16 {
                    return Err("truncated query set".into());
                }
                let handle = u32_at(payload, 0);
                if 16usize.checked_add(u32_at(payload, 12) as usize) != Some(payload.len()) {
                    return Err("invalid query set label length".into());
                }
                if self.handle_used(handle) {
                    return Err("invalid or duplicate query set handle".into());
                }
                let label =
                    std::str::from_utf8(&payload[16..]).map_err(|_| "invalid query set label")?;
                self.set_label(handle, label);
                let count = u32_at(payload, 8);
                let set = match u32_at(payload, 4) {
                    1 => self
                        .scoped(|| {
                            self.device.create_query_set(&wgpu::QuerySetDescriptor {
                                label: Some(label),
                                ty: wgpu::QueryType::Timestamp,
                                count,
                            })
                        })
                        .map(|raw| QuerySet {
                            raw,
                            count,
                            destroyed: false,
                        }),
                    _ => Err("unsupported query type".into()),
                };
                keep(&mut self.query_sets, handle, set)
            }
            55 => {
                size(payload, 24)?;
                if self.pass_open() {
                    return Err("a resolve cannot be encoded in a pass".into());
                }
                if self.invalid_encoder {
                    return Ok(None);
                }
                let (set, first, count, handle) = (
                    u32_at(payload, 0),
                    u32_at(payload, 4),
                    u32_at(payload, 8),
                    u32_at(payload, 12),
                );
                let offset = u64_at(payload, 16);
                let used = [
                    (self.query_set_use(set), "query set"),
                    (self.buffer_use(handle), "buffer"),
                ]
                .into_iter()
                .max_by_key(|(used, _)| *used)
                .expect("two uses");
                match used {
                    (Use::Invalid, _) => {
                        return self.invalidate_encoder(
                            "a resolve uses an object that is invalid due to a previous error"
                                .into(),
                        );
                    }
                    (Use::Freed, kind) => {
                        self.destroyed_use.get_or_insert(kind);
                        return Ok(None);
                    }
                    (Use::Destroyed, kind) => {
                        self.destroyed_use.get_or_insert(kind);
                    }
                    (Use::Live, _) => {}
                }
                let Some(end) = first.checked_add(count) else {
                    return self.invalidate_encoder("the query range overflows".into());
                };
                let query_count = self.query_sets[&set]
                    .as_ref()
                    .expect("a used query set")
                    .count;
                let buffer = self.buffers[&handle].as_ref().expect("a used buffer");
                // The conversion runs only after a resolve that WebGPU accepts, which binds nothing
                // out of the buffer's range.
                let accepted = count > 0
                    && end <= query_count
                    && offset.is_multiple_of(256)
                    && buffer.usage.contains(wgpu::BufferUsages::QUERY_RESOLVE)
                    && offset
                        .checked_add(u64::from(count) * 8)
                        .is_some_and(|end| end <= buffer.size);
                if accepted && self.converts() {
                    self.conversion();
                }
                let mut encoder = self
                    .encoder
                    .take()
                    .unwrap_or_else(|| self.device.create_command_encoder(&Default::default()));
                let query_set = &self.query_sets[&set]
                    .as_ref()
                    .expect("a used query set")
                    .raw;
                let buffer = &self.buffers[&handle].as_ref().expect("a used buffer").raw;
                encoder.resolve_query_set(query_set, first..end, buffer, offset);
                if let Some(conversion) = self
                    .conversion
                    .as_ref()
                    .filter(|_| accepted && self.converts())
                {
                    conversion.encode(&self.device, &mut encoder, buffer, offset, count)?;
                }
                self.encoder = Some(encoder);
                Ok(None)
            }
            56 => {
                size(payload, 28)?;
                let (request, handle) = (u32_at(payload, 0), u32_at(payload, 4));
                let (offset, len) = (u64_at(payload, 12), u64_at(payload, 20));
                if matches!(self.buffer_use(handle), Use::Destroyed | Use::Freed) {
                    return Err("a destroyed buffer is mapped".into());
                }
                self.flush();
                let buffer = valid(&self.buffers, handle, "buffer")?;
                let (mode, usage) = match u32_at(payload, 8) {
                    1 => (wgpu::MapMode::Read, wgpu::BufferUsages::MAP_READ),
                    2 => (wgpu::MapMode::Write, wgpu::BufferUsages::MAP_WRITE),
                    _ => return Err("invalid buffer map mode".into()),
                };
                if request == 0
                    || buffer.mapped
                    || !buffer.usage.contains(usage)
                    || !offset.is_multiple_of(8)
                    || !len.is_multiple_of(4)
                    || offset.checked_add(len).is_none_or(|end| end > buffer.size)
                {
                    return Err("invalid buffer map".into());
                }
                // The executor reads the range at once, as it does a readback, and the buffer stays
                // mapped, so a submit that uses it fails, until its unmap.
                let bytes = if len == 0 {
                    Vec::new()
                } else {
                    let slice = buffer.raw.slice(offset..offset + len);
                    timed_map(&self.device, slice, mode, deadline, &mut self.map_time)
                        .map_err(|e| e.to_string())?;
                    slice
                        .get_mapped_range()
                        .inspect_err(|_| buffer.raw.unmap())
                        .map_err(|e| e.to_string())?
                        .to_vec()
                };
                // wgpu cannot map an empty range, so a buffer mapped for one stays unmapped here.
                if let Some(Some(buffer)) = self.buffers.get_mut(&handle) {
                    buffer.mapped = len != 0;
                    self.mapped_buffers += usize::from(buffer.mapped);
                }
                Ok(Some(Response::Readback { request, bytes }))
            }
            _ => Err(format!("GPU opcode {opcode} is not implemented")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(records: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut body = Vec::new();
        for (opcode, payload) in records {
            body.extend_from_slice(&opcode.to_le_bytes());
            body.extend_from_slice(&0u16.to_le_bytes());
            body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            body.extend_from_slice(payload);
        }
        let mut bytes = b"3JSC".to_vec();
        bytes.extend_from_slice(&crate::VERSION.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&(20 + body.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&(records.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    fn software() -> (wgpu::Device, wgpu::Queue) {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::from_env().unwrap_or(wgpu::Backends::VULKAN),
            flags: wgpu::InstanceFlags::default(),
            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
            backend_options: wgpu::BackendOptions::default(),
            display: None,
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            ..Default::default()
        }))
        .expect("a software adapter is required");
        pollster::block_on(adapter.request_device(&Default::default())).unwrap()
    }

    #[test]
    #[ignore = "requires a Vulkan adapter; run in the Modal gpu_replay lane"]
    fn timestamp_conversion_scales_ticks_exactly() {
        let (device, queue) = software();
        let ticks: [u64; 6] = [
            0,
            1,
            12_345,
            0xffff_ffff,
            0x1_0000_0001,
            123_456_789_012_345,
        ];
        let bytes: Vec<u8> = ticks.iter().flat_map(|tick| tick.to_le_bytes()).collect();
        for period in [100.0, 41.666_668, 1.5, 10.0, 0.25] {
            let conversion = TimestampConversion::new(&device, period);
            let times = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 512,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let staging = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 48,
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            queue.write_buffer(&times, 256, &bytes);
            let mut encoder = device.create_command_encoder(&Default::default());
            conversion
                .encode(&device, &mut encoder, &times, 256, ticks.len() as u32)
                .unwrap();
            encoder.copy_buffer_to_buffer(&times, 256, &staging, 0, 48);
            queue.submit([encoder.finish()]);
            staging.slice(..).map_async(wgpu::MapMode::Read, |_| {});
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            let converted: Vec<u64> = staging
                .slice(..)
                .get_mapped_range()
                .unwrap()
                .chunks(8)
                .map(|time| u64::from_le_bytes(time.try_into().unwrap()))
                .collect();
            let exact: Vec<u64> = ticks
                .iter()
                .map(|&tick| {
                    ((u128::from(tick) * u128::from(conversion.multiplier)) >> conversion.shift)
                        as u64
                })
                .collect();
            assert_eq!(converted, exact, "period {period}");
            let large = 123_456_789_012_345.0 * f64::from(period);
            assert!(
                (converted[5] as f64 - large).abs() / large < 2e-5,
                "period {period}: {converted:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires a Vulkan adapter; run in the Modal gpu_replay lane"]
    fn destroyed_invalid_objects_leave_no_labels() {
        let (device, queue) = software();
        let count = 100_000u32;
        let mut records = Vec::new();
        for handle in 1..=count {
            let label = format!("invalid-buffer-{handle}");
            let mut payload = handle.to_le_bytes().to_vec();
            payload.extend_from_slice(&(1u64 << 40).to_le_bytes());
            payload.extend_from_slice(&128u32.to_le_bytes());
            payload.extend_from_slice(&(label.len() as u32).to_le_bytes());
            payload.extend_from_slice(label.as_bytes());
            records.push((1, payload));
            records.push((3, handle.to_le_bytes().to_vec()));
        }
        for handle in count + 1..=2 * count {
            let (format, label) = ("rgba99unorm", format!("invalid-texture-{handle}"));
            let mut payload: Vec<u8> = [handle, 4, 4, 1, 1, 1, 7, 11, label.len() as u32]
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            payload.extend_from_slice(format.as_bytes());
            payload.extend_from_slice(label.as_bytes());
            records.push((4, payload));
            records.push((6, handle.to_le_bytes().to_vec()));
        }
        let mut executor = Executor::new(device, queue);
        let responses = executor.replay(&stream(&records), None).unwrap();
        assert_eq!(
            responses.len(),
            2 * count as usize,
            "each create raises one error and each destroy none"
        );
        assert!(matches!(
            &responses[0],
            Response::Error { label: Some(label), message, .. }
                if label == "invalid-buffer-1" && message == "invalid buffer size"
        ));
        assert!(executor.buffers.is_empty() && executor.textures.is_empty());
        assert_eq!(
            executor.labels.len(),
            0,
            "destroyed invalid objects retained labels"
        );
    }

    /// A frame shaped like folio's: 5 texture writes, 18 submits, each after 32 small buffer writes, 2 more texture
    /// writes after the third submit, and the host's trailer. A texture write sends the batch before it.
    #[test]
    #[ignore = "requires a Vulkan adapter; run in the Modal gpu_replay lane"]
    fn a_folio_shaped_frame_reaches_the_queue_in_two_submits_without_buffer_writes() {
        let (device, queue) = software();
        let usage = (wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST).bits();
        let buffer = |handle: u32, size: u64| {
            let mut payload = handle.to_le_bytes().to_vec();
            payload.extend_from_slice(&size.to_le_bytes());
            payload.extend_from_slice(&[usage, 0].map(u32::to_le_bytes).concat());
            (1, payload)
        };
        let words = |values: &[u32]| {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let mut texture = words(&[
            3,
            4,
            1,
            1,
            1,
            1,
            wgpu::TextureUsages::COPY_DST.bits(),
            10,
            0,
        ]);
        texture.extend_from_slice(b"rgba8unorm");
        let write_texture = || {
            let mut payload = words(&[3, 0, 0, 0, 0, 16, 1, 4, 1, 1]);
            payload.extend_from_slice(&[9; 16]);
            (5, payload)
        };
        let mut setup = vec![
            buffer(1, 18 * 32 * 16),
            buffer(2, 18 * 32 * 16),
            (4, texture),
        ];
        setup.push((26, Vec::new()));
        let mut frame: Vec<_> = (0..5).map(|_| write_texture()).collect();
        for group in 0..18u64 {
            for write in 0..32u64 {
                let offset = (group * 32 + write) * 16;
                let mut payload = 1u32.to_le_bytes().to_vec();
                payload.extend_from_slice(&offset.to_le_bytes());
                payload.extend_from_slice(&[(group * 32 + write) as u8; 16]);
                frame.push((2, payload));
            }
            let mut copy = 1u32.to_le_bytes().to_vec();
            copy.extend_from_slice(&(group * 512).to_le_bytes());
            copy.extend_from_slice(&2u32.to_le_bytes());
            copy.extend_from_slice(&(group * 512).to_le_bytes());
            copy.extend_from_slice(&512u64.to_le_bytes());
            frame.push((38, copy));
            frame.push((26, Vec::new()));
            if group == 2 {
                frame.extend([write_texture(), write_texture()]);
            }
        }
        let mut canvas = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 4,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let mut executor = Executor::new(device.clone(), queue);
        executor.replay(&stream(&setup), None).unwrap();
        executor.calls.take();
        for _ in 0..3 {
            let mut trailer = |_: &wgpu::Texture, _: bool| {
                Some(device.create_command_encoder(&Default::default()).finish())
            };
            let responses = executor
                .replay_then(&[&stream(&frame)], Some(&mut canvas), Some(&mut trailer))
                .unwrap();
            assert_eq!(responses, []);
            assert!(executor.trailed());
            assert_eq!(
                executor.calls.take(),
                (2, 0),
                "queue submits and buffer writes in the frame"
            );
        }
        let mut read = [7u32, 2].map(u32::to_le_bytes).concat();
        read.extend_from_slice(&0u64.to_le_bytes());
        read.extend_from_slice(&(18 * 32 * 16u64).to_le_bytes());
        let responses = executor.replay(&stream(&[(27, read)]), None).unwrap();
        let expected: Vec<u8> = (0..18 * 32).flat_map(|value| [value as u8; 16]).collect();
        assert_eq!(
            responses,
            [Response::Readback {
                request: 7,
                bytes: expected
            }]
        );
    }

    /// A texture write sends the buffer writes held before it, so the queue runs them in call order.
    #[test]
    #[ignore = "requires a Vulkan adapter; run in the Modal gpu_replay lane"]
    fn a_texture_write_sends_the_buffer_writes_held_before_it() {
        let (device, queue) = software();
        let words = |values: &[u32]| {
            values
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect::<Vec<_>>()
        };
        let mut buffer = 1u32.to_le_bytes().to_vec();
        buffer.extend_from_slice(&16u64.to_le_bytes());
        buffer.extend_from_slice(&words(&[
            (wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::COPY_DST).bits(),
            0,
        ]));
        let mut texture = words(&[
            2,
            4,
            1,
            1,
            1,
            1,
            wgpu::TextureUsages::COPY_DST.bits(),
            10,
            0,
        ]);
        texture.extend_from_slice(b"rgba8unorm");
        let write = |value: u8| {
            let mut payload = 1u32.to_le_bytes().to_vec();
            payload.extend_from_slice(&0u64.to_le_bytes());
            payload.extend_from_slice(&[value; 16]);
            (2, payload)
        };
        let mut write_texture = words(&[2, 0, 0, 0, 0, 16, 1, 4, 1, 1]);
        write_texture.extend_from_slice(&[9; 16]);
        let mut executor = Executor::new(device, queue);
        executor
            .replay(&stream(&[(1, buffer), (4, texture)]), None)
            .unwrap();
        executor.calls.take();
        let responses = executor
            .replay(&stream(&[write(1), (5, write_texture), write(2)]), None)
            .unwrap();
        assert_eq!(responses, []);
        assert_eq!(
            executor.calls.take(),
            (2, 0),
            "the texture write's submit, then the frame's"
        );
    }
}
