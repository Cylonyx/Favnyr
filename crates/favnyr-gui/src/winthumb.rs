//! **Native Windows** thumbnails for a **standalone** Favnyr
//! (no external binary: no ffmpeg, no poppler, no console window).
//!
//! - **Audio / video**: shell thumbnail API (`IShellItemImageFactory::GetImage`)
//!   provides album art or a representative frame through Windows providers.
//! - **PDF**: PDF engine **built into Windows** via WinRT (`Windows.Data.Pdf`) —
//!   renders the 1st page in memory, independent of any installed PDF reader.
//!
//! The calling thread (thumbnail worker) is initialized in **MTA**: required
//! to block on WinRT `IAsyncOperation` (`.join()`) without a message pump,
//! and compatible with the shell API.

use std::path::Path;

use favnyr_core::thumbnail::{PdfRegion, Thumbnail, from_encoded};
use windows::Data::Pdf::{PdfDocument, PdfPage, PdfPageRenderOptions};
use windows::Foundation::Rect;
use windows::Graphics::Imaging::{
    BitmapAlphaMode, BitmapDecoder, BitmapEncoder, BitmapPixelFormat, BitmapTransform,
    ColorManagementMode, ExifOrientationMode,
};
use windows::Storage::StorageFile;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF, SIIGBF_RESIZETOFIT,
    SIIGBF_THUMBNAILONLY,
};
use windows::core::{HSTRING, PCWSTR};

use crate::winutil::{hbitmap_to_rgba, wide};

/// Initializes COM in **MTA** on the current thread. Idempotent (returns
/// `S_FALSE` if already initialized in the same mode).
unsafe fn ensure_com_mta() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// **Video** thumbnail (and any type handled by the shell) via
/// `IShellItemImageFactory`. `None` if the file doesn't exist or no provider
/// responds.
pub fn shell_thumbnail(path: &Path, max_px: u32) -> Option<Thumbnail> {
    if !path.is_file() {
        return None;
    }
    let wpath = wide(&path.to_string_lossy());
    unsafe {
        ensure_com_mta();
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wpath.as_ptr()), None).ok()?;
        let size = SIZE {
            cx: max_px as i32,
            cy: max_px as i32,
        };
        // THUMBNAILONLY: a REAL thumbnail (video frame), not the type icon;
        // RESIZETOFIT (=0): fits within max_px while keeping the aspect ratio.
        let flags = SIIGBF(SIIGBF_RESIZETOFIT.0 | SIIGBF_THUMBNAILONLY.0);
        let hbitmap = factory.GetImage(size, flags).ok()?;
        let out = hbitmap_to_rgba(hbitmap).map(|(rgba, width, height)| Thumbnail {
            width,
            height,
            rgba,
        });
        let _ = DeleteObject(HGDIOBJ(hbitmap.0));
        out
    }
}

/// **PDF** thumbnail via the PDF engine built into Windows (WinRT
/// `Windows.Data.Pdf`), from its 1st page. Standalone: does not depend on any
/// PDF reader or external binary. `None` on failure.
pub fn pdf_thumbnail(path: &Path, max_px: u32) -> Option<Thumbnail> {
    pdf_page(path, 0, max_px).map(|(thumbnail, _)| thumbnail)
}

/// Renders page `index` of a PDF, counted from 0, in memory and returns it
/// with the document's page count.
/// `None` for a page past the end, as for any other failure.
pub fn pdf_page(path: &Path, index: u32, max_px: u32) -> Option<(Thumbnail, u32)> {
    pdf_preview(path, index, max_px, || {})
}

pub fn pdf_preview(
    path: &Path,
    index: u32,
    max_px: u32,
    rendering: impl FnOnce(),
) -> Option<(Thumbnail, u32)> {
    with_pdf_page(path, index, rendering, |page, count| {
        pdf_bitmap(page, PdfRender::Page(max_px)).map(|image| (image, count))
    })
}

pub fn pdf_region(path: &Path, index: u32, region: PdfRegion) -> Option<Thumbnail> {
    with_pdf_page(
        path,
        index,
        || {},
        |page, _| {
            pdf_bitmap(page, PdfRender::Region(region))
                .filter(|image| image.width == region.width && image.height == region.height)
        },
    )
}

fn with_pdf_page<T>(
    path: &Path,
    index: u32,
    rendering: impl FnOnce(),
    render: impl FnOnce(&PdfPage, u32) -> Option<T>,
) -> Option<T> {
    if !path.is_file() {
        return None;
    }
    unsafe {
        ensure_com_mta();
        let s = path.to_string_lossy();
        let hpath = HSTRING::from(s.as_ref());
        let file = StorageFile::GetFileFromPathAsync(&hpath)
            .ok()?
            .join()
            .ok()?;
        let doc = PdfDocument::LoadFromFileAsync(&file).ok()?.join().ok()?;
        let count = doc.PageCount().ok()?;
        if index >= count {
            return None;
        }
        rendering();
        let page = doc.GetPage(index).ok()?;
        render(&page, count)
    }
}

#[derive(Clone, Copy)]
enum PdfRender {
    Page(u32),
    Region(PdfRegion),
}

fn pdf_bitmap(page: &PdfPage, render: PdfRender) -> Option<Thumbnail> {
    let max_px = match render {
        PdfRender::Page(max_px) => max_px,
        PdfRender::Region(region) => region.width.max(region.height),
    };
    fast_pdf_bitmap(page, render, max_px).or_else(|| {
        let stream = render_pdf_bitmap(page, render, false)?;
        let size = u32::try_from(stream.Size().ok()?).ok()?;
        if size == 0 {
            return None;
        }
        let input = stream.GetInputStreamAt(0).ok()?;
        let reader = DataReader::CreateDataReader(&input).ok()?;
        reader.LoadAsync(size).ok()?.join().ok()?;
        let mut buf = vec![0u8; size as usize];
        reader.ReadBytes(&mut buf).ok()?;
        from_encoded(&buf, max_px)
    })
}

fn render_pdf_bitmap(
    page: &PdfPage,
    render: PdfRender,
    uncompressed: bool,
) -> Option<InMemoryRandomAccessStream> {
    let stream = InMemoryRandomAccessStream::new().ok()?;
    let opts = PdfPageRenderOptions::new().ok()?;
    let size = page.Size().ok()?;
    match render {
        PdfRender::Page(max_px) => {
            // Windows scales the other edge to preserve the aspect ratio.
            if size.Height > size.Width {
                opts.SetDestinationHeight(max_px).ok()?;
            } else {
                opts.SetDestinationWidth(max_px).ok()?;
            }
        }
        PdfRender::Region(region) => {
            let x = size.Width / region.page_width as f32;
            let y = size.Height / region.page_height as f32;
            opts.SetSourceRect(Rect {
                X: region.x as f32 * x,
                Y: region.y as f32 * y,
                Width: region.width as f32 * x,
                Height: region.height as f32 * y,
            })
            .ok()?;
            opts.SetDestinationWidth(region.width).ok()?;
            opts.SetDestinationHeight(region.height).ok()?;
        }
    }
    if uncompressed {
        opts.SetBitmapEncoderId(BitmapEncoder::BmpEncoderId().ok()?)
            .ok()?;
    }
    page.RenderWithOptionsToStreamAsync(&stream, &opts)
        .ok()?
        .join()
        .ok()?;
    Some(stream)
}

fn fast_pdf_bitmap(page: &PdfPage, render: PdfRender, max_px: u32) -> Option<Thumbnail> {
    // The bitmap stays in memory, so PNG compression and a second resampling
    // pass would only delay showing the already sized page.
    let stream = render_pdf_bitmap(page, render, true)?;
    stream.Seek(0).ok()?;
    let decoder = BitmapDecoder::CreateAsync(&stream).ok()?.join().ok()?;
    let width = decoder.PixelWidth().ok()?;
    let height = decoder.PixelHeight().ok()?;
    if width == 0 || height == 0 || width > max_px || height > max_px {
        return None;
    }
    let transform = BitmapTransform::new().ok()?;
    let pixels = decoder
        .GetPixelDataTransformedAsync(
            BitmapPixelFormat::Rgba8,
            BitmapAlphaMode::Straight,
            &transform,
            ExifOrientationMode::IgnoreExifOrientation,
            ColorManagementMode::DoNotColorManage,
        )
        .ok()?
        .join()
        .ok()?
        .DetachPixelData()
        .ok()?;
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (pixels.len() == expected).then(|| Thumbnail {
        width,
        height,
        rgba: pixels.to_vec(),
    })
}
