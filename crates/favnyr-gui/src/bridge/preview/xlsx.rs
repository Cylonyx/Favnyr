use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;

use anyhow::{Result, ensure};
use calamine::{Data, DataRef, Reader, SheetType, SheetVisible, Xlsx, XlsxCellFormula};
use unicode_width::UnicodeWidthStr;

use super::MAX_TEXT_BYTES;

const MAX_SHEETS: usize = 32;
const MAX_CELLS: usize = 25_000;
const MAX_CELL_CHARS: usize = 120;

pub(super) fn preview(path: &Path) -> Option<String> {
    let (text, cut) = std::panic::catch_unwind(|| read(path)).ok()?.ok()?;
    let (mut text, _, more) = super::excerpt(&text, super::MAX_TEXT_LINES);
    if cut || more {
        text.push_str("\n…");
    }
    (!text.is_empty()).then_some(text)
}

fn read(path: &Path) -> Result<(String, bool)> {
    let file = File::open(path)?;
    ensure!(
        file.metadata()?.len() <= 64 * 1024 * 1024,
        "Workbook too large"
    );
    let archive = zip::ZipArchive::new(file)?;
    let mut size = 0u128;
    for i in 0..archive.len() {
        size += u128::from(archive.by_index_data(i)?.size());
    }
    ensure!(size <= 64 * 1024 * 1024, "Workbook too large");
    let mut book = Xlsx::new(archive.into_inner())?;
    let sheets: Vec<_> = book
        .sheets_metadata()
        .iter()
        .filter(|s| s.typ == SheetType::WorkSheet && s.visible == SheetVisible::Visible)
        .take(MAX_SHEETS + 1)
        .map(|s| s.name.clone())
        .collect();
    let mut text = String::new();
    let mut truncated = sheets.len() > MAX_SHEETS;
    let mut remaining = MAX_CELLS;
    for name in sheets.into_iter().take(MAX_SHEETS) {
        if remaining == 0 || text.len() + name.len() + 4 > MAX_TEXT_BYTES {
            return Ok((text, true));
        }
        let mut cells = book.worksheet_cells_reader(&name)?;
        let mut rows = BTreeMap::<u64, BTreeMap<u32, String>>::new();
        let mut widths = BTreeMap::new();
        while let Some(cell) = cells.next_cell_with_formula()? {
            if remaining == 0 {
                truncated = true;
                break;
            }
            remaining -= 1;
            let (row, col) = cell.pos;
            let value = match cell.value {
                DataRef::SharedString(s) => std::borrow::Cow::Borrowed(s),
                _ => std::borrow::Cow::Owned(display(cell)),
            };
            if value.is_empty() {
                continue;
            }
            let mut chars = value.chars();
            let mut value: String = chars.by_ref().take(MAX_CELL_CHARS).collect();
            if chars.next().is_some() {
                value.push('…');
                truncated = true;
            }
            let value = value.replace(['\n', '\r', '\t'], " ");
            let label = rows
                .entry(0)
                .or_default()
                .entry(col)
                .or_insert_with(|| column(col));
            let width = widths.entry(col).or_insert_with(|| label.width());
            *width = (*width).max(value.width());
            rows.entry(u64::from(row) + 1)
                .or_default()
                .insert(col, value);
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&format!("[{name}]\n"));
        let row_width = rows
            .last_key_value()
            .map_or(0, |(row, _)| row.to_string().len());
        let mut next = row_width + 2;
        let mut offsets = widths;
        for width in offsets.values_mut() {
            let start = next;
            next += *width + 2;
            *width = start;
        }
        for (number, row) in rows {
            let index = if number == 0 {
                String::new()
            } else {
                number.to_string()
            };
            if text.len() + row_width >= MAX_TEXT_BYTES {
                return Ok((text, true));
            }
            text.push_str(&format!("{index:>row_width$}"));
            let mut cursor = row_width;
            for (col, value) in row {
                let start = offsets[&col];
                let padding = start - cursor;
                if text.len() + padding + value.len() + 1 > MAX_TEXT_BYTES {
                    return Ok((text, true));
                }
                text.extend(std::iter::repeat_n(' ', padding));
                text.push_str(&value);
                cursor = start + value.width();
            }
            text.push('\n');
        }
    }
    Ok((text, truncated))
}

fn column(mut index: u32) -> String {
    let mut name = String::new();
    loop {
        name.insert(0, char::from(b'A' + (index % 26) as u8));
        if index < 26 {
            return name;
        }
        index = index / 26 - 1;
    }
}

fn display(cell: XlsxCellFormula<'_>) -> String {
    match cell.value {
        DataRef::Empty => cell.formula.map_or_else(String::new, |f| format!("={f}")),
        DataRef::DateTime(date) if date.is_datetime() => {
            let (y, m, d, h, min, s, _) = date.to_ymd_hms_milli();
            if date.as_f64() < 1.0 {
                format!("{h:02}:{min:02}:{s:02}")
            } else if (h, min, s) == (0, 0, 0) {
                format!("{y:04}-{m:02}-{d:02}")
            } else {
                format!("{y:04}-{m:02}-{d:02} {h:02}:{min:02}:{s:02}")
            }
        }
        value => Data::from(value).to_string(),
    }
}

#[test]
fn excel_preview_aligns_visible_cells_and_uses_saved_formula_results() {
    use std::io::Write;
    let folder = crate::test_support::TestFolder::new();
    let file = folder.0.join("stock.XLSX");
    std::fs::write(&file, b"broken").unwrap();
    assert!(preview(&file).is_none());

    let mut writer = zip::ZipWriter::new(std::fs::File::create(&file).unwrap());
    let options: zip::write::FileOptions<'_, '_, ()> = Default::default();
    for (name, xml) in [
        (
            "_rels/.rels",
            r#"<Relationships>
                <Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
            </Relationships>"#,
        ),
        (
            "xl/workbook.xml",
            r#"<workbook xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets>
                <sheet name="Stock" sheetId="1" r:id="r1"/>
                <sheet name="Private" sheetId="2" state="hidden" r:id="r2"/>
            </sheets></workbook>"#,
        ),
        (
            "xl/_rels/workbook.xml.rels",
            r#"<Relationships>
                <Relationship Id="r1" Type="relationships/worksheet" Target="worksheets/sheet1.xml"/>
                <Relationship Id="r2" Type="relationships/worksheet" Target="worksheets/sheet2.xml"/>
            </Relationships>"#,
        ),
        (
            "xl/sharedStrings.xml",
            r#"<sst><si><t>Bolts</t></si></sst>"#,
        ),
        (
            "xl/worksheets/sheet1.xml",
            r#"<worksheet><sheetData>
                <row r="1"><c r="A1" t="s"><v>0</v></c><c r="C1"><v>42</v></c></row>
                <row r="2"><c r="C2"><f>C1*2</f><v>84</v></c></row>
                <row r="3"><c r="C3"><f>SUM(C1:C2)</f></c></row>
            </sheetData></worksheet>"#,
        ),
        (
            "xl/worksheets/sheet2.xml",
            r#"<worksheet><sheetData>
                <row r="1"><c r="A1"><v>777</v></c></row>
            </sheetData></worksheet>"#,
        ),
    ] {
        writer.start_file(name, options).unwrap();
        writer.write_all(xml.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let text = preview(&file).unwrap();
    assert!(text.contains("Stock") && text.contains("Bolts"));
    assert!(!text.contains("Private") && !text.contains("777"));
    let column = |value: &str| text.lines().find_map(|line| line.find(value)).unwrap();
    assert_eq!(column("42"), column("84"));
    assert_eq!(column("42"), column("=SUM(C1:C2)"));
}
