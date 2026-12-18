use std::collections::VecDeque;
use std::fs::Metadata;
use std::time::SystemTime;

use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::*;

mod raster;
pub(super) use raster::crop;

pub(super) type Sharp = std::thread::JoinHandle<Option<pdf_detail::Pixels>>;

pub(super) struct Page {
    pub(super) initial: Raster,
    pub(super) sharp: Option<Sharp>,
}

const CACHED_PAGES: usize = 8;
const CACHE_BYTES: usize = CACHED_PAGES * 768 * 768 * 4;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PageKey {
    path: PathBuf,
    modified: SystemTime,
    created: Option<SystemTime>,
    size: u64,
    page: u32,
}

impl PageKey {
    pub(super) fn new(path: &Path, metadata: &Metadata, page: u32) -> Option<Self> {
        Some(Self {
            path: path.to_path_buf(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
            size: metadata.len(),
            page,
        })
    }

    fn same_file(&self, other: &Self) -> bool {
        self.path == other.path
            && self.modified == other.modified
            && self.created == other.created
            && self.size == other.size
    }
}

pub(super) type Raster = SharedPixelBuffer<Rgba8Pixel>;

struct CachedPage {
    key: PageKey,
    image: Raster,
    pages: Option<u32>,
}

#[derive(Default)]
pub(super) struct Cache {
    fits: Mutex<VecDeque<CachedPage>>,
    ahead: Mutex<Lookahead>,
}

// The fit and the visible full page can finish in either order. Keep one
// high-resolution task so turning the page can also reuse work in flight.
#[derive(Default)]
struct Lookahead {
    revision: u64,
    visible_ready: bool,
    next: Option<(PageKey, u32, u32)>,
    sharp: Option<(PageKey, Sharp)>,
}

impl Lookahead {
    fn start(&mut self) {
        if !self.visible_ready {
            return;
        }
        let Some((key, width, height)) = self.next.take() else {
            return;
        };
        if self
            .sharp
            .as_ref()
            .is_some_and(|(cached, _)| cached == &key)
        {
            return;
        }
        let file = key.path.clone();
        let page = key.page;
        self.sharp = std::thread::Builder::new()
            .name("favnyr-pdf-ahead".into())
            .spawn(move || {
                // Keep speculative work off the parallel foreground renderer.
                let region = pdf_detail::full_region(width, height);
                pdf_detail::render(&file, page, &region)
            })
            .ok()
            .map(|task| (key, task));
    }
}

impl Cache {
    pub(super) fn begin(&self, revision: u64) {
        if let Ok(mut ahead) = self.ahead.lock() {
            ahead.revision = revision;
            ahead.visible_ready = false;
            ahead.next = None;
        }
    }

    pub(super) fn visible_ready(&self, revision: u64) {
        if let Ok(mut ahead) = self.ahead.lock()
            && ahead.revision == revision
        {
            ahead.visible_ready = true;
            ahead.start();
        }
    }

    fn take_sharp(&self, key: &PageKey) -> Option<Sharp> {
        let mut ahead = self.ahead.lock().ok()?;
        if ahead.sharp.as_ref()?.0 == *key {
            return ahead.sharp.take().map(|(_, task)| task);
        }
        None
    }

    pub(super) fn invalidate(&self, file: &Path) {
        if let Ok(mut ahead) = self.ahead.lock() {
            if ahead
                .sharp
                .as_ref()
                .is_some_and(|(key, _)| key.path == file)
            {
                ahead.sharp = None;
            }
            if ahead
                .next
                .as_ref()
                .is_some_and(|(key, ..)| key.path == file)
            {
                ahead.next = None;
            }
        }
        if let Ok(mut cache) = self.fits.lock() {
            cache.retain(|entry| entry.key.path != file);
        }
    }

    fn get(&self, key: &PageKey) -> Option<(Raster, Option<u32>)> {
        let mut cache = self.fits.lock().ok()?;
        let index = cache.iter().position(|entry| entry.key == *key)?;
        let entry = cache.remove(index)?;
        let result = (entry.image.clone(), entry.pages);
        cache.push_back(entry);
        Some(result)
    }

    fn insert(
        &self,
        key: PageKey,
        image: Raster,
        native_count: Option<u32>,
        speculative: bool,
    ) -> Option<u32> {
        let Ok(mut cache) = self.fits.lock() else {
            return native_count;
        };
        // A refresh or a foreground render may have won the race.
        if speculative
            && (!cache.iter().any(|entry| entry.key.same_file(&key))
                || cache.iter().any(|entry| entry.key == key))
        {
            return None;
        }
        let pages = native_count.or_else(|| {
            cache
                .iter()
                .find_map(|entry| (entry.key.same_file(&key)).then_some(entry.pages).flatten())
        });
        cache.retain(|entry| {
            entry.key.path != key.path || (entry.key.same_file(&key) && entry.key.page != key.page)
        });
        cache.push_back(CachedPage { key, image, pages });
        while cache.len() > CACHED_PAGES
            || cache
                .iter()
                .map(|entry| entry.image.as_bytes().len())
                .sum::<usize>()
                > CACHE_BYTES
        {
            cache.pop_front();
        }
        pages
    }

    // Run only after delivering the requested page. Speculative work uses
    // the fit cache and leaves the sharp renderer free for navigation.
    pub(super) fn preload_next(&self, revision: u64, current: PageKey, window_height: u32) {
        if !self
            .ahead
            .lock()
            .is_ok_and(|ahead| ahead.revision == revision)
        {
            return;
        }
        let Some((_, Some(pages))) = self.get(&current) else {
            return;
        };
        let Some(page) = current.page.checked_add(1).filter(|&page| page < pages) else {
            return;
        };
        let next = PageKey { page, ..current };
        if self.get(&next).is_none() {
            let edge = window_height.clamp(768, 1280);
            let Some((preview, _)) = raster::open(&next.path, page, edge, false)
                .or_else(|| platform_render(&next.path, page, edge, || {}))
            else {
                return;
            };
            self.insert(next.clone(), preview.initial, Some(pages), true);
        }
        if let Some((fit, _)) = self.get(&next)
            && let Ok(mut ahead) = self.ahead.lock()
            && ahead.revision == revision
        {
            ahead.next = Some((next, fit.width(), fit.height()));
            ahead.start();
        }
    }

    #[cfg(not(windows))]
    pub(super) fn set_count(&self, key: &PageKey, pages: u32) {
        if let Ok(mut cache) = self.fits.lock() {
            for entry in cache.iter_mut().filter(|entry| entry.key.same_file(key)) {
                entry.pages = Some(pages);
            }
        }
    }
}

pub(super) fn render(
    file: &Path,
    page: u32,
    metadata: &Metadata,
    window_height: u32,
    cache: &Cache,
    progress: impl Fn(crate::PreviewPhase),
) -> Option<(Page, Option<u32>)> {
    let key = PageKey::new(file, metadata, page);
    if let Some((initial, pages)) = key.as_ref().and_then(|key| cache.get(key)) {
        let sharp = key
            .as_ref()
            .and_then(|key| cache.take_sharp(key))
            .or_else(|| raster::reload(file, page, &initial));
        return Some((Page { initial, sharp }, pages));
    }
    let edge = window_height.clamp(768, 1280);
    progress(crate::PreviewPhase::OpeningPdf);
    let rendering = || progress(crate::PreviewPhase::RenderingPage);
    let (preview, count) = raster::open(file, page, edge, true)
        .or_else(|| platform_render(file, page, edge, rendering))?;
    let pages = key.map_or(count, |key| {
        cache.insert(key, preview.initial.clone(), count, false)
    });
    Some((preview, pages))
}

fn platform_render(
    file: &Path,
    page: u32,
    edge: u32,
    rendering: impl FnOnce(),
) -> Option<(Page, Option<u32>)> {
    #[cfg(windows)]
    let (pixels, pages) = {
        let (pixels, pages) = crate::winthumb::pdf_preview(file, page, edge, rendering)?;
        (pixels, Some(pages))
    };
    #[cfg(not(windows))]
    let (pixels, pages) = {
        rendering();
        (thumbnail::from_pdf_page(file, page, edge)?, None)
    };

    let initial = Raster::clone_from_slice(&pixels.rgba, pixels.width, pixels.height);
    Some((
        Page {
            initial,
            sharp: None,
        },
        pages,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_pdf(file: &Path) {
        let paint = "1 0 0 rg 0 50 50 50 re f 0 0 1 rg 0 0 50 50 re f";
        let stream = format!("<< /Length {} >>\nstream\n{paint}\nendstream", paint.len());
        let mut data = String::from("%PDF-1.4\n");
        let mut xref = String::from("xref\n0 7\n0000000000 65535 f \n");
        let page = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 100] /Resources <<>> /Contents 4 0 R >>";
        for (i, object) in [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 5 0 R 6 0 R] /Count 3 >>",
            page,
            &stream,
            page,
            page,
        ]
        .iter()
        .enumerate()
        {
            xref.push_str(&format!("{:010} 00000 n \n", data.len()));
            data.push_str(&format!("{} 0 obj\n{object}\nendobj\n", i + 1));
        }
        data.push_str(&format!(
            "{xref}trailer\n<< /Root 1 0 R /Size 7 >>\nstartxref\n{}\n%%EOF\n",
            data.len()
        ));
        std::fs::write(file, data).unwrap();
    }

    #[test]
    fn preloads_only_the_next_page_even_when_the_current_page_is_cached() {
        let dir = crate::test_support::TestFolder::new();
        let file = dir.0.join("three-pages.pdf");
        write_pdf(&file);
        let metadata = file.metadata().unwrap();
        let key = |page| PageKey::new(&file, &metadata, page).unwrap();
        let cache = Cache::default();
        cache.insert(key(0), Raster::new(1, 1), Some(3), false);
        cache.preload_next(0, key(0), 720);
        let (second, pages) = cache.get(&key(1)).unwrap();
        assert_eq!(second.height(), 768);
        assert_eq!(pages, Some(3));
        assert!(cache.get(&key(2)).is_none());

        cache.preload_next(0, key(1), 720);
        assert!(cache.get(&key(2)).is_some());
        cache.preload_next(0, key(2), 720);
        assert_eq!(cache.fits.lock().unwrap().len(), 3);
    }

    #[test]
    fn rapid_pdf_clicks_keep_only_the_latest_request_and_ignore_late_sharp_work() {
        crate::test_support::run(|| {
            let window = MainWindow::new().unwrap();
            let state = State::default();
            let tab = TabId::new();
            let mut job = Job {
                tab,
                file: "rapid.pdf".into(),
                page: 0,
                serial: 0,
                refresh: false,
            };
            // Hold the first read open while the user clicks ahead and back.
            state.running.borrow_mut().insert(tab);
            request(&window, &state, job.clone());
            state.queued.borrow_mut().remove(&tab);
            state.shown.borrow_mut().get_mut(&tab).unwrap().view.pages = 8;
            for delta in [1, 1, 1, 1, -1, 1, 1, 1, 1, 1, -1] {
                job.page = page_for_delta(&state, &job, delta);
                request(&window, &state, job.clone());
                assert_eq!(state.queued.borrow().len(), 1);
                assert_eq!(state.shown.borrow()[&tab].view.page, job.page as i32);
            }
            let latest = state.queued.borrow_mut().remove(&tab).unwrap();
            assert_eq!(latest.page, 6);
            assert_eq!(latest.serial, state.shown.borrow()[&tab].revision);
            for stale in (1..latest.serial).rev() {
                state.pdf_cache.visible_ready(stale);
            }
            assert!(!state.pdf_cache.ahead.lock().unwrap().visible_ready);
        });
    }

    #[test]
    fn turning_a_page_reuses_the_sharp_task_and_replacing_the_pdf_misses_both_caches() {
        let dir = crate::test_support::TestFolder::new();
        let file = dir.0.join("next.pdf");
        write_pdf(&file);
        let metadata = file.metadata().unwrap();
        let key = |page| PageKey::new(&file, &metadata, page).unwrap();
        let cache = Cache::default();
        cache.begin(1);
        cache.insert(key(0), Raster::new(1, 1), Some(3), false);
        cache.preload_next(1, key(0), 720);
        assert!(cache.ahead.lock().unwrap().sharp.is_none());
        cache.visible_ready(1);
        let worker = {
            let ahead = cache.ahead.lock().unwrap();
            let (_, task) = ahead.sharp.as_ref().unwrap();
            task.thread().id()
        };

        cache.begin(2);
        let (second, _) = render(&file, 1, &metadata, 720, &cache, |_| {
            panic!("fit cache miss")
        })
        .unwrap();
        let task = second.sharp.unwrap();
        assert_eq!(task.thread().id(), worker);
        let pdf_detail::Pixels::Rgba(image) = task.join().unwrap().unwrap() else {
            panic!("expected a full-page raster")
        };
        assert_eq!((image.width(), image.height()), (2048, 4096));
        assert_eq!(&image.as_bytes()[..4], &[255, 0, 0, 255]);

        // This time the visible page finishes before the next fit.
        cache.visible_ready(2);
        cache.preload_next(2, key(1), 720);
        let mut other_version = key(2);
        other_version.size += 1;
        assert!(cache.take_sharp(&other_version).is_none());
        let task = cache.take_sharp(&key(2)).unwrap();
        let third = task.join().unwrap().unwrap();
        #[cfg(target_os = "linux")]
        assert!(
            !std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter_map(|fd| std::fs::read_link(fd.path()).ok())
                .any(|path| path == file)
        );
        std::fs::rename(&file, dir.0.join("old.pdf")).unwrap();
        std::fs::write(&file, b"replacement").unwrap();
        let replacement = PageKey::new(&file, &file.metadata().unwrap(), 2).unwrap();
        assert!(cache.get(&replacement).is_none());

        assert!(cache.get(&key(2)).is_some());
        cache.invalidate(&file);
        assert!(cache.get(&key(2)).is_none());
        drop(third);
    }

    #[test]
    fn the_fit_image_full_page_and_zoom_agree_on_page_coordinates() {
        let dir = crate::test_support::TestFolder::new();
        let file = dir.0.join("two-colors.pdf");
        write_pdf(&file);
        let cache = Cache::default();
        let (page, count) =
            render(&file, 0, &file.metadata().unwrap(), 720, &cache, |_| {}).unwrap();
        assert_eq!(count, Some(3));
        assert_eq!((page.initial.width(), page.initial.height()), (384, 768));
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        assert_eq!(&page.initial.as_bytes()[..4], &red);
        let pdf_detail::Pixels::Bands(bands) = page.sharp.unwrap().join().unwrap().unwrap() else {
            panic!("expected parallel page render")
        };
        let mut y = 0;
        for band in &bands {
            assert_eq!(band.width(), 2048);
            for row in band.as_bytes().chunks_exact(2048 * 4) {
                assert_eq!(&row[..4], if y < 2048 { &red } else { &blue });
                y += 1;
            }
        }
        assert_eq!(y, 4096);
        let detail = crop(
            &file,
            0,
            thumbnail::PdfRegion {
                page_width: 4096,
                page_height: 8192,
                x: 2000,
                y: 4095,
                width: 1,
                height: 2,
            },
        )
        .unwrap();
        assert_eq!(&detail.as_bytes()[..4], &red);
        assert_eq!(&detail.as_bytes()[4..], &blue);
    }

    #[test]
    #[ignore = "Set FAVNYR_PDF_BENCH to a local PDF and run in release mode"]
    fn uncached_sharp_render() {
        let file = PathBuf::from(std::env::var_os("FAVNYR_PDF_BENCH").unwrap());
        let start = std::time::Instant::now();
        let (page, count) = render(
            &file,
            0,
            &file.metadata().unwrap(),
            720,
            &Cache::default(),
            |_| {},
        )
        .unwrap();
        let initial = start.elapsed();
        let pdf_detail::Pixels::Bands(bands) = page.sharp.unwrap().join().unwrap().unwrap() else {
            panic!("expected parallel page render")
        };
        let ready = start.elapsed();
        let width = bands[0].width();
        let height = bands.iter().map(Raster::height).sum::<u32>();
        assert_eq!(width.max(height), 4096);
        assert!(bands.iter().all(|b| b.width() == width));
        assert!(count.unwrap() > 0);
        eprintln!("First image {initial:?}, full {width} x {height} page {ready:?}");
    }
}
