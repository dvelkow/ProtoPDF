//! Background rendering: a small pool of threads sharing one parsed PDF that
//! turn pages into bitmaps and extract page text. The UI replaces the wanted-job
//! list whenever it changes, so work that scrolled out of view is dropped without
//! ever being started.

use crate::info::{self, DocInfo};
use crate::pdf_bytes::PdfBytes;
use crate::text::{PageText, TGlyph};
use eframe::egui::ColorImage;
use hayro::hayro_interpret::font::{FontData, FontQuery, Glyph, GlyphRun, StandardFont};
use hayro::hayro_interpret::hayro_cmap::BfString;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, SoftMask, interpret_page,
};
use hayro::hayro_syntax::page::Page;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::kurbo::{Affine, BezPath, Point, Rect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    /// Render a main document page at this pixel width.
    Page(u32),
    /// Render a sidebar/overview preview thumbnail at this pixel width.
    Thumb(u32),
    Text,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Job {
    pub page: usize,
    pub kind: Kind,
}

/// Optional hint used to pre-render the first page right after the file opens,
/// even before the UI finishes creating its window.
#[derive(Clone, Copy)]
pub struct Speculative {
    pub page: usize,
    pub view_w: f32,
    pub ppp: f32,
    pub thumb_px: Option<u32>,
}

pub enum OpenError {
    NeedPassword,
    Invalid,
    Io(String),
}

pub enum Out {
    /// File bytes and page sizes in points, as displayed (rotation applied).
    Opened { bytes: PdfBytes, sizes: Vec<(f32, f32)> },
    /// Links, contents, comments, form fields and signature flag, read directly
    /// from the opened `Pdf` without a second parse.
    Info { info: DocInfo, has_signatures: bool },
    Failed(OpenError, Option<PdfBytes>),
    PageImage { page: usize, width: u32, image: ColorImage },
    ThumbImage { page: usize, width: u32, image: ColorImage },
    Text { page: usize, text: PageText },
}

#[derive(Default)]
struct State {
    jobs: Vec<Job>,
    running: Vec<Job>,
    ui_submitted: bool,
    closed: bool,
}

type WakeFn = Box<dyn Fn() + Send + Sync>;

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    wake: Mutex<Option<WakeFn>>,
}

impl Shared {
    fn wake(&self) {
        if let Ok(guard) = self.wake.lock() {
            if let Some(f) = guard.as_ref() {
                f();
            }
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    pub rx: Receiver<Out>,
}

impl Pool {
    /// Open from already-loaded bytes (edits, undo/redo, password retry).
    pub fn new(
        bytes: PdfBytes,
        password: String,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Self {
        Self::spawn(Source::Bytes(bytes), password, Some(Box::new(wake)), None)
    }

    /// Read from disk and parse on a background thread. Can be called before
    /// the window is created; attach the UI wake callback later with `set_wake`.
    pub fn open_path(
        path: PathBuf,
        wake: Option<WakeFn>,
        speculative: Option<Speculative>,
    ) -> Self {
        Self::spawn(Source::Path(path), String::new(), wake, speculative)
    }

    pub fn set_wake(&self, wake: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut guard) = self.shared.wake.lock() {
            *guard = Some(Box::new(wake));
        }
        self.shared.wake();
    }

    fn spawn(
        source: Source,
        password: String,
        wake: Option<WakeFn>,
        speculative: Option<Speculative>,
    ) -> Self {
        let shared = Arc::new(Shared {
            state: Mutex::new(State::default()),
            cv: Condvar::new(),
            wake: Mutex::new(wake),
        });
        let (tx, rx) = channel();
        let shared_bg = shared.clone();
        let _ = std::thread::Builder::new()
            .name("render-0".into())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || opener(source, &password, shared_bg, tx, speculative));
        Self { shared, rx }
    }

    /// Replace the queue. Jobs are taken from the front, so order is priority.
    pub fn set_jobs(&self, mut jobs: Vec<Job>) {
        let mut st = self.shared.state.lock().unwrap();
        st.ui_submitted = true;
        jobs.retain(|j| !st.running.contains(j));
        if st.jobs == jobs {
            return;
        }
        let n = jobs.len();
        st.jobs = jobs;
        drop(st);
        if n == 1 {
            self.shared.cv.notify_one();
        } else if n > 1 {
            self.shared.cv.notify_all();
        }
    }

    pub fn busy(&self) -> bool {
        let st = self.shared.state.lock().unwrap();
        !st.jobs.is_empty() || !st.running.is_empty()
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.state.lock().unwrap().closed = true;
        self.shared.cv.notify_all();
    }
}

enum Source {
    Path(PathBuf),
    Bytes(PdfBytes),
}

pub fn open_pdf(bytes: &PdfBytes, password: &str) -> Result<Pdf, OpenError> {
    Pdf::new_with_password(bytes.to_pdf_data(), password).map_err(|e| match e {
        LoadPdfError::Decryption(_) => OpenError::NeedPassword,
        LoadPdfError::Invalid => OpenError::Invalid,
    })
}

/// Quantize a requested page pixel width slightly so 1-2px layout jitter does not
/// throw away cached bitmaps.
pub fn quantize_page_width(w: f32) -> u32 {
    ((w / 4.0).round() * 4.0).max(16.0) as u32
}

fn opener(
    source: Source,
    password: &str,
    shared: Arc<Shared>,
    tx: Sender<Out>,
    speculative: Option<Speculative>,
) {
    let bytes = match source {
        Source::Bytes(b) => b,
        Source::Path(p) => match PdfBytes::open_file(&p) {
            Ok(data) => data,
            Err(e) => {
                let _ = tx.send(Out::Failed(OpenError::Io(format!("Cannot open {}\n{e}", p.display())), None));
                shared.wake();
                return;
            }
        },
    };
    if shared.state.lock().unwrap().closed {
        return;
    }

    let pdf = match catch_unwind(AssertUnwindSafe(|| open_pdf(&bytes, password))) {
        Ok(Ok(pdf)) => Arc::new(pdf),
        Ok(Err(e)) => {
            let _ = tx.send(Out::Failed(e, Some(bytes)));
            shared.wake();
            return;
        }
        Err(_) => {
            let _ = tx.send(Out::Failed(OpenError::Invalid, None));
            shared.wake();
            return;
        }
    };

    let sizes: Vec<(f32, f32)> = pdf.pages().iter().map(|p| p.render_dimensions()).collect();
    let page_count = sizes.len();

    // Seed speculative jobs before telling the UI, so worker threads start
    // rendering page 0 immediately while the window finishes initializing.
    if let Some(spec) = speculative {
        if page_count > 0 {
            let mut st = shared.state.lock().unwrap();
            if !st.ui_submitted && st.jobs.is_empty() && !st.closed {
                let target = spec.page.min(page_count - 1);
                let max_w = sizes.iter().map(|s| s.0).fold(1.0f32, f32::max);
                let avail_w = (spec.view_w - 2.0 * 18.0 - 16.0).max(50.0);
                let pt_to_px = 96.0 / 72.0;
                let zoom = (avail_w / (max_w * pt_to_px)).clamp(0.1, 6.0).min(1.25);
                let ppt = zoom * pt_to_px;
                let (pw, ph) = sizes[target];
                let (w, h) = (pw * ppt * spec.ppp, ph * ppt * spec.ppp);
                let s = (8192.0 / w.max(h).max(1.0)).min(1.0);
                let want = quantize_page_width(w * s);
                st.jobs.push(Job { page: target, kind: Kind::Page(want) });
                if let Some(tpx) = spec.thumb_px {
                    for p in target..(target + 3).min(page_count) {
                        st.jobs.push(Job { page: p, kind: Kind::Thumb(tpx) });
                    }
                }
            }
        }
    }

    if tx.send(Out::Opened { bytes, sizes }).is_err() {
        return;
    }
    shared.wake();

    // Extract links, outlines, notes, forms and signature flag directly from
    // the already-parsed zero-parse Pdf (milliseconds, ~0 extra RAM).
    {
        let pdf_info = pdf.clone();
        let tx_info = tx.clone();
        let shared_info = shared.clone();
        let _ = std::thread::Builder::new().name("pdf-info".into()).spawn(move || {
            let (info, has_signatures) = catch_unwind(AssertUnwindSafe(|| info::extract_from_pdf(&pdf_info)))
                .unwrap_or_else(|_| (DocInfo::default(), false));
            if !shared_info.state.lock().unwrap().closed {
                let _ = tx_info.send(Out::Info { info, has_signatures });
                shared_info.wake();
            }
        });
    }

    let max_threads = std::thread::available_parallelism()
        .map(|n| n.get().saturating_sub(1))
        .unwrap_or(2)
        .clamp(2, 4);
    // Avoid spawning idle threads for tiny 1-page PDFs.
    let threads = max_threads.min(page_count.saturating_add(1).max(1));

    for i in 1..threads {
        let pdf = pdf.clone();
        let shared = shared.clone();
        let tx = tx.clone();
        let _ = std::thread::Builder::new()
            .name(format!("render-{i}"))
            .stack_size(16 * 1024 * 1024)
            .spawn(move || worker_loop(pdf, shared, tx));
    }

    worker_loop(pdf, shared, tx);
}

fn worker_loop(pdf: Arc<Pdf>, shared: Arc<Shared>, tx: Sender<Out>) {
    let pages = pdf.pages();
    let settings = interpreter_settings();
    let mut cache = RenderCache::new();
    let mut done = 0usize;

    loop {
        let job = {
            let mut st = shared.state.lock().unwrap();
            loop {
                if st.closed {
                    return;
                }
                if !st.jobs.is_empty() {
                    let job = st.jobs.remove(0);
                    st.running.push(job);
                    break job;
                }
                st = shared.cv.wait(st).unwrap();
            }
        };

        let out = pages.get(job.page).and_then(|page| {
            let res = catch_unwind(AssertUnwindSafe(|| match job.kind {
                Kind::Page(width) => {
                    let image = render_color_image(page, &cache, &settings, width, 8192, true);
                    Out::PageImage { page: job.page, width, image }
                }
                Kind::Thumb(width) => {
                    let image = render_color_image(page, &cache, &settings, width, 2048, false);
                    Out::ThumbImage { page: job.page, width, image }
                }
                Kind::Text => Out::Text { page: job.page, text: page_text(page, &settings) },
            }));
            res.ok()
        });

        // The glyph and object caches only grow (including decoded catalog images),
        // and a panic can leave them half-updated, so start fresh regularly.
        done += 1;
        if out.is_none() || done % 12 == 0 {
            cache = RenderCache::new();
        }

        let out = out.unwrap_or_else(|| match job.kind {
            // A page that cannot be drawn shows as blank instead of retrying forever.
            Kind::Page(width) => Out::PageImage {
                page: job.page,
                width,
                image: ColorImage::from_rgba_premultiplied([1, 1], &[255, 255, 255, 255]),
            },
            Kind::Thumb(width) => Out::ThumbImage {
                page: job.page,
                width,
                image: ColorImage::from_rgba_premultiplied([1, 1], &[255, 255, 255, 255]),
            },
            Kind::Text => Out::Text { page: job.page, text: PageText::default() },
        });

        {
            let mut st = shared.state.lock().unwrap();
            st.running.retain(|j| *j != job);
            if st.closed {
                return;
            }
        }
        if tx.send(out).is_err() {
            return;
        }
        shared.wake();
    }
}

/// Open a PDF and render one of its pages, for small one-off images.
pub fn render_one(bytes: PdfBytes, password: &str, index: usize, width: u32, max_side: u32) -> Option<(usize, usize, Vec<u8>)> {
    let pdf = open_pdf(&bytes, password).ok()?;
    let pages = pdf.pages();
    let page = pages.get(index)?;
    let cache = RenderCache::new();
    let settings = interpreter_settings();
    catch_unwind(AssertUnwindSafe(|| render_page(page, &cache, &settings, width, max_side))).ok()
}

fn page_scale(page: &Page<'_>, width: u32, max_side: u32) -> f32 {
    let (pw, ph) = page.render_dimensions();
    let mut scale = width as f32 / pw.max(1.0);
    let longest = (pw.max(ph) * scale).max(1.0);
    if longest > max_side as f32 {
        scale *= max_side as f32 / longest;
    }
    // Round up a hair so the bitmap is not one pixel short of the request.
    scale * 1.0005
}

/// Render a page directly into an egui `ColorImage` on a worker thread so the
/// UI thread does zero pixel copying.
pub fn render_color_image<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    width: u32,
    max_side: u32,
    hinting: bool,
) -> ColorImage {
    let scale = page_scale(page, width, max_side);
    let rsettings = RenderSettings { hinting, ..Default::default() };
    let pix = hayro::render(
        page,
        cache,
        settings,
        &rsettings,
        &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
    );
    let (w, h) = (pix.width() as usize, pix.height() as usize);
    ColorImage::from_rgba_premultiplied([w, h], pix.data_as_u8_slice())
}

/// Render a page `width` pixels wide (capped so neither side exceeds `max_side`).
/// Returns width, height and opaque RGBA pixels.
pub fn render_page<'a>(
    page: &'a Page<'a>,
    cache: &RenderCache<'a>,
    settings: &InterpreterSettings,
    width: u32,
    max_side: u32,
) -> (usize, usize, Vec<u8>) {
    let scale = page_scale(page, width, max_side);
    let pix = hayro::render(
        page,
        cache,
        settings,
        &RenderSettings::default(),
        &PixmapSettings { x_scale: scale, y_scale: scale, bg_color: WHITE },
    );
    let (w, h) = (pix.width() as usize, pix.height() as usize);
    (w, h, pix.data_as_u8_slice().to_vec())
}

pub fn page_text<'a>(page: &'a Page<'a>, settings: &InterpreterSettings) -> PageText {
    let (w, h) = page.render_dimensions();
    let transform = page.initial_transform(true).to_kurbo();
    let cache = InterpreterCache::new();
    let mut ctx = Context::new(
        transform,
        Rect::new(0.0, 0.0, w as f64, h as f64),
        &cache,
        page.xref(),
        settings.clone(),
    );
    let mut dev = TextDevice { glyphs: Vec::new() };
    interpret_page(page, &mut ctx, &mut dev);
    PageText::build(dev.glyphs)
}

struct TextDevice {
    glyphs: Vec<TGlyph>,
}

impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for g in run.glyphs() {
            let Glyph::Outline(outline) = &**g else { continue };
            let Some(u) = g.as_unicode() else { continue };
            let s = match u {
                BfString::Char(c) => c.to_string(),
                BfString::String(s) => s,
            };
            if s.is_empty() || s.chars().all(|c| c.is_control()) {
                continue;
            }
            let adv = outline.advance_width().filter(|a| *a > 0.0).unwrap_or(500.0) as f64;
            let t: Affine = props.transform * g.transform();
            // Glyph space is 1000 units per em, y up: cover descender to ascender.
            let pts = [
                t * Point::new(0.0, -220.0),
                t * Point::new(adv, -220.0),
                t * Point::new(0.0, 780.0),
                t * Point::new(adv, 780.0),
            ];
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for p in pts {
                x0 = x0.min(p.x);
                y0 = y0.min(p.y);
                x1 = x1.max(p.x);
                y1 = y1.max(p.y);
            }
            if !(x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite()) {
                continue;
            }
            self.glyphs.push(TGlyph {
                s,
                x0: x0 as f32,
                y0: y0 as f32,
                x1: x1 as f32,
                y1: y1 as f32,
            });
        }
    }
}

/// Fonts that a PDF names but does not embed are taken from the system (Arial,
/// Times New Roman and Courier New on Windows, the Liberation fonts on Linux), so
/// that Cyrillic text in such files shows correctly. The built-in fonts are the fallback.
pub fn interpreter_settings() -> InterpreterSettings {
    InterpreterSettings {
        font_resolver: Arc::new(|query| match query {
            FontQuery::Standard(s) => system_font(s).or_else(|| Some(s.get_font_data())),
            FontQuery::Fallback(f) => {
                let s = f.pick_standard_font();
                system_font(&s).or_else(|| Some(s.get_font_data()))
            }
        }),
        ..Default::default()
    }
}

fn system_font(font: &StandardFont) -> Option<(FontData, u32)> {
    // Windows names first, then fonts with the same widths found on Linux.
    let files: &'static [&'static str] = match font {
        StandardFont::Helvetica => &["arial.ttf", "LiberationSans-Regular.ttf", "Arimo-Regular.ttf"],
        StandardFont::HelveticaBold => &["arialbd.ttf", "LiberationSans-Bold.ttf", "Arimo-Bold.ttf"],
        StandardFont::HelveticaOblique => &["ariali.ttf", "LiberationSans-Italic.ttf", "Arimo-Italic.ttf"],
        StandardFont::HelveticaBoldOblique => &["arialbi.ttf", "LiberationSans-BoldItalic.ttf", "Arimo-BoldItalic.ttf"],
        StandardFont::Courier => &["cour.ttf", "LiberationMono-Regular.ttf", "Cousine-Regular.ttf"],
        StandardFont::CourierBold => &["courbd.ttf", "LiberationMono-Bold.ttf", "Cousine-Bold.ttf"],
        StandardFont::CourierOblique => &["couri.ttf", "LiberationMono-Italic.ttf", "Cousine-Italic.ttf"],
        StandardFont::CourierBoldOblique => &["courbi.ttf", "LiberationMono-BoldItalic.ttf", "Cousine-BoldItalic.ttf"],
        StandardFont::TimesRoman => &["times.ttf", "LiberationSerif-Regular.ttf", "Tinos-Regular.ttf"],
        StandardFont::TimesBold => &["timesbd.ttf", "LiberationSerif-Bold.ttf", "Tinos-Bold.ttf"],
        StandardFont::TimesItalic => &["timesi.ttf", "LiberationSerif-Italic.ttf", "Tinos-Italic.ttf"],
        StandardFont::TimesBoldItalic => &["timesbi.ttf", "LiberationSerif-BoldItalic.ttf", "Tinos-BoldItalic.ttf"],
        StandardFont::ZapfDingBats | StandardFont::Symbol => return None,
    };
    static FONTS: OnceLock<Mutex<HashMap<&'static str, Option<Arc<Vec<u8>>>>>> = OnceLock::new();
    let mut map = FONTS.get_or_init(Default::default).lock().ok()?;
    let data = map.entry(files[0]).or_insert_with(|| crate::fonts::find(files).map(Arc::new)).clone()?;
    Some((data, 0))
}
