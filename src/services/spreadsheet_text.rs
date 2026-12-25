// SPDX-FileCopyrightText: 2026 Perter Technology Solutions Private Limited
// SPDX-License-Identifier: Apache-2.0

// Runs only in the child process that document_text starts.
pub fn spreadsheet_text(bytes: &[u8]) -> Result<String, String> {
    use calamine::{Data, Reader, open_workbook_auto_from_rs};
    use std::io::Cursor;

    let cursor = Cursor::new(bytes);
    let mut workbook = open_workbook_auto_from_rs(cursor).map_err(|e| e.to_string())?;
    let sheet_names = workbook.sheet_names().to_vec();
    let mut all_text = Vec::new();

    for name in &sheet_names {
        let Ok(range) = workbook.worksheet_range(name) else {
            continue;
        };
        let mut sheet_lines = Vec::new();
        for row in range.rows() {
            let cells: Vec<String> = row
                .iter()
                .map(|c| match c {
                    Data::Empty => String::new(),
                    other => other.to_string(),
                })
                .collect();
            let line = cells.join("\t");
            if !line.trim().is_empty() {
                sheet_lines.push(line);
            }
        }
        if !sheet_lines.is_empty() {
            all_text.push(format!("# {name}\n{}", sheet_lines.join("\n")));
        }
    }

    Ok(all_text.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::document_text::{DocumentKind, DocumentTextFailure, tests::read_in_child};
    use std::io::{Cursor, Write};
    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    const RELS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
    const DOC: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";

    fn xlsx(sheet_name: &str, sheet_data: &str) -> Vec<u8> {
        let parts = [
            (
                "[Content_Types].xml",
                r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#.to_string(),
            ),
            (
                "_rels/.rels",
                format!(r#"<Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="{DOC}/officeDocument" Target="xl/workbook.xml"/></Relationships>"#),
            ),
            (
                "xl/workbook.xml",
                format!(r#"<workbook xmlns="{MAIN}" xmlns:r="{DOC}"><sheets><sheet name="{sheet_name}" sheetId="1" r:id="rId1"/></sheets></workbook>"#),
            ),
            (
                "xl/_rels/workbook.xml.rels",
                format!(r#"<Relationships xmlns="{RELS}"><Relationship Id="rId1" Type="{DOC}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#),
            ),
            (
                "xl/worksheets/sheet1.xml",
                format!(r#"<worksheet xmlns="{MAIN}"><sheetData>{sheet_data}</sheetData></worksheet>"#),
            ),
        ];
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, body) in parts {
            writer.start_file(name, options).unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn spreadsheet_text_keeps_sheet_names_and_cells() {
        let bytes = xlsx(
            "Budget",
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>Item</t></is></c><c r="B1" t="inlineStr"><is><t>Cost</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>Laptop</t></is></c><c r="B2"><v>1200</v></c></row>"#,
        );
        assert_eq!(
            spreadsheet_text(&bytes).unwrap(),
            "# Budget\nItem\tCost\nLaptop\t1200"
        );
    }

    // Basic error handling only: it passes on calamine 0.38 too, so it does not reproduce RUSTSEC-2026-0628.
    #[test]
    fn a_malformed_legacy_workbook_is_an_error() {
        let mut bytes = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        bytes.resize(4096, 0xFF);
        assert!(spreadsheet_text(&bytes).is_err());
    }

    #[tokio::test]
    async fn a_spreadsheet_is_read_in_the_child() {
        let bytes = xlsx("Budget", r#"<row r="1"><c r="A1"><v>1200</v></c></row>"#);
        let text = read_in_child(DocumentKind::Spreadsheet, &bytes).await;
        assert_eq!(text.expect("text"), "# Budget\n1200");
    }

    #[tokio::test]
    async fn two_far_apart_cells_only_end_the_child() {
        let bytes = xlsx(
            "S",
            r#"<row r="1"><c r="A1"><v>1</v></c></row><row r="1000000"><c r="CQ1000000"><v>2</v></c></row>"#,
        );
        let failure = read_in_child(DocumentKind::Spreadsheet, &bytes)
            .await
            .expect_err("refused");
        assert!(
            matches!(failure, DocumentTextFailure::Exited(_)),
            "{failure:?}"
        );
    }
}
