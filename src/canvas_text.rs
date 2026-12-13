// Modified by ibis inc. for ibisOffice (2026-12-13, #404 Web SVG text fontdb): added `render_svg_fallback_texts` for compositing SVG `<text>` runs whose glyphs are absent from bundled wasm32 font files.
use anyhow::{Context as _, Result, anyhow, ensure};
use gpui::{Bounds, DevicePixels, SvgDominantBaseline, SvgFallbackText, SvgTextAnchor};
use std::{cell::RefCell, collections::HashMap};
use wasm_bindgen::{JsCast as _, JsValue};
use web_sys::{OffscreenCanvas, OffscreenCanvasRenderingContext2d};

const MAX_RASTER_DIMENSION: u32 = 4096;
const MAX_RASTER_PIXELS: usize = 4 * 1024 * 1024;
const MAX_SVG_FALLBACK_DIMENSION: u32 = 8192;
const MAX_SVG_FALLBACK_CANVAS_DIM: u32 = 4096;
const MAX_SVG_FALLBACK_PIXELS: usize = 8 * 1024 * 1024;

thread_local! {
    static CANVAS: RefCell<Option<TextCanvas>> = const { RefCell::new(None) };
    static SVG_TEXT_CANVAS: RefCell<Option<TextCanvas>> = const { RefCell::new(None) };
    static INSTALLED: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CanvasTextMetrics {
    pub(crate) advance: f32,
    pub(crate) left: f32,
    pub(crate) right: f32,
    pub(crate) ascent: f32,
    pub(crate) descent: f32,
}

struct TextCanvas {
    canvas: OffscreenCanvas,
    context: OffscreenCanvasRenderingContext2d,
}

impl TextCanvas {
    fn new() -> Result<Self> {
        let canvas = OffscreenCanvas::new(1, 1)
            .map_err(|error| anyhow!("creating text OffscreenCanvas: {error:?}"))?;
        let options = js_sys::Object::new();
        // Every rasterized glyph is read back for upload into GPUI's atlas.
        let assigned = js_sys::Reflect::set(
            &options,
            &JsValue::from_str("willReadFrequently"),
            &JsValue::TRUE,
        )
        .map_err(|error| anyhow!("setting Canvas readback option: {error:?}"))?;
        ensure!(assigned, "Canvas readback option could not be set");
        let context = canvas
            .get_context_with_context_options("2d", &options)
            .map_err(|error| anyhow!("getting OffscreenCanvas 2D context: {error:?}"))?
            .context("OffscreenCanvas 2D text rendering is unavailable")?
            .dyn_into::<OffscreenCanvasRenderingContext2d>()
            .map_err(|error| anyhow!("unexpected OffscreenCanvas 2D context: {error:?}"))?;
        Ok(Self { canvas, context })
    }

    fn configure(&self, css_font: &str) -> Result<()> {
        ensure!(!css_font.trim().is_empty(), "Canvas text font is empty");
        // An invalid CSS font assignment is ignored by Canvas. Reset first so
        // it cannot accidentally inherit the preceding request's font.
        self.context.set_font("10px sans-serif");
        self.context.set_font(css_font);
        self.context.set_text_align("left");
        self.context.set_text_baseline("alphabetic");
        // Modified by ibis inc.: the glyph's coverage is the alpha of black text. Skia picks its contrast and gamma table by the brightness
        // of the text's colour and thickens light text (the alpha of the same glyph summed 25 to 34 % higher in white than in black on
        // Windows' Chrome: Times New Roman 307,528 against 229,459, Consolas 339,187 against 272,489, Georgia 362,363 against 279,552),
        // so white made black text look bold. The colour is multiplied in by the shader.
        self.context.set_fill_style_str("black");
        // web-sys does not expose direction on the offscreen 2D context.
        let assigned = js_sys::Reflect::set(
            self.context.as_ref(),
            &JsValue::from_str("direction"),
            &JsValue::from_str("ltr"),
        )
        .map_err(|error| anyhow!("setting Canvas text direction: {error:?}"))?;
        ensure!(assigned, "Canvas text direction could not be set");
        Ok(())
    }
}

fn with_canvas<T>(operation: impl FnOnce(&mut TextCanvas) -> Result<T>) -> Result<T> {
    CANVAS.with(|canvas| {
        let mut canvas = canvas
            .try_borrow_mut()
            .context("Canvas text renderer was called reentrantly")?;
        if canvas.is_none() {
            *canvas = Some(TextCanvas::new()?);
        }
        operation(
            canvas
                .as_mut()
                .context("Canvas text renderer is unavailable")?,
        )
    })
}

pub(crate) fn measure(text: &str, css_font: &str) -> Result<CanvasTextMetrics> {
    with_canvas(|canvas| {
        canvas.configure(css_font)?;
        let metrics = canvas
            .context
            .measure_text(text)
            .map_err(|error| anyhow!("measuring Canvas text: {error:?}"))?;
        let metrics = CanvasTextMetrics {
            advance: metrics.width() as f32,
            left: -metrics.actual_bounding_box_left() as f32,
            right: metrics.actual_bounding_box_right() as f32,
            ascent: metrics.actual_bounding_box_ascent() as f32,
            descent: metrics.actual_bounding_box_descent() as f32,
        };
        ensure!(
            [
                metrics.advance,
                metrics.left,
                metrics.right,
                metrics.ascent,
                metrics.descent
            ]
            .into_iter()
            .all(f32::is_finite),
            "Canvas returned non-finite text metrics"
        );
        Ok(metrics)
    })
}

/// Whether the browser has a typeface named `family` installed (or aliases it).
///
/// A Canvas draws a name it does not know with the generic family that follows
/// it, so a name is known when a string is wider or narrower with it than
/// with each of the three generic families alone. Fonts that cannot be
/// told apart from all three of them do not exist.
pub(crate) fn family_installed(family: &str) -> bool {
    if let Some(known) = INSTALLED.with(|cache| cache.borrow().get(family).copied()) {
        return known;
    }
    let installed = (|| -> Result<bool> {
        const PROBE: &str = "mmmmmmmmmmlli0123456789ABCDEFxyzWjg";
        let quoted = format!("\"{}\"", family.replace(['\\', '"'], " "));
        for generic in ["monospace", "serif", "sans-serif"] {
            let alone = measure(PROBE, &format!("72px {generic}"))?.advance;
            let named = measure(PROBE, &format!("72px {quoted}, {generic}"))?.advance;
            if (alone - named).abs() > 0.01 {
                return Ok(true);
            }
        }
        Ok(false)
    })()
    .unwrap_or(false);
    INSTALLED.with(|cache| cache.borrow_mut().insert(family.to_owned(), installed));
    installed
}

pub(crate) fn rasterize(
    text: &str,
    css_font: &str,
    bounds: Bounds<DevicePixels>,
    subpixel_offset: (f32, f32),
    color: bool,
) -> Result<Vec<u8>> {
    ensure!(
        subpixel_offset.0.is_finite() && subpixel_offset.1.is_finite(),
        "Canvas text subpixel offset must be finite"
    );
    let width = u32::try_from(bounds.size.width.0)
        .context("Canvas text raster width must be nonnegative")?;
    let height = u32::try_from(bounds.size.height.0)
        .context("Canvas text raster height must be nonnegative")?;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    ensure!(
        width <= MAX_RASTER_DIMENSION && height <= MAX_RASTER_DIMENSION,
        "Canvas text raster exceeds maximum dimension {MAX_RASTER_DIMENSION}: {width}x{height}"
    );
    let pixel_count = usize::try_from(width)?
        .checked_mul(usize::try_from(height)?)
        .context("Canvas text raster pixel count overflow")?;
    ensure!(
        pixel_count <= MAX_RASTER_PIXELS,
        "Canvas text raster exceeds maximum pixel count {MAX_RASTER_PIXELS}: {width}x{height}"
    );
    let byte_count = pixel_count
        .checked_mul(4)
        .context("Canvas text raster byte count overflow")?;

    with_canvas(|canvas| {
        // Shrink before growing so intermediate canvas sizes obey the pixel cap.
        if height < canvas.canvas.height() {
            canvas.canvas.set_height(height);
        }
        if canvas.canvas.width() != width {
            canvas.canvas.set_width(width);
        }
        if canvas.canvas.height() != height {
            canvas.canvas.set_height(height);
        }
        canvas.configure(css_font)?;
        canvas
            .context
            .clear_rect(0.0, 0.0, f64::from(width), f64::from(height));
        canvas
            .context
            .fill_text(
                text,
                -f64::from(bounds.origin.x.0) + f64::from(subpixel_offset.0),
                -f64::from(bounds.origin.y.0) + f64::from(subpixel_offset.1),
            )
            .map_err(|error| anyhow!("drawing Canvas text: {error:?}"))?;
        let image = canvas
            .context
            .get_image_data(0.0, 0.0, f64::from(width), f64::from(height))
            .map_err(|error| anyhow!("reading Canvas text raster pixels: {error:?}"))?;
        let mut pixels = image.data().0;
        ensure!(
            pixels.len() == byte_count,
            "Canvas text raster returned {} bytes, expected {byte_count}",
            pixels.len()
        );
        if color {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            Ok(pixels)
        } else {
            let mut alpha = Vec::new();
            alpha
                .try_reserve_exact(pixel_count)
                .context("allocating Canvas text alpha mask")?;
            alpha.extend(pixels.chunks_exact(4).map(|pixel| pixel[3]));
            Ok(alpha)
        }
    })
}

/// Composite SVG `<text>` runs onto a premultiplied RGBA pixmap using the browser's OffscreenCanvas
/// so CJK / system glyphs absent from wasm32 bundled font files still render cleanly offline.
pub(crate) fn render_svg_fallback_texts(
    pixmap_rgba: &mut [u8],
    width: u32,
    height: u32,
    scale_x: f32,
    scale_y: f32,
    texts: &[SvgFallbackText],
) {
    if texts.is_empty()
        || width == 0
        || height == 0
        || width > MAX_SVG_FALLBACK_DIMENSION
        || height > MAX_SVG_FALLBACK_DIMENSION
    {
        return;
    }
    let Some(pixel_count) = (width as usize).checked_mul(height as usize) else {
        return;
    };
    if pixmap_rgba.len() != pixel_count * 4 {
        return;
    }

    // Keep the OffscreenCanvas within safe browser texture limits (e.g. 8192x2880 PDF export
    // renders text at 4096x1440 = ~350 ppi and composites cleanly onto the full pixmap).
    let dim_scale = (MAX_SVG_FALLBACK_CANVAS_DIM as f32 / width.max(height) as f32).min(1.0);
    let area_scale = if pixel_count > MAX_SVG_FALLBACK_PIXELS {
        (MAX_SVG_FALLBACK_PIXELS as f32 / pixel_count as f32).sqrt()
    } else {
        1.0
    };
    let down = dim_scale.min(area_scale);
    let cw = if down < 1.0 {
        ((width as f32 * down).round() as u32).clamp(1, width)
    } else {
        width
    };
    let ch = if down < 1.0 {
        ((height as f32 * down).round() as u32).clamp(1, height)
    } else {
        height
    };
    let eff_scale_x = scale_x * (cw as f32 / width as f32);
    let eff_scale_y = scale_y * (ch as f32 / height as f32);

    let rendered = SVG_TEXT_CANVAS.with(|slot| -> Result<Vec<u8>> {
        let mut slot = slot
            .try_borrow_mut()
            .context("SVG fallback text canvas reentrantly borrowed")?;
        if slot.is_none() {
            *slot = Some(TextCanvas::new()?);
        }
        let canvas = slot.as_mut().context("SVG fallback text canvas unavailable")?;
        if ch < canvas.canvas.height() {
            canvas.canvas.set_height(ch);
        }
        if canvas.canvas.width() != cw {
            canvas.canvas.set_width(cw);
        }
        if canvas.canvas.height() != ch {
            canvas.canvas.set_height(ch);
        }
        let ctx = &canvas.context;
        let _ = ctx.set_transform(1.0, 0.0, 0.0, 1.0, 0.0, 0.0);
        ctx.clear_rect(0.0, 0.0, f64::from(cw), f64::from(ch));

        for item in texts {
            ctx.save();
            let [sx, ky, kx, sy, tx, ty] = item.transform;
            let _ = ctx.set_transform(
                f64::from(eff_scale_x * sx),
                f64::from(eff_scale_y * ky),
                f64::from(eff_scale_x * kx),
                f64::from(eff_scale_y * sy),
                f64::from(eff_scale_x * tx),
                f64::from(eff_scale_y * ty),
            );
            let style = if item.italic { "italic " } else { "" };
            let css_font = format!(
                "{style}{} {:.2}px {}",
                item.font_weight,
                item.font_size.max(1.0),
                item.font_family
            );
            ctx.set_font("12px sans-serif");
            ctx.set_font(&css_font);
            let align = match item.anchor {
                SvgTextAnchor::Start => "left",
                SvgTextAnchor::Middle => "center",
                SvgTextAnchor::End => "right",
            };
            ctx.set_text_align(align);
            let baseline = match item.baseline {
                SvgDominantBaseline::Alphabetic => "alphabetic",
                SvgDominantBaseline::Middle => "middle",
                SvgDominantBaseline::Hanging => "hanging",
                SvgDominantBaseline::Ideographic => "ideographic",
            };
            ctx.set_text_baseline(baseline);
            let [r, g, b, a] = item.rgba;
            let alpha = f32::from(a) / 255.0;
            ctx.set_fill_style_str(&format!("rgba({r}, {g}, {b}, {alpha:.4})"));
            let _ = js_sys::Reflect::set(
                ctx.as_ref(),
                &JsValue::from_str("direction"),
                &JsValue::from_str("ltr"),
            );
            let _ = ctx.fill_text(&item.text, f64::from(item.x), f64::from(item.y));
            ctx.restore();
        }

        let image = ctx
            .get_image_data(0.0, 0.0, f64::from(cw), f64::from(ch))
            .map_err(|error| anyhow!("reading SVG fallback text pixels: {error:?}"))?;
        Ok(image.data().0)
    });

    let Ok(src) = rendered else {
        return;
    };
    let expected_src = (cw as usize) * (ch as usize) * 4;
    if src.len() != expected_src {
        return;
    }

    // Porter-Duff source-over: `src` is unpremultiplied RGBA from Canvas2D,
    // `pixmap_rgba` is premultiplied RGBA from tiny_skia::Pixmap.
    let blend = |dst: &mut [u8], s: &[u8]| {
        let sa = u32::from(s[3]);
        if sa == 0 {
            return;
        }
        let inv_a = 255 - sa;
        dst[0] = ((u32::from(s[0]) * sa + u32::from(dst[0]) * inv_a + 127) / 255).min(255) as u8;
        dst[1] = ((u32::from(s[1]) * sa + u32::from(dst[1]) * inv_a + 127) / 255).min(255) as u8;
        dst[2] = ((u32::from(s[2]) * sa + u32::from(dst[2]) * inv_a + 127) / 255).min(255) as u8;
        dst[3] = (sa + (u32::from(dst[3]) * inv_a + 127) / 255).min(255) as u8;
    };

    if cw == width && ch == height {
        for (dst, s) in pixmap_rgba.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            blend(dst, s);
        }
    } else {
        let w = width as usize;
        let h = height as usize;
        let cw_u = cw as usize;
        let ch_u = ch as usize;
        for dy in 0..h {
            let sy = (dy * ch_u) / h;
            let src_row = sy * cw_u * 4;
            let dst_row = dy * w * 4;
            for dx in 0..w {
                let sx = (dx * cw_u) / w;
                let s_off = src_row + sx * 4;
                let d_off = dst_row + dx * 4;
                blend(&mut pixmap_rgba[d_off..d_off + 4], &src[s_off..s_off + 4]);
            }
        }
    }
}
