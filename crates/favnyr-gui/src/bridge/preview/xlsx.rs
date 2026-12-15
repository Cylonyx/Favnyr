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

pub(super) fn read(path: &Path) -> Result<(String, bool)> {
    let archive = zip::ZipArchive::new(File::open(path)?)?;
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
