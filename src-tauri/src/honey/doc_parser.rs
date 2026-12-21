use std::{borrow::Cow, path::Path};

use kreuzberg::{ExtractionConfig, OutputFormat};
use sha2::{Digest, Sha256};

use crate::honey::error::{HoneyError, HoneyResult};

const DEFAULT_CHUNK_MAX_CHARS: usize = 1200;
const DEFAULT_CHUNK_OVERLAP_CHARS: usize = 120;

/// Extracted section-aware documentation chunk (pure domain model, zero DB traits).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct ParsedDocChunk {
    pub source_file: String,
    pub section_path: String,
    pub chunk_index: i32,
    pub content: String,
    pub content_hash: String,
}

fn decode_help_text(bytes: &[u8], html: bool) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        if !html || !declares_gb_charset(text) {
            return Cow::Borrowed(text);
        }
    }
    encoding_rs::GB18030.decode_without_bom_handling(bytes).0
}

// Both <meta charset=...> and legacy http-equiv Content-Type declarations occur in CHM.
fn declares_gb_charset(html: &str) -> bool {
    html.split('<').skip(1).any(|tag| {
        if !tag.get(..4).is_some_and(|s| s.eq_ignore_ascii_case("meta")) {
            return false;
        }
        let tag = tag
            .split('>')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let Some((_, value)) = tag.split_once("charset") else {
            return false;
        };
        let Some(value) = value.trim_start().strip_prefix('=') else {
            return false;
        };
        let label = value
            .trim_start()
            .trim_start_matches(['\'', '"'])
            .split(|c: char| !c.is_ascii_alphanumeric())
            .next();
        matches!(label, Some("gb2312" | "gbk" | "gb18030"))
    })
}

/// Parses a local documentation file (`.pdf`, `.docx`, `.xlsx`, `.pptx`, `.chm`, `.html`, `.md`, `.txt`)
/// using `kreuzberg` + pure-Rust `libchm`.
pub fn parse_document_file(path: &Path) -> HoneyResult<Vec<ParsedDocChunk>> {
    if !path.is_file() {
        return Err(HoneyError::InvalidInput(format!(
            "document file does not exist: {}",
            path.display()
        )));
    }

    let source_label = path.to_string_lossy().into_owned();
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    if ext == "chm" {
        return parse_chm_file(path, &source_label);
    }

    let mime = mime_for_extension(&ext).ok_or_else(|| {
        HoneyError::InvalidInput(format!(
            "unsupported documentation format `.{ext}` for {}",
            path.display()
        ))
    })?;

    if mime.starts_with("text/") {
        return parse_document_bytes(&source_label, mime, &std::fs::read(path)?);
    }

    let path_owned = path.to_path_buf();
    let mime_owned = mime.to_owned();
    let extracted = run_without_nested_tokio_panic(move || {
        kreuzberg::extract_file_sync(&path_owned, Some(&mime_owned), &extraction_config()).map_err(
            |err| {
                HoneyError::InvalidInput(format!(
                    "kreuzberg failed to extract {}: {err}",
                    path_owned.display()
                ))
            },
        )
    })?;

    let combined = format_extraction_text(&extracted.content, &extracted.tables);
    Ok(chunk_text_with_sections(
        &source_label,
        None,
        &combined,
        DEFAULT_CHUNK_MAX_CHARS,
        DEFAULT_CHUNK_OVERLAP_CHARS,
        0,
    ))
}

/// Parses raw document bytes, transcoding legacy Chinese help pages before extraction.
pub fn parse_document_bytes(
    source_label: &str,
    mime_type: &str,
    bytes: &[u8],
) -> HoneyResult<Vec<ParsedDocChunk>> {
    if bytes.is_empty() {
        return Err(HoneyError::InvalidInput(format!(
            "document payload `{source_label}` is empty"
        )));
    }

    if mime_type == "text/plain" || mime_type == "text/markdown" {
        let text = decode_help_text(bytes, false);
        return Ok(chunk_text_with_sections(
            source_label,
            None,
            &text,
            DEFAULT_CHUNK_MAX_CHARS,
            DEFAULT_CHUNK_OVERLAP_CHARS,
            0,
        ));
    }

    let payload = if mime_type == "text/html" {
        decode_help_text(bytes, true).into_owned().into_bytes()
    } else {
        bytes.to_vec()
    };
    let mime_owned = mime_type.to_owned();
    let label_owned = source_label.to_owned();
    let extracted = run_without_nested_tokio_panic(move || {
        kreuzberg::extract_bytes_sync(&payload, &mime_owned, &extraction_config()).map_err(|err| {
            HoneyError::InvalidInput(format!(
                "kreuzberg failed to extract bytes for `{label_owned}` ({mime_owned}): {err}"
            ))
        })
    })?;

    let combined = format_extraction_text(&extracted.content, &extracted.tables);
    Ok(chunk_text_with_sections(
        source_label,
        None,
        &combined,
        DEFAULT_CHUNK_MAX_CHARS,
        DEFAULT_CHUNK_OVERLAP_CHARS,
        0,
    ))
}

fn parse_chm_file(path: &Path, source_label: &str) -> HoneyResult<Vec<ParsedDocChunk>> {
    let mut chm = libchm::ChmFile::open(path).map_err(|err| {
        HoneyError::InvalidInput(format!(
            "failed to open CHM archive {}: {err}",
            path.display()
        ))
    })?;

    let entries = chm
        .entries(libchm::EntrySel::NORMAL | libchm::EntrySel::FILES)
        .map_err(|err| {
            HoneyError::InvalidInput(format!(
                "failed to enumerate CHM entries in {}: {err}",
                path.display()
            ))
        })?;

    let mut chunks = Vec::new();
    let mut next_idx = 0_i32;

    for entry in entries {
        let lower = entry.path.to_ascii_lowercase();
        let is_html = lower.ends_with(".html") || lower.ends_with(".htm");
        let is_text = lower.ends_with(".txt") || lower.ends_with(".md");
        if !is_html && !is_text {
            continue;
        }

        let raw_bytes = match chm.read(&entry) {
            Ok(data) if !data.is_empty() => data,
            _ => continue,
        };

        let decoded = decode_help_text(&raw_bytes, is_html);
        let page_text = if is_html {
            let html_bytes = decoded.as_bytes().to_vec();
            match run_without_nested_tokio_panic(move || {
                kreuzberg::extract_bytes_sync(&html_bytes, "text/html", &extraction_config())
                    .map_err(|err| HoneyError::InvalidInput(err.to_string()))
            }) {
                Ok(res) if !res.content.trim().is_empty() => res.content,
                _ => decoded.into_owned(),
            }
        } else {
            decoded.into_owned()
        };

        let produced = chunk_text_with_sections(
            source_label,
            Some(&entry.path),
            &page_text,
            DEFAULT_CHUNK_MAX_CHARS,
            DEFAULT_CHUNK_OVERLAP_CHARS,
            next_idx,
        );
        next_idx = next_idx.saturating_add(i32::try_from(produced.len()).unwrap_or(0));
        chunks.extend(produced);
    }

    Ok(chunks)
}

fn extraction_config() -> ExtractionConfig {
    ExtractionConfig {
        output_format: OutputFormat::Markdown,
        ..ExtractionConfig::default()
    }
}

fn mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "pdf" => Some("application/pdf"),
        "docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
        "xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
        "pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
        "html" | "htm" => Some("text/html"),
        "md" => Some("text/markdown"),
        "txt" => Some("text/plain"),
        _ => None,
    }
}

fn format_extraction_text(content: &str, tables: &[kreuzberg::Table]) -> String {
    let mut out = content.trim().to_owned();
    if tables.is_empty() {
        return out;
    }
    for table in tables {
        if !table.markdown.trim().is_empty() && !out.contains(table.markdown.trim()) {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            out.push_str(table.markdown.trim());
        }
    }
    out
}

/// Guard against `kreuzberg::extract_*_sync` starting its internal Tokio runtime inside a Tokio thread.
fn run_without_nested_tokio_panic<T, F>(work: F) -> HoneyResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> HoneyResult<T> + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        let handle = std::thread::spawn(work);
        handle.join().map_err(|_| {
            HoneyError::Internal("document parser worker thread panicked".to_owned())
        })?
    } else {
        work()
    }
}

/// Splits extracted Markdown/text into heading-aware, UTF-8-safe chunks with deterministic SHA-256 hashes.
pub fn chunk_text_with_sections(
    source_file: &str,
    prefix_section: Option<&str>,
    text: &str,
    max_chars: usize,
    overlap_chars: usize,
    start_index: i32,
) -> Vec<ParsedDocChunk> {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut heading_stack: Vec<(usize, String)> = Vec::new();
    let mut current_lines: Vec<String> = Vec::new();

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if let Some((level, title)) = parse_markdown_heading(trimmed) {
            if !current_lines.is_empty() {
                let body = current_lines.join("\n");
                if !body.trim().is_empty() {
                    sections.push((format_section_path(prefix_section, &heading_stack), body));
                }
                current_lines.clear();
            }
            while heading_stack
                .last()
                .is_some_and(|(existing_level, _)| *existing_level >= level)
            {
                heading_stack.pop();
            }
            heading_stack.push((level, title.to_owned()));
            current_lines.push(trimmed.to_owned());
        } else {
            current_lines.push(raw_line.trim_end().to_owned());
        }
    }

    if !current_lines.is_empty() {
        let body = current_lines.join("\n");
        if !body.trim().is_empty() {
            sections.push((format_section_path(prefix_section, &heading_stack), body));
        }
    }

    let mut chunks = Vec::new();
    let mut idx = start_index;
    for (section_path, body) in sections {
        for piece in split_with_overlap(body.trim(), max_chars.max(64), overlap_chars) {
            if piece.trim().is_empty() {
                continue;
            }
            let content = piece.trim().to_owned();
            let content_hash = sha256_chunk_hash(source_file, &section_path, idx, &content);
            chunks.push(ParsedDocChunk {
                source_file: source_file.to_owned(),
                section_path: section_path.clone(),
                chunk_index: idx,
                content,
                content_hash,
            });
            idx = idx.saturating_add(1);
        }
    }

    chunks
}

fn parse_markdown_heading(line: &str) -> Option<(usize, &str)> {
    let hashes = line.bytes().take_while(|b| *b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = line[hashes..].trim();
    if rest.is_empty() || !line[hashes..].starts_with(' ') {
        return None;
    }
    Some((hashes, rest))
}

fn format_section_path(prefix: Option<&str>, stack: &[(usize, String)]) -> String {
    let mut parts = Vec::new();
    if let Some(p) = prefix.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(p.to_owned());
    }
    for (_, heading) in stack {
        parts.push(heading.clone());
    }
    parts.join(" > ")
}

fn split_with_overlap(text: &str, max_chars: usize, overlap_chars: usize) -> Vec<String> {
    let char_count = text.chars().count();
    if char_count <= max_chars {
        return vec![text.to_owned()];
    }

    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(byte_idx, _)| byte_idx)
        .chain(std::iter::once(text.len()))
        .collect();

    let step = max_chars
        .saturating_sub(overlap_chars.min(max_chars / 2))
        .max(1);
    let mut out = Vec::new();
    let mut start_char = 0_usize;

    while start_char < char_count {
        let end_char = (start_char + max_chars).min(char_count);
        let slice = &text[boundaries[start_char]..boundaries[end_char]];
        out.push(slice.to_owned());
        if end_char == char_count {
            break;
        }
        start_char += step;
    }

    out
}

fn sha256_chunk_hash(
    source_file: &str,
    section_path: &str,
    chunk_index: i32,
    content: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(source_file.as_bytes());
    hasher.update(b"\0");
    hasher.update(section_path.as_bytes());
    hasher.update(b"\0");
    hasher.update(chunk_index.to_le_bytes());
    hasher.update(b"\0");
    hasher.update(content.as_bytes());
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gbk_help_is_decoded_before_html_extraction_and_text_chunking() -> HoneyResult<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("augi.htm");
        let html = b"<html><head><meta http-equiv='Content-Type' content='text/html; charset=gb2312'></head><body><p>OLE Automation \xb4\xed\xce\xf3\xd0\xc5\xcf\xa2 211</p></body></html>";
        std::fs::write(&file, html)?;
        let chunks = parse_document_file(&file)?;
        assert!(chunks.iter().any(|c| c.content.contains("错误信息")));
        assert!(chunks.iter().all(|c| !c.content.contains('\u{fffd}')));
        assert_eq!(decode_help_text(b"\xd6\xd0\xce\xc4", false), "中文");
        assert_eq!(decode_help_text("中文".as_bytes(), false), "中文");
        // C2 A9 is valid in both UTF-8 and GBK. The declaration resolves the ambiguity.
        for charset in ["GBK", "gb2312", "GB18030"] {
            let page = format!("<META CHARSET = \"{charset}\"><p>©</p>");
            assert!(decode_help_text(page.as_bytes(), true).contains("漏"));
        }
        Ok(())
    }

    #[test]
    fn heading_aware_chunker_tracks_hierarchy_and_deterministic_hashes() {
        let md =
            "# Draw Tools\nIntro text.\n\n## Polyline\nUse PLINE to draw continuous segments.\n";
        let chunks = chunk_text_with_sections("manual.md", None, md, 1200, 120, 0);
        let again = chunk_text_with_sections("manual.md", None, md, 1200, 120, 0);

        assert_eq!(chunks, again);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].section_path, "Draw Tools");
        assert_eq!(chunks[1].section_path, "Draw Tools > Polyline");
        assert!(chunks[1].content.contains("PLINE"));
        assert_eq!(chunks[1].content_hash.len(), 64);
    }

    #[tokio::test]
    async fn parse_document_bytes_works_inside_tokio_runtime() {
        let html = b"<html><body><h1>Commands</h1><p>Use LINE or PLINE.</p></body></html>";
        let chunks = parse_document_bytes("online.html", "text/html", html);
        match chunks {
            Ok(list) => {
                assert!(!list.is_empty());
                assert!(list.iter().any(|c| c.content.contains("PLINE")));
            }
            Err(err) => panic!("parse_document_bytes inside tokio runtime failed: {err}"),
        }
    }
}
