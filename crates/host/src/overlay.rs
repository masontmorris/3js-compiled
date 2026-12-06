use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;

const MAX_DIMENSION: u32 = 8192;

/// How many patches a frame keeps before folding them into a new full image. A frame clones its patch
/// list on every submit, so a cap keeps that work bounded however many one-pixel changes a long-running
/// HUD makes, without waiting for their bytes to reach half the image.
const MAX_PATCHES: usize = 512;

/// How many overlay frames one game submitted as a full image and as patches. It lives in the game's
/// op state, so games in one process, such as tests that run in parallel, never count each other's frames.
#[derive(Clone, Default)]
pub struct OverlayCounter(Arc<[AtomicU64; 2]>);

impl OverlayCounter {
    /// The full and the patched frames submitted since the last call.
    pub fn take(&self) -> [u64; 2] {
        [self.0[0].swap(0, Relaxed), self.0[1].swap(0, Relaxed)]
    }
}

/// The pixels of one rectangle of the overlay, tightly packed, premultiplied RGBA8.
#[derive(Clone)]
pub struct OverlayPatch {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: Arc<[u8]>,
}

/// One upload into the overlay texture: the tightly packed rows of a rectangle.
#[derive(Clone, Debug, PartialEq)]
struct Upload<'a> {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    pixels: Cow<'a, [u8]>,
}

/// The overlay's pixels for one frame: a full image, then the patches that changed after it. Every frame
/// shares the images it holds with the frames after it and never writes to them, so the render thread can
/// read one while the game thread paints the next.
#[derive(Clone)]
pub struct OverlayFrame {
    width: u32,
    height: u32,
    full: Arc<[u8]>,
    patches: Arc<[OverlayPatch]>,
    /// The same pixels as they stood one compaction back. A compositor still on that snapshot resumes
    /// from it instead of uploading the whole image again.
    earlier: Option<Box<OverlayFrame>>,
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
            full: Arc::from(pixels),
            patches: Arc::default(),
            earlier: None,
        })
    }

    /// Replaces the pixels of each `[x, y, width, height]` rectangle in `rects` with that rectangle of
    /// `pixels`, a canvas of this frame's size. Patches past half the full image, or past `MAX_PATCHES`,
    /// fold into one full image so neither the bytes a texture replays nor the list a frame copies grows
    /// without bound.
    fn patch(&mut self, rects: &[u32], pixels: &[u8]) -> Result<(), JsErrorBox> {
        if pixels.len() != self.full.len() {
            return Err(JsErrorBox::type_error(
                "overlay pixels do not match its size",
            ));
        }
        if !rects.len().is_multiple_of(4) {
            return Err(JsErrorBox::type_error(
                "overlay rectangles are not x, y, width, height tuples",
            ));
        }
        let mut patches = self.patches.to_vec();
        for rect in rects.as_chunks::<4>().0 {
            let [x, y, width, height] = [
                rect[0] as usize,
                rect[1] as usize,
                rect[2] as usize,
                rect[3] as usize,
            ];
            if width == 0
                || height == 0
                || x.checked_add(width)
                    .is_none_or(|right| right > self.width as usize)
                || y.checked_add(height)
                    .is_none_or(|bottom| bottom > self.height as usize)
            {
                return Err(JsErrorBox::range_error("overlay rectangle is out of range"));
            }
            let row = width * 4;
            let mut data = Vec::with_capacity(row * height);
            for at in y..y + height {
                let start = (at * self.width as usize + x) * 4;
                data.extend_from_slice(&pixels[start..start + row]);
            }
            patches.push(OverlayPatch {
                x: x as u32,
                y: y as u32,
                width: width as u32,
                height: height as u32,
                pixels: data.into(),
            });
        }
        if patches.len() >= MAX_PATCHES
            || patches
                .iter()
                .map(|patch| patch.pixels.len())
                .sum::<usize>()
                * 2
                >= self.full.len()
        {
            let mut full = self.full.to_vec();
            apply(&mut full, self.width, &patches);
            self.earlier = Some(Box::new(Self {
                width: self.width,
                height: self.height,
                full: std::mem::replace(&mut self.full, full.into_boxed_slice().into()),
                patches: patches.into(),
                earlier: None,
            }));
            self.patches = Arc::default();
        } else {
            self.patches = patches.into();
        }
        Ok(())
    }

    fn extent(&self) -> wgpu::Extent3d {
        wgpu::Extent3d {
            width: self.width,
            height: self.height,
            depth_or_array_layers: 1,
        }
    }

    #[cfg(test)]
    fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.width + x) * 4) as usize;
        self.premultiplied_rgba()[offset..offset + 4]
            .try_into()
            .expect("four bytes per pixel")
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Every pixel of the frame, with its patches applied.
    pub fn premultiplied_rgba(&self) -> Cow<'_, [u8]> {
        if self.patches.is_empty() {
            return Cow::Borrowed(&self.full);
        }
        let mut pixels = self.full.to_vec();
        apply(&mut pixels, self.width, &self.patches);
        Cow::Owned(pixels)
    }

    /// The uploads that bring a texture to this frame's pixels, oldest first. `uploaded` holds the image a
    /// compositor last wrote, by strong reference so its address cannot be handed to a later image, and
    /// how many of the patches after it that texture holds. A texture on an image this frame no longer
    /// leads back to gets the full image again.
    fn uploads<'a>(&'a self, uploaded: Option<(&Arc<[u8]>, usize)>) -> Vec<Upload<'a>> {
        fn patch(patch: &OverlayPatch) -> Upload<'_> {
            Upload {
                x: patch.x,
                y: patch.y,
                width: patch.width,
                height: patch.height,
                pixels: Cow::Borrowed(&patch.pixels),
            }
        }
        // The segments that make up the frame's pixels, newest first.
        let segments: Vec<&OverlayFrame> = [Some(self), self.earlier.as_deref()]
            .into_iter()
            .flatten()
            .collect();
        let resumed = uploaded.and_then(|(base, count)| {
            segments
                .iter()
                .position(|frame| Arc::ptr_eq(base, &frame.full))
                .map(|index| (index, count))
        });
        let mut uploads = Vec::new();
        let (first, from) = match resumed {
            Some(resumed) => resumed,
            None => {
                return vec![Upload {
                    x: 0,
                    y: 0,
                    width: self.width,
                    height: self.height,
                    pixels: self.premultiplied_rgba(),
                }];
            }
        };
        // The segment the texture holds catches up, then every segment after it plays in full.
        uploads.extend(segments[first].patches[from..].iter().map(patch));
        for frame in segments[..first].iter().rev() {
            uploads.extend(frame.patches.iter().map(patch));
        }
        uploads
    }
}

/// Writes each patch's rows over the pixels of its rectangle in a full image.
fn apply(pixels: &mut [u8], width: u32, patches: &[OverlayPatch]) {
    for patch in patches {
        let row = patch.width as usize * 4;
        for (offset, at) in (patch.y as usize..(patch.y + patch.height) as usize).enumerate() {
            let start = (at * width as usize + patch.x as usize) * 4;
            pixels[start..start + row]
                .copy_from_slice(&patch.pixels[offset * row..(offset + 1) * row]);
        }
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
    if let Some(counter) = state.try_borrow::<OverlayCounter>() {
        counter.0[0].fetch_add(1, Relaxed);
    }
    Ok(())
}

#[op2(fast)]
fn op_overlay_patches(
    state: &mut OpState,
    width: u32,
    height: u32,
    #[buffer] rects: &[u32],
    #[buffer] pixels: &[u8],
) -> Result<(), JsErrorBox> {
    let frame = state
        .try_borrow_mut::<OverlayFrame>()
        .ok_or_else(|| JsErrorBox::type_error("overlay patches need a full frame first"))?;
    if frame.width != width || frame.height != height {
        return Err(JsErrorBox::type_error(
            "overlay patches do not match the frame's size",
        ));
    }
    frame.patch(rects, pixels)?;
    if let Some(counter) = state.try_borrow::<OverlayCounter>() {
        counter.0[1].fetch_add(1, Relaxed);
    }
    Ok(())
}

#[op2(fast)]
fn op_overlay_clear(state: &mut OpState) {
    state.try_take::<OverlayFrame>();
}

deno_core::extension!(
    extension,
    ops = [op_overlay_frame, op_overlay_patches, op_overlay_clear]
);

pub fn current(state: &OpState) -> Option<OverlayFrame> {
    state.try_borrow::<OverlayFrame>().cloned()
}

pub struct Compositor {
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    image: Option<(wgpu::Texture, wgpu::BindGroup)>,
    /// The image the texture holds, and how many of the patches after it it holds. The strong reference
    /// keeps the image, and its address, out of the allocator's hands until the next frame replaces it.
    uploaded: Option<(Arc<[u8]>, usize)>,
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
                // COPY_SRC lets a test on a software adapter read the uploaded pixels back.
                usage: wgpu::TextureUsages::COPY_DST
                    | wgpu::TextureUsages::TEXTURE_BINDING
                    | wgpu::TextureUsages::COPY_SRC,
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
            // A new texture holds no pixels of any frame.
            self.image = Some((image, group));
            self.uploaded = None;
        }
        let (image, group) = self.image.as_ref().expect("overlay image matches frame");
        let started = upload_time.is_some().then(Instant::now);
        for upload in frame.uploads(self.uploaded.as_ref().map(|(base, count)| (base, *count))) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d {
                        x: upload.x,
                        y: upload.y,
                        z: 0,
                    },
                    ..image.as_image_copy()
                },
                &upload.pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.width * 4),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: upload.width,
                    height: upload.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        if let Some((time, started)) = upload_time.zip(started) {
            *time += started.elapsed();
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
        self.uploaded = Some((Arc::clone(&frame.full), frame.patches.len()));
    }

    #[cfg(test)]
    fn texture(&self) -> &wgpu::Texture {
        &self.image.as_ref().expect("overlay image matches frame").0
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

    // A canvas of `size` with the pixels of `value` inside `[x, y, width, height]` and `background` around it.
    fn canvas(size: (u32, u32), rect: [u32; 4], value: u8, background: u8) -> Vec<u8> {
        let mut canvas = vec![background; (size.0 * size.1 * 4) as usize];
        paint(&mut canvas, size.0, rect, value);
        canvas
    }

    fn paint(canvas: &mut [u8], width: u32, [x, y, w, h]: [u32; 4], value: u8) {
        for row in y..y + h {
            let start = ((row * width + x) * 4) as usize;
            canvas[start..start + (w * 4) as usize].fill(value);
        }
    }

    // An overlay one compaction back (four 1x1 patches on a 4x2 image) with `pending` patches after it.
    fn compacted(pending: usize) -> OverlayFrame {
        let mut frame = OverlayFrame::new(4, 2, &[0; 32]).unwrap();
        for step in 0u32..4 + pending as u32 {
            let rect = [step % 4, 0, 1, 1];
            frame
                .patch(&rect, &canvas((4, 2), rect, step as u8 + 1, 0))
                .unwrap();
        }
        frame
    }

    #[test]
    fn a_fresh_texture_uploads_the_final_compacted_frame_once() {
        let frame = compacted(0);
        let uploads = frame.uploads(None);
        assert_eq!(uploads.len(), 1);
        assert_eq!(
            (
                uploads[0].x,
                uploads[0].y,
                uploads[0].width,
                uploads[0].height
            ),
            (0, 0, 4, 2)
        );
        assert_eq!(
            uploads[0].pixels.as_ref(),
            &[
                1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                0, 0, 0, 0
            ]
        );
    }

    #[test]
    fn an_overlay_uploads_only_what_its_texture_lacks() {
        fn patch(patch: &OverlayPatch) -> Upload<'_> {
            Upload {
                x: patch.x,
                y: patch.y,
                width: patch.width,
                height: patch.height,
                pixels: Cow::Borrowed(&patch.pixels),
            }
        }
        fn image(frame: &OverlayFrame) -> Upload<'_> {
            Upload {
                x: 0,
                y: 0,
                width: frame.width,
                height: frame.height,
                pixels: Cow::Borrowed(&frame.full),
            }
        }
        let frame = compacted(2);
        let earlier = frame.earlier.as_ref().expect("a compacted frame");
        let missed: Vec<_> = earlier.patches.iter().map(patch).collect();
        let pending: Vec<_> = frame.patches.iter().map(patch).collect();
        // A texture with no matching image starts with the complete current pixels.
        let fresh = vec![Upload {
            pixels: frame.premultiplied_rgba(),
            ..image(&frame)
        }];
        assert_eq!(frame.uploads(None), fresh);
        // So does one on a snapshot from before the oldest image, here another overlay's.
        let other = compacted(0);
        assert_eq!(frame.uploads(Some((&other.full, 4))), fresh);
        // A texture on the frame's own image catches up with the patches after the ones it holds.
        assert_eq!(frame.uploads(Some((&frame.full, 0))), pending);
        assert_eq!(frame.uploads(Some((&frame.full, 1))), pending[1..]);
        assert_eq!(frame.uploads(Some((&frame.full, 2))), []);
        // A texture still on the image before the last compaction resumes from there, without the full image.
        assert_eq!(
            frame.uploads(Some((&earlier.full, 0))),
            [missed.as_slice(), pending.as_slice()].concat()
        );
        assert_eq!(
            frame.uploads(Some((&earlier.full, 2))),
            [missed[2..].to_vec(), pending.to_vec()].concat()
        );
    }

    // A compositor's texture and what it has uploaded into it.
    #[derive(Default)]
    struct Texture {
        pixels: Vec<u8>,
        uploaded: Option<(Arc<[u8]>, usize)>,
        full_uploads: usize,
    }

    impl Texture {
        fn render(&mut self, frame: &OverlayFrame, expected: &[u8], step: u32) {
            let uploads = frame.uploads(self.uploaded.as_ref().map(|(base, count)| (base, *count)));
            self.full_uploads += usize::from(
                uploads
                    .first()
                    .is_some_and(|upload| upload.width == frame.width),
            );
            for upload in uploads {
                let row = upload.width as usize * 4;
                for (offset, at) in (upload.y..upload.y + upload.height).enumerate() {
                    let start = ((at * frame.width + upload.x) * 4) as usize;
                    self.pixels[start..start + row]
                        .copy_from_slice(&upload.pixels[offset * row..][..row]);
                }
            }
            self.uploaded = Some((Arc::clone(&frame.full), frame.patches.len()));
            assert!(
                self.pixels == expected,
                "texture after frame {step} differs"
            );
        }
    }

    #[test]
    fn overlay_patches_match_a_full_frame_through_compactions() {
        let size = (8, 4);
        let mut frame = OverlayFrame::new(size.0, size.1, &[10; 128]).unwrap();
        let mut expected = vec![10u8; 128];
        let mut every_frame = Texture::default();
        every_frame.pixels = expected.clone();
        // One that draws only every seventh frame, so it misses frames, and sometimes a whole compaction.
        let mut every_seventh = Texture::default();
        every_seventh.pixels = expected.clone();
        for step in 1..=24u32 {
            let rect = [(step * 3) % 6, (step * 2) % 3, 3, 2];
            let value = step as u8 * 9;
            frame.patch(&rect, &canvas(size, rect, value, 0)).unwrap();
            paint(&mut expected, size.0, rect, value);
            assert!(
                frame.premultiplied_rgba().as_ref() == expected,
                "frame {step} differs"
            );
            every_frame.render(&frame, &expected, step);
            if step % 7 == 0 {
                every_seventh.render(&frame, &expected, step);
            }
        }
        assert!(frame.earlier.is_some(), "no compaction ran");
        // A compositor that keeps up uploads the full image once, however many compactions pass. One
        // that skips past two compactions starts over, and still ends on the same pixels.
        assert_eq!(every_frame.full_uploads, 1);
        assert!(every_seventh.full_uploads > 1);
    }

    #[test]
    fn small_patches_keep_the_stored_history_bounded() {
        // A one-pixel indicator that toggles every frame. Even a million such patches would not reach half
        // of a 1080p image, so a byte-only fold leaves a frame copying a longer list on every submit.
        let size = (512usize, 512usize);
        let mut canvas = vec![0u8; size.0 * size.1 * 4];
        let mut frame = OverlayFrame::new(size.0 as u32, size.1 as u32, &canvas).unwrap();
        for step in 0..20_000usize {
            let x = step % size.0;
            let y = step / size.0;
            let at = (y * size.0 + x) * 4;
            canvas[at..at + 4].copy_from_slice(&[1, 2, 3, 255]);
            frame.patch(&[x as u32, y as u32, 1, 1], &canvas).unwrap();
            assert!(
                frame.patches.len() < MAX_PATCHES,
                "step {step} stored {} patches",
                frame.patches.len()
            );
            // What a submit replays: one image plus the patches of at most two segments.
            let uploads = frame.uploads(None).len();
            assert!(
                uploads < MAX_PATCHES * 2 + 1,
                "step {step} needs {uploads} uploads"
            );
        }
        assert!(frame.earlier.is_some(), "the history never folded");
    }

    #[test]
    fn a_recorded_snapshot_does_not_resume_a_later_image() {
        // The compositor keeps the image its texture holds by strong reference, so the allocator cannot
        // hand that address to another image between frames. A later image then gets the full upload
        // rather than resuming from patches it never applied.
        let first = OverlayFrame::new(4, 2, &[0; 32]).unwrap();
        let recorded = (Arc::clone(&first.full), first.patches.len());
        let address = Arc::as_ptr(&first.full);
        drop(first);
        let second = OverlayFrame::new(4, 2, &[7; 32]).unwrap();
        assert_ne!(
            Arc::as_ptr(&second.full),
            address,
            "the recorded image must stay allocated while the recording holds it"
        );
        let uploads = second.uploads(Some((&recorded.0, recorded.1)));
        assert_eq!(uploads.len(), 1);
        assert_eq!(uploads[0].width, 4);
        assert_eq!(uploads[0].pixels.as_ref(), &[7u8; 32]);
    }

    #[test]
    fn overlay_patches_reject_what_they_cannot_copy() {
        let mut frame = OverlayFrame::new(2, 2, &[7u8; 16]).unwrap();
        assert!(frame.patch(&[0, 0, 1, 1], &[0; 15]).is_err());
        assert!(frame.patch(&[0, 0, 1], &[0; 16]).is_err());
        for rect in [
            [0, 0, 0, 1],
            [0, 0, 1, 0],
            [2, 0, 1, 1],
            [0, 1, 1, 2],
            [u32::MAX, 0, 2, 1],
            [0, u32::MAX, 1, 2],
            [1, 1, u32::MAX, u32::MAX],
        ] {
            assert!(
                frame.patch(&rect, &[0u8; 16]).is_err(),
                "{rect:?} is out of range"
            );
        }
        assert!(frame.patches.is_empty() && frame.premultiplied_rgba().as_ref() == [7u8; 16]);
        let other = OverlayFrame::new(1, 1, &[0; 4]).unwrap();
        assert_eq!(
            frame.uploads(Some((&other.full, 0))),
            [Upload {
                x: 0,
                y: 0,
                width: 2,
                height: 2,
                pixels: Cow::Borrowed(&frame.full),
            }]
        );
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a software adapter (WARP)"]
    fn overlay_patches_fill_texture_rows_without_row_alignment() {
        use threejsc_gpu::{GPU_TIMEOUT, map_buffer};
        use wgpu::TextureFormat;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            ..Default::default()
        }))
        .expect("a DX12 software adapter is required for overlay uploads");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        // Rows of 1204 bytes, which no row alignment rule divides.
        let size = (301, 5);
        let pixels = (0..size.0 * size.1 * 4)
            .map(|i| i as u8)
            .collect::<Vec<u8>>();
        let mut frame = OverlayFrame::new(size.0, size.1, &pixels).unwrap();
        let mut compositor = Compositor::new(&device, TextureFormat::Rgba8Unorm);
        compositor.encode(
            &device,
            &queue,
            &mut device.create_command_encoder(&Default::default()),
            [],
            &frame,
            None,
        );
        let mut encoder = device.create_command_encoder(&Default::default());
        let mut expected = pixels;
        for (rect, value) in [([7, 1, 13, 3], 200), ([0, 0, 301, 1], 50)] {
            frame.patch(&rect, &canvas(size, rect, value, 0)).unwrap();
            paint(&mut expected, size.0, rect, value);
        }
        compositor.encode(&device, &queue, &mut encoder, [], &frame, None);
        let stride: u32 = 1280;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: u64::from(stride) * u64::from(size.1),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        encoder.copy_texture_to_buffer(
            compositor.texture().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            frame.extent(),
        );
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        map_buffer(
            &device,
            slice,
            wgpu::MapMode::Read,
            Instant::now() + GPU_TIMEOUT,
        )
        .unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        for (row, expected) in expected.chunks(size.0 as usize * 4).enumerate() {
            assert_eq!(&bytes[row * stride as usize..][..expected.len()], expected);
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a software adapter (WARP)"]
    fn overlay_texture_matches_a_full_repaint_through_compaction_a_skip_and_a_resize() {
        use threejsc_gpu::{GPU_TIMEOUT, map_buffer};
        use wgpu::TextureFormat;

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            force_fallback_adapter: true,
            ..Default::default()
        }))
        .expect("a DX12 software adapter is required for overlay uploads");
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let mut compositor = Compositor::new(&device, TextureFormat::Rgba8Unorm);
        // Every pixel the compositor's texture holds, as tightly packed rows.
        let readback = |texture: &wgpu::Texture, size: (u32, u32)| {
            let stride: u32 = 256;
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: u64::from(stride) * u64::from(size.1),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            let mut encoder = device.create_command_encoder(&Default::default());
            encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(stride),
                        rows_per_image: None,
                    },
                },
                wgpu::Extent3d {
                    width: size.0,
                    height: size.1,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit([encoder.finish()]);
            let slice = buffer.slice(..);
            map_buffer(
                &device,
                slice,
                wgpu::MapMode::Read,
                Instant::now() + GPU_TIMEOUT,
            )
            .unwrap();
            let bytes = slice.get_mapped_range().unwrap();
            let row = size.0 as usize * 4;
            let mut pixels = Vec::with_capacity(row * size.1 as usize);
            for at in 0..size.1 as usize {
                pixels.extend_from_slice(&bytes[at * stride as usize..][..row]);
            }
            pixels
        };
        let size = (8, 4);
        let mut frame = OverlayFrame::new(size.0, size.1, &[10; 128]).unwrap();
        let mut expected = vec![10u8; 128];
        let mut encoder = device.create_command_encoder(&Default::default());
        compositor.encode(&device, &queue, &mut encoder, [], &frame, None);
        for step in 1..=8u32 {
            let rect = [(step * 3) % 6, (step * 2) % 3, 3, 2];
            let value = step as u8 * 9;
            frame.patch(&rect, &canvas(size, rect, value, 0)).unwrap();
            paint(&mut expected, size.0, rect, value);
            // Step 5 has no overlay, so the compositor keeps a texture that the next encode resumes.
            if step != 5 {
                compositor.encode(&device, &queue, &mut encoder, [], &frame, None);
            }
        }
        assert!(frame.earlier.is_some(), "no compaction ran");
        assert_eq!(frame.premultiplied_rgba().as_ref(), expected);
        assert_eq!(readback(compositor.texture(), size), expected);
        // A resized overlay recreates the texture and uploads the full image again.
        let size = (5, 3);
        let mut frame = OverlayFrame::new(size.0, size.1, &[3; 60]).unwrap();
        let mut expected = vec![3u8; 60];
        compositor.encode(&device, &queue, &mut encoder, [], &frame, None);
        frame
            .patch(&[1, 1, 3, 2], &canvas(size, [1, 1, 3, 2], 77, 0))
            .unwrap();
        paint(&mut expected, size.0, [1, 1, 3, 2], 77);
        compositor.encode(&device, &queue, &mut encoder, [], &frame, None);
        assert_eq!(frame.premultiplied_rgba().as_ref(), expected);
        assert_eq!(readback(compositor.texture(), size), expected);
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
