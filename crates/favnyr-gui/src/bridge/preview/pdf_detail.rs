use super::*;
use crate::PdfRegion;
use favnyr_core::thumbnail::PdfRegion as RenderRegion;
#[cfg(any(not(windows), test))]
use slint::SharedPixelBuffer;

#[derive(Default)]
pub(super) struct Renders {
    running: RefCell<HashSet<TabId>>,
    deliveries: Arc<Mutex<Vec<Detail>>>,
}

pub(super) struct Pending {
    region: PdfRegion,
    sharp: Option<pdf::Sharp>,
}

pub(super) enum Pixels {
    Rgba(pdf::Raster),
    #[cfg(not(windows))]
    Rgb(SharedPixelBuffer<slint::Rgb8Pixel>),
    Bands(Vec<pdf::Raster>),
}

struct Detail {
    tab: TabId,
    revision: u64,
    region: PdfRegion,
    pixels: Option<Pixels>,
}

pub(super) fn request(
    window: &MainWindow,
    state: &State,
    job: &Job,
    file: i32,
    page: i32,
    region: PdfRegion,
) -> bool {
    if file != file_id(&job.file) || page != job.page as i32 || !valid(&region) {
        return false;
    }
    let show_status = {
        let mut shown = state.shown.borrow_mut();
        let Some(shown) = shown.get_mut(&job.tab).filter(|shown| {
            shown.view.document
                && !shown.view.busy
                && !shown.view.preloading_page
                && shown.file == job.file
                && shown.page == job.page
        }) else {
            return false;
        };
        shown.pending_detail = Some(Pending {
            region,
            sharp: None,
        });
        !std::mem::replace(&mut shown.view.rendering_detail, true)
    };
    start(window, state, job.tab);
    show_status
}

fn valid(region: &PdfRegion) -> bool {
    region.x >= 0
        && region.y >= 0
        && (1..=4096).contains(&region.width)
        && (1..=4096).contains(&region.height)
        && (1..=65_536).contains(&region.page_width)
        && (1..=65_536).contains(&region.page_height)
        && region.x <= region.page_width - region.width
        && region.y <= region.page_height - region.height
}

// A cached full page and a fresh render use the same detail delivery path.
pub(super) fn preload(shown: &mut Shown, sharp: Option<pdf::Sharp>) {
    let size = shown.view.image.size();
    let edge = size.width.max(size.height);
    if edge == 0 || edge >= 4096 {
        return;
    }
    shown.pending_detail = Some(Pending {
        sharp,
        region: full_region(size.width, size.height),
    });
    shown.view.preloading_page = true;
}

pub(super) fn full_region(width: u32, height: u32) -> PdfRegion {
    let edge = width.max(height);
    let scale = |n: u32| ((n * 4096 + edge / 2) / edge).max(1) as i32;
    let width = scale(width);
    let height = scale(height);
    PdfRegion {
        page_width: width,
        page_height: height,
        width,
        height,
        ..Default::default()
    }
}

pub(super) fn start(window: &MainWindow, state: &State, tab: TabId) {
    // A new file or page can render immediately while old detail finishes.
    if state.pdf_detail.running.borrow().contains(&tab) {
        return;
    }
    #[cfg(not(windows))]
    let office_pdf;
    let (file, page, revision, Pending { region, sharp }) = {
        let mut shown = state.shown.borrow_mut();
        let Some(shown) = shown.get_mut(&tab) else {
            return;
        };
        let Some(pending) = shown.pending_detail.take() else {
            return;
        };
        #[cfg(not(windows))]
        {
            office_pdf = shown.office_pdf.clone();
        }
        (shown.file.clone(), shown.page, shown.revision, pending)
    };
    let deliveries = state.pdf_detail.deliveries.clone();
    let weak = window.as_weak();
    let spawned = std::thread::Builder::new()
        .name("favnyr-pdf-detail".into())
        .spawn(move || {
            #[cfg(not(windows))]
            let file = office_pdf.as_ref().map_or(file, |pdf| pdf.path());
            let pixels = sharp
                .and_then(|task| task.join().ok().flatten())
                .or_else(|| {
                    let file = resolve_preview_file(&file).ok()?;
                    render(&file, page, &region)
                });
            if let Ok(mut queue) = deliveries.lock() {
                queue.push(Detail {
                    tab,
                    revision,
                    region,
                    pixels,
                });
            }
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(window) = weak.upgrade() {
                    window.invoke_preview_ready();
                }
            });
        });
    match spawned {
        Ok(_) => {
            state.pdf_detail.running.borrow_mut().insert(tab);
        }
        Err(error) => {
            if let Some(shown) = state.shown.borrow_mut().get_mut(&tab) {
                shown.view.preloading_page = false;
                shown.view.rendering_detail = false;
            }
            error!(%error, "PDF detail worker could not start");
        }
    }
}

pub(super) fn render(file: &Path, page: u32, region: &PdfRegion) -> Option<Pixels> {
    let region = RenderRegion {
        page_width: region.page_width as u32,
        page_height: region.page_height as u32,
        x: region.x as u32,
        y: region.y as u32,
        width: region.width as u32,
        height: region.height as u32,
    };
    if let Some(image) = pdf::crop(file, page, region) {
        return Some(Pixels::Rgba(image));
    }
    #[cfg(windows)]
    {
        let pixels = crate::winthumb::pdf_region(file, page, region)?;
        Some(Pixels::Rgba(pdf::Raster::clone_from_slice(
            &pixels.rgba,
            pixels.width,
            pixels.height,
        )))
    }
    #[cfg(not(windows))]
    {
        let pixels = thumbnail::pdf_region_rgb(file, page, region)?;
        Some(Pixels::Rgb(SharedPixelBuffer::clone_from_slice(
            pixels.as_raw(),
            region.width,
            region.height,
        )))
    }
}

pub(super) fn apply_deliveries(window: &MainWindow, state: &AppState) {
    let previews = &state.preview;
    let Ok(mut deliveries) = previews.pdf_detail.deliveries.lock() else {
        return;
    };
    let ready = std::mem::take(&mut *deliveries);
    drop(deliveries);

    for detail in ready {
        previews.pdf_detail.running.borrow_mut().remove(&detail.tab);
        let applied = apply_detail(previews, &detail);
        let finished = previews
            .shown
            .borrow_mut()
            .get_mut(&detail.tab)
            .is_some_and(|shown| {
                shown.revision == detail.revision
                    && shown.pending_detail.is_none()
                    && std::mem::replace(&mut shown.view.rendering_detail, false)
            });
        if applied || finished {
            publish_view(window, state, detail.tab);
        }
        start(window, previews, detail.tab);
    }
}

// Compare fractions of the page without rounding at the crop edges.
fn covers(outer: &PdfRegion, inner: &PdfRegion) -> bool {
    let before = |a: i32, a_size: i32, b: i32, b_size: i32| {
        i64::from(a) * i64::from(b_size) <= i64::from(b) * i64::from(a_size)
    };
    before(outer.x, outer.page_width, inner.x, inner.page_width)
        && before(outer.y, outer.page_height, inner.y, inner.page_height)
        && before(
            inner.x + inner.width,
            inner.page_width,
            outer.x + outer.width,
            outer.page_width,
        )
        && before(
            inner.y + inner.height,
            inner.page_height,
            outer.y + outer.height,
            outer.page_height,
        )
}

impl Pixels {
    fn image(&self) -> Option<Image> {
        match self {
            Self::Rgba(pixels) => Some(Image::from_rgba8(pixels.clone())),
            #[cfg(not(windows))]
            Self::Rgb(pixels) => Some(Image::from_rgb8(pixels.clone())),
            Self::Bands(_) => None,
        }
    }
}

fn apply_detail(state: &State, detail: &Detail) -> bool {
    let mut shown = state.shown.borrow_mut();
    let Some(shown) = shown.get_mut(&detail.tab).filter(|shown| {
        shown.revision == detail.revision && !shown.view.busy && shown.view.document
    }) else {
        return false;
    };
    if std::mem::take(&mut shown.view.preloading_page) {
        match &detail.pixels {
            Some(Pixels::Bands(bands)) => {
                shown.view.page_raster_width = bands[0].width() as i32;
                shown.view.page_raster_height = bands.iter().map(|band| band.height() as i32).sum();
                let images = bands
                    .iter()
                    .cloned()
                    .map(Image::from_rgba8_premultiplied)
                    .collect::<Vec<_>>();
                shown.view.page_bands = std::rc::Rc::new(slint::VecModel::from(images)).into();
            }
            Some(bitmap) => shown.view.page_image = bitmap.image().unwrap_or_default(),
            None => {}
        }
        if detail.pixels.is_some() {
            state.pdf_cache.visible_ready(detail.revision);
        }
        // Publish even on failure so the viewport renderer can take over.
        return true;
    }
    let Some(image) = detail.pixels.as_ref().and_then(Pixels::image) else {
        return false;
    };
    if let Some(pending) = &shown.pending_detail {
        if pending.region == detail.region {
            shown.pending_detail = None;
        } else {
            // During a long zoom, show intermediate improvements without
            // dropping the latest request or replacing a sharper crop.
            let edge = |r: &PdfRegion| r.page_width.max(r.page_height);
            if edge(&detail.region) <= edge(&shown.view.detail_region)
                || !covers(&detail.region, &pending.region)
            {
                return false;
            }
        }
    }
    shown.view.detail_region = detail.region.clone();
    shown.view.detail_image = image;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_page_is_preloaded_once_and_failure_unblocks_detail() {
        crate::test_support::run(|| {
            let state = State::default();
            let tab = TabId::new();
            let mut shown = Shown {
                file: "plan.pdf".into(),
                page: 0,
                view: PreviewView {
                    document: true,
                    image: Image::from_rgba8(SharedPixelBuffer::new(768, 480)),
                    ..Default::default()
                },
                info: SharedString::new(),
                content_of: None,
                revision: 1,
                #[cfg(not(windows))]
                office_pdf: None,
                pending_detail: None,
            };
            preload(&mut shown, None);
            assert!(shown.view.preloading_page);
            let region = shown.pending_detail.take().unwrap().region;
            assert!(valid(&region));
            assert_eq!((region.width, region.height), (4096, 2560));
            assert_eq!((region.page_width, region.page_height), (4096, 2560));
            state.shown.borrow_mut().insert(tab, shown);
            let mut detail = Detail {
                tab,
                revision: 0,
                region,
                pixels: None,
            };
            assert!(!apply_detail(&state, &detail));
            assert!(state.shown.borrow()[&tab].view.preloading_page);
            detail.revision = 1;
            assert!(apply_detail(&state, &detail));
            assert!(!state.shown.borrow()[&tab].view.preloading_page);
        });
    }

    #[test]
    fn sharp_bands_only_replace_the_matching_preview() {
        use slint::Model;
        crate::test_support::run(|| {
            let state = State::default();
            let tab = TabId::new();
            state.shown.borrow_mut().insert(
                tab,
                Shown {
                    file: "plan.pdf".into(),
                    page: 0,
                    view: PreviewView {
                        document: true,
                        preloading_page: true,
                        ..Default::default()
                    },
                    info: SharedString::new(),
                    content_of: None,
                    revision: 2,
                    #[cfg(not(windows))]
                    office_pdf: None,
                    pending_detail: None,
                },
            );
            let mut detail = Detail {
                tab,
                revision: 1,
                region: Default::default(),
                pixels: Some(Pixels::Bands(vec![
                    pdf::Raster::new(10, 3),
                    pdf::Raster::new(10, 4),
                ])),
            };
            assert!(!apply_detail(&state, &detail));
            assert_eq!(state.shown.borrow()[&tab].view.page_bands.row_count(), 0);
            detail.revision = 2;
            assert!(apply_detail(&state, &detail));
            let shown = state.shown.borrow();
            let view = &shown[&tab].view;
            assert!(!view.preloading_page);
            assert_eq!((view.page_raster_width, view.page_raster_height), (10, 7));
            assert_eq!(view.page_bands.row_count(), 2);
            assert_eq!(view.page_bands.row_data(0).unwrap().size().height, 3);
            assert_eq!(view.page_bands.row_data(1).unwrap().size().height, 4);
        });
    }

    #[test]
    fn detail_for_an_old_page_or_viewport_cannot_replace_the_current_crop() {
        crate::test_support::run(|| {
            let state = State::default();
            let tab = TabId::new();
            let file = PathBuf::from("drawing.pdf");
            let region = PdfRegion {
                page_width: 8000,
                page_height: 6000,
                x: 2500,
                y: 3000,
                width: 1,
                height: 1,
            };
            let newer_region = PdfRegion { x: 3500, ..region };
            state.shown.borrow_mut().insert(
                tab,
                Shown {
                    file: file.clone(),
                    page: 1,
                    view: PreviewView {
                        state: 1,
                        document: true,
                        page: 1,
                        ..Default::default()
                    },
                    info: SharedString::new(),
                    content_of: Some((file, 1)),
                    revision: 2,
                    #[cfg(not(windows))]
                    office_pdf: None,
                    pending_detail: Some(Pending {
                        region: newer_region.clone(),
                        sharp: None,
                    }),
                },
            );
            let mut detail = Detail {
                tab,
                revision: 1,
                region: newer_region.clone(),
                pixels: Some(Pixels::Rgba(SharedPixelBuffer::new(1, 1))),
            };
            assert!(!apply_detail(&state, &detail));
            detail.revision = 2;
            detail.region = region;
            assert!(!apply_detail(&state, &detail));
            // A lower zoom covers the same location in page coordinates.
            detail.region = PdfRegion {
                page_width: 4000,
                page_height: 3000,
                x: 1750,
                y: 1500,
                width: 1,
                height: 1,
            };
            assert!(apply_detail(&state, &detail));
            assert_eq!(
                state.shown.borrow()[&tab]
                    .pending_detail
                    .as_ref()
                    .map(|pending| &pending.region),
                Some(&newer_region)
            );
            assert!(!apply_detail(&state, &detail));
            detail.region = newer_region.clone();
            assert!(apply_detail(&state, &detail));
            let shown = state.shown.borrow();
            let view = &shown[&tab].view;
            assert_eq!(view.page, 1);
            assert_eq!(view.detail_region, newer_region);
            let size = view.detail_image.size();
            assert_eq!((size.width, size.height), (1, 1));
        });
    }
}
