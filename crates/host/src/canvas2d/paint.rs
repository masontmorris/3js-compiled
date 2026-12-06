//! Drawing onto a canvas's pixels: premultiplied RGBA8, top row first, which the page's script owns. vello_cpu
//! rasterizes paths, rectangles, gradients, images and glyphs. Fills and images composite onto the pixels with vello's
//! source-over. Text renders its coverage into a scratch layer first, so the compositor here can correct it with
//! Skia's glyph mask gamma before it blends, as Edge's glyphs are.

use super::fonts::Fonts;
use super::text::{Layout, Run};
use serde::Deserialize;
use skrifa::{
    GlyphId, MetadataProvider,
    instance::{LocationRef, NormalizedCoord, Size},
};
use std::sync::Arc;
use vello_cpu::{
    Pixmap, PixmapMut, RenderContext, RenderMode, Resources,
    color::{AlphaColor, Srgb},
    kurbo::{
        self, Affine, BezPath, Cap, Join, ParamCurveNearest, PathEl, Point, Rect, Shape, Stroke,
        StrokeOpts,
    },
    peniko::{self, Extend, Fill, Gradient, ImageQuality, ImageSampler},
};

#[derive(Deserialize, Clone, Debug)]
pub struct Stop {
    pub offset: f32,
    /// Straight-alpha RGBA, 0 to 1.
    pub rgba: [f32; 4],
}

#[derive(Deserialize, Clone, Debug)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Paint {
    Color {
        rgba: [f32; 4],
    },
    Linear {
        from: [f64; 2],
        to: [f64; 2],
        stops: Vec<Stop>,
    },
    Radial {
        from: [f64; 3],
        to: [f64; 3],
        stops: Vec<Stop>,
    },
}

/// The drawing state a fill uses.
#[derive(Deserialize, Clone, Debug)]
#[serde(try_from = "StyleRepr")]
pub struct Style {
    pub paint: Paint,
    pub alpha: f32,
    /// The canvas transform as `[a, b, c, d, e, f]`.
    pub transform: [f64; 6],
    pub clips: Vec<Clip>,
    /// The device rectangle a partial repaint is held to, `[x, y, width, height]`. It is the draw's last
    /// clip, or its only one.
    pub repaint: Option<[u16; 4]>,
}

/// The wire form of `Style`, checked where the request enters the host.
#[derive(Deserialize)]
struct StyleRepr {
    paint: Paint,
    alpha: f32,
    transform: [f64; 6],
    #[serde(default)]
    clips: Vec<Clip>,
    #[serde(default)]
    repaint: Option<[u16; 4]>,
}

impl TryFrom<StyleRepr> for Style {
    type Error = &'static str;

    fn try_from(repr: StyleRepr) -> Result<Self, Self::Error> {
        // `rendering_clips` drops the repaint rectangle from the end of `clips`, so there has to be a
        // clip before it. Reject the pair here rather than slicing an empty list.
        if repr.repaint.is_some() && repr.clips.is_empty() {
            return Err("a canvas repaint rectangle needs a clip");
        }
        Ok(Self {
            paint: repr.paint,
            alpha: repr.alpha,
            transform: repr.transform,
            clips: repr.clips,
            repaint: repr.repaint,
        })
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Clip {
    path: Path,
    fill_rule: FillRule,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(try_from = "Vec<Vec<f64>>")]
pub struct Path(pub BezPath);

impl TryFrom<Vec<Vec<f64>>> for Path {
    type Error = &'static str;

    fn try_from(commands: Vec<Vec<f64>>) -> Result<Self, Self::Error> {
        let mut path = BezPath::new();
        for command in commands {
            if !command.iter().all(|v| v.is_finite()) {
                return Err("non-finite canvas path coordinate");
            }
            let open = matches!(path.elements().last(), Some(el) if *el != PathEl::ClosePath);
            match command.as_slice() {
                [0.0, x, y] => path.move_to((*x, *y)),
                [1.0, x, y] if open => path.line_to((*x, *y)),
                [2.0, cx, cy, x, y] if open => path.quad_to((*cx, *cy), (*x, *y)),
                [3.0, ax, ay, bx, by, x, y] if open => {
                    path.curve_to((*ax, *ay), (*bx, *by), (*x, *y));
                }
                [4.0] if open => path.close_path(),
                _ => return Err("invalid canvas path command"),
            }
        }
        Ok(Self(path))
    }
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "lowercase")]
pub enum FillRule {
    NonZero,
    EvenOdd,
}

impl From<FillRule> for Fill {
    fn from(value: FillRule) -> Self {
        match value {
            FillRule::NonZero => Self::NonZero,
            FillRule::EvenOdd => Self::EvenOdd,
        }
    }
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct StrokeStyle {
    pub width: f64,
    pub miter_limit: f64,
    pub join: LineJoin,
    #[serde(default)]
    pub cap: LineCap,
    #[serde(default)]
    pub dash: Vec<f64>,
    #[serde(default)]
    pub dash_offset: f64,
}

#[derive(Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub enum LineJoin {
    Miter,
    Round,
    Bevel,
}

#[derive(Default, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "camelCase")]
pub enum LineCap {
    #[default]
    Butt,
    Round,
    Square,
}

impl StrokeStyle {
    fn to_stroke(&self, dash_scale: f64) -> Stroke {
        let mut stroke = Stroke::new(self.width)
            .with_join(match self.join {
                LineJoin::Miter => Join::Miter,
                LineJoin::Round => Join::Round,
                LineJoin::Bevel => Join::Bevel,
            })
            .with_caps(match self.cap {
                LineCap::Butt => Cap::Butt,
                LineCap::Round => Cap::Round,
                LineCap::Square => Cap::Square,
            })
            .with_miter_limit(self.miter_limit)
            .with_dashes(0.0, self.dash.iter().map(|&length| length * dash_scale));
        if !matches!(self.cap, LineCap::Butt) {
            for pair in stroke.dash_pattern.as_chunks_mut::<2>().0 {
                if pair[0] == 0.0 && pair[1] > 0.0 {
                    pair[0] = (pair[1] * 0.5).min(1e-6);
                    pair[1] -= pair[0];
                }
            }
        }
        let mut period = stroke.dash_pattern.iter().sum::<f64>();
        if !stroke.dash_pattern.len().is_multiple_of(2) {
            period *= 2.0;
        }
        let offset = self.dash_offset * dash_scale;
        if period.is_finite()
            && period > 0.0
            && offset.is_finite()
            && stroke.dash_pattern.iter().all(|&length| length >= 0.0)
        {
            stroke.dash_offset = offset.rem_euclid(period);
        } else {
            stroke.dash_pattern.clear();
        }
        stroke
    }
}

pub struct Surface<'a> {
    pub data: &'a mut [u8],
    pub width: u16,
    pub height: u16,
}

/// A run's covered box on the surface and its coverage, which the caller blends in.
#[cfg(windows)]
type Coverage = ((u16, u16, u16, u16), Vec<u8>);

/// Skia's glyph mask gamma for Edge on Windows, Windows' display gamma, fitted to Edge's canvas text
/// (`spikes/canvas2d`).
const MASK_GAMMA: f32 = 2.2;
const MASK_CONTRAST: f32 = 1.0;

/// The renderer the canvases share, reused between draws.
pub struct Painter {
    context: RenderContext,
    resources: Resources,
    /// The coverage table for each paint luminance, Skia's 8 levels.
    tables: [[u8; 256]; 8],
    /// The pixels of the last cropped draw, reused so a crop costs a copy instead of an allocation.
    scratch: Vec<u8>,
    #[cfg(test)]
    raster_size: Option<(u16, u16)>,
    #[cfg(windows)]
    glyphs: super::dwrite::Rasterizer,
}

impl Default for Painter {
    fn default() -> Self {
        Self {
            context: RenderContext::new(1, 1),
            resources: Resources::new(),
            tables: std::array::from_fn(|level| mask_gamma_table(level as u32)),
            scratch: Vec::new(),
            #[cfg(test)]
            raster_size: None,
            #[cfg(windows)]
            glyphs: super::dwrite::Rasterizer::default(),
        }
    }
}

/// SkTMaskGamma_build_correcting_lut for one of the 3-bit luminance levels Skia quantizes a paint's color to.
fn mask_gamma_table(level: u32) -> [u8; 256] {
    let src_i = (level << 5) | (level << 2) | (level >> 1);
    let src = src_i as f32 / 255.0;
    let lin_src = src.powf(MASK_GAMMA);
    let dst = 1.0 - src;
    let lin_dst = dst.powf(MASK_GAMMA);
    let contrast = MASK_CONTRAST * lin_dst;
    std::array::from_fn(|i| {
        let raw = i as f32 / 255.0;
        let a = raw + (1.0 - raw) * contrast * raw;
        if (src - dst).abs() < 1.0 / 256.0 {
            return (255.0 * a).round() as u8;
        }
        let out = (lin_src * a + (1.0 - a) * lin_dst).powf(1.0 / MASK_GAMMA);
        (255.0 * (out - dst) / (src - dst))
            .round()
            .clamp(0.0, 255.0) as u8
    })
}

/// The luminance Skia gives a paint for its glyph masks: a color's own, and mid gray for a gradient.
fn luminance_level(paint: &Paint) -> usize {
    let [r, g, b] = match paint {
        Paint::Color { rgba } => [rgba[0], rgba[1], rgba[2]].map(|c| (c * 255.0).round() as u32),
        _ => [0x7f, 0x80, 0x7f],
    };
    (((r * 54 + g * 183 + b * 19) >> 8) >> 5) as usize
}

fn color([r, g, b, a]: [f32; 4]) -> AlphaColor<Srgb> {
    AlphaColor::new([r, g, b, a])
}

fn gradient(kind: Gradient, stops: &[Stop]) -> Gradient {
    let stops: Vec<(f32, AlphaColor<Srgb>)> = stops
        .iter()
        .map(|stop| (stop.offset, color(stop.rgba)))
        .collect();
    let mut gradient = kind.with_stops(stops.as_slice());
    gradient.extend = Extend::Pad;
    gradient.interpolation_alpha_space = peniko::InterpolationAlphaSpace::Unpremultiplied;
    gradient
}

fn affine(transform: [f64; 6]) -> Affine {
    Affine::new(transform)
}

fn contains_point(path: &BezPath, point: Point, rule: FillRule) -> bool {
    if !path.is_finite() || !point.is_finite() {
        return false;
    }
    let winding = path.winding(point);
    let inside = match rule {
        FillRule::NonZero => winding != 0,
        FillRule::EvenOdd => winding % 2 != 0,
    };
    inside
        || path
            .segments()
            .any(|segment| segment.nearest(point, 1e-9).distance_sq <= 1e-18)
}

pub fn point_in_path(
    path: &BezPath,
    path_transform: [f64; 6],
    point: Point,
    rule: FillRule,
) -> bool {
    let mut closed = BezPath::new();
    let mut needs_close = false;
    for el in path.iter() {
        if matches!(el, PathEl::MoveTo(_)) && needs_close {
            closed.close_path();
        }
        needs_close = !matches!(el, PathEl::MoveTo(_) | PathEl::ClosePath);
        closed.push(el);
    }
    if needs_close {
        closed.close_path();
    }
    contains_point(&(affine(path_transform) * closed), point, rule)
}

pub fn point_in_stroke(
    path: &BezPath,
    path_transform: [f64; 6],
    transform: [f64; 6],
    point: Point,
    style: &StrokeStyle,
) -> bool {
    let Some((user_path, inverse, stroke)) =
        stroke_geometry(path, path_transform, transform, style)
    else {
        return false;
    };
    let user_point = inverse * point;
    if !user_point.is_finite() {
        return false;
    }
    let outline = kurbo::stroke(&user_path, &stroke, &StrokeOpts::default(), 0.01);
    contains_point(&outline, user_point, FillRule::NonZero)
}

fn stroke_geometry(
    path: &BezPath,
    path_transform: [f64; 6],
    transform: [f64; 6],
    style: &StrokeStyle,
) -> Option<(BezPath, Affine, Stroke)> {
    let ctm = affine(transform);
    let inverse = ctm.inverse();
    let stroke = style.to_stroke(1.0);
    if !ctm.is_finite() || !inverse.is_finite() || !stroke.is_finite() || stroke.width <= 0.0 {
        return None;
    }
    // The outline uses the current user-space pen, even for path points recorded under older transforms.
    let user_path = (inverse * affine(path_transform)) * path;
    user_path
        .is_finite()
        .then_some((user_path, inverse, stroke))
}

/// Whether the transform only moves, so pixel snapping and the fast paths apply.
fn translation(transform: [f64; 6]) -> Option<(f64, f64)> {
    (transform[0] == 1.0 && transform[1] == 0.0 && transform[2] == 0.0 && transform[3] == 1.0)
        .then_some((transform[4], transform[5]))
}

/// The pixel box a user-space rectangle covers under a transform, clipped to the surface: x, y, width, height.
fn device_box(
    transform: [f64; 6],
    rect: Rect,
    width: u16,
    height: u16,
) -> Option<(u16, u16, u16, u16)> {
    let bounds = affine(transform).transform_rect_bbox(rect);
    let x0 = bounds.x0.floor().max(0.0);
    let y0 = bounds.y0.floor().max(0.0);
    let x1 = bounds.x1.ceil().min(width as f64);
    let y1 = bounds.y1.ceil().min(height as f64);
    (x1 > x0 && y1 > y0 && x1.is_finite() && y1.is_finite()).then_some((
        x0 as u16,
        y0 as u16,
        (x1 - x0) as u16,
        (y1 - y0) as u16,
    ))
}

/// The tile-aligned device box a shape's bounds and the active clips leave visible on the surface: x, y, width,
/// height. Vello rasterizes in four-pixel tiles, so a tile-aligned origin keeps the tile grid, and the f32
/// coordinates it sees, the same as in a full-surface draw.
fn visible_box(
    bounds: Rect,
    clips: &[Clip],
    width: u16,
    height: u16,
) -> Option<(u16, u16, u16, u16)> {
    if !bounds.is_finite() {
        return None;
    }
    let mut visible = bounds;
    for clip in clips {
        let clip = clip.path.0.bounding_box();
        if !clip.is_finite() {
            return None;
        }
        visible = visible.intersect(clip);
    }
    let x0 = visible.x0.floor().max(0.0);
    let y0 = visible.y0.floor().max(0.0);
    let x1 = visible.x1.ceil().min(f64::from(width));
    let y1 = visible.y1.ceil().min(f64::from(height));
    if !(x1 > x0 && y1 > y0) {
        return None;
    }
    let left = (x0 as u16) & !3;
    let top = (y0 as u16) & !3;
    let right = (x1 as u32).next_multiple_of(4).min(u32::from(width)) as u16;
    let bottom = (y1 as u32).next_multiple_of(4).min(u32::from(height)) as u16;
    Some((left, top, right - left, bottom - top))
}

/// The clips that decide where a draw renders: every clip but the rectangle a partial repaint is held to,
/// which is the last one and only limits what the draw writes back.
fn rendering_clips(style: &Style) -> &[Clip] {
    &style.clips[..style.clips.len() - usize::from(style.repaint.is_some())]
}

/// `area` narrowed to the repaint rectangle `[x, y, width, height]`, or None when they do not overlap.
fn narrowed(
    (x, y, width, height): (u16, u16, u16, u16),
    [rx, ry, rw, rh]: [u16; 4],
) -> Option<(u16, u16, u16, u16)> {
    let x0 = u32::from(x.max(rx));
    let y0 = u32::from(y.max(ry));
    let x1 = (u32::from(x) + u32::from(width)).min(u32::from(rx) + u32::from(rw));
    let y1 = (u32::from(y) + u32::from(height)).min(u32::from(ry) + u32::from(rh));
    (x1 > x0 && y1 > y0).then(|| (x0 as u16, y0 as u16, (x1 - x0) as u16, (y1 - y0) as u16))
}

/// Sets every pixel of the surface's box to `pixel`.
fn fill_area(surface: &mut Surface, (x, y, w, h): (u16, u16, u16, u16), pixel: [u8; 4]) {
    for row in y as usize..(y + h) as usize {
        let start = (row * surface.width as usize + x as usize) * 4;
        for target in surface.data[start..start + w as usize * 4]
            .as_chunks_mut::<4>()
            .0
        {
            *target = pixel;
        }
    }
}

/// Blends premultiplied `source` pixels, `alpha` times, over the surface's box at (x, y).
fn blend(
    surface: &mut Surface,
    (x, y, w, h): (u16, u16, u16, u16),
    source: impl Fn(usize) -> [u8; 4],
    alpha: f32,
) {
    let alpha = (alpha.clamp(0.0, 1.0) * 255.0).round() as u32;
    for row in 0..h as usize {
        let start = ((y as usize + row) * surface.width as usize + x as usize) * 4;
        for column in 0..w as usize {
            let s = source(row * w as usize + column);
            if s[3] == 0 {
                continue;
            }
            let d = &mut surface.data[start + column * 4..][..4];
            let sa = div255(s[3] as u32 * alpha);
            let keep = 255 - sa;
            for c in 0..4 {
                d[c] = (div255(s[c] as u32 * alpha) + div255(d[c] as u32 * keep)).min(255) as u8;
            }
        }
    }
}

fn div255(v: u32) -> u32 {
    (v + 128 + ((v + 128) >> 8)) >> 8
}

fn mask_alpha(mask: &Option<Pixmap>, index: usize) -> u32 {
    mask.as_ref().map_or(255, |mask| {
        u32::from(mask.data_as_u8_slice()[index * 4 + 3])
    })
}

/// The image paint for a source and destination rectangle, plus the paint transform that places it.
fn image_paint(
    pixels: &[u8],
    width: u16,
    premultiplied: bool,
    source: Rect,
    dest: Rect,
    repeat: [bool; 2],
    smoothing: bool,
) -> (vello_cpu::Image, Affine) {
    // The whole pixels the source touches; the paint transform below places its fractional part.
    let (sx, sy) = (source.x0.floor() as u16, source.y0.floor() as u16);
    let sw = source.x1.ceil() as u16 - sx;
    let sh = source.y1.ceil() as u16 - sy;
    let source_rows = (sy as usize..(sy + sh) as usize)
        .map(|row| &pixels[(row * width as usize + sx as usize) * 4..][..sw as usize * 4]);
    let mut data = Vec::with_capacity(sw as usize * sh as usize);
    if premultiplied {
        for row in source_rows {
            data.extend(
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|&[r, g, b, a]| vello_cpu::color::PremulRgba8 { r, g, b, a }),
            );
        }
    } else {
        let m = |c: u8, a: u8| div255(c as u32 * a as u32) as u8;
        for row in source_rows {
            data.extend(row.as_chunks::<4>().0.iter().map(|&[r, g, b, a]| {
                vello_cpu::color::PremulRgba8 {
                    r: m(r, a),
                    g: m(g, a),
                    b: m(b, a),
                    a,
                }
            }));
        }
    }
    let image = vello_cpu::Image {
        image: vello_cpu::ImageSource::Pixmap(Arc::new(Pixmap::from_parts(data, sw, sh))),
        sampler: ImageSampler {
            x_extend: if repeat[0] {
                Extend::Repeat
            } else {
                Extend::Pad
            },
            y_extend: if repeat[1] {
                Extend::Repeat
            } else {
                Extend::Pad
            },
            quality: if smoothing {
                ImageQuality::Medium
            } else {
                ImageQuality::Low
            },
            alpha: 1.0,
        },
    };
    let transform = Affine::translate((dest.x0, dest.y0))
        * Affine::scale_non_uniform(
            dest.width() / source.width(),
            dest.height() / source.height(),
        )
        * Affine::translate((sx as f64 - source.x0, sy as f64 - source.y0));
    (image, transform)
}

impl Painter {
    #[cfg(all(test, windows))]
    pub fn refuse_directwrite_faces(&mut self) {
        self.glyphs.refuse_faces = true;
    }

    fn begin(&mut self, width: u16, height: u16) {
        #[cfg(test)]
        {
            self.raster_size = Some((width, height));
        }
        self.context.reset_and_resize(width, height);
    }

    fn set_paint(&mut self, paint: &Paint) {
        match paint {
            Paint::Color { rgba } => self.context.set_paint(color(*rgba)),
            Paint::Linear { from, to, stops } => self.context.set_paint(gradient(
                Gradient::new_linear((from[0], from[1]), (to[0], to[1])),
                stops,
            )),
            Paint::Radial { from, to, stops } => self.context.set_paint(gradient(
                Gradient::new_two_point_radial(
                    (from[0], from[1]),
                    from[2] as f32,
                    (to[0], to[1]),
                    to[2] as f32,
                ),
                stops,
            )),
        }
    }

    /// Renders what the context holds over the surface.
    fn finish(&mut self, surface: &mut Surface) {
        self.context.flush();
        let target = PixmapMut::new(surface.width, surface.height, surface.data)
            .expect("the surface holds width * height pixels");
        let settings = vello_cpu::RasterizerSettings {
            render_mode: RenderMode::OptimizeSpeed,
            composite_mode: vello_cpu::CompositeMode::SrcOver,
            ..Default::default()
        };
        self.context
            .render_with(target, &mut self.resources, settings);
    }

    /// Renders what the context holds, alone, into a new layer of the given size.
    fn layer(&mut self, width: u16, height: u16) -> Pixmap {
        self.context.flush();
        let mut layer = Pixmap::new(width, height);
        self.context.render(&mut layer, &mut self.resources);
        layer
    }

    fn push_clips(&mut self, clips: &[Clip], transform: Affine) {
        self.context.set_transform(transform);
        for clip in clips {
            self.context.set_fill_rule(clip.fill_rule.into());
            self.context.push_clip_layer(&clip.path.0);
        }
        self.context.set_fill_rule(Fill::NonZero);
    }

    fn pop_layers(&mut self, count: usize) {
        for _ in 0..count {
            self.context.pop_layer();
        }
    }

    /// Renders a draw cropped to a tile-aligned box of the surface, compositing over the pixels already there.
    /// `draw` gets the device-to-box offset to apply to the scene's transform and clips. Coverage and paints
    /// are derived again at the box origin, so a channel can differ from the full-surface draw by one step.
    /// A partial repaint keeps the box a full repaint renders, so it leaves the same pixels, and writes back
    /// only what lies inside its rectangle.
    fn draw_cropped(
        &mut self,
        surface: &mut Surface,
        style: &Style,
        (x, y, width, height): (u16, u16, u16, u16),
        draw: impl FnOnce(&mut Self, Affine),
    ) {
        let stride = usize::from(surface.width) * 4;
        let row_len = usize::from(width) * 4;
        // The part of the box a partial repaint writes back.
        let (bx, by, bw, bh) = match style.repaint {
            None => (x, y, width, height),
            Some(repaint) => match narrowed((x, y, width, height), repaint) {
                Some(part) => part,
                None => return,
            },
        };
        let full_width = width == surface.width;
        let too_large = u64::from(width) * u64::from(height) * 2
            >= u64::from(surface.width) * u64::from(surface.height);
        if style.repaint.is_none() {
            if full_width {
                // A full-width band renders in place, so cropping costs nothing beyond the shape's own rows.
                let mut rows = Surface {
                    data: &mut surface.data
                        [usize::from(y) * stride..usize::from(y + height) * stride],
                    width: surface.width,
                    height,
                };
                self.render_cropped(
                    &mut rows,
                    style,
                    Affine::translate((0.0, -(f64::from(y)))),
                    draw,
                );
                return;
            }
            if too_large {
                // Copying a box this large out and back costs more than rasterizing the whole surface.
                self.render_cropped(surface, style, Affine::IDENTITY, draw);
                return;
            }
        }
        // A partial repaint renders into a copy, so that pixels outside its rectangle keep theirs.
        let mut buffer = std::mem::take(&mut self.scratch);
        buffer.clear();
        // The surface point the buffer's first pixel stands for, and the buffer's rows.
        let (origin_x, origin_y, buffer_width, offset) = if full_width {
            buffer.extend_from_slice(
                &surface.data[usize::from(y) * stride..usize::from(y + height) * stride],
            );
            (
                0,
                y,
                surface.width,
                Affine::translate((0.0, -(f64::from(y)))),
            )
        } else if style.repaint.is_some() && too_large {
            buffer.extend_from_slice(surface.data);
            (0, 0, surface.width, Affine::IDENTITY)
        } else {
            buffer.resize(row_len * usize::from(height), 0);
            for row in 0..usize::from(height) {
                let start = (usize::from(y) + row) * stride + usize::from(x) * 4;
                buffer[row * row_len..][..row_len]
                    .copy_from_slice(&surface.data[start..][..row_len]);
            }
            (
                x,
                y,
                width,
                Affine::translate((-(f64::from(x)), -(f64::from(y)))),
            )
        };
        let buffer_height = (buffer.len() / (buffer_width as usize * 4)) as u16;
        {
            let mut local = Surface {
                data: &mut buffer,
                width: buffer_width,
                height: buffer_height,
            };
            self.render_cropped(&mut local, style, offset, draw);
        }
        let part = usize::from(bw) * 4;
        for row in usize::from(by)..usize::from(by + bh) {
            let from = ((row - usize::from(origin_y)) * buffer_width as usize
                + usize::from(bx - origin_x))
                * 4;
            let start = row * stride + usize::from(bx) * 4;
            surface.data[start..][..part].copy_from_slice(&buffer[from..][..part]);
        }
        self.scratch = buffer;
    }

    fn render_cropped(
        &mut self,
        surface: &mut Surface,
        style: &Style,
        offset: Affine,
        draw: impl FnOnce(&mut Self, Affine),
    ) {
        self.begin(surface.width, surface.height);
        self.push_clips(rendering_clips(style), offset);
        if style.alpha < 1.0 {
            self.context.push_opacity_layer(style.alpha);
        }
        draw(self, offset);
        self.pop_layers(rendering_clips(style).len() + usize::from(style.alpha < 1.0));
        self.finish(surface);
    }

    pub fn fill_path(
        &mut self,
        surface: &mut Surface,
        style: &Style,
        path: &BezPath,
        transform: [f64; 6],
        rule: FillRule,
    ) {
        let device_path = affine(transform) * path;
        if !device_path.is_finite() || !affine(style.transform).is_finite() {
            return;
        }
        let Some(area) = visible_box(
            device_path.bounding_box(),
            rendering_clips(style),
            surface.width,
            surface.height,
        ) else {
            return;
        };
        self.draw_cropped(surface, style, area, |painter, offset| {
            painter.context.set_transform(offset);
            painter.context.set_paint_transform(affine(style.transform));
            painter.set_paint(&style.paint);
            painter.context.set_fill_rule(rule.into());
            painter.context.fill_path(&device_path);
        });
    }

    pub fn stroke_path(
        &mut self,
        surface: &mut Surface,
        style: &Style,
        path: &BezPath,
        transform: [f64; 6],
        stroke: &StrokeStyle,
    ) {
        let Some((user_path, _, stroke)) =
            stroke_geometry(path, transform, style.transform, stroke)
        else {
            return;
        };
        // The stroke expands in user space, so bound it there, generously for miter joins and caps.
        let reach = stroke.width * stroke.miter_limit.max(2.0) / 2.0 + 1.0;
        let bounds = affine(style.transform)
            .transform_rect_bbox(user_path.bounding_box().inflate(reach, reach));
        let Some(area) = visible_box(
            bounds,
            rendering_clips(style),
            surface.width,
            surface.height,
        ) else {
            return;
        };
        self.draw_cropped(surface, style, area, |painter, offset| {
            painter
                .context
                .set_transform(offset * affine(style.transform));
            painter.set_paint(&style.paint);
            painter.context.set_stroke(stroke);
            painter.context.stroke_path(&user_path);
        });
    }

    pub fn fill_rect(&mut self, surface: &mut Surface, style: &Style, rect: Rect) {
        let rect = Rect::from_points((rect.x0, rect.y0), (rect.x1, rect.y1));
        // Whole-pixel rectangles stay on the fast path inside a repaint rectangle, which is their one
        // clip, so a partial repaint leaves the same bytes a full one does.
        if style.clips.len() <= usize::from(style.repaint.is_some())
            && let Paint::Color { rgba } = &style.paint
            && style.transform[1] == 0.0
            && style.transform[2] == 0.0
        {
            let moved = affine(style.transform).transform_rect_bbox(rect);
            if moved.is_finite()
                && [moved.x0, moved.y0, moved.x1, moved.y1]
                    .iter()
                    .all(|v| v.fract() == 0.0)
            {
                let Some(area) = device_box(style.transform, rect, surface.width, surface.height)
                else {
                    return;
                };
                let Some(area) = style
                    .repaint
                    .map_or(Some(area), |repaint| narrowed(area, repaint))
                else {
                    return;
                };
                let a = rgba[3].clamp(0.0, 1.0);
                let premultiplied =
                    [rgba[0] * a, rgba[1] * a, rgba[2] * a, a].map(|c| (c * 255.0).round() as u8);
                if premultiplied[3] == 255 && style.alpha >= 1.0 {
                    fill_area(surface, area, premultiplied);
                } else {
                    blend(surface, area, |_| premultiplied, style.alpha);
                }
                return;
            }
        }
        let Some(area) = visible_box(
            affine(style.transform).transform_rect_bbox(rect),
            rendering_clips(style),
            surface.width,
            surface.height,
        ) else {
            return;
        };
        self.draw_cropped(surface, style, area, |painter, offset| {
            painter
                .context
                .set_transform(offset * affine(style.transform));
            painter.set_paint(&style.paint);
            painter.context.fill_rect(&rect);
        });
    }

    pub fn clear_rect(&mut self, surface: &mut Surface, style: &Style, rect: Rect) {
        let transform = style.transform;
        let rect = Rect::from_points((rect.x0, rect.y0), (rect.x1, rect.y1));
        let Some((x, y, w, h)) = device_box(transform, rect, surface.width, surface.height) else {
            return;
        };
        if style.clips.is_empty()
            && let Some((tx, ty)) = translation(transform)
            && [rect.x0 + tx, rect.y0 + ty, rect.x1 + tx, rect.y1 + ty]
                .iter()
                .all(|v| v.fract() == 0.0)
        {
            fill_area(surface, (x, y, w, h), [0; 4]);
            return;
        }
        self.begin(w, h);
        let offset = Affine::translate((-(x as f64), -(y as f64)));
        self.push_clips(&style.clips, offset);
        self.context.set_transform(offset * affine(transform));
        self.context.set_paint(color([1.0; 4]));
        self.context.fill_rect(&rect);
        self.pop_layers(style.clips.len());
        let coverage = self.layer(w, h);
        let coverage = coverage.data_as_u8_slice();
        for row in 0..h as usize {
            let start = ((y as usize + row) * surface.width as usize + x as usize) * 4;
            for column in 0..w as usize {
                let keep = 255 - coverage[(row * w as usize + column) * 4 + 3] as u32;
                for value in &mut surface.data[start + column * 4..][..4] {
                    *value = div255(*value as u32 * keep) as u8;
                }
            }
        }
    }

    /// Draws the `source` rectangle of an image into the `dest` rectangle. `pixels` are RGBA8, premultiplied when
    /// `premultiplied` says so, and the source rectangle is in whole pixels inside the image.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_image(
        &mut self,
        surface: &mut Surface,
        style: &Style,
        pixels: &[u8],
        width: u16,
        premultiplied: bool,
        source: Rect,
        dest: Rect,
        pattern: Option<(Rect, [bool; 2])>,
        smoothing: bool,
    ) {
        let (area, [repeat_x, repeat_y]) = pattern.unwrap_or((dest, [false; 2]));
        if !area.is_finite()
            || !dest.is_finite()
            || area.width() <= 0.0
            || area.height() <= 0.0
            || dest.width() <= 0.0
            || dest.height() <= 0.0
        {
            return;
        }
        // Clipped out or off screen: nothing to copy or premultiply.
        let Some(visible) = visible_box(
            affine(style.transform).transform_rect_bbox(area),
            rendering_clips(style),
            surface.width,
            surface.height,
        ) else {
            return;
        };
        let (image, image_transform) = image_paint(
            pixels,
            width,
            premultiplied,
            source,
            dest,
            [repeat_x, repeat_y],
            smoothing,
        );
        self.draw_cropped(surface, style, visible, |painter, offset| {
            painter
                .context
                .set_transform(offset * affine(style.transform));
            painter.context.set_paint(image);
            painter.context.set_paint_transform(image_transform);
            painter.context.fill_rect(&area);
        });
    }

    /// Draws laid-out text with its pen start at (x, y) on the alphabetic baseline, filled or stroked, and
    /// squeezed horizontally by `x_scale` to fit a maximum width.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_text(
        &mut self,
        surface: &mut Surface,
        fonts: &Fonts,
        layout: &Layout,
        size: f32,
        (x, y): (f64, f64),
        x_scale: f64,
        style: &Style,
        stroke: Option<StrokeStyle>,
    ) {
        let level = luminance_level(&style.paint);
        for run in &layout.runs {
            self.draw_run(
                surface,
                fonts,
                run,
                size,
                (x, y),
                x_scale,
                style,
                stroke.as_ref(),
                level,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_run(
        &mut self,
        surface: &mut Surface,
        fonts: &Fonts,
        run: &Run,
        size: f32,
        (x, y): (f64, f64),
        x_scale: f64,
        style: &Style,
        stroke: Option<&StrokeStyle>,
        level: usize,
    ) {
        let face = fonts.get(run.instance.face);
        // Under a transform that only moves and scales, Skia positions glyphs at quarter pixels on a whole-pixel
        // baseline, and hints them only when unscaled.
        let [a, b, c, d, e, f] = style.transform;
        let snapped = (b == 0.0 && c == 0.0 && a > 0.0 && d > 0.0).then_some((a * x_scale, d));
        let place = |gx: f64, gy: f64| match snapped {
            Some(_) => (
                ((e + a * (x + gx * x_scale)) * 4.0).round() / 4.0,
                (f + d * y).round() + d * gy,
            ),
            None => (x + gx * x_scale, y + gy),
        };
        let (glyph_x_scale, glyph_y_scale) = snapped.unwrap_or((x_scale, 1.0));
        let upright = snapped == Some((1.0, 1.0));
        let glyphs: Vec<vello_cpu::Glyph> = run
            .glyphs
            .iter()
            .map(|&(id, gx, gy)| {
                let (px, py) = place(gx, gy);
                vello_cpu::Glyph {
                    id,
                    x: px as f32,
                    y: py as f32,
                }
            })
            .collect();
        let Some(first) = glyphs.first() else { return };
        let last = glyphs.last().expect("a run with a first glyph has a last");
        // The layer covers the glyphs' outlines, two pixels more for hinting and anti-aliasing, and the stroke,
        // which the glyph transform scales with the outlines. A color glyph can paint past its outline, so it gets a
        // margin of the font size.
        let coords: Vec<_> = run
            .instance
            .coords
            .iter()
            .map(|bits| NormalizedCoord::from_bits(*bits))
            .collect();
        let metrics = face
            .font()
            .glyph_metrics(Size::new(size), LocationRef::new(&coords));
        let mut ink = Rect::new(first.x as f64, first.y as f64, last.x as f64, last.y as f64);
        for (glyph, &(id, ..)) in glyphs.iter().zip(&run.glyphs) {
            if let Some(b) = metrics.bounds(GlyphId::new(id)) {
                ink = ink.union(Rect::new(
                    glyph.x as f64 + b.x_min as f64 * glyph_x_scale,
                    glyph.y as f64 - b.y_max as f64 * glyph_y_scale,
                    glyph.x as f64 + b.x_max as f64 * glyph_x_scale,
                    glyph.y as f64 - b.y_min as f64 * glyph_y_scale,
                ));
            }
        }
        let stroke_reach = stroke.map_or(0.0, |s| s.width * s.miter_limit.max(1.0) / 2.0)
            * glyph_x_scale.max(glyph_y_scale);
        let margin = 2.0 + stroke_reach + if face.color { size as f64 } else { 0.0 };
        let ink = ink.inflate(margin, margin);
        let user_to_device = if snapped.is_some() {
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]
        } else {
            style.transform
        };
        #[cfg(windows)]
        if !face.color
            && stroke.is_none()
            && self.glyphs.available()
            && self.glyphs.opens(
                run.instance.face,
                face,
                run.instance.weight,
                run.instance.synthetic_bold,
            )
        {
            let matrix = match snapped {
                Some((sx, sy)) => (!upright).then_some([sx as f32, 0.0, 0.0, sy as f32]),
                None => Some([
                    (a * x_scale) as f32,
                    (b * x_scale) as f32,
                    c as f32,
                    d as f32,
                ]),
            };
            let placed: Vec<(f64, f64)> = glyphs.iter().map(|g| (g.x as f64, g.y as f64)).collect();
            if let Some((area, coverage)) = self.dwrite_coverage(
                surface,
                fonts,
                run,
                size,
                style,
                &placed,
                snapped.is_some(),
                matrix,
            ) {
                self.blend_coverage(surface, area, &coverage, style, level);
            }
            return;
        }
        let Some((bx, by, bw, bh)) = device_box(user_to_device, ink, surface.width, surface.height)
        else {
            return;
        };
        let to_layer = Affine::translate((-(bx as f64), -(by as f64))) * affine(user_to_device);

        self.begin(bw, bh);
        self.context.set_transform(to_layer);
        let glyph_paint = match (&style.paint, face.color) {
            (Paint::Color { rgba }, true) => color(*rgba),
            _ => color([1.0; 4]),
        };
        self.context.set_paint(glyph_paint);
        let font = peniko::FontData::new(peniko::Blob::new(face.data.clone()), face.index);
        let glyph_transform = (glyph_x_scale != 1.0 || glyph_y_scale != 1.0)
            .then(|| Affine::scale_non_uniform(glyph_x_scale, glyph_y_scale));
        if let Some(s) = stroke {
            let [a, b, c, d, _, _] =
                (to_layer * glyph_transform.unwrap_or(Affine::IDENTITY)).as_coeffs();
            // Glifo absorbs positive uniform scales into the font size. Vello adjusts the width, but not the dashes.
            const GLYPH_SCALE_TOLERANCE: f64 = 1.0 / 4096.0;
            let dash_scale = if size > 0.0
                && a > 0.0
                && d > 0.0
                && (a - d).abs() <= GLYPH_SCALE_TOLERANCE
                && b.abs() <= GLYPH_SCALE_TOLERANCE
                && c.abs() <= GLYPH_SCALE_TOLERANCE
            {
                f64::from(size * d as f32 / size)
            } else {
                1.0
            };
            self.context.set_stroke(s.to_stroke(dash_scale));
        }
        let mut builder = self
            .context
            .glyph_run(&mut self.resources, &font)
            .font_size(size)
            .hint(upright)
            .normalized_coords(&run.instance.coords);
        if let Some(transform) = glyph_transform {
            builder = builder.glyph_transform(transform);
        }
        if stroke.is_some() {
            builder.stroke_glyphs(glyphs.into_iter());
        } else {
            builder.fill_glyphs(glyphs.into_iter());
        }
        let glyph_layer = self.layer(bw, bh);
        let glyph_pixels = glyph_layer.data_as_u8_slice();
        let area = (bx, by, bw, bh);

        if face.color {
            let clip = self.clip_mask(area, &style.clips);
            blend(
                surface,
                area,
                |i| {
                    let mask = mask_alpha(&clip, i);
                    [0, 1, 2, 3].map(|c| div255(glyph_pixels[i * 4 + c] as u32 * mask) as u8)
                },
                style.alpha,
            );
            return;
        }
        let coverage: Vec<u8> = glyph_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| p[3])
            .collect();
        self.blend_coverage(surface, area, &coverage, style, level);
    }

    fn clip_mask(&mut self, (x, y, w, h): (u16, u16, u16, u16), clips: &[Clip]) -> Option<Pixmap> {
        if clips.is_empty() {
            return None;
        }
        self.begin(w, h);
        self.push_clips(clips, Affine::translate((-(x as f64), -(y as f64))));
        self.context.set_paint(color([1.0; 4]));
        self.context.fill_rect(&Rect::new(
            x as f64,
            y as f64,
            (x + w) as f64,
            (y + h) as f64,
        ));
        self.pop_layers(clips.len());
        Some(self.layer(w, h))
    }

    /// Blends the paint over the surface's box through glyph `coverage`, corrected by Skia's mask gamma.
    fn blend_coverage(
        &mut self,
        surface: &mut Surface,
        area: (u16, u16, u16, u16),
        coverage: &[u8],
        style: &Style,
        level: usize,
    ) {
        let (bx, by, bw, bh) = area;
        let table = self.tables[level];
        let clip = self.clip_mask(area, &style.clips);
        let covered = |i: usize| div255(table[coverage[i] as usize] as u32 * mask_alpha(&clip, i));
        match &style.paint {
            Paint::Color { rgba } => {
                let a = rgba[3].clamp(0.0, 1.0);
                let paint = [rgba[0] * a, rgba[1] * a, rgba[2] * a, a].map(|c| c * 255.0);
                blend(
                    surface,
                    area,
                    |i| {
                        let coverage = covered(i) as f32 / 255.0;
                        paint.map(|c| (c * coverage).round() as u8)
                    },
                    style.alpha,
                );
            }
            paint => {
                self.begin(bw, bh);
                self.context
                    .set_transform(Affine::translate((-(bx as f64), -(by as f64))));
                self.context.set_paint_transform(affine(style.transform));
                self.set_paint(paint);
                self.context.fill_rect(&Rect::new(
                    bx as f64,
                    by as f64,
                    (bx + bw) as f64,
                    (by + bh) as f64,
                ));
                let paint_layer = self.layer(bw, bh);
                let paint_pixels = paint_layer.data_as_u8_slice();
                blend(
                    surface,
                    area,
                    |i| {
                        let coverage = covered(i);
                        let p = &paint_pixels[i * 4..][..4];
                        [0, 1, 2, 3].map(|c| div255(p[c] as u32 * coverage) as u8)
                    },
                    style.alpha,
                );
            }
        }
    }

    /// Glyph coverage from DirectWrite for a run's fill, in the box its glyph masks cover on the surface. `placed`
    /// holds device positions when `snapped`, else user positions under the style's transform, and `matrix` scales,
    /// rotates or skews each glyph.
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    fn dwrite_coverage(
        &mut self,
        surface: &Surface,
        fonts: &Fonts,
        run: &Run,
        size: f32,
        style: &Style,
        placed: &[(f64, f64)],
        snapped: bool,
        matrix: Option<[f32; 4]>,
    ) -> Option<Coverage> {
        let face = fonts.get(run.instance.face);
        let [a, b, c, d, e, f] = style.transform;
        let device = |(x, y): (f64, f64)| {
            if snapped {
                (x, y)
            } else {
                (a * x + c * y + e, b * x + d * y + f)
            }
        };
        let instance = &run.instance;
        let mut pieces = Vec::with_capacity(run.glyphs.len());
        for (&(id, ..), &point) in run.glyphs.iter().zip(placed) {
            let (dx, dy) = device(point);
            // A surface is at most u16 wide, so a glyph this far off it cannot reach it, and its mask offsets would
            // overflow i32.
            if dx.abs() > 1e9 || dy.abs() > 1e9 {
                continue;
            }
            let (ix, iy) = (dx.floor(), dy.floor());
            let offset = ((dx - ix) as f32, (dy - iy) as f32);
            let glyph = id as u16;
            if let Some(mask) = self.glyphs.glyph(
                instance.face,
                face,
                instance.weight,
                instance.synthetic_bold,
                size,
                glyph,
                offset,
                matrix,
            ) {
                pieces.push((
                    glyph,
                    offset,
                    ix as i32 + mask.left,
                    iy as i32 + mask.top,
                    mask.width as i32,
                    mask.height as i32,
                ));
            }
        }
        let x0 = pieces.iter().map(|p| p.2).min()?.max(0);
        let y0 = pieces.iter().map(|p| p.3).min()?.max(0);
        let x1 = pieces
            .iter()
            .map(|p| p.2 + p.4)
            .max()?
            .min(surface.width as i32);
        let y1 = pieces
            .iter()
            .map(|p| p.3 + p.5)
            .max()?
            .min(surface.height as i32);
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let (bw, bh) = ((x1 - x0) as usize, (y1 - y0) as usize);
        let mut coverage = vec![0u8; bw * bh];
        for &(glyph, offset, left, top, width, height) in &pieces {
            let Some(mask) = self.glyphs.glyph(
                instance.face,
                face,
                instance.weight,
                instance.synthetic_bold,
                size,
                glyph,
                offset,
                matrix,
            ) else {
                continue;
            };
            for row in 0..height {
                let y = top + row - y0;
                if y < 0 || y >= bh as i32 {
                    continue;
                }
                for column in 0..width {
                    let x = left + column - x0;
                    if x < 0 || x >= bw as i32 {
                        continue;
                    }
                    let a = mask.alpha[(row * width + column) as usize] as u32;
                    let target = &mut coverage[y as usize * bw + x as usize];
                    *target = (*target as u32 + a - div255(*target as u32 * a)) as u8;
                }
            }
        }
        Some(((x0 as u16, y0 as u16, bw as u16, bh as u16), coverage))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn surface(data: &mut [u8], width: u16, height: u16) -> Surface<'_> {
        Surface {
            data,
            width,
            height,
        }
    }
    const IDENTITY: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

    fn rect_clip(x0: f64, y0: f64, x1: f64, y1: f64) -> Clip {
        let mut path = BezPath::new();
        path.move_to((x0, y0));
        path.line_to((x1, y0));
        path.line_to((x1, y1));
        path.line_to((x0, y1));
        path.close_path();
        Clip {
            path: Path(path),
            fill_rule: FillRule::NonZero,
        }
    }

    /// Runs `draw` through the full-surface path, which every cropped path must reproduce pixel for pixel.
    fn render_full(
        painter: &mut Painter,
        pixels: &mut [u8],
        width: u16,
        height: u16,
        style: &Style,
        draw: impl FnOnce(&mut Painter),
    ) {
        painter.begin(width, height);
        painter.push_clips(&style.clips, Affine::IDENTITY);
        if style.alpha < 1.0 {
            painter.context.push_opacity_layer(style.alpha);
        }
        draw(painter);
        painter.pop_layers(style.clips.len() + usize::from(style.alpha < 1.0));
        let mut target = surface(pixels, width, height);
        painter.finish(&mut target);
    }

    struct Rng(u32);

    impl Rng {
        fn next(&mut self) -> f64 {
            self.0 = self.0.wrapping_mul(1664525).wrapping_add(1013904223);
            f64::from(self.0 >> 16) / 65536.0
        }
        fn below(&mut self, n: u32) -> u32 {
            (self.next() * f64::from(n)) as u32
        }
        fn range(&mut self, low: f64, high: f64) -> f64 {
            low + self.next() * (high - low)
        }
        fn chance(&mut self) -> bool {
            self.next() < 0.5
        }
    }

    fn random_color(rng: &mut Rng) -> [f32; 4] {
        [
            rng.next() as f32,
            rng.next() as f32,
            rng.next() as f32,
            0.25 + rng.next() as f32 * 0.75,
        ]
    }

    fn random_stops(rng: &mut Rng) -> Vec<Stop> {
        [0.0, 0.5, 1.0]
            .map(|offset| Stop {
                offset,
                rgba: random_color(rng),
            })
            .to_vec()
    }

    fn random_paint(rng: &mut Rng) -> Paint {
        match rng.below(3) {
            0 => Paint::Color {
                rgba: random_color(rng),
            },
            1 => Paint::Linear {
                from: [rng.range(-40.0, 200.0), rng.range(-40.0, 200.0)],
                to: [rng.range(-40.0, 200.0), rng.range(-40.0, 200.0)],
                stops: random_stops(rng),
            },
            _ => {
                let cx = rng.range(-40.0, 200.0);
                let cy = rng.range(-40.0, 200.0);
                Paint::Radial {
                    from: [cx, cy, rng.range(0.0, 20.0)],
                    to: [
                        cx + rng.range(-20.0, 20.0),
                        cy + rng.range(-20.0, 20.0),
                        rng.range(1.0, 80.0),
                    ],
                    stops: random_stops(rng),
                }
            }
        }
    }

    fn random_transform(rng: &mut Rng, width: u16, height: u16) -> [f64; 6] {
        let scale = rng.range(0.3, 2.0);
        let (a, b, c, d) = match rng.below(3) {
            0 => (scale, 0.0, 0.0, scale),
            1 => (
                scale * rng.range(0.5, 1.5),
                0.0,
                0.0,
                scale * rng.range(0.5, 1.5),
            ),
            _ => {
                let (sin, cos) = rng.range(-1.5, 1.5).sin_cos();
                (scale * cos, scale * sin, -scale * sin, scale * cos)
            }
        };
        [
            a,
            b,
            c,
            d,
            rng.range(-0.25, 0.25) * f64::from(width),
            rng.range(-0.25, 0.25) * f64::from(height),
        ]
    }

    fn random_clip(rng: &mut Rng, width: u16, height: u16) -> Clip {
        let x = rng.range(-0.2, 0.8) * f64::from(width);
        let y = rng.range(-0.2, 0.8) * f64::from(height);
        let w = rng.range(4.0, 1.2 * f64::from(width));
        let h = rng.range(4.0, 1.2 * f64::from(height));
        let mut path = BezPath::new();
        path.move_to((x, y));
        path.line_to((x + w, y));
        path.line_to((x + w * rng.range(0.2, 0.8), y + h));
        path.close_path();
        Clip {
            path: Path(path),
            fill_rule: if rng.chance() {
                FillRule::EvenOdd
            } else {
                FillRule::NonZero
            },
        }
    }

    fn random_style(rng: &mut Rng, width: u16, height: u16) -> Style {
        Style {
            paint: random_paint(rng),
            alpha: match rng.below(3) {
                0 => 1.0,
                1 => rng.range(0.25, 0.99) as f32,
                _ => 0.5,
            },
            transform: random_transform(rng, width, height),
            clips: if rng.chance() {
                vec![random_clip(rng, width, height)]
            } else {
                Vec::new()
            },
            repaint: None,
        }
    }

    fn random_stroke(rng: &mut Rng) -> StrokeStyle {
        StrokeStyle {
            width: rng.range(0.5, 6.0),
            miter_limit: rng.range(1.0, 10.0),
            join: [LineJoin::Miter, LineJoin::Round, LineJoin::Bevel][rng.below(3) as usize],
            cap: [LineCap::Butt, LineCap::Round, LineCap::Square][rng.below(3) as usize],
            dash: if rng.chance() {
                Vec::new()
            } else {
                vec![rng.range(1.0, 6.0), rng.range(1.0, 6.0)]
            },
            dash_offset: rng.range(0.0, 8.0),
        }
    }

    fn differences(actual: &[u8], reference: &[u8]) -> (u8, usize) {
        let mut worst = 0;
        let mut differing = 0;
        for (a, b) in actual.iter().zip(reference) {
            let difference = a.abs_diff(*b);
            worst = worst.max(difference);
            differing += usize::from(difference != 0);
        }
        (worst, differing)
    }

    #[test]
    fn cropped_rectangles_match_the_full_rasterizer() {
        fn check(width: u16, height: u16, count: usize, seed: u32) {
            let mut rng = Rng(seed);
            let mut actual = Painter::default();
            let mut reference = Painter::default();
            let mut cropped = vec![64u8; usize::from(width) * usize::from(height) * 4];
            let mut full = cropped.clone();
            let (mut solid_worst, mut solid_differing) = (0u8, 0usize);
            let (mut paint_worst, mut paint_differing) = (0u8, 0usize);
            for i in 0..count {
                let rect = if i % 17 == 0 {
                    Rect::new(-5.0, -5.0, f64::from(width) + 5.0, f64::from(height) + 5.0)
                } else if i % 13 == 0 {
                    let (x, y) = (
                        rng.range(0.0, f64::from(width)),
                        rng.range(0.0, f64::from(height)),
                    );
                    Rect::new(x, y, x, y)
                } else {
                    let (x, y) = (
                        rng.range(-30.0, f64::from(width) + 30.0),
                        rng.range(-30.0, f64::from(height) + 30.0),
                    );
                    Rect::new(x, y, x + rng.range(0.5, 90.0), y + rng.range(0.5, 70.0))
                };
                let style = random_style(&mut rng, width, height);
                actual.fill_rect(&mut surface(&mut cropped, width, height), &style, rect);
                render_full(
                    &mut reference,
                    &mut full,
                    width,
                    height,
                    &style,
                    |painter| {
                        painter.context.set_transform(affine(style.transform));
                        painter.set_paint(&style.paint);
                        painter.context.fill_rect(&rect);
                    },
                );
                let (worst, differing) = differences(&cropped, &full);
                if matches!(style.paint, Paint::Color { .. }) {
                    solid_worst = solid_worst.max(worst);
                    solid_differing += differing;
                } else {
                    paint_worst = paint_worst.max(worst);
                    paint_differing += differing;
                }
            }
            // Vello derives coverage again in the cropped viewport, so f64 rounding can move an edge sample
            // by one f32 step. No channel may move by more than one.
            for (worst, differing) in [
                (solid_worst, solid_differing),
                (paint_worst, paint_differing),
            ] {
                assert!(
                    worst <= 1,
                    "rect {width}x{height}: {worst} ({differing} bytes)"
                );
                assert!(
                    differing * 1000 <= count * cropped.len(),
                    "rect {width}x{height}: {differing} bytes of {}",
                    count * cropped.len()
                );
            }
        }

        check(37, 31, 300, 649);
        check(320, 180, 60, 1_441);
        check(640, 360, 20, 2_560);
    }

    #[test]
    fn cropped_images_match_the_full_rasterizer() {
        fn check(width: u16, height: u16, count: usize, seed: u32) {
            let mut rng = Rng(seed);
            let mut actual = Painter::default();
            let mut reference = Painter::default();
            let mut cropped = vec![48u8; usize::from(width) * usize::from(height) * 4];
            let mut full = cropped.clone();
            let (image_width, image_height) = (13u16, 9u16);
            let image: Vec<u8> = (0..usize::from(image_width) * usize::from(image_height) * 4)
                .map(|_| rng.below(256) as u8)
                .collect();
            let iw = f64::from(image_width);
            let ih = f64::from(image_height);
            let (mut worst, mut differing) = (0u8, 0usize);
            for i in 0..count {
                let style = random_style(&mut rng, width, height);
                let smoothing = rng.chance();
                let premultiplied = rng.chance();
                let sx = rng.range(0.0, iw - 2.0);
                let sy = rng.range(0.0, ih - 2.0);
                let source = Rect::new(
                    sx,
                    sy,
                    sx + rng.range(0.5, iw - sx),
                    sy + rng.range(0.5, ih - sy),
                );
                let (dx, dy) = (
                    rng.range(-30.0, f64::from(width)),
                    rng.range(-30.0, f64::from(height)),
                );
                let dest = Rect::new(
                    dx,
                    dy,
                    dx + rng.range(1.0, 120.0),
                    dy + rng.range(1.0, 90.0),
                );
                let pattern = (i % 4 == 0).then(|| {
                    let (x, y) = (
                        rng.range(-20.0, f64::from(width)),
                        rng.range(-20.0, f64::from(height)),
                    );
                    (
                        Rect::new(x, y, x + rng.range(8.0, 140.0), y + rng.range(8.0, 100.0)),
                        [rng.chance(), rng.chance()],
                    )
                });
                actual.draw_image(
                    &mut surface(&mut cropped, width, height),
                    &style,
                    &image,
                    image_width,
                    premultiplied,
                    source,
                    dest,
                    pattern,
                    smoothing,
                );
                let (area, repeat) = pattern.unwrap_or((dest, [false; 2]));
                render_full(
                    &mut reference,
                    &mut full,
                    width,
                    height,
                    &style,
                    |painter| {
                        let (paint, paint_transform) = image_paint(
                            &image,
                            image_width,
                            premultiplied,
                            source,
                            dest,
                            repeat,
                            smoothing,
                        );
                        painter.context.set_transform(affine(style.transform));
                        painter.context.set_paint(paint);
                        painter.context.set_paint_transform(paint_transform);
                        painter.context.fill_rect(&area);
                    },
                );
                let (w, d) = differences(&cropped, &full);
                worst = worst.max(w);
                differing += d;
            }
            // The image is sampled again at the cropped origin, so a channel may move by one step.
            assert!(
                worst <= 1,
                "image {width}x{height}: {worst} ({differing} bytes)"
            );
            assert!(
                differing * 1000 <= count * cropped.len(),
                "image {width}x{height}: {differing} bytes of {}",
                count * cropped.len()
            );
        }

        check(37, 31, 200, 649);
        check(320, 180, 50, 1_441);
        check(640, 360, 16, 2_560);
    }

    #[test]
    fn cropped_paths_match_the_full_rasterizer() {
        fn check(width: u16, height: u16, count: usize, seed: u32) {
            let mut rng = Rng(seed);
            let mut actual = Painter::default();
            let mut reference = Painter::default();
            let mut cropped = vec![64u8; usize::from(width) * usize::from(height) * 4];
            let mut full = cropped.clone();
            let (mut worst, mut differing) = (0u8, 0usize);
            for _ in 0..count {
                let style = random_style(&mut rng, width, height);
                let rule = if rng.chance() {
                    FillRule::EvenOdd
                } else {
                    FillRule::NonZero
                };
                let mut path = BezPath::new();
                path.move_to((
                    rng.range(-20.0, f64::from(width)),
                    rng.range(-20.0, f64::from(height)),
                ));
                for _ in 0..2 + rng.below(4) {
                    let point = (
                        rng.range(-20.0, f64::from(width) + 20.0),
                        rng.range(-20.0, f64::from(height) + 20.0),
                    );
                    if rng.chance() {
                        path.line_to(point);
                    } else {
                        path.quad_to(
                            (
                                rng.range(0.0, f64::from(width)),
                                rng.range(0.0, f64::from(height)),
                            ),
                            point,
                        );
                    }
                }
                path.close_path();
                actual.fill_path(
                    &mut surface(&mut cropped, width, height),
                    &style,
                    &path,
                    IDENTITY,
                    rule,
                );
                render_full(
                    &mut reference,
                    &mut full,
                    width,
                    height,
                    &style,
                    |painter| {
                        painter.context.set_transform(Affine::IDENTITY);
                        painter.context.set_paint_transform(affine(style.transform));
                        painter.set_paint(&style.paint);
                        painter.context.set_fill_rule(rule.into());
                        painter.context.fill_path(&path);
                    },
                );
                let (w, d) = differences(&cropped, &full);
                worst = worst.max(w);
                differing += d;
            }
            // Curves flatten and edges rasterize again at the cropped origin, so a channel may move one step.
            assert!(
                worst <= 1,
                "path {width}x{height}: {worst} ({differing} bytes)"
            );
            assert!(
                differing * 1000 <= count * cropped.len(),
                "path {width}x{height}: {differing} bytes of {}",
                count * cropped.len()
            );
        }

        check(37, 31, 200, 649);
        check(320, 180, 50, 1_441);
        check(640, 360, 16, 2_560);
    }

    #[test]
    fn cropped_strokes_match_the_full_rasterizer() {
        fn check(width: u16, height: u16, count: usize, seed: u32) {
            let mut rng = Rng(seed);
            let mut actual = Painter::default();
            let mut reference = Painter::default();
            let mut cropped = vec![64u8; usize::from(width) * usize::from(height) * 4];
            let mut full = cropped.clone();
            let (mut worst, mut differing) = (0u8, 0usize);
            for _ in 0..count {
                let style = random_style(&mut rng, width, height);
                let stroke_style = random_stroke(&mut rng);
                let mut path = BezPath::new();
                path.move_to((
                    rng.range(0.0, f64::from(width)),
                    rng.range(0.0, f64::from(height)),
                ));
                for _ in 0..1 + rng.below(4) {
                    let point = (
                        rng.range(0.0, f64::from(width)),
                        rng.range(0.0, f64::from(height)),
                    );
                    if rng.chance() {
                        path.line_to(point);
                    } else {
                        path.quad_to(
                            (
                                rng.range(0.0, f64::from(width)),
                                rng.range(0.0, f64::from(height)),
                            ),
                            point,
                        );
                    }
                }
                actual.stroke_path(
                    &mut surface(&mut cropped, width, height),
                    &style,
                    &path,
                    IDENTITY,
                    &stroke_style,
                );
                render_full(
                    &mut reference,
                    &mut full,
                    width,
                    height,
                    &style,
                    |painter| {
                        let (user_path, _, stroke) =
                            stroke_geometry(&path, IDENTITY, style.transform, &stroke_style)
                                .expect("a finite stroke with a positive width");
                        painter.context.set_transform(affine(style.transform));
                        painter.set_paint(&style.paint);
                        painter.context.set_stroke(stroke);
                        painter.context.stroke_path(&user_path);
                    },
                );
                let (w, d) = differences(&cropped, &full);
                worst = worst.max(w);
                differing += d;
            }
            // The stroke outline rasterizes again at the cropped origin, so a channel may move one step.
            assert!(
                worst <= 1,
                "stroke {width}x{height}: {worst} ({differing} bytes)"
            );
            assert!(
                differing * 1000 <= count * cropped.len(),
                "stroke {width}x{height}: {differing} bytes of {}",
                count * cropped.len()
            );
        }

        check(37, 31, 200, 649);
        check(320, 180, 50, 1_441);
        check(640, 360, 16, 2_560);
    }

    #[test]
    fn the_mask_gamma_keeps_its_ends_and_lifts_white_text_edges() {
        let painter = Painter::default();
        for table in &painter.tables {
            assert_eq!((table[0], table[255]), (0, 255));
            assert!(table.windows(2).all(|pair| pair[0] <= pair[1]), "{table:?}");
        }
        // White on black: Edge shows a quarter-covered pixel at about 140 of 255 (spikes/canvas2d).
        assert!(
            (135..=150).contains(&painter.tables[7][64]),
            "{}",
            painter.tables[7][64]
        );
    }

    #[test]
    fn a_repaint_rectangle_leaves_whole_pixel_fills_equal_to_a_full_repaint() {
        let mut painter = Painter::default();
        let blue = Style {
            paint: Paint::Color {
                rgba: [0.0, 0.0, 1.0, 1.0],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        let half_red = Style {
            paint: Paint::Color {
                rgba: [1.0, 0.0, 0.0, 0.5],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        // A full repaint: blue, then translucent red over it.
        let mut full = vec![0u8; 8 * 4 * 4];
        painter.fill_rect(
            &mut surface(&mut full, 8, 4),
            &blue,
            Rect::new(1.0, 1.0, 6.0, 3.0),
        );
        painter.fill_rect(
            &mut surface(&mut full, 8, 4),
            &half_red,
            Rect::new(2.0, 0.0, 7.0, 4.0),
        );
        // A partial repaint clears the right half and draws both rectangles held to it.
        let right_half = Path::try_from(vec![
            vec![0.0, 4.0, 0.0],
            vec![1.0, 8.0, 0.0],
            vec![1.0, 8.0, 4.0],
            vec![1.0, 4.0, 4.0],
            vec![4.0],
        ])
        .unwrap();
        let held = Clip {
            path: right_half.clone(),
            fill_rule: FillRule::NonZero,
        };
        let mut partial = full.clone();
        for row in 0..4 {
            partial[row * 32 + 16..row * 32 + 32].fill(0);
        }
        painter.fill_rect(
            &mut surface(&mut partial, 8, 4),
            &Style {
                clips: vec![held.clone()],
                repaint: Some([4, 0, 4, 4]),
                ..blue.clone()
            },
            Rect::new(1.0, 1.0, 6.0, 3.0),
        );
        painter.fill_rect(
            &mut surface(&mut partial, 8, 4),
            &Style {
                clips: vec![held],
                repaint: Some([4, 0, 4, 4]),
                ..half_red
            },
            Rect::new(2.0, 0.0, 7.0, 4.0),
        );
        assert_eq!(partial, full);
    }

    #[test]
    fn a_scaled_background_patch_avoids_full_surface_scratch() {
        let style = Style {
            paint: Paint::Color {
                rgba: [0.2, 0.4, 0.6, 1.0],
            },
            alpha: 1.0,
            transform: [2.0, 0.0, 0.0, 2.0, 0.0, 0.0],
            clips: vec![Clip {
                path: Path::try_from(vec![
                    vec![0.0, 10.0, 10.0],
                    vec![1.0, 12.0, 10.0],
                    vec![1.0, 12.0, 12.0],
                    vec![1.0, 10.0, 12.0],
                    vec![4.0],
                ])
                .unwrap(),
                fill_rule: FillRule::NonZero,
            }],
            repaint: Some([10, 10, 2, 2]),
        };
        let mut painter = Painter::default();
        let mut pixels = vec![0u8; 100 * 100 * 4];
        painter.fill_rect(
            &mut surface(&mut pixels, 100, 100),
            &style,
            Rect::new(0.0, 0.0, 50.0, 50.0),
        );
        assert_eq!(
            painter.scratch.len(),
            0,
            "a solid whole-pixel patch needs no raster scratch"
        );
        assert_eq!(
            painter.raster_size, None,
            "a solid whole-pixel patch needs no rasterization"
        );
        for y in 0..100 {
            for x in 0..100 {
                let expected = if (10..12).contains(&x) && (10..12).contains(&y) {
                    [51, 102, 153, 255]
                } else {
                    [0; 4]
                };
                assert_eq!(&pixels[(y * 100 + x) * 4..][..4], &expected);
            }
        }
    }

    #[test]
    fn a_repaint_rectangle_matches_a_full_repaint_through_a_scroll_clip() {
        // A gradient and an image that overflow their scrollport and are redrawn inside a dirty rectangle
        // that crosses the scrollport's anti-aliased edge. Rendering the full scroll-clipped box and
        // writing back only the rectangle must leave the same bytes a full repaint does, with no allowed
        // channel difference.
        fn draw(painter: &mut Painter, surface: &mut Surface<'_>, style: &Style, image: &[u8]) {
            painter.fill_rect(surface, style, Rect::new(10.0, 4.0, 70.0, 52.0));
            painter.draw_image(
                surface,
                style,
                image,
                7,
                true,
                Rect::new(0.0, 0.0, 7.0, 5.0),
                Rect::new(12.0, 6.0, 72.0, 58.0),
                None,
                true,
            );
        }
        let (width, height) = (96u16, 64u16);
        let scroll = rect_clip(14.3, 6.7, 62.9, 50.3);
        let dirty = [30u16, 40, 20, 16];
        let image: Vec<u8> = (0..7 * 5 * 4)
            .map(|i| {
                if i % 4 == 3 {
                    255
                } else {
                    (i * 37 % 256) as u8
                }
            })
            .collect();
        let gradient = Style {
            paint: Paint::Linear {
                from: [10.0, 4.0],
                to: [70.0, 52.0],
                stops: vec![
                    Stop {
                        offset: 0.0,
                        rgba: [1.0, 0.0, 0.0, 1.0],
                    },
                    Stop {
                        offset: 0.6,
                        rgba: [0.0, 0.8, 0.4, 0.7],
                    },
                    Stop {
                        offset: 1.0,
                        rgba: [0.0, 0.0, 1.0, 1.0],
                    },
                ],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![scroll.clone()],
            repaint: None,
        };
        let mut painter = Painter::default();
        let mut full = vec![0u8; width as usize * height as usize * 4];
        draw(
            &mut painter,
            &mut surface(&mut full, width, height),
            &gradient,
            &image,
        );
        // A patch starts from that frame, clears the dirty rectangle as the overlay does, then redraws
        // both items held to the rectangle.
        let mut patched = full.clone();
        for row in dirty[1] as usize..(dirty[1] + dirty[3]) as usize {
            let start = (row * width as usize + dirty[0] as usize) * 4;
            patched[start..start + dirty[2] as usize * 4].fill(0);
        }
        let style = Style {
            clips: vec![
                scroll,
                rect_clip(
                    f64::from(dirty[0]),
                    f64::from(dirty[1]),
                    f64::from(dirty[0] + dirty[2]),
                    f64::from(dirty[1] + dirty[3]),
                ),
            ],
            repaint: Some(dirty),
            ..gradient.clone()
        };
        draw(
            &mut painter,
            &mut surface(&mut patched, width, height),
            &style,
            &image,
        );
        assert_eq!(patched, full);
    }

    #[test]
    fn a_rectangle_blends_over_the_pixels_with_global_alpha() {
        let mut painter = Painter::default();
        let mut pixels = vec![0u8; 4 * 4 * 4];
        let red = Style {
            paint: Paint::Color {
                rgba: [1.0, 0.0, 0.0, 1.0],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.fill_rect(
            &mut surface(&mut pixels, 4, 4),
            &red,
            Rect::new(0.0, 0.0, 4.0, 4.0),
        );
        let blue = Style {
            paint: Paint::Color {
                rgba: [0.0, 0.0, 1.0, 1.0],
            },
            alpha: 0.5,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.fill_rect(
            &mut surface(&mut pixels, 4, 4),
            &blue,
            Rect::new(1.0, 1.0, 2.0, 2.0),
        );
        assert_eq!(&pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(&pixels[(4 + 1) * 4..][..4], &[127, 0, 128, 255]);
        assert_eq!(&pixels[(3 * 4 + 3) * 4..][..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn a_fractional_rectangle_covers_its_edge_pixels_in_part() {
        let mut painter = Painter::default();
        let mut pixels = vec![0u8; 4 * 4];
        let white = Style {
            paint: Paint::Color { rgba: [1.0; 4] },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.fill_rect(
            &mut surface(&mut pixels, 4, 1),
            &white,
            Rect::new(0.5, 0.0, 2.5, 1.0),
        );
        let alphas: Vec<u8> = pixels.as_chunks::<4>().0.iter().map(|p| p[3]).collect();
        assert_eq!(alphas[1], 255);
        assert!(
            (120..=135).contains(&alphas[0]) && (120..=135).contains(&alphas[2]),
            "{alphas:?}"
        );
        assert_eq!(alphas[3], 0);
    }

    #[test]
    fn clearing_a_rectangle_leaves_transparent_pixels_under_a_transform() {
        let mut painter = Painter::default();
        let mut pixels = vec![255u8; 8 * 8 * 4];
        painter.clear_rect(
            &mut surface(&mut pixels, 8, 8),
            &Style {
                paint: Paint::Color { rgba: [1.0; 4] },
                alpha: 1.0,
                transform: [2.0, 0.0, 0.0, 2.0, 2.0, 2.0],
                clips: vec![],
                repaint: None,
            },
            Rect::new(0.0, 0.0, 2.0, 2.0),
        );
        assert_eq!(&pixels[(2 * 8 + 2) * 4..][..4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[(5 * 8 + 5) * 4..][..4], &[0, 0, 0, 0]);
        assert_eq!(&pixels[(6 * 8 + 6) * 4..][..4], &[255, 255, 255, 255]);
    }

    #[test]
    fn an_image_draws_at_half_global_alpha() {
        let mut painter = Painter::default();
        let mut pixels = vec![0u8; 4 * 4 * 4];
        let red = [255u8, 0, 0, 255].repeat(4);
        let style = Style {
            paint: Paint::Color {
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            alpha: 0.5,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.draw_image(
            &mut surface(&mut pixels, 4, 4),
            &style,
            &red,
            2,
            false,
            Rect::new(0.0, 0.0, 2.0, 2.0),
            Rect::new(0.0, 0.0, 4.0, 4.0),
            None,
            true,
        );
        let pixel = &pixels[(4 + 1) * 4..][..4];
        assert!(
            (126..=129).contains(&pixel[0]) && pixel[1] == 0 && (126..=129).contains(&pixel[3]),
            "{pixel:?}"
        );
    }

    #[test]
    fn a_dashed_stroke_leaves_gaps_shifted_by_the_offset() {
        let mut painter = Painter::default();
        let style = Style {
            paint: Paint::Color {
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        let mut path = BezPath::new();
        path.move_to((0.0, 1.0));
        path.line_to((16.0, 1.0));
        for (dash, dash_offset, expected) in [
            (vec![4.0, 4.0], 0.0, [255, 255, 255, 255, 0, 0, 0, 0]),
            (vec![4.0, 4.0], 2.0, [255, 255, 0, 0, 0, 0, 255, 255]),
            (vec![0.0, 0.0], 2.0, [255; 8]),
        ] {
            let mut pixels = [0; 16 * 2 * 4];
            let stroke = StrokeStyle {
                width: 2.0,
                miter_limit: 10.0,
                join: LineJoin::Miter,
                cap: LineCap::Butt,
                dash,
                dash_offset,
            };
            painter.stroke_path(
                &mut surface(&mut pixels, 16, 2),
                &style,
                &path,
                IDENTITY,
                &stroke,
            );
            assert_eq!(
                pixels.as_chunks::<4>().0[..8]
                    .iter()
                    .map(|p| p[3])
                    .collect::<Vec<_>>(),
                expected
            );
        }
    }

    #[test]
    fn zero_length_dashes_draw_dots_with_round_or_square_caps() {
        let mut painter = Painter::default();
        let style = Style {
            paint: Paint::Color {
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        let mut path = BezPath::new();
        path.move_to((0.0, 2.0));
        path.line_to((20.0, 2.0));
        for (cap, expected) in [
            (LineCap::Round, 255),
            (LineCap::Square, 255),
            (LineCap::Butt, 0),
        ] {
            let mut pixels = [0; 20 * 4 * 4];
            let stroke = StrokeStyle {
                width: 4.0,
                miter_limit: 10.0,
                join: LineJoin::Miter,
                cap,
                dash: vec![0.0, 8.0],
                dash_offset: 0.0,
            };
            painter.stroke_path(
                &mut surface(&mut pixels, 20, 4),
                &style,
                &path,
                IDENTITY,
                &stroke,
            );
            let row = &pixels.as_chunks::<4>().0[20..40];
            for x in [0, 8, 16] {
                assert_eq!(row[x][3], expected, "{cap:?} at x={x}");
                assert_eq!(
                    point_in_stroke(
                        &path,
                        IDENTITY,
                        IDENTITY,
                        Point::new(x as f64, 2.0),
                        &stroke
                    ),
                    expected != 0,
                    "{cap:?} hit at x={x}"
                );
            }
            for x in [4, 12] {
                assert_eq!(row[x][3], 0, "{cap:?} gap at x={x}");
            }
        }
    }

    #[test]
    fn a_linear_gradient_runs_between_its_stops() {
        let mut painter = Painter::default();
        let mut pixels = vec![0u8; 16 * 4];
        let stops = vec![
            Stop {
                offset: 0.0,
                rgba: [0.0, 0.0, 0.0, 1.0],
            },
            Stop {
                offset: 1.0,
                rgba: [1.0, 1.0, 1.0, 1.0],
            },
        ];
        let style = Style {
            paint: Paint::Linear {
                from: [0.0, 0.0],
                to: [0.0, 16.0],
                stops,
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.fill_rect(
            &mut surface(&mut pixels, 1, 16),
            &style,
            Rect::new(0.0, 0.0, 1.0, 16.0),
        );
        let reds: Vec<u8> = pixels.as_chunks::<4>().0.iter().map(|p| p[0]).collect();
        assert!(reds.windows(2).all(|pair| pair[0] < pair[1]), "{reds:?}");
        assert!(reds[0] < 16 && reds[15] > 239, "{reds:?}");
    }

    #[test]
    fn a_radial_gradient_runs_from_its_inner_circle_to_its_outer_circle() {
        let mut painter = Painter::default();
        let mut pixels = [0; 17 * 4];
        let style = Style {
            paint: Paint::Radial {
                from: [8.5, 0.5, 0.0],
                to: [8.5, 0.5, 8.0],
                stops: vec![
                    Stop {
                        offset: 0.0,
                        rgba: [1.0, 0.0, 0.0, 1.0],
                    },
                    Stop {
                        offset: 1.0,
                        rgba: [0.0, 0.0, 1.0, 1.0],
                    },
                ],
            },
            alpha: 1.0,
            transform: IDENTITY,
            clips: vec![],
            repaint: None,
        };
        painter.fill_rect(
            &mut surface(&mut pixels, 17, 1),
            &style,
            Rect::new(0.0, 0.0, 17.0, 1.0),
        );
        let row = pixels.as_chunks::<4>().0;
        assert!(row[8][0] > 230 && row[8][2] < 25, "{:?}", row[8]);
        assert!(row[16][2] > 230 && row[16][0] < 25, "{:?}", row[16]);
        assert!(row[12][0] > 100 && row[12][2] > 100, "{:?}", row[12]);
        assert!(row.iter().all(|pixel| pixel[3] == 255));
    }
}
