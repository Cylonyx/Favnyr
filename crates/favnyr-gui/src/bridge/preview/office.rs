//! Keep the print layout alive for page turns and high-resolution crops.
use super::*;

pub(super) struct OfficePdf {
    key: pdf::PageKey,
    directory: tempfile::TempDir,
    pages: u32,
}

impl OfficePdf {
    pub(super) fn path(&self) -> PathBuf {
        self.directory.path().join("document.pdf")
    }

    fn convert(file: &Path, key: pdf::PageKey) -> Result<Self, Found> {
        // Reject renamed text and retain the decompressed package limit.
        let input = std::fs::File::open(file).map_err(|_| Found::Failed)?;
        if input.metadata().map_err(|_| Found::Failed)?.len() > 64 * 1024 * 1024 {
            return Err(Found::Failed);
        }
        let mut archive = zip::ZipArchive::new(input).map_err(|_| Found::Failed)?;
        let (part, tool, filename) = match file.extension().and_then(|ext| ext.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("docx") => {
                ("word/document.xml", "LibreOffice Writer", "document.docx")
            }
            Some(ext) if ext.eq_ignore_ascii_case("xlsx") => {
                ("xl/workbook.xml", "LibreOffice Calc", "document.xlsx")
            }
            _ => return Err(Found::Unsupported),
        };
        archive.by_name(part).map_err(|_| Found::Failed)?;
        let mut bytes = 0u128;
        for index in 0..archive.len() {
            bytes += u128::from(
                archive
                    .by_index_data(index)
                    .map_err(|_| Found::Failed)?
                    .size(),
            );
        }
        if bytes > 64 * 1024 * 1024 {
            return Err(Found::Failed);
        }
        let program = crate::actions::resolve_program(&["libreoffice", "soffice"])
            .ok_or(Found::NeedsTool(tool))?;
        if crate::actions::resolve_program(&["pdfinfo"]).is_none()
            || crate::actions::resolve_program(&["pdftoppm", "pdftocairo"]).is_none()
        {
            return Err(Found::NeedsTool("Poppler (poppler-utils)"));
        }
        let mut builder = tempfile::Builder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let directory = builder.tempdir().map_err(|_| Found::Failed)?;
        let profile = url::Url::from_directory_path(directory.path().join("profile"))
            .map_err(|_| Found::Failed)?;
        let copy = directory.path().join(filename);
        let mut input = archive.into_inner();
        std::io::Seek::rewind(&mut input).map_err(|_| Found::Failed)?;
        let mut output = std::fs::File::create(&copy).map_err(|_| Found::Failed)?;
        std::io::copy(&mut input, &mut output).map_err(|_| Found::Failed)?;
        drop(output);
        if !thumbnail::export_office_pdf(&program, directory.path(), profile.as_str(), filename) {
            return Err(Found::Failed);
        }
        let pages = thumbnail::pdf_page_count(&directory.path().join("document.pdf"))
            .ok_or(Found::Failed)?;
        Ok(Self {
            key,
            directory,
            pages,
        })
    }
}

pub(super) fn render(
    file: &Path,
    metadata: &std::fs::Metadata,
    window_height: u32,
    cache: &pdf::Cache,
    delivery: &mut Delivery,
    progress: impl Fn(PreviewPhase),
) -> Found {
    let Some(key) = pdf::PageKey::new(file, metadata, 0) else {
        return Found::Failed;
    };
    let document = match delivery
        .office_pdf
        .take()
        .filter(|document| !delivery.job.refresh && document.key == key)
    {
        Some(document) => document,
        None => match OfficePdf::convert(file, key) {
            Ok(document) => Arc::new(document),
            Err(found) => return found,
        },
    };
    let path = document.path();
    let Ok(meta) = path.metadata() else {
        return Found::Failed;
    };
    let Some((image, _)) = pdf::render(
        &path,
        delivery.job.page,
        &meta,
        window_height,
        cache,
        progress,
    ) else {
        return Found::Failed;
    };
    delivery.pages = Some(document.pages);
    delivery.office_pdf = Some(document);
    Found::Pdf(image)
}

#[test]
#[ignore = "requires LibreOffice Calc and Poppler"]
fn rendered_workbook_supports_page_turns_without_reexporting() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("stock.xlsx");
    let rows = "Bolts,42\n".repeat(150);
    std::fs::write(folder.path().join("stock.csv"), rows).unwrap();
    let profile = url::Url::from_directory_path(folder.path().join("profile")).unwrap();
    assert!(
        std::process::Command::new("libreoffice")
            .current_dir(folder.path())
            .arg(format!("-env:UserInstallation={profile}"))
            .args(["--headless", "--convert-to", "xlsx", "stock.csv"])
            .status()
            .unwrap()
            .success()
    );
    check_page_turns(file);
}

#[test]
#[ignore = "requires LibreOffice Writer and Poppler"]
fn rendered_word_document_supports_page_turns_without_reexporting() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(
        folder.path().join("notes.txt"),
        "Quarterly report\n".repeat(150),
    )
    .unwrap();
    let profile = url::Url::from_directory_path(folder.path().join("profile")).unwrap();
    assert!(
        std::process::Command::new("libreoffice")
            .current_dir(folder.path())
            .arg(format!("-env:UserInstallation={profile}"))
            .args(["--headless", "--convert-to", "docx", "notes.txt"])
            .status()
            .unwrap()
            .success()
    );
    check_page_turns(folder.path().join("notes.docx"));
}

#[cfg(test)]
fn check_page_turns(file: PathBuf) {
    let original = std::fs::read(&file).unwrap();
    let mut job = Job {
        tab: TabId::new(),
        file: file.clone(),
        page: 0,
        serial: 1,
        refresh: false,
    };
    let cache = pdf::Cache::default();
    let first = read(
        job.clone(),
        slint::PhysicalSize::new(1024, 768),
        &cache,
        None,
        |_| {},
    );
    assert!(matches!(first.found, Found::Pdf(_)));
    assert!(first.pages.unwrap() > 1);
    let document = first.office_pdf.unwrap();
    job.page = 1;
    let second = read(
        job,
        slint::PhysicalSize::new(1024, 768),
        &cache,
        Some(document.clone()),
        |_| {},
    );
    assert!(matches!(second.found, Found::Pdf(_)));
    assert!(Arc::ptr_eq(&document, &second.office_pdf.unwrap()));
    assert_eq!(std::fs::read(file).unwrap(), original);
    let path = document.path();
    drop(document);
    assert!(!path.exists());
}
