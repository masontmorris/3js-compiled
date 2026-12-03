use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;

const MAX_DIMENSION: u32 = 8192;

#[derive(Clone)]
pub struct OverlayFrame {
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
}

impl OverlayFrame {
    fn new(width: u32, height: u32, pixels: &[u8]) -> Result<Self, JsErrorBox> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(JsErrorBox::range_error("overlay size is out of range"));
        }
        if pixels.len() != width as usize * height as usize * 4 {
            return Err(JsErrorBox::type_error(
                "overlay pixels do not match its size",
            ));
        }
        Ok(Self {
            width,
            height,
            pixels: Arc::from(pixels),
        })
    }

    fn extent(&self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }

    #[cfg(test)]
    fn at(&self, x: u32, y: u32) -> &[u8] {
        let offset = ((y * self.width + x) * 4) as usize;
        &self.pixels[offset..offset + 4]
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn premultiplied_rgba(&self) -> &[u8] {
        &self.pixels
    }
}

#[op2(fast)]
fn op_overlay_frame(
    state: &mut OpState,
    width: u32,
    height: u32,
    #[buffer] pixels: &[u8],
) -> Result<(), JsErrorBox> {
    state.put(OverlayFrame::new(width, height, pixels)?);
    Ok(())
}

#[op2(fast)]
fn op_overlay_clear(state: &mut OpState) {
    state.try_take::<OverlayFrame>();
}

deno_core::extension!(extension, ops = [op_overlay_frame, op_overlay_clear]);

pub fn current(state: &OpState) -> Option<OverlayFrame> {
    state.try_borrow::<OverlayFrame>().cloned()
}

pub struct Compositor {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    image: Option<(wgpu::Texture, wgpu::BindGroup)>,
    uploaded: Option<Weak<[u8]>>,
}

impl Compositor {
    pub fn new(device: &wgpu::Device, format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("stretch.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("DOM overlay"),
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
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: format.remove_srgb_suffix(),
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            sampler,
            image: None,
            uploaded: None,
        }
    }

    pub fn encode<'a>(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        targets: impl IntoIterator<Item = &'a wgpu::Texture>,
        frame: &OverlayFrame,
        upload_time: Option<&mut Duration>,
    ) {
        let size = frame.extent();
        if self
            .image
            .as_ref()
            .is_none_or(|(image, _)| image.size() != size)
        {
            let image = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("DOM overlay pixels"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("DOM overlay"),
                layout: &self.pipeline.get_bind_group_layout(0),
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(
                            &image.create_view(&Default::default()),
                        ),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            });
            self.image = Some((image, group));
        }
        let (image, group) = self.image.as_ref().expect("overlay image matches frame");
        let pixels = Arc::downgrade(&frame.pixels);
        if !self
            .uploaded
            .as_ref()
            .is_some_and(|uploaded| uploaded.ptr_eq(&pixels))
        {
            let started = upload_time.is_some().then(Instant::now);
            queue.write_texture(
                image.as_image_copy(),
                &frame.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(frame.width * 4),
                    rows_per_image: None,
                },
                size,
            );
            if let Some((time, started)) = upload_time.zip(started) {
                *time += started.elapsed();
            }
            self.uploaded = Some(pixels);
        }
        for target in targets {
            // Canvas2D supplies premultiplied sRGB bytes. Blend against the stored bytes, even
            // when the game pass used an sRGB view, so captures agree across surface formats.
            let view = target.create_view(&wgpu::TextureViewDescriptor {
                format: Some(target.format().remove_srgb_suffix()),
                ..Default::default()
            });
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("DOM overlay"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_frame_accepts_only_complete_rgba_pixels() {
        assert!(OverlayFrame::new(0, 1, &[]).is_err());
        assert!(OverlayFrame::new(MAX_DIMENSION + 1, 1, &[]).is_err());
        assert!(OverlayFrame::new(2, 1, &[0; 7]).is_err());
        let frame = OverlayFrame::new(2, 1, &[64, 32, 0, 128, 0, 0, 0, 0]).unwrap();
        assert_eq!(frame.dimensions(), (2, 1));
        assert_eq!(frame.at(0, 0), [64, 32, 0, 128]);
        assert_eq!(frame.at(1, 0), [0, 0, 0, 0]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a Vulkan software adapter (Mesa lavapipe)"]
    fn overlay_capture_bytes_match_on_unorm_and_srgb_targets() {
        use std::time::Instant;
        use threejsc_gpu::{GPU_TIMEOUT, map_buffer};
        use wgpu::{TextureFormat, TextureUsages};

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::VULKAN,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            ..Default::default()
        }))
        .expect("a Vulkan software adapter is required for overlay readback");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let overlay = OverlayFrame::new(1, 1, &[64, 32, 16, 128]).unwrap();
        let size = overlay.extent();
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 12,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut compositor = Compositor::new(&device, TextureFormat::Rgba8UnormSrgb);
        let mut offset = 0;
        for (format, count) in [
            (TextureFormat::Rgba8Unorm, 1),
            (TextureFormat::Rgba8UnormSrgb, 2),
        ] {
            let targets: Vec<_> = (0..count)
                .map(|_| {
                    let target = device.create_texture(&wgpu::TextureDescriptor {
                        label: None,
                        size,
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format,
                        usage: TextureUsages::COPY_DST
                            | TextureUsages::COPY_SRC
                            | TextureUsages::RENDER_ATTACHMENT,
                        view_formats: &[TextureFormat::Rgba8Unorm],
                    });
                    queue.write_texture(
                        target.as_image_copy(),
                        &[64, 64, 64, 255],
                        Default::default(),
                        size,
                    );
                    target
                })
                .collect();
            compositor.encode(&device, &queue, &mut encoder, &targets, &overlay, None);
            for target in targets {
                encoder.copy_texture_to_buffer(
                    target.as_image_copy(),
                    wgpu::TexelCopyBufferInfo {
                        buffer: &readback,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset,
                            ..Default::default()
                        },
                    },
                    size,
                );
                offset += 4;
            }
        }
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        map_buffer(
            &device,
            slice,
            wgpu::MapMode::Read,
            Instant::now() + GPU_TIMEOUT,
        )
        .unwrap();
        for pixel in slice.get_mapped_range().unwrap().chunks_exact(4) {
            assert_eq!(pixel, [96, 64, 48, 255]);
        }
    }
}
