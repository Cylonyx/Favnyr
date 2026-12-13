use super::*;
use crate::PdfRegion;
use favnyr_core::thumbnail::PdfRegion as RenderRegion;
use slint::{Rgba8Pixel, SharedPixelBuffer};

#[derive(Default)]
pub(super) struct Renders {
    running: RefCell<HashSet<TabId>>,
    deliveries: Arc<Mutex<Vec<Detail>>>,
}

struct Detail {
    tab: TabId,
    revision: u64,
    region: PdfRegion,
    pixels: Option<SharedPixelBuffer<Rgba8Pixel>>,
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
                && shown.file == job.file
                && shown.page == job.page
        }) else {
            return false;
        };
        shown.pending_detail = Some(region);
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

fn start(window: &MainWindow, state: &State, tab: TabId) {
    // A new file or page can render immediately while old detail finishes.
    if state.pdf_detail.running.borrow().contains(&tab) {
        return;
    }
    let (file, page, revision, region) = {
        let mut shown = state.shown.borrow_mut();
        let Some(shown) = shown.get_mut(&tab) else {
            return;
        };
        let Some(region) = shown.pending_detail.take() else {
            return;
        };
        (shown.file.clone(), shown.page, shown.revision, region)
    };
    let deliveries = state.pdf_detail.deliveries.clone();
    let weak = window.as_weak();
    let spawned = std::thread::Builder::new()
        .name("favnyr-pdf-detail".into())
        .spawn(move || {
            let pixels = resolve_preview_file(&file)
                .ok()
                .and_then(|file| render(&file, page, &region))
                .map(|pixels| {
                    SharedPixelBuffer::clone_from_slice(&pixels.rgba, pixels.width, pixels.height)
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
                shown.view.rendering_detail = false;
            }
            error!(%error, "PDF detail worker could not start");
        }
    }
}

fn render(file: &Path, page: u32, region: &PdfRegion) -> Option<Thumbnail> {
    let region = RenderRegion {
        page_width: region.page_width as u32,
        page_height: region.page_height as u32,
        x: region.x as u32,
        y: region.y as u32,
        width: region.width as u32,
        height: region.height as u32,
    };
    #[cfg(windows)]
    {
        crate::winthumb::pdf_region(file, page, region)
    }
    #[cfg(not(windows))]
    {
        thumbnail::from_pdf_region(file, page, region)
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

fn apply_detail(state: &State, detail: &Detail) -> bool {
    let Some(pixels) = detail.pixels.as_ref() else {
        return false;
    };
    let mut shown = state.shown.borrow_mut();
    let Some(shown) = shown.get_mut(&detail.tab).filter(|shown| {
        shown.revision == detail.revision
            && !shown.view.busy
            && shown.view.document
            && shown
                .pending_detail
                .as_ref()
                .is_none_or(|pending| pending == &detail.region)
    }) else {
        return false;
    };
    shown.pending_detail = None;
    shown.view.detail_region = detail.region.clone();
    shown.view.detail_image = Image::from_rgba8(pixels.clone());
    true
}

#[cfg(test)]
mod tests {
    use super::*;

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
                    pending_detail: Some(newer_region.clone()),
                },
            );
            let mut detail = Detail {
                tab,
                revision: 1,
                region: newer_region.clone(),
                pixels: Some(SharedPixelBuffer::new(1, 1)),
            };
            assert!(!apply_detail(&state, &detail));
            detail.revision = 2;
            detail.region = region;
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
