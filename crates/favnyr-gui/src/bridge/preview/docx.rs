use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use roxmltree::{Document, ParsingOptions};

const MAX_XML_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn read(file: &Path) -> Result<String> {
    let mut archive = zip::ZipArchive::new(File::open(file)?)?;
    let part = archive.by_name("word/document.xml")?;
    let mut xml = String::new();
    let size = part.take(MAX_XML_BYTES + 1).read_to_string(&mut xml)?;
    ensure!(size as u64 <= MAX_XML_BYTES, "Word document too large");

    let options = ParsingOptions {
        nodes_limit: 250_000,
        ..Default::default()
    };
    let document = Document::parse_with_options(&xml, options)?;
    let root = document.root_element();
    let word = root.tag_name().namespace();
    let body = root
        .children()
        .find(|node| node.has_tag_name("body") && node.tag_name().namespace() == word)
        .context("Missing Word document body")?;

    let mut text = String::new();
    let mut first_paragraph = true;
    for node in body.descendants().filter(|node| node.is_element()) {
        if node.tag_name().namespace() != word {
            continue;
        }
        match node.tag_name().name() {
            "p" => {
                if !first_paragraph {
                    text.push('\n');
                }
                first_paragraph = false;
            }
            "t" => text.push_str(node.text().unwrap_or_default()),
            "tab" if node.parent_element().is_some_and(|p| p.has_tag_name("r")) => text.push('\t'),
            "br" | "cr" => text.push('\n'),
            _ => {}
        }
    }
    Ok(text)
}
