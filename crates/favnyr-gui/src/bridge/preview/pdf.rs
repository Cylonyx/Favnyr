use std::collections::VecDeque;
use std::fs::Metadata;
use std::time::SystemTime;

use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::*;

mod raster;
pub(super) use raster::crop;

pub(super) type Sharp = std::thread::JoinHandle<Option<Vec<Raster>>>;

pub(super) struct Page {
    pub(super) initial: Raster,
    pub(super) sharp: Option<Sharp>,
}

const CACHED_PAGES: usize = 8;
const CACHE_BYTES: usize = CACHED_PAGES * 768 * 768 * 4;

#[derive(PartialEq, Eq)]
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
pub(super) struct Cache(Mutex<VecDeque<CachedPage>>);

impl Cache {
    pub(super) fn invalidate(&self, file: &Path) {
        if let Ok(mut cache) = self.0.lock() {
            cache.retain(|entry| entry.key.path != file);
        }
    }

    fn get(&self, key: &PageKey) -> Option<(Raster, Option<u32>)> {
        let mut cache = self.0.lock().ok()?;
        let index = cache.iter().position(|entry| entry.key == *key)?;
        let entry = cache.remove(index)?;
        let result = (entry.image.clone(), entry.pages);
        cache.push_back(entry);
        Some(result)
    }

    fn insert(&self, key: PageKey, image: Raster, native_count: Option<u32>) -> Option<u32> {
        let Ok(mut cache) = self.0.lock() else {
            return native_count;
        };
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

    #[cfg(not(windows))]
    pub(super) fn set_count(&self, key: &PageKey, pages: u32) {
        if let Ok(mut cache) = self.0.lock() {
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
        let sharp = raster::reload(file, page, &initial);
        return Some((Page { initial, sharp }, pages));
    }
    let edge = window_height.clamp(768, 1280);
    progress(crate::PreviewPhase::OpeningPdf);
    let rendering = || progress(crate::PreviewPhase::RenderingPage);
    let (preview, count) =
        raster::open(file, page, edge).or_else(|| platform_render(file, page, edge, rendering))?;
    let pages = key.map_or(count, |key| {
        cache.insert(key, preview.initial.clone(), count)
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

    #[test]
    fn the_fit_image_full_page_and_zoom_agree_on_page_coordinates() {
        let dir = crate::test_support::TestFolder::new();
        let file = dir.0.join("two-colors.pdf");
        let paint = "1 0 0 rg 0 50 50 50 re f 0 0 1 rg 0 0 50 50 re f";
        let stream = format!("<< /Length {} >>\nstream\n{paint}\nendstream", paint.len());
        let mut data = String::from("%PDF-1.4\n");
        let mut xref = String::from("xref\n0 5\n0000000000 65535 f \n");
        for (i, object) in [
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 50 100] /Resources <<>> /Contents 4 0 R >>",
            &stream,
        ].iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n",data.len()));
            data.push_str(&format!("{} 0 obj\n{object}\nendobj\n",i+1));
        }
        data.push_str(&format!(
            "{xref}trailer\n<< /Root 1 0 R /Size 5 >>\nstartxref\n{}\n%%EOF\n",
            data.len()
        ));
        std::fs::write(&file, data).unwrap();
        let cache = Cache::default();
        let (page, count) =
            render(&file, 0, &file.metadata().unwrap(), 720, &cache, |_| {}).unwrap();
        assert_eq!(count, Some(1));
        assert_eq!((page.initial.width(), page.initial.height()), (384, 768));
        let red = [255, 0, 0, 255];
        let blue = [0, 0, 255, 255];
        assert_eq!(&page.initial.as_bytes()[..4], &red);
        let bands = page.sharp.unwrap().join().unwrap().unwrap();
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
        let bands = page.sharp.unwrap().join().unwrap().unwrap();
        let ready = start.elapsed();
        let width = bands[0].width();
        let height = bands.iter().map(Raster::height).sum::<u32>();
        assert_eq!(width.max(height), 4096);
        assert!(bands.iter().all(|b| b.width() == width));
        assert!(count.unwrap() > 0);
        eprintln!("First image {initial:?}, full {width} x {height} page {ready:?}");
    }
}
