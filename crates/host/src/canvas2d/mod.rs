//! Canvas 2D for `packages/three-native/src/platform/canvas2d.js`. A canvas's pixels live in the page's script as
//! premultiplied RGBA8, and each draw call passes them to an op here, which shapes text, rasterizes and composites
//! in place. The ops keep the fonts the page loaded and a renderer the canvases share.

#[cfg(windows)]
mod dwrite;
mod fonts;
mod paint;
mod text;

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use paint::{FillRule, Painter, Path, StrokeStyle, Style, Surface};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use text::{FontMetrics, FontSpec, Layout};
use vello_cpu::kurbo::{Point, Rect};

pub use fonts::Fonts;

/// How many texts the host keeps shaped.
const SHAPED_TEXTS: usize = 512;

/// The font and text a shaped layout belongs to. Its floats hash by their bits, with both zeros as one.
#[derive(Clone)]
struct TextKey(FontSpec, String);

fn float_bits(value: f32) -> u32 {
    if value == 0.0 { 0 } else { value.to_bits() }
}

impl PartialEq for TextKey {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.1 == other.1
    }
}

impl Eq for TextKey {}

impl Hash for TextKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let FontSpec {
            families,
            size,
            weight,
            italic,
        } = &self.0;
        float_bits(*size).hash(state);
        float_bits(*weight).hash(state);
        italic.hash(state);
        for family in families {
            std::mem::discriminant(family).hash(state);
            match family {
                text::Family::Face(face) => {
                    face.id.hash(state);
                    for bound in &face.weight {
                        float_bits(*bound).hash(state);
                    }
                    face.ranges.hash(state);
                }
                text::Family::System(name) | text::Family::Generic(name) => name.hash(state),
            }
        }
        self.1.hash(state);
    }
}

/// One text shaped in one font, for every draw and measurement of it until a font loads.
#[derive(Clone)]
struct Shaped {
    layout: Arc<Layout>,
    /// The first font's metrics, with none when no font draws the text.
    metrics: Option<FontMetrics>,
    size: f32,
}

pub struct Canvas2d {
    fonts: Fonts,
    painter: Painter,
    shaped_texts: Lru<TextKey, Shaped>,
}

/// `layout` of `text` in `font`, shaped now unless it is in `shaped_texts`.
fn shaped(
    fonts: &mut Fonts,
    shaped_texts: &mut Lru<TextKey, Shaped>,
    font: FontSpec,
    text: String,
) -> Shaped {
    let key = TextKey(font, text);
    if let Some(shaped) = shaped_texts.get(&key) {
        return shaped.clone();
    }
    let TextKey(font, text) = key;
    let size = text::used_size(font.size);
    let mut chain = text::chain(fonts, &font);
    let metrics = chain
        .primary()
        .map(|primary| text::font_metrics(fonts, primary, size));
    let shaped = Shaped {
        layout: Arc::new(text::layout(fonts, &mut chain, &text, size)),
        metrics,
        size,
    };
    shaped_texts.insert(TextKey(font, text), shaped.clone());
    shaped
}

/// A bounded cache of the least recently used entries, in slots a fixed array holds.
struct Lru<K, V> {
    capacity: usize,
    index: HashMap<K, usize>,
    /// Each slot holds its entry and its neighbours in the recency list, or, while unused, the next unused slot.
    slots: Vec<Slot<K, V>>,
    unused: usize,
    least_recent: usize,
    most_recent: usize,
}

struct Slot<K, V> {
    entry: Option<(K, V)>,
    previous: usize,
    next: usize,
}

const NO_SLOT: usize = usize::MAX;

impl<K: Hash + Eq + Clone, V> Lru<K, V> {
    fn with_capacity(capacity: usize) -> Self {
        let slots = (0..capacity)
            .map(|slot| Slot {
                entry: None,
                previous: NO_SLOT,
                next: if slot + 1 < capacity {
                    slot + 1
                } else {
                    NO_SLOT
                },
            })
            .collect();
        Self {
            capacity,
            index: HashMap::with_capacity(capacity),
            slots,
            unused: if capacity > 0 { 0 } else { NO_SLOT },
            least_recent: NO_SLOT,
            most_recent: NO_SLOT,
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        let slot = *self.index.get(key)?;
        self.unlink(slot);
        self.link_as_most_recent(slot);
        self.slots[slot].entry.as_ref().map(|(_, value)| value)
    }

    fn insert(&mut self, key: K, value: V) {
        let slot = if self.unused != NO_SLOT {
            let slot = self.unused;
            self.unused = self.slots[slot].next;
            slot
        } else {
            // The least recent entry's slot, which leaves the list with its key.
            let slot = self.least_recent;
            self.unlink(slot);
            if let Some((old, _)) = self.slots[slot].entry.take() {
                self.index.remove(&old);
            }
            slot
        };
        self.slots[slot].entry = Some((key.clone(), value));
        self.index.insert(key, slot);
        self.link_as_most_recent(slot);
    }

    fn clear(&mut self) {
        *self = Self::with_capacity(self.capacity);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.index.len()
    }

    /// Takes `slot` out of the recency list.
    fn unlink(&mut self, slot: usize) {
        let (previous, next) = (self.slots[slot].previous, self.slots[slot].next);
        if next != NO_SLOT {
            self.slots[next].previous = previous;
        } else {
            self.least_recent = previous;
        }
        if previous != NO_SLOT {
            self.slots[previous].next = next;
        } else {
            self.most_recent = next;
        }
    }

    /// Puts `slot` at the most recent end of the list.
    fn link_as_most_recent(&mut self, slot: usize) {
        let most_recent = self.most_recent;
        self.slots[slot].previous = NO_SLOT;
        self.slots[slot].next = most_recent;
        if most_recent != NO_SLOT {
            self.slots[most_recent].previous = slot;
        } else {
            self.least_recent = slot;
        }
        self.most_recent = slot;
    }
}

impl Default for Canvas2d {
    fn default() -> Self {
        Self {
            fonts: Fonts::default(),
            painter: Painter::default(),
            shaped_texts: Lru::with_capacity(SHAPED_TEXTS),
        }
    }
}

fn surface(data: &mut [u8], width: u32, height: u32) -> Result<Surface<'_>, JsErrorBox> {
    let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(JsErrorBox::range_error(format!(
            "a {width}x{height} canvas is larger than the host draws"
        )));
    };
    if data.len() != width as usize * height as usize * 4 {
        return Err(JsErrorBox::type_error(
            "canvas pixels do not match its size",
        ));
    }
    Ok(Surface {
        data,
        width: w,
        height: h,
    })
}

/// Loads a TrueType, OpenType, WOFF or WOFF2 font for `FontFace` and returns its face ID.
#[op2(fast)]
fn op_canvas2d_font_load(state: &mut OpState, #[buffer] bytes: &[u8]) -> Result<u32, JsErrorBox> {
    let canvas = &mut *state.borrow_mut::<Canvas2d>();
    // A new face can draw a text that an older face drew, so no shaped text outlives it.
    canvas.shaped_texts.clear();
    canvas
        .fonts
        .load(bytes)
        .map_err(|error| JsErrorBox::generic(format!("{error:#}")))
}

#[derive(Deserialize)]
struct RectDraw {
    /// x, y, width, height.
    rect: [f64; 4],
    style: Style,
}

#[op2]
fn op_canvas2d_fill_rect(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[serde] draw: RectDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    let [x, y, w, h] = draw.rect;
    state.borrow_mut::<Canvas2d>().painter.fill_rect(
        &mut surface,
        &draw.style,
        Rect::new(x, y, x + w, y + h),
    );
    Ok(())
}

#[op2]
fn op_canvas2d_clear_rect(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[serde] draw: RectDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    let [x, y, w, h] = draw.rect;
    state.borrow_mut::<Canvas2d>().painter.clear_rect(
        &mut surface,
        &draw.style,
        Rect::new(x, y, x + w, y + h),
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathDraw {
    path: Path,
    path_transform: [f64; 6],
    style: Style,
    fill_rule: FillRule,
    stroke: Option<StrokeStyle>,
}

#[op2]
fn op_canvas2d_fill_path(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[serde] draw: PathDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    state.borrow_mut::<Canvas2d>().painter.fill_path(
        &mut surface,
        &draw.style,
        &draw.path.0,
        draw.path_transform,
        draw.fill_rule,
    );
    Ok(())
}

#[op2]
fn op_canvas2d_stroke_path(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[serde] draw: PathDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    let stroke = draw
        .stroke
        .ok_or_else(|| JsErrorBox::type_error("missing canvas stroke style"))?;
    state.borrow_mut::<Canvas2d>().painter.stroke_path(
        &mut surface,
        &draw.style,
        &draw.path.0,
        draw.path_transform,
        &stroke,
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathHit {
    path: Path,
    path_transform: [f64; 6],
    transform: [f64; 6],
    fill_rule: FillRule,
    x: f64,
    y: f64,
    stroke: Option<StrokeStyle>,
}

#[op2]
fn op_canvas2d_point_in_path(#[serde] query: PathHit) -> bool {
    paint::point_in_path(
        &query.path.0,
        query.path_transform,
        Point::new(query.x, query.y),
        query.fill_rule,
    )
}

#[op2]
fn op_canvas2d_point_in_stroke(#[serde] query: PathHit) -> Result<bool, JsErrorBox> {
    let stroke = query
        .stroke
        .ok_or_else(|| JsErrorBox::type_error("missing canvas stroke style"))?;
    Ok(paint::point_in_stroke(
        &query.path.0,
        query.path_transform,
        query.transform,
        Point::new(query.x, query.y),
        &stroke,
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImageDraw {
    width: u32,
    height: u32,
    premultiplied: bool,
    /// The rectangle inside the image to draw, in image pixels, which may be fractional: x, y, width, height.
    source: [f64; 4],
    dest: [f64; 4],
    pattern: Option<ImagePattern>,
    smoothing: bool,
    style: Style,
}

#[derive(Deserialize)]
struct ImagePattern {
    area: [f64; 4],
    repeat: [bool; 2],
}

#[op2]
fn op_canvas2d_draw_image(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[buffer] image: &[u8],
    #[serde] draw: ImageDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    let [sx, sy, sw, sh] = draw.source;
    // The dimension limits come first, so the byte count cannot overflow. The negated comparisons also reject NaN.
    if draw.width > u16::MAX as u32
        || draw.height > u16::MAX as u32
        || image.len() != draw.width as usize * draw.height as usize * 4
        || !(sx >= 0.0 && sy >= 0.0 && sw > 0.0 && sh > 0.0)
        || !(sx + sw <= draw.width as f64 && sy + sh <= draw.height as f64)
    {
        return Err(JsErrorBox::type_error(
            "image pixels do not match the source rectangle",
        ));
    }
    let [dx, dy, dw, dh] = draw.dest;
    let pattern = draw.pattern.map(|pattern| {
        let [x, y, w, h] = pattern.area;
        (Rect::new(x, y, x + w, y + h), pattern.repeat)
    });
    state.borrow_mut::<Canvas2d>().painter.draw_image(
        &mut surface,
        &draw.style,
        image,
        draw.width as u16,
        draw.premultiplied,
        Rect::new(sx, sy, sx + sw, sy + sh),
        Rect::new(dx, dy, dx + dw, dy + dh),
        pattern,
        draw.smoothing,
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextDraw {
    text: String,
    font: FontSpec,
    x: f64,
    y: f64,
    align: String,
    baseline: String,
    max_width: Option<f64>,
    style: Style,
    stroke: Option<StrokeStyle>,
}

#[op2]
fn op_canvas2d_text(
    state: &mut OpState,
    #[buffer] pixels: &mut [u8],
    width: u32,
    height: u32,
    #[serde] draw: TextDraw,
) -> Result<(), JsErrorBox> {
    let mut surface = surface(pixels, width, height)?;
    let Canvas2d {
        fonts,
        painter,
        shaped_texts,
    } = state.borrow_mut::<Canvas2d>();
    let shaped = shaped(fonts, shaped_texts, draw.font, draw.text);
    let Shaped {
        layout,
        metrics: Some(metrics),
        size,
    } = &shaped
    else {
        return Ok(());
    };
    let x_scale = match draw.max_width {
        Some(max) if layout.width > max && layout.width > 0.0 => max.max(0.0) / layout.width,
        _ => 1.0,
    };
    let x = draw.x - align_offset(&draw.align, layout.width * x_scale);
    let y = draw.y + text::baseline_shift(metrics, &draw.baseline);
    painter.draw_text(
        &mut surface,
        fonts,
        layout,
        *size,
        (x, y),
        x_scale,
        &draw.style,
        draw.stroke,
    );
    Ok(())
}

/// How far left of x the text starts, for a left-to-right `textAlign`.
fn align_offset(align: &str, width: f64) -> f64 {
    match align {
        "center" => width / 2.0,
        "right" | "end" => width,
        _ => 0.0,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Measure {
    text: String,
    font: FontSpec,
    align: String,
    baseline: String,
}

/// `TextMetrics`, relative to the text's `textAlign` point and `textBaseline`.
#[derive(Serialize, Debug, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    width: f64,
    actual_bounding_box_left: f64,
    actual_bounding_box_right: f64,
    actual_bounding_box_ascent: f64,
    actual_bounding_box_descent: f64,
    font_bounding_box_ascent: f64,
    font_bounding_box_descent: f64,
    em_height_ascent: f64,
    em_height_descent: f64,
    hanging_baseline: f64,
    alphabetic_baseline: f64,
    ideographic_baseline: f64,
}

const NO_FONT_METRICS: Metrics = Metrics {
    width: 0.0,
    actual_bounding_box_left: 0.0,
    actual_bounding_box_right: 0.0,
    actual_bounding_box_ascent: 0.0,
    actual_bounding_box_descent: 0.0,
    font_bounding_box_ascent: 0.0,
    font_bounding_box_descent: 0.0,
    em_height_ascent: 0.0,
    em_height_descent: 0.0,
    hanging_baseline: 0.0,
    alphabetic_baseline: 0.0,
    ideographic_baseline: 0.0,
};

fn measure(
    fonts: &mut Fonts,
    shaped_texts: &mut Lru<TextKey, Shaped>,
    measure: Measure,
) -> Metrics {
    let Measure {
        text,
        font,
        align,
        baseline,
    } = measure;
    let shaped = shaped(fonts, shaped_texts, font, text);
    let Shaped {
        layout,
        metrics: Some(font),
        size,
    } = &shaped
    else {
        return NO_FONT_METRICS;
    };
    let shift = text::baseline_shift(font, &baseline);
    let dx = align_offset(&align, layout.width);
    let [left, top, right, bottom] = text::ink_bounds(fonts, layout, *size).unwrap_or([0.0; 4]);
    Metrics {
        width: layout.width,
        actual_bounding_box_left: dx - left,
        actual_bounding_box_right: right - dx,
        actual_bounding_box_ascent: -top - shift,
        actual_bounding_box_descent: bottom + shift,
        font_bounding_box_ascent: font.ascent - shift,
        font_bounding_box_descent: font.descent + shift,
        em_height_ascent: font.em_ascent - shift,
        em_height_descent: font.em_descent + shift,
        hanging_baseline: font.ascent * 0.8 - shift,
        alphabetic_baseline: -shift,
        ideographic_baseline: -font.descent - shift,
    }
}

#[op2]
#[serde]
fn op_canvas2d_measure(state: &mut OpState, #[serde] request: Measure) -> Metrics {
    let Canvas2d {
        fonts,
        shaped_texts,
        ..
    } = state.borrow_mut::<Canvas2d>();
    measure(fonts, shaped_texts, request)
}

/// Copies premultiplied pixels to straight alpha, for uploads and `getImageData`.
#[op2(fast)]
fn op_canvas2d_unpremultiply(#[buffer] from: &[u8], #[buffer] to: &mut [u8]) {
    for (source, target) in from
        .as_chunks::<4>()
        .0
        .iter()
        .zip(to.as_chunks_mut::<4>().0)
    {
        let a = source[3] as u32;
        if a == 0 {
            target.fill(0);
            continue;
        }
        for c in 0..3 {
            target[c] = ((source[c] as u32 * 255 + a / 2) / a).min(255) as u8;
        }
        target[3] = source[3];
    }
}

deno_core::extension!(
    canvas2d_ext,
    ops = [
        op_canvas2d_font_load,
        op_canvas2d_fill_rect,
        op_canvas2d_clear_rect,
        op_canvas2d_fill_path,
        op_canvas2d_stroke_path,
        op_canvas2d_point_in_path,
        op_canvas2d_point_in_stroke,
        op_canvas2d_draw_image,
        op_canvas2d_text,
        op_canvas2d_measure,
        op_canvas2d_unpremultiply
    ],
    state = |state| state.put(Canvas2d::default())
);
pub use canvas2d_ext as extension;

#[cfg(test)]
mod boundary_tests {
    use deno_core::{JsRuntime, ModuleSpecifier, RuntimeOptions};
    use std::rc::Rc;

    #[test]
    fn canvas_paths_rasterize_through_the_host() {
        let entry = ModuleSpecifier::parse("threejsc:/canvas-path-test.js").unwrap();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut runtime = JsRuntime::new(RuntimeOptions {
                    extensions: vec![super::extension::init()],
                    module_loader: Some(Rc::new(crate::platform::Loader::new(
                        crate::platform::content_root::ContentRoot::new(std::path::Path::new(
                            env!("CARGO_MANIFEST_DIR"),
                        ))
                        .unwrap(),
                    ))),
                    ..Default::default()
                });
                let module = runtime
                    .load_main_es_module_from_code(&entry, include_str!("path-test.js"))
                    .await
                    .unwrap();
                let evaluation = runtime.mod_evaluate(module);
                runtime
                    .with_event_loop_future(Box::pin(evaluation), Default::default())
                    .await
                    .unwrap();
            });
    }

    #[test]
    fn overflowing_image_rectangle_returns_a_type_error() {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        runtime.execute_script("image", r#"
          const draw = {width: 1, height: 1, premultiplied: false, source: [4294967295, 0, 1, 1],
            dest: [0, 0, 1, 1], smoothing: false,
            style: {paint: {kind: 'color', rgba: [0, 0, 0, 1]}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}};
          let error;
          try { Deno.core.ops.op_canvas2d_draw_image(new Uint8Array(4), 1, 1, new Uint8Array(4), draw); }
          catch (e) { error = e; }
          if (!(error instanceof TypeError)) throw new Error('expected a TypeError');
        "#).unwrap();
    }

    #[test]
    fn huge_image_dimensions_return_a_type_error() {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        runtime.execute_script("image", r#"
          const draw = {width: 4294967295, height: 4294967295, premultiplied: false, source: [0, 0, 1, 1],
            dest: [0, 0, 1, 1], smoothing: false,
            style: {paint: {kind: 'color', rgba: [0, 0, 0, 1]}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}};
          let error;
          try { Deno.core.ops.op_canvas2d_draw_image(new Uint8Array(4), 1, 1, new Uint8Array(4), draw); }
          catch (e) { error = e; }
          if (!(error instanceof TypeError)) throw new Error('expected a TypeError');
        "#).unwrap();
    }

    #[test]
    fn a_repaint_rectangle_without_a_clip_returns_a_type_error() {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        runtime.execute_script("repaint", r#"
          const gradient = {kind: 'linear', from: [0, 0], to: [2, 2],
            stops: [{offset: 0, rgba: [0, 0, 0, 1]}, {offset: 1, rgba: [1, 1, 1, 1]}]};
          const style = {paint: gradient, alpha: 1, transform: [1, 0, 0, 1, 0, 0],
            clips: [], repaint: [0, 0, 1, 1]};
          const results = [];
          const attempt = call => { try { call(); results.push(null); } catch (e) { results.push(e); } };
          attempt(() => Deno.core.ops.op_canvas2d_fill_rect(
            new Uint8Array(16), 2, 2, {rect: [0, 0, 1, 1], style}));
          attempt(() => Deno.core.ops.op_canvas2d_fill_path(
            new Uint8Array(16), 2, 2, {path: [[0, 0, 0], [1, 2, 0], [1, 2, 2], [4]],
              pathTransform: [1, 0, 0, 1, 0, 0], style, fillRule: 'nonzero'}));
          for (const result of results) {
            if (!(result instanceof TypeError)) {
              throw new Error('a repaint rectangle without a clip was accepted');
            }
          }
        "#).unwrap();
    }

    #[test]
    fn a_text_stroke_keeps_its_dash_lengths_and_phase_when_scale_is_absorbed() {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        let id = runtime
            .op_state()
            .borrow_mut()
            .borrow_mut::<super::Canvas2d>()
            .fonts
            .load(include_bytes!(
                "../../../../examples/canvas2d/fonts/Nunito-wght.ttf"
            ))
            .unwrap();
        let script = format!(
            r#"
          function stroke(verticalScale, dash = [5, 7], dashOffset = 3) {{
            const pixels = new Uint8Array(96 * 96 * 4);
            Deno.core.ops.op_canvas2d_text(pixels, 96, 96, {{text: 'I', x: 10, y: 36, align: 'start',
              baseline: 'alphabetic', maxWidth: null,
              stroke: {{width: 2, miterLimit: 10, join: 'miter', dash, dashOffset}},
              font: {{families: [{{face: {{id: {id}, weight: [400, 400]}}}}], size: 32, weight: 400, italic: false}},
              style: {{paint: {{kind: 'color', rgba: [0, 0, 0, 1]}}, alpha: 1, transform: [2, 0, 0, verticalScale, 0, 0]}}}});
            return pixels;
          }}
          const uniform = stroke(2), nonuniform = stroke(2.001);
          let coverage = 0, difference = 0;
          for (let i = 3; i < uniform.length; i += 4) {{
            coverage += nonuniform[i];
            difference += Math.abs(uniform[i] - nonuniform[i]);
          }}
          if (coverage < 25500 || difference > coverage * 0.1) {{
            throw new Error(`text dash coverage ${{coverage}}, difference ${{difference}}`);
          }}
          const solid = stroke(2, []);
          for (const [dash, offset] of [
            [[8e307, 8e307], -1],
            [[5, 7], -1e308],
          ]) {{
            const overflow = stroke(2, dash, offset);
            if (overflow.some((value, i) => value !== solid[i])) {{
              throw new Error('overflowing text dash should render a solid stroke');
            }}
          }}
        "#
        );
        runtime.execute_script("text", script).unwrap();
    }

    /// Draws "I" in 32 px Arial at (10, 40) under scale(4, 4) on a 200x220 canvas, filled or stroked 10 wide with
    /// miter joins and a miter limit of 1, and returns the painted pixels' box: left, top, right, bottom.
    #[cfg(windows)]
    fn scaled_text_box(stroke: bool) -> [i64; 4] {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        let stroke = if stroke {
            "{width: 10, miterLimit: 1, join: 'miter'}"
        } else {
            "null"
        };
        let script = format!(
            r#"
          const pixels = new Uint8Array(200 * 220 * 4);
          Deno.core.ops.op_canvas2d_text(pixels, 200, 220, {{text: 'I', x: 10, y: 40, align: 'start',
            baseline: 'alphabetic', maxWidth: null, stroke: {stroke},
            font: {{families: [{{system: 'Arial'}}], size: 32, weight: 400, italic: false}},
            style: {{paint: {{kind: 'color', rgba: [0, 0, 0, 1]}}, alpha: 1, transform: [4, 0, 0, 4, 0, 0]}}}});
          const box = [200, 220, -1, -1];
          for (let i = 0; i < 200 * 220; i++) {{
            if (!pixels[i * 4 + 3]) continue;
            const x = i % 200, y = Math.floor(i / 200);
            box[0] = Math.min(box[0], x); box[1] = Math.min(box[1], y);
            box[2] = Math.max(box[2], x); box[3] = Math.max(box[3], y);
          }}
          JSON.stringify(box);
        "#
        );
        let value = runtime.execute_script("text", script).unwrap();
        deno_core::scope!(scope, runtime);
        let text = deno_core::v8::Local::new(scope, value).to_rust_string_lossy(scope);
        serde_json::from_str(&text).unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn a_stroke_under_a_scale_keeps_its_scaled_width() {
        let fill = scaled_text_box(false);
        let stroke = scaled_text_box(true);
        // The stroke reaches half its width, 5 px scaled by 4, past the outline on every side.
        let reach = [
            fill[0] - stroke[0],
            fill[1] - stroke[1],
            stroke[2] - fill[2],
            stroke[3] - fill[3],
        ];
        assert!(
            reach.iter().all(|&r| r >= 18),
            "fill {fill:?}, stroke {stroke:?}"
        );
    }

    /// Fills "Hi" in 32 px Arial at `x` on a 100x60 canvas and returns the canvas's summed alpha. With
    /// `refuse_directwrite`, DirectWrite fails to open every face.
    #[cfg(windows)]
    fn text_alpha(x: f64, refuse_directwrite: bool) -> u64 {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        if refuse_directwrite {
            let state = runtime.op_state();
            let mut state = state.borrow_mut();
            state
                .borrow_mut::<super::Canvas2d>()
                .painter
                .refuse_directwrite_faces();
        }
        let script = format!(
            r#"
          const pixels = new Uint8Array(100 * 60 * 4);
          Deno.core.ops.op_canvas2d_text(pixels, 100, 60, {{text: 'Hi', x: {x}, y: 40, align: 'start',
            baseline: 'alphabetic', maxWidth: null, stroke: null,
            font: {{families: [{{system: 'Arial'}}], size: 32, weight: 400, italic: false}},
            style: {{paint: {{kind: 'color', rgba: [0, 0, 0, 1]}}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}}}});
          let alpha = 0;
          for (let i = 3; i < pixels.length; i += 4) alpha += pixels[i];
          alpha;
        "#
        );
        let value = runtime.execute_script("text", script).unwrap();
        deno_core::scope!(scope, runtime);
        deno_core::v8::Local::new(scope, value)
            .integer_value(scope)
            .unwrap() as u64
    }

    #[cfg(windows)]
    #[test]
    fn text_far_off_the_canvas_draws_nothing() {
        assert!(text_alpha(10.0, false) > 0);
        assert_eq!(text_alpha(1e12, false), 0);
        assert_eq!(text_alpha(-1e12, false), 0);
    }

    #[test]
    fn a_fractional_source_rectangle_samples_inside_its_bounds() {
        let mut runtime = JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        });
        // A red and a blue pixel. The source starts three quarters into the red one, so a 4 px wide copy of a
        // 1 px source takes red for its first pixel only.
        let value = runtime
            .execute_script(
                "image",
                r#"
          const pixels = new Uint8Array(4 * 4);
          const image = new Uint8Array([255, 0, 0, 255, 0, 0, 255, 255]);
          Deno.core.ops.op_canvas2d_draw_image(pixels, 4, 1, image, {width: 2, height: 1, premultiplied: true,
            source: [0.75, 0, 1, 1], dest: [0, 0, 4, 1], smoothing: false,
            style: {paint: {kind: 'color', rgba: [0, 0, 0, 1]}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}});
          [0, 1, 2, 3].map(i => pixels[i * 4] ? 'r' : pixels[i * 4 + 2] ? 'b' : '-').join('');
        "#,
            )
            .unwrap();
        deno_core::scope!(scope, runtime);
        let colors = deno_core::v8::Local::new(scope, value).to_rust_string_lossy(scope);
        assert_eq!(colors, "rbbb");
    }

    #[cfg(windows)]
    #[test]
    fn text_draws_when_directwrite_cannot_open_its_face() {
        assert!(text_alpha(10.0, true) > 0);
    }

    #[cfg(windows)]
    #[test]
    fn measured_text_draws_the_pixels_a_fresh_layout_draws() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let draw = |measure_first: bool, font: &str, text: &str| {
                    let mut runtime = JsRuntime::new(RuntimeOptions {
                        extensions: vec![super::extension::init()],
                        ..Default::default()
                    });
                    let nunito = runtime
                        .op_state()
                        .borrow_mut()
                        .borrow_mut::<super::Canvas2d>()
                        .fonts
                        .load(include_bytes!(
                            "../../../../examples/canvas2d/fonts/Nunito-wght.ttf"
                        ))
                        .unwrap();
                    let (families, weight) = match font {
                        "nunito" => (format!("{{face: {{id: {nunito}, weight: [100, 900]}}}}"), 400),
                        "nunito bold" => (format!("{{face: {{id: {nunito}, weight: [100, 900]}}}}"), 800),
                        _ => ("{system: 'Arial'}".to_string(), 400),
                    };
                    let script = format!(
                        r#"
                          const font = {{families: [{families}], size: 32, weight: {weight}, italic: false}};
                          const metrics = () => JSON.stringify(Deno.core.ops.op_canvas2d_measure({{text: {text:?}, font, align: 'start', baseline: 'alphabetic'}}));
                          const before = {measure_first} ? metrics() : null;
                          function draw() {{
                            const pixels = new Uint8Array(200 * 40 * 4);
                            Deno.core.ops.op_canvas2d_text(pixels, 200, 40, {{text: {text:?}, font, x: 4, y: 32, align: 'start',
                              baseline: 'alphabetic', maxWidth: null, stroke: null,
                              style: {{paint: {{kind: 'color', rgba: [0, 0, 0, 1]}}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}}}});
                            return Array.from(pixels);
                          }}
                          JSON.stringify([before === null || before === metrics(), draw()]);
                        "#
                    );
                    let value = runtime.execute_script("text", script).unwrap();
                    deno_core::scope!(scope, runtime);
                    deno_core::v8::Local::new(scope, value).to_rust_string_lossy(scope)
                };
                for (font, text) in [
                    ("arial", "SPEED 00:14.832"),
                    ("nunito", "BEST"),
                    ("nunito bold", "BEST"),
                    ("arial", "caf\u{e9} \u{4e2d}\u{6587} \u{1f600}"),
                    ("nunito", "CHECKPOINT \u{4e2d}"),
                ] {
                    // Each call gets its own runtime, so the draw is the first for its text unless a measurement shaped it.
                    let measured = draw(true, font, text);
                    let fresh = draw(false, font, text);
                    assert_eq!(fresh, measured, "{text:?} in {font}");
                    assert!(measured.starts_with("[true,"), "{measured:.40}");
                }
            });
    }
}

#[cfg(all(test, windows))]
mod shaped_tests {
    use deno_core::{JsRuntime, RuntimeOptions};

    // Draws `text` in `font` and returns the canvas's pixels, as a page painting a label sees them.
    fn draw(runtime: &mut JsRuntime, font: &str, text: &str) -> Vec<u8> {
        let script = format!(
            r#"
              (() => {{
                const pixels = new Uint8Array(200 * 40 * 4);
                Deno.core.ops.op_canvas2d_text(pixels, 200, 40, {{text: {text:?}, font: {font}, x: 4, y: 32, align: 'start',
                  baseline: 'alphabetic', maxWidth: null, stroke: null,
                  style: {{paint: {{kind: 'color', rgba: [0, 0, 0, 1]}}, alpha: 1, transform: [1, 0, 0, 1, 0, 0]}}}});
                return JSON.stringify(Array.from(pixels));
              }})();
            "#
        );
        let value = runtime.execute_script("text", script).unwrap();
        deno_core::scope!(scope, runtime);
        let json = deno_core::v8::Local::new(scope, value).to_rust_string_lossy(scope);
        serde_json::from_str(&json).unwrap()
    }

    fn runtime() -> JsRuntime {
        JsRuntime::new(RuntimeOptions {
            extensions: vec![super::extension::init()],
            ..Default::default()
        })
    }

    fn load_nunito(runtime: &mut JsRuntime) -> u32 {
        let bytes = include_bytes!("../../../../examples/canvas2d/fonts/Nunito-wght.ttf");
        let value = runtime
            .execute_script(
                "font",
                format!("String(Deno.core.ops.op_canvas2d_font_load(new Uint8Array({bytes:?})))"),
            )
            .unwrap();
        deno_core::scope!(scope, runtime);
        deno_core::v8::Local::new(scope, value)
            .to_rust_string_lossy(scope)
            .parse()
            .unwrap()
    }

    #[test]
    fn a_text_keeps_its_glyphs_when_drawn_again_beside_other_text() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut runtime = runtime();
                let id = load_nunito(&mut runtime);
                let font = format!(
                    "{{families: [{{face: {{id: {id}, weight: [400, 400]}}}}], size: 32, weight: 400, italic: false}}"
                );
                let one = draw(&mut runtime, &font, "one");
                let two = draw(&mut runtime, &font, "two");
                assert!(one.iter().any(|&value| value != 0), "the text drew nothing");
                assert_ne!(one, two, "different text drew the same pixels");
                assert_eq!(
                    draw(&mut runtime, &font, "one"),
                    one,
                    "the text drawn again between other draws changed"
                );
            });
    }

    fn shaped_len(runtime: &mut JsRuntime) -> usize {
        runtime
            .op_state()
            .borrow_mut()
            .borrow_mut::<super::Canvas2d>()
            .shaped_texts
            .len()
    }

    #[test]
    fn a_font_load_drops_shaped_texts_and_the_loaded_face_draws_new_pixels() {
        // The same text in the same font is drawn before and after the load, and the loaded
        // face draws pixels the fallback did not. The same specification shapes identically
        // across the load, because loaded faces keep stable IDs and installed-name lookups
        // never match a loaded face, so the redrawn pixels match and no pixel comparison can
        // observe the invalidation. The clearing is defensive, so this also pins it directly:
        // one cached text after the draw, none after the load.
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let mut runtime = runtime();
                let spec =
                    "{families: [{system: 'threejsc no such family'}], size: 32, weight: 400, italic: false}";
                let before = draw(&mut runtime, spec, "BEST");
                assert_eq!(shaped_len(&mut runtime), 1, "the draw cached nothing");
                let id = load_nunito(&mut runtime);
                assert_eq!(
                    shaped_len(&mut runtime),
                    0,
                    "the font load kept its shaped texts"
                );
                assert_eq!(
                    draw(&mut runtime, spec, "BEST"),
                    before,
                    "the same text and font drew differently across the load"
                );
                let loaded = draw(
                    &mut runtime,
                    &format!(
                        "{{families: [{{face: {{id: {id}, weight: [100, 900]}}}}], size: 32, weight: 400, italic: false}}"
                    ),
                    "BEST",
                );
                assert!(loaded.iter().any(|&value| value != 0), "the text drew nothing");
                assert_ne!(loaded, before, "the loaded face drew the fallback's pixels");
            });
    }
}
