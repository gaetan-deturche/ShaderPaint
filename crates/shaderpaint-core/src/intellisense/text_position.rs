//! UTF-16 (LSP-style) positions ↔ UTF-8 byte offsets; translated from HLSL-LSP's `src/workspace/text_position.cpp`.
//! Lines and characters are 0-based; `\r\n`, `\r` and `\n` all end a line.

use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Position {
    pub line: u32,
    /// UTF-16 code units from the start of the line.
    pub character: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentErrorCode {
    MalformedUtf8,
    InvalidPosition,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocumentError {
    pub code: DocumentErrorCode,
    pub message: &'static str,
}

impl fmt::Display for DocumentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl std::error::Error for DocumentError {}

fn invalid_position(message: &'static str) -> DocumentError {
    DocumentError { code: DocumentErrorCode::InvalidPosition, message }
}

struct CodePoint {
    value: u32,
    bytes: usize,
}

fn malformed() -> DocumentError {
    DocumentError { code: DocumentErrorCode::MalformedUtf8, message: "Text contains malformed UTF-8" }
}

// `&str` is valid UTF-8 already; the checks stay so the translation matches the C++ (which takes raw bytes).
fn decode(text: &[u8], offset: usize) -> Result<CodePoint, DocumentError> {
    let first: u8 = text[offset];
    if first < 0x80 {
        return Ok(CodePoint { value: first as u32, bytes: 1 });
    }

    let (bytes, mut value, minimum): (usize, u32, u32) = if (0xC2..=0xDF).contains(&first) {
        (2, (first & 0x1F) as u32, 0x80)
    } else if (0xE0..=0xEF).contains(&first) {
        (3, (first & 0x0F) as u32, 0x800)
    } else if (0xF0..=0xF4).contains(&first) {
        (4, (first & 0x07) as u32, 0x10000)
    } else {
        return Err(malformed());
    };

    if offset + bytes > text.len() {
        return Err(malformed());
    }
    for index in 1..bytes {
        let continuation: u8 = text[offset + index];
        if (continuation & 0xC0) != 0x80 {
            return Err(malformed());
        }
        value = (value << 6) | (continuation & 0x3F) as u32;
    }
    if value < minimum || value > 0x10FFFF || (0xD800..=0xDFFF).contains(&value) {
        return Err(malformed());
    }
    Ok(CodePoint { value, bytes })
}

fn validate(text: &[u8]) -> Result<(), DocumentError> {
    let mut offset: usize = 0;
    while offset < text.len() {
        offset += decode(text, offset)?.bytes;
    }
    Ok(())
}

fn line_bounds(text: &[u8], target_line: u32) -> Result<(usize, usize), DocumentError> {
    let mut start: usize = 0;
    let mut line: u32 = 0;
    let mut offset: usize = 0;
    while offset < text.len() {
        if text[offset] != b'\r' && text[offset] != b'\n' {
            offset += 1;
            continue;
        }
        if line == target_line {
            return Ok((start, offset));
        }
        if text[offset] == b'\r' && offset + 1 < text.len() && text[offset + 1] == b'\n' {
            offset += 1;
        }
        line += 1;
        start = offset + 1;
        offset += 1;
    }
    if line == target_line {
        return Ok((start, text.len()));
    }
    Err(invalid_position("Line is outside the document"))
}

fn checked_character(value: usize) -> Result<u32, DocumentError> {
    u32::try_from(value).map_err(|_| invalid_position("Character offset is too large"))
}

/// The UTF-8 byte offset of an LSP position (UTF-16 character in a 0-based line).
pub fn utf8_offset_at(text: &str, position: Position) -> Result<usize, DocumentError> {
    let text: &[u8] = text.as_bytes();
    validate(text)?;
    let (start, end): (usize, usize) = line_bounds(text, position.line)?;
    let mut utf16_offset: usize = 0;
    let mut offset: usize = start;
    while offset < end {
        if utf16_offset == position.character as usize {
            return Ok(offset);
        }
        let code_point: CodePoint = decode(text, offset)?;
        let units: usize = if code_point.value > 0xFFFF { 2 } else { 1 };
        if utf16_offset + units > position.character as usize {
            return Err(invalid_position("Position splits a UTF-16 surrogate pair"));
        }
        utf16_offset += units;
        offset += code_point.bytes;
    }
    if utf16_offset == position.character as usize {
        return Ok(end);
    }
    Err(invalid_position("Character is outside the requested line"))
}

/// The LSP position (0-based line, UTF-16 character) of a UTF-8 byte offset.
pub fn lsp_position_at(text: &str, utf8_offset: usize) -> Result<Position, DocumentError> {
    let text: &[u8] = text.as_bytes();
    validate(text)?;
    if utf8_offset > text.len() {
        return Err(invalid_position("UTF-8 offset is outside the document"));
    }

    let mut position: Position = Position::default();
    let mut offset: usize = 0;
    while offset < text.len() {
        if offset == utf8_offset {
            return Ok(position);
        }
        if text[offset] == b'\r' || text[offset] == b'\n' {
            let newline_bytes: usize =
                if text[offset] == b'\r' && offset + 1 < text.len() && text[offset + 1] == b'\n' { 2 } else { 1 };
            if utf8_offset > offset && utf8_offset < offset + newline_bytes {
                return Err(invalid_position("Offset splits a CRLF sequence"));
            }
            offset += newline_bytes;
            position.line += 1;
            position.character = 0;
            continue;
        }

        let code_point: CodePoint = decode(text, offset)?;
        if utf8_offset > offset && utf8_offset < offset + code_point.bytes {
            return Err(invalid_position("Offset splits a UTF-8 sequence"));
        }
        position.character =
            checked_character(position.character as usize + if code_point.value > 0xFFFF { 2 } else { 1 })?;
        offset += code_point.bytes;
    }
    if utf8_offset == text.len() {
        return Ok(position);
    }
    Err(invalid_position("UTF-8 offset is outside the document"))
}

/// The length of `text` in UTF-16 code units.
pub fn utf16_length(text: &str) -> Result<usize, DocumentError> {
    let text: &[u8] = text.as_bytes();
    let mut length: usize = 0;
    let mut offset: usize = 0;
    while offset < text.len() {
        let code_point: CodePoint = decode(text, offset)?;
        length += if code_point.value > 0xFFFF { 2 } else { 1 };
        offset += code_point.bytes;
    }
    Ok(length)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "float a;\r\n// é 😀 x\nend";

    #[test]
    fn round_trips_every_boundary() {
        for (offset, _) in TEXT.char_indices().chain(std::iter::once((TEXT.len(), ' '))) {
            if TEXT.as_bytes().get(offset.wrapping_sub(1)) == Some(&b'\r') && TEXT.as_bytes()[offset] == b'\n' {
                assert!(lsp_position_at(TEXT, offset).is_err(), "offset {offset} splits CRLF");
                continue;
            }
            let position: Position = lsp_position_at(TEXT, offset).unwrap();
            assert_eq!(utf8_offset_at(TEXT, position).unwrap(), offset, "{position:?}");
        }
    }

    #[test]
    fn non_ascii_and_surrogate_pairs() {
        // Line 1 is "// é 😀 x": é = 2 UTF-8 bytes / 1 UTF-16 unit, 😀 = 4 bytes / 2 units.
        let line_start: usize = TEXT.find("//").unwrap();
        assert_eq!(utf8_offset_at(TEXT, Position { line: 1, character: 4 }).unwrap(), line_start + 5);
        assert_eq!(utf8_offset_at(TEXT, Position { line: 1, character: 8 }).unwrap(), line_start + 11);
        let error: DocumentError = utf8_offset_at(TEXT, Position { line: 1, character: 6 }).unwrap_err();
        assert_eq!(error.message, "Position splits a UTF-16 surrogate pair");
        assert_eq!(lsp_position_at(TEXT, line_start + 7).unwrap_err().message, "Offset splits a UTF-8 sequence");
        assert_eq!(lsp_position_at(TEXT, TEXT.len()).unwrap(), Position { line: 2, character: 3 });
        assert_eq!(utf16_length("é😀").unwrap(), 3);
        assert!(utf8_offset_at(TEXT, Position { line: 3, character: 0 }).is_err());
        assert!(utf8_offset_at(TEXT, Position { line: 0, character: 9 }).is_err());
    }
}
