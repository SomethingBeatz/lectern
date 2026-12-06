//! Keep a PDF's pictures: find where each image is drawn on a page, render the page,
//! and cut the picture out. Rendering (rather than decoding the image data) means every
//! image format, mask and colour space works, and what you see matches the PDF.
//!
//! Small images (icons, bullets), full-page backgrounds and images repeated in the same
//! place on many pages (logos in headers) are skipped. A page with no text at all (a scan)
//! is kept whole, so scanned PDFs still show something readable.

use std::collections::HashMap;

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps, InterpreterCache, InterpreterSettings,
    SoftMask, TransformExt, interpret_page,
};
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::{Affine, BezPath, Point, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::peniko::color::PremulRgba8;
use hayro::vello_cpu::Pixmap;
use hayro::{PixmapSettings, RenderCache, RenderSettings, render};

/// Pixels per PDF point: 2 = 144 dpi, sharp on high-resolution screens.
const SCALE: f64 = 2.0;
/// At most this many pictures per document.
const MAX_IMAGES: usize = 300;

pub struct PageImage {
    /// 1-based page number.
    pub page: usize,
    /// Top and bottom edge in PDF user space (y grows upwards), for placing it in the text.
    pub top: f64,
    pub bottom: f64,
    pub png: Vec<u8>,
}

/// Records where images are drawn, in device pixels.
#[derive(Default)]
struct ImageBoxes(Vec<Rect>);

impl<'a> Device<'a> for ImageBoxes {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph_run(&mut self, _: &GlyphRun<'_, 'a>, _: DrawProps<'a>, _: &DrawMode) {}
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        // The transform maps the image's own pixel grid onto the page.
        let px = Rect::new(0.0, 0.0, image.width() as f64, image.height() as f64);
        self.0.push(props.transform.transform_rect_bbox(px));
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// Extract the pictures of a PDF. `text_pages[i]` says whether page i+1 has any text.
pub fn extract(bytes: &[u8], text_pages: &[bool]) -> Vec<PageImage> {
    std::panic::catch_unwind(|| extract_inner(bytes, text_pages)).unwrap_or_default()
}

fn extract_inner(bytes: &[u8], text_pages: &[bool]) -> Vec<PageImage> {
    let Ok(pdf) = Pdf::new(bytes.to_vec()) else { return Vec::new() };
    let pages = pdf.pages();
    let cache = InterpreterCache::new();

    // 1. Where is each image drawn? (device pixels, plus the page -> pixel transform)
    struct Found {
        boxes: Vec<Rect>,
        to_px: Affine,
        size: (f64, f64),
    }
    let mut found = Vec::new();
    for page in pages.iter() {
        let (w, h) = page.render_dimensions();
        let (w, h) = (w as f64 * SCALE, h as f64 * SCALE);
        let to_px = Affine::scale(SCALE) * page.initial_transform(true).to_kurbo();
        let mut ctx = Context::new(to_px, Rect::new(0.0, 0.0, w, h), &cache, page.xref(), InterpreterSettings::default());
        let mut dev = ImageBoxes::default();
        interpret_page(page, &mut ctx, &mut dev);
        found.push(Found { boxes: dev.0, to_px, size: (w, h) });
    }

    // 2. Which boxes to keep.
    let key = |r: &Rect| (r.x0.round() as i64 / 4, r.y0.round() as i64 / 4, r.x1.round() as i64 / 4, r.y1.round() as i64 / 4);
    let mut repeats: HashMap<_, usize> = HashMap::new();
    for f in &found {
        let mut seen: Vec<_> = f.boxes.iter().map(key).collect();
        seen.sort();
        seen.dedup();
        for k in seen {
            *repeats.entry(k).or_default() += 1;
        }
    }
    let many_pages = (found.len() / 3).max(3);
    let mut keep: Vec<Vec<Rect>> = Vec::new();
    for (i, f) in found.iter().enumerate() {
        let (w, h) = f.size;
        let page_rect = Rect::new(0.0, 0.0, w, h);
        let has_text = text_pages.get(i).copied().unwrap_or(true);
        let mut boxes: Vec<Rect> = Vec::new();
        if !has_text {
            // A scanned page: keep the whole page.
            if !f.boxes.is_empty() {
                boxes.push(page_rect);
            }
        } else {
            for r in &f.boxes {
                let r = r.intersect(page_rect);
                let (bw, bh) = (r.width(), r.height());
                let small = bw < 48.0 * SCALE / 2.0 || bh < 48.0 * SCALE / 2.0;
                let background = bw * bh > 0.85 * w * h;
                let repeated = repeats.get(&key(&r)).copied().unwrap_or(0) >= many_pages;
                if small || background || repeated || r.is_zero_area() {
                    continue;
                }
                // Skip a box that's (almost) inside one we already have, e.g. an image and its mask.
                if boxes.iter().any(|b| b.inflate(4.0, 4.0).contains_rect(r)) {
                    continue;
                }
                boxes.retain(|b| !r.inflate(4.0, 4.0).contains_rect(*b));
                boxes.push(r);
            }
        }
        keep.push(boxes);
    }

    // 3. Render pages that have pictures and cut them out.
    let render_cache = RenderCache::new();
    let mut out = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        let boxes = &keep[i];
        if boxes.is_empty() || out.len() >= MAX_IMAGES {
            continue;
        }
        let settings = PixmapSettings { x_scale: SCALE as f32, y_scale: SCALE as f32, bg_color: WHITE };
        let pixmap = render(page, &render_cache, &InterpreterSettings::default(), &RenderSettings::default(), &settings);
        let from_px = found[i].to_px.inverse();
        let mut boxes = boxes.clone();
        boxes.sort_by(|a, b| a.y0.total_cmp(&b.y0).then(a.x0.total_cmp(&b.x0)));
        for r in boxes {
            let Some(png) = crop_png(&pixmap, r) else { continue };
            let top = (from_px * Point::new(r.x0, r.y0)).y.max((from_px * Point::new(r.x1, r.y0)).y);
            let bottom = (from_px * Point::new(r.x0, r.y1)).y.min((from_px * Point::new(r.x1, r.y1)).y);
            out.push(PageImage { page: i + 1, top, bottom, png });
            if out.len() >= MAX_IMAGES {
                break;
            }
        }
    }
    out
}

/// For each page: the transform from PDF user space to the rendered page (points, origin
/// top-left, crop box and rotation applied) and the rendered page size in points.
pub fn page_frames(bytes: &[u8]) -> Option<Vec<(Affine, f64, f64)>> {
    std::panic::catch_unwind(|| {
        let pdf = Pdf::new(bytes.to_vec()).ok()?;
        let frames = pdf
            .pages()
            .iter()
            .map(|page| {
                let (w, h) = page.render_dimensions();
                (page.initial_transform(true).to_kurbo(), w as f64, h as f64)
            })
            .collect();
        Some(frames)
    })
    .ok()
    .flatten()
}

/// Render one page (1-based) as PNG, `width` pixels wide.
pub fn render_page(bytes: &[u8], page: usize, width: f64) -> Option<Vec<u8>> {
    std::panic::catch_unwind(|| {
        let pdf = Pdf::new(bytes.to_vec()).ok()?;
        let pages = pdf.pages();
        let p = pages.get(page.checked_sub(1)?)?;
        let (w, _) = p.render_dimensions();
        let scale = (width / (w as f64).max(1.0)).clamp(0.25, 4.0) as f32;
        let settings = PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE };
        render(p, &RenderCache::new(), &InterpreterSettings::default(), &RenderSettings::default(), &settings).into_png().ok()
    })
    .ok()
    .flatten()
}

fn crop_png(src: &Pixmap, r: Rect) -> Option<Vec<u8>> {
    let x0 = r.x0.floor().max(0.0) as u16;
    let y0 = r.y0.floor().max(0.0) as u16;
    let x1 = (r.x1.ceil() as u16).min(src.width());
    let y1 = (r.y1.ceil() as u16).min(src.height());
    if x1 <= x0 + 2 || y1 <= y0 + 2 {
        return None;
    }
    let mut dst = Pixmap::new(x1 - x0, y1 - y0);
    for y in y0..y1 {
        for x in x0..x1 {
            let p: PremulRgba8 = src.sample(x, y);
            dst.set_pixel(x - x0, y - y0, p);
        }
    }
    dst.into_png().ok()
}
