use std::collections::VecDeque;
use std::fs::Metadata;
use std::time::SystemTime;

use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::*;

// Start with a small fit bitmap. The viewport renderer fills in details in
// larger panes and at higher zoom levels.
const FIRST_RENDER_EDGE: u32 = 768;
const CACHED_PAGES: usize = 8;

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
        if cache.len() > CACHED_PAGES {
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
    cache: &Cache,
    progress: impl Fn(crate::PreviewPhase),
) -> Option<(Raster, Option<u32>)> {
    let key = PageKey::new(file, metadata, page);
    if let Some(cached) = key.as_ref().and_then(|key| cache.get(key)) {
        return Some(cached);
    }
    progress(crate::PreviewPhase::OpeningPdf);
    let rendering = || progress(crate::PreviewPhase::RenderingPage);
    #[cfg(windows)]
    let (pixels, pages) = {
        let (pixels, pages) =
            crate::winthumb::pdf_preview(file, page, FIRST_RENDER_EDGE, rendering)?;
        (pixels, Some(pages))
    };
    #[cfg(not(windows))]
    let (pixels, pages) = {
        rendering();
        (
            thumbnail::from_pdf_page(file, page, FIRST_RENDER_EDGE)?,
            None,
        )
    };

    let image = Raster::clone_from_slice(&pixels.rgba, pixels.width, pixels.height);
    let pages = key.map_or(pages, |key| cache.insert(key, image.clone(), pages));
    Some((image, pages))
}
