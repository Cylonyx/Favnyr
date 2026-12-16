//! PDF page previews and page counts using optional Poppler tools.

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::Thumbnail;
use super::tools::{TOOL_TIMEOUT, no_console, run_bounded, run_bounded_output};
use image::{DynamicImage, RgbImage};

/// Thumbnail of a PDF's 1st page via the **poppler** tools (`pdftoppm` then
/// `pdftocairo`), using optional installed executables.
/// `None` if the file isn't a `.pdf`, if no tool is present, or on
/// failure.
pub fn from_pdf(path: &Path, max_px: u32) -> Option<Thumbnail> {
    from_pdf_page(path, 0, max_px)
}

/// Renders page `page` of a PDF, counted from 0, with its larger side bounded
/// by `max_px`. Returns `None` for
/// a page past the end, as for any other failure.
pub fn from_pdf_page(path: &Path, page: u32, max_px: u32) -> Option<Thumbnail> {
    render(path, page, &["-scale-to", &max_px.to_string()], max_px).map(thumbnail)
}

/// A crop measured in pixels of the page at the requested render scale.
#[derive(Clone, Copy)]
pub struct PdfRegion {
    pub page_width: u32,
    pub page_height: u32,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

pub fn from_pdf_region(path: &Path, page: u32, region: PdfRegion) -> Option<Thumbnail> {
    render_region(path, page, region).map(thumbnail)
}

/// Keep Poppler's native RGB layout for display buffers without alpha.
pub fn pdf_region_rgb(path: &Path, page: u32, region: PdfRegion) -> Option<RgbImage> {
    render_region(path, page, region).map(DynamicImage::into_rgb8)
}

fn render_region(path: &Path, page: u32, region: PdfRegion) -> Option<DynamicImage> {
    render(
        path,
        page,
        &[
            "-scale-to-x",
            &region.page_width.to_string(),
            "-scale-to-y",
            &region.page_height.to_string(),
            "-x",
            &region.x.to_string(),
            "-y",
            &region.y.to_string(),
            "-W",
            &region.width.to_string(),
            "-H",
            &region.height.to_string(),
        ],
        region.width.max(region.height),
    )
    .filter(|image| image.width() == region.width && image.height() == region.height)
}

fn render(path: &Path, page: u32, args: &[&str], max_px: u32) -> Option<DynamicImage> {
    // Strict filter: `generate` routes ALL `Document`s here; only PDF has a
    // render (avoids launching poppler on a .txt/.docx).
    if !is_pdf(path) {
        return None;
    }
    let number = page.saturating_add(1);
    if let Some(image) = render_ppm(path, number, args, max_px) {
        return Some(image);
    }
    // Unique output prefix in the temp folder → `<prefix>.png`.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    static SERIAL: AtomicUsize = AtomicUsize::new(0);
    let pid = std::process::id();
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    let prefix = std::env::temp_dir().join(format!("favnyr-pdf-{pid}-{stamp}-{serial}"));
    let png = prefix.with_extension("png");

    let ran = ["pdftoppm", "pdftocairo"].into_iter().any(|tool| {
        let mut cmd = pdf_command(tool, path, number, args);
        cmd.arg("-png").arg(&prefix);
        run_bounded(cmd, TOOL_TIMEOUT).is_some()
    });
    let result = if ran {
        std::fs::read(&png)
            .ok()
            .and_then(|bytes| image::load_from_memory(&bytes).ok())
            .map(|img| {
                if img.width().max(img.height()) > max_px {
                    img.thumbnail(max_px, max_px)
                } else {
                    img
                }
            })
    } else {
        None
    };
    let _ = std::fs::remove_file(&png); // best-effort cleanup
    result
}

fn render_ppm(path: &Path, page: u32, args: &[&str], max_px: u32) -> Option<DynamicImage> {
    let max_px = max_px as usize;
    let limit = max_px
        .checked_mul(max_px)?
        .checked_mul(3)?
        .checked_add(128)?;
    let output = run_bounded_output(
        pdf_command("pdftoppm", path, page, args),
        TOOL_TIMEOUT,
        limit,
    )?;
    output.complete.then(|| decode_ppm(output.bytes, max_px))?
}

// pdftoppm writes a three-line P6 header followed by uncompressed RGB.
fn decode_ppm(mut bytes: Vec<u8>, max_px: usize) -> Option<DynamicImage> {
    let mut parts = bytes.splitn(4, |&byte| byte == b'\n');
    if parts.next()? != b"P6" {
        return None;
    }
    let (width, height) = std::str::from_utf8(parts.next()?).ok()?.split_once(' ')?;
    let (width, height): (u32, u32) = (width.parse().ok()?, height.parse().ok()?);
    if !(1..=max_px).contains(&(width as usize))
        || !(1..=max_px).contains(&(height as usize))
        || parts.next()? != b"255"
    {
        return None;
    }
    let rgb = parts.next()?;
    let pixels = (width as usize).checked_mul(height as usize)?;
    if rgb.len() != pixels.checked_mul(3)? {
        return None;
    }
    let header = bytes.len() - rgb.len();
    bytes.drain(..header);
    RgbImage::from_raw(width, height, bytes).map(DynamicImage::ImageRgb8)
}

fn thumbnail(image: DynamicImage) -> Thumbnail {
    Thumbnail {
        width: image.width(),
        height: image.height(),
        rgba: image.into_rgba8().into_raw(),
    }
}

/// Number of pages of a PDF, read by `pdfinfo` from the same Poppler tools.
/// `None` when the tool is missing or the document cannot be read.
pub fn pdf_page_count(path: &Path) -> Option<u32> {
    if !is_pdf(path) {
        return None;
    }
    let mut cmd = Command::new("pdfinfo");
    cmd.arg(path);
    no_console(&mut cmd);
    page_count_from_info(&String::from_utf8_lossy(&run_bounded(cmd, TOOL_TIMEOUT)?))
}

fn is_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

/// The `Pages:` line of `pdfinfo`'s report.
fn page_count_from_info(info: &str) -> Option<u32> {
    info.lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|count| count.trim().parse().ok())
        .filter(|&count| count > 0)
}

fn pdf_command(tool: &str, pdf: &Path, number: u32, args: &[&str]) -> Command {
    let number = number.to_string();
    let mut cmd = Command::new(tool);
    // Both tools take crop coordinates in the rotated page. Tell pdftoppm
    // to also interpret the requested width and height in that orientation.
    if tool == "pdftoppm" && args.first() == Some(&"-scale-to-x") {
        cmd.arg("-scale-dimension-before-rotation");
    }
    cmd.args(["-f", &number, "-l", &number, "-singlefile"])
        .args(args)
        .arg(pdf);
    no_console(&mut cmd);
    cmd
}

/// Export a private document copy with an isolated LibreOffice profile.
#[cfg(not(windows))]
pub fn export_office_pdf(program: &str, directory: &Path, profile: &str, filename: &str) -> bool {
    let mut cmd = Command::new(program);
    cmd.current_dir(directory)
        .arg(format!("-env:UserInstallation={profile}"))
        .args(["--headless", "--norestore", "--convert-to", "pdf", filename]);
    run_bounded(cmd, TOOL_TIMEOUT).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_count_is_read_from_the_info_report() {
        let info = "Title:          report01\nPages:          12\nEncrypted:      no\n";
        assert_eq!(page_count_from_info(info), Some(12));
        assert_eq!(page_count_from_info("Pages: 0\n"), None);
        assert_eq!(page_count_from_info("Producer: tool01\n"), None);
    }

    #[test]
    fn the_raw_poppler_preview_reads_exactly_the_declared_pixels() {
        let raster = b"P6\n2 1\n255\n\n\0\xfe\x01\x02\x03";
        let pixels = decode_ppm(raster.to_vec(), 2).unwrap();
        assert_eq!(pixels.as_rgb8().unwrap().as_raw(), &[10, 0, 254, 1, 2, 3]);
        let image = thumbnail(pixels);
        assert_eq!((image.width, image.height), (2, 1));
        assert_eq!(image.rgba, [10, 0, 254, 255, 1, 2, 3, 255]);
        assert!(decode_ppm(raster.to_vec(), 1).is_none());
        assert!(decode_ppm(raster[..raster.len() - 1].to_vec(), 2).is_none());
    }
}
