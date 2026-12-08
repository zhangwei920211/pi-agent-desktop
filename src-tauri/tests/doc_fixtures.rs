use std::fs;
use std::path::Path;

use pi_agent_desktop_lib::honey::doc_parser::parse_document_file;
use pi_agent_desktop_lib::honey::error::HoneyError;

fn write_stored_zip(path: &Path, entries: &[(&str, &[u8])]) {
    let mut archive = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let crc = crc32_ieee(data);
        let size = data.len() as u32;
        let local_offset = archive.len() as u32;

        // Local file header
        archive.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        archive.extend_from_slice(&20u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes()); // method 0 = Store
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(&crc.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        archive.extend_from_slice(&0u16.to_le_bytes());
        archive.extend_from_slice(name_bytes);
        archive.extend_from_slice(data);

        // Central directory header
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&crc.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&size.to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes());
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = archive.len() as u32;
    let cd_size = central_dir.len() as u32;
    archive.extend_from_slice(&central_dir);

    // End of central directory record
    archive.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    archive.extend_from_slice(&cd_size.to_le_bytes());
    archive.extend_from_slice(&cd_offset.to_le_bytes());
    archive.extend_from_slice(&0u16.to_le_bytes());

    fs::write(path, archive).expect("failed to write zip fixture");
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320u32 & mask);
        }
    }
    !crc
}

fn build_minimal_pdf(text_line: &str) -> Vec<u8> {
    let content_stream = format!("BT\n/F1 12 Tf\n72 720 Td\n({text_line}) Tj\nET\n");
    let obj1 = "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n";
    let obj2 = "2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n";
    let obj3 = "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n";
    let obj4 = format!(
        "4 0 obj\n<< /Length {} >>\nstream\n{content_stream}endstream\nendobj\n",
        content_stream.len()
    );
    let obj5 = "5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n";

    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for obj in [obj1, obj2, obj3, obj4.as_str(), obj5] {
        offsets.push(pdf.len());
        pdf.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = pdf.len();
    pdf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for off in offsets {
        pdf.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n")
            .as_bytes(),
    );
    pdf
}

fn encode_cword(mut value: u64, out: &mut Vec<u8>) {
    let mut bytes = [0u8; 10];
    let mut count = 0usize;
    loop {
        bytes[count] = (value & 0x7f) as u8;
        if count > 0 {
            bytes[count] |= 0x80;
        }
        count += 1;
        value >>= 7;
        if value == 0 {
            break;
        }
    }
    for i in (0..count).rev() {
        out.push(bytes[i]);
    }
}

fn build_minimal_uncompressed_chm(entry_path: &str, html_bytes: &[u8]) -> Vec<u8> {
    const ITSF_LEN: usize = 0x60;
    const ITSP_LEN: usize = 0x54;
    const BLOCK_LEN: usize = 0x1000;
    const PMGL_HDR_LEN: usize = 0x14;

    let mut pmgl = vec![0u8; BLOCK_LEN];
    let mut record = Vec::new();
    encode_cword(entry_path.len() as u64, &mut record);
    record.extend_from_slice(entry_path.as_bytes());
    encode_cword(0, &mut record); // space 0 = uncompressed
    encode_cword(0, &mut record); // start offset 0 from data_offset
    encode_cword(html_bytes.len() as u64, &mut record);

    let used_end = PMGL_HDR_LEN + record.len();
    let free_space = (BLOCK_LEN - used_end) as u32;
    pmgl[0..4].copy_from_slice(b"PMGL");
    pmgl[4..8].copy_from_slice(&free_space.to_le_bytes());
    pmgl[0x10..0x14].copy_from_slice(&(-1i32).to_le_bytes());
    pmgl[PMGL_HDR_LEN..used_end].copy_from_slice(&record);

    let mut itsp = vec![0u8; ITSP_LEN];
    itsp[0..4].copy_from_slice(b"ITSP");
    itsp[4..8].copy_from_slice(&1u32.to_le_bytes());
    itsp[8..12].copy_from_slice(&(ITSP_LEN as u32).to_le_bytes());
    itsp[0x10..0x14].copy_from_slice(&(BLOCK_LEN as u32).to_le_bytes());
    itsp[0x1c..0x20].copy_from_slice(&(-1i32).to_le_bytes()); // no PMGI blocks
    itsp[0x20..0x24].copy_from_slice(&0i32.to_le_bytes()); // index_head = 0

    let dir_offset = ITSF_LEN as u64;
    let dir_len = (ITSP_LEN + BLOCK_LEN) as u64;
    let data_offset = dir_offset + dir_len;

    let mut itsf = vec![0u8; ITSF_LEN];
    itsf[0..4].copy_from_slice(b"ITSF");
    itsf[4..8].copy_from_slice(&3u32.to_le_bytes());
    itsf[8..12].copy_from_slice(&(ITSF_LEN as u32).to_le_bytes());
    itsf[0x48..0x50].copy_from_slice(&dir_offset.to_le_bytes());
    itsf[0x50..0x58].copy_from_slice(&dir_len.to_le_bytes());
    itsf[0x58..0x60].copy_from_slice(&data_offset.to_le_bytes());

    let mut chm = Vec::with_capacity(ITSF_LEN + ITSP_LEN + BLOCK_LEN + html_bytes.len());
    chm.extend_from_slice(&itsf);
    chm.extend_from_slice(&itsp);
    chm.extend_from_slice(&pmgl);
    chm.extend_from_slice(html_bytes);
    chm
}

#[test]
fn parses_all_five_fixture_formats_and_rejects_corrupt_chm_without_panic() {
    let dir = tempfile::tempdir().expect("tempdir failed");

    // 1. PDF
    let pdf_path = dir.path().join("guide.pdf");
    fs::write(&pdf_path, build_minimal_pdf("PLINE draws a 2D polyline")).expect("write pdf");
    let pdf_chunks = parse_document_file(&pdf_path).expect("parse pdf fixture");
    assert!(
        pdf_chunks
            .iter()
            .any(|c| c.content.contains("PLINE") && c.content_hash.len() == 64),
        "PDF chunks did not contain PLINE: {pdf_chunks:?}"
    );

    // 2. DOCX
    let docx_path = dir.path().join("guide.docx");
    let docx_content_types = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>
</Types>"#;
    let docx_rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/>
</Relationships>"#;
    let docx_body = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>
    <w:p><w:r><w:t>AutoCAD LAYER command controls visibility.</w:t></w:r></w:p>
  </w:body>
</w:document>"#;
    write_stored_zip(
        &docx_path,
        &[
            ("[Content_Types].xml", docx_content_types),
            ("_rels/.rels", docx_rels),
            ("word/document.xml", docx_body),
        ],
    );
    let docx_chunks = parse_document_file(&docx_path).expect("parse docx fixture");
    assert!(
        docx_chunks.iter().any(|c| c.content.contains("LAYER")),
        "DOCX chunks did not contain LAYER: {docx_chunks:?}"
    );

    // 3. XLSX
    let xlsx_path = dir.path().join("commands.xlsx");
    let xlsx_ct = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
    let xlsx_rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
    let xlsx_wb = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets><sheet name="Shortcuts" sheetId="1" r:id="rId1"/></sheets>
</workbook>"#;
    let xlsx_wb_rels = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
</Relationships>"#;
    let xlsx_sheet = br#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1">
      <c r="A1" t="inlineStr"><is><t>PLINE</t></is></c>
      <c r="B1" t="inlineStr"><is><t>Create 2D polyline</t></is></c>
    </row>
  </sheetData>
</worksheet>"#;
    write_stored_zip(
        &xlsx_path,
        &[
            ("[Content_Types].xml", xlsx_ct),
            ("_rels/.rels", xlsx_rels),
            ("xl/workbook.xml", xlsx_wb),
            ("xl/_rels/workbook.xml.rels", xlsx_wb_rels),
            ("xl/worksheets/sheet1.xml", xlsx_sheet),
        ],
    );
    let xlsx_chunks = parse_document_file(&xlsx_path).expect("parse xlsx fixture");
    assert!(
        xlsx_chunks.iter().any(|c| c.content.contains("PLINE")),
        "XLSX chunks did not contain PLINE: {xlsx_chunks:?}"
    );

    // 4. HTML
    let html_path = dir.path().join("manual.html");
    fs::write(
        &html_path,
        "<h1>Draw Tools</h1><h2>Polyline</h2><p>Use PLINE to draw segments.</p>",
    )
    .expect("write html");
    let html_chunks = parse_document_file(&html_path).expect("parse html fixture");
    assert!(
        html_chunks
            .iter()
            .any(|c| c.content.contains("PLINE") && !c.section_path.is_empty()),
        "HTML chunks missing content or section_path: {html_chunks:?}"
    );

    // 5. CHM + negative control
    let chm_path = dir.path().join("acad.chm");
    fs::write(
        &chm_path,
        build_minimal_uncompressed_chm(
            "/index.html",
            b"<html><body><h1>AutoCAD Help</h1><p>Invoke OFFSET to create parallel curves.</p></body></html>",
        ),
    )
    .expect("write chm");
    let chm_chunks = parse_document_file(&chm_path).expect("parse chm fixture");
    assert!(
        chm_chunks
            .iter()
            .any(|c| c.content.contains("OFFSET") && c.section_path.contains("/index.html")),
        "CHM chunks missing OFFSET or entry path: {chm_chunks:?}"
    );

    // Negative control: corrupt CHM fails cleanly without panic.
    let bad_chm = dir.path().join("corrupt.chm");
    fs::write(&bad_chm, b"NOT_A_CHM_HEADER_0000").expect("write bad chm");
    let bad_res = parse_document_file(&bad_chm);
    assert!(matches!(bad_res, Err(HoneyError::InvalidInput(_))));
}
