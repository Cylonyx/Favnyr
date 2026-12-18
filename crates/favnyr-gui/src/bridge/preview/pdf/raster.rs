use super::{Page, Raster, Sharp};
use favnyr_core::thumbnail::PdfRegion;
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_syntax::{
    Pdf,
    object::{Dict, Stream},
    page::Page as PdfPage,
};
use hayro::kurbo::Affine;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use vello_common::pixmap::PixmapMut;
use vello_cpu::{
    RasterizerSettings, RenderContext, RenderSettings, Resources, TargetInit,
    color::palette::css::WHITE,
};

const MAX_BYTES: u64 = 64 * 1024 * 1024;

fn load(file: &Path, index: u32) -> Option<Pdf> {
    let file = std::fs::File::open(file).ok()?;
    if file.metadata().ok()?.len() > MAX_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_BYTES {
        return None;
    }
    let pdf = Pdf::new(bytes).ok()?;
    let page = pdf.pages().get(index as usize)?;
    // Preserve the platform renderer's annotations and transparency groups.
    if page.raw().contains_key(b"Annots") || page.raw().contains_key(b"Group") {
        return None;
    }
    // Forms may define their own transparency groups. Defer nested forms
    // to the platform too, so checking them never follows a resource cycle.
    let objects = &page.resources().x_objects;
    for key in objects.keys() {
        let object = objects.get::<Stream>(key)?;
        let dict = object.dict();
        if dict.contains_key(b"Group")
            || dict
                .get::<Dict>(b"Resources")
                .is_some_and(|r| r.contains_key(b"XObject"))
        {
            return None;
        }
    }
    let (w, h) = page.render_dimensions();
    if !w.is_finite() || !h.is_finite() || w <= 0. || h <= 0. {
        return None;
    }
    page.page_stream()?;
    Some(pdf)
}

pub(super) fn open(
    file: &Path,
    index: u32,
    edge: u32,
    sharpen: bool,
) -> Option<(Page, Option<u32>)> {
    std::panic::catch_unwind(|| {
        let pdf = Arc::new(load(file, index)?);
        let page = &pdf.pages()[index as usize];
        let (w, h) = page.render_dimensions();
        let scaled = |n: f32| ((n / w.max(h) * edge as f32).ceil() as u32).max(1);
        let size = (scaled(w), scaled(h));
        let sharp = if sharpen {
            let source = pdf.clone();
            spawn(move || full_page(&source, index, size))
        } else {
            None
        };
        let initial = draw(page, whole(size), 0)?;
        Some((Page { initial, sharp }, Some(pdf.pages().len() as u32)))
    })
    .ok()
    .flatten()
}

pub(super) fn reload(file: &Path, index: u32, initial: &Raster) -> Option<Sharp> {
    let file = file.to_owned();
    let size = (initial.width(), initial.height());
    spawn(move || full_page(&load(&file, index)?, index, size))
}

fn spawn(render: impl FnOnce() -> Option<Vec<Raster>> + Send + 'static) -> Option<Sharp> {
    thread::Builder::new()
        .name("favnyr-pdf-page".into())
        .spawn(move || {
            static ACTIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _slot = ACTIVE.try_lock().ok()?;
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(render))
                .ok()
                .flatten()
                .filter(|bands| !bands.is_empty())
                .map(super::pdf_detail::Pixels::Bands)
        })
        .ok()
}

fn full_page(pdf: &Pdf, index: u32, (w, h): (u32, u32)) -> Option<Vec<Raster>> {
    let page = &pdf.pages()[index as usize];
    let edge = w.max(h);
    let scale = |n: u32| ((n * 4096 + edge / 2) / edge).max(1);
    let size = (scale(w), scale(h));
    let workers = thread::available_parallelism().map_or(1, |n| n.get().min(8)) as u32;
    // Replaying a large embedded image for every strip would repeatedly decode it.
    if !page.resources().x_objects.is_empty() || workers == 1 || size.1 < workers {
        return Some(vec![draw(page, whole(size), workers as u16)?]);
    }
    thread::scope(|scope| {
        let jobs: Vec<_> = (0..workers)
            .map(|i| {
                let start = i * size.1 / workers;
                let end = (i + 1) * size.1 / workers;
                let band = PdfRegion {
                    y: start,
                    height: end - start,
                    ..whole(size)
                };
                scope.spawn(move || draw(page, band, 0))
            })
            .collect();
        jobs.into_iter()
            .map(|job| job.join().ok().flatten())
            .collect()
    })
}

fn whole((width, height): (u32, u32)) -> PdfRegion {
    PdfRegion {
        page_width: width,
        page_height: height,
        x: 0,
        y: 0,
        width,
        height,
    }
}

pub(crate) fn crop(file: &Path, index: u32, region: PdfRegion) -> Option<Raster> {
    std::panic::catch_unwind(|| {
        let pdf = load(file, index)?;
        draw(&pdf.pages()[index as usize], region, 0)
    })
    .ok()
    .flatten()
}

fn draw(page: &PdfPage<'_>, region: PdfRegion, threads: u16) -> Option<Raster> {
    let (w, h) = page.render_dimensions();
    let transform = Affine::translate((-f64::from(region.x), -f64::from(region.y)))
        * Affine::scale_non_uniform(
            f64::from(region.page_width) / f64::from(w),
            f64::from(region.page_height) / f64::from(h),
        )
        * page.initial_transform(true).to_kurbo();
    let width = region.width;
    let rows = region.height;
    let mut ctx = RenderContext::new_with(
        width as u16,
        rows as u16,
        RenderSettings {
            num_threads: threads,
            ..Default::default()
        },
    );
    let mut pixels = thread::scope(|scope| {
        let buffer = scope.spawn(move || Raster::new(width, rows));
        hayro::render_into(
            page,
            &hayro::RenderCache::new(),
            &Default::default(),
            &hayro::RenderSettings {
                // Each strip is drawn once. Caching glyph bitmaps duplicates work across strips.
                glyph_caching: region.height == region.page_height,
                ..Default::default()
            },
            &mut ctx,
            transform,
        );
        ctx.flush();
        buffer.join().ok()
    })?;
    let target = PixmapMut::new(ctx.width(), ctx.height(), pixels.make_mut_bytes())?;
    ctx.render_with(
        target,
        &mut Resources::default(),
        RasterizerSettings {
            target_init: TargetInit::Clear(WHITE),
            ..Default::default()
        },
    );
    Some(pixels)
}
