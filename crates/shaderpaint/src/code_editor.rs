//! The HLSL code editor, pure egui: a `TextEdit` (selection, clipboard, undo) with a highlighting layouter, a
//! line-number gutter, error squiggles and their messages on hover, and (with an `Assist`) completion, signature
//! help and hover from the IntelliSense worker (`code_assist`).

use std::sync::Arc;

use egui::text::{CCursor, LayoutJob, TextFormat};
use egui::{Color32, FontId, Galley, Pos2, Rect, Stroke, Ui, Vec2};

use crate::code_assist::{Assist, AssistState, PopupKeys};

/// A message to show in the editor (1-based line and column, as DXC reports).
#[derive(Clone, PartialEq, Debug)]
pub struct EditorDiagnostic {
    pub line: u32,
    pub column: u32,
    pub is_error: bool,
    pub message: String,
}

#[derive(Default)]
pub struct CodeEditor {
    /// Focus the shown editor and put the cursor at this (1-based line, byte column) on its next frame.
    cursor_request: Option<(u32, u32)>,
    pub assist: AssistState,
}

const FONT_SIZE: f32 = 13.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TokenKind {
    Comment,
    Preprocessor,
    String,
    Number,
    Keyword,
    Type,
    Intrinsic,
    Builtin,
    Identifier,
    Punctuation,
    Whitespace,
}

const KEYWORDS: [&str; 26] = [
    "if",
    "else",
    "for",
    "while",
    "do",
    "switch",
    "case",
    "default",
    "break",
    "continue",
    "return",
    "discard",
    "struct",
    "static",
    "const",
    "in",
    "out",
    "inout",
    "uniform",
    "groupshared",
    "true",
    "false",
    "cbuffer",
    "typedef",
    "precise",
    "unroll",
];

const TYPES: [&str; 37] = [
    "void",
    "bool",
    "int",
    "uint",
    "half",
    "float",
    "double",
    "bool2",
    "bool3",
    "bool4",
    "int2",
    "int3",
    "int4",
    "uint2",
    "uint3",
    "uint4",
    "half2",
    "half3",
    "half4",
    "float2",
    "float3",
    "float4",
    "float2x2",
    "float3x3",
    "float4x4",
    "float3x4",
    "float4x3",
    "min16float",
    "min16float2",
    "min16float3",
    "min16float4",
    "Texture2D",
    "RWTexture2D",
    "SamplerState",
    "Image",
    "matrix",
    "vector",
];

pub const INTRINSICS: [&str; 74] = [
    "abs",
    "acos",
    "all",
    "any",
    "asfloat",
    "asin",
    "asint",
    "asuint",
    "atan",
    "atan2",
    "ceil",
    "clamp",
    "cos",
    "cosh",
    "cross",
    "ddx",
    "ddy",
    "degrees",
    "determinant",
    "distance",
    "dot",
    "exp",
    "exp2",
    "f16tof32",
    "f32tof16",
    "faceforward",
    "firstbithigh",
    "firstbitlow",
    "floor",
    "fma",
    "fmod",
    "frac",
    "frexp",
    "fwidth",
    "isfinite",
    "isinf",
    "isnan",
    "ldexp",
    "length",
    "lerp",
    "log",
    "log10",
    "log2",
    "mad",
    "max",
    "min",
    "modf",
    "mul",
    "normalize",
    "pow",
    "radians",
    "rcp",
    "reflect",
    "refract",
    "reversebits",
    "round",
    "rsqrt",
    "saturate",
    "sign",
    "sin",
    "sincos",
    "sinh",
    "smoothstep",
    "sqrt",
    "step",
    "tan",
    "tanh",
    "transpose",
    "trunc",
    "select",
    "countbits",
    "and",
    "or",
    "noise",
];

const BUILTINS: [&str; 4] = ["Input", "uv", "pixel", "OutputSize"];

/// Splits HLSL into (byte range, kind) tokens covering the whole text.
pub fn tokenize(text: &str) -> Vec<(std::ops::Range<usize>, TokenKind)> {
    let bytes: &[u8] = text.as_bytes();
    let mut tokens: Vec<(std::ops::Range<usize>, TokenKind)> = Vec::new();
    let mut index: usize = 0;
    let mut line_start: bool = true;
    while index < bytes.len() {
        let start: usize = index;
        let byte: u8 = bytes[index];
        let kind: TokenKind = if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            TokenKind::Comment
        } else if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            index += 2;
            while index < bytes.len() && !(bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/')) {
                index += 1;
            }
            index = (index + 2).min(bytes.len());
            TokenKind::Comment
        } else if byte == b'#' && line_start {
            while index < bytes.len() && bytes[index] != b'\n' {
                index += 1;
            }
            TokenKind::Preprocessor
        } else if byte == b'"' {
            index += 1;
            while index < bytes.len() && bytes[index] != b'"' && bytes[index] != b'\n' {
                index += if bytes[index] == b'\\' { 2 } else { 1 };
            }
            index = (index + 1).min(bytes.len());
            TokenKind::String
        } else if byte.is_ascii_digit() || (byte == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit)) {
            while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'.') {
                index += 1;
            }
            TokenKind::Number
        } else if byte.is_ascii_alphabetic() || byte == b'_' {
            while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
                index += 1;
            }
            let word: &str = &text[start..index];
            if KEYWORDS.contains(&word) {
                TokenKind::Keyword
            } else if TYPES.contains(&word) {
                TokenKind::Type
            } else if INTRINSICS.contains(&word) {
                TokenKind::Intrinsic
            } else if BUILTINS.contains(&word) {
                TokenKind::Builtin
            } else {
                TokenKind::Identifier
            }
        } else if byte.is_ascii_whitespace() {
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                if bytes[index] == b'\n' {
                    line_start = true;
                }
                index += 1;
            }
            tokens.push((start..index, TokenKind::Whitespace));
            continue;
        } else {
            // One character (UTF-8 safe)
            index += text[index..].chars().next().map(char::len_utf8).unwrap_or(1);
            TokenKind::Punctuation
        };
        line_start = false;
        tokens.push((start..index, kind));
    }
    tokens
}

fn color(kind: TokenKind, dark: bool) -> Color32 {
    if dark {
        match kind {
            TokenKind::Comment => Color32::from_rgb(106, 153, 85),
            TokenKind::Preprocessor => Color32::from_rgb(197, 134, 192),
            TokenKind::String => Color32::from_rgb(206, 145, 120),
            TokenKind::Number => Color32::from_rgb(181, 206, 168),
            TokenKind::Keyword => Color32::from_rgb(86, 156, 214),
            TokenKind::Type => Color32::from_rgb(78, 201, 176),
            TokenKind::Intrinsic => Color32::from_rgb(220, 220, 170),
            TokenKind::Builtin => Color32::from_rgb(156, 220, 254),
            TokenKind::Identifier | TokenKind::Whitespace => Color32::from_rgb(212, 212, 212),
            TokenKind::Punctuation => Color32::from_rgb(180, 180, 180),
        }
    } else {
        match kind {
            TokenKind::Comment => Color32::from_rgb(0, 128, 0),
            TokenKind::Preprocessor => Color32::from_rgb(175, 0, 219),
            TokenKind::String => Color32::from_rgb(163, 21, 21),
            TokenKind::Number => Color32::from_rgb(9, 134, 88),
            TokenKind::Keyword => Color32::from_rgb(0, 0, 255),
            TokenKind::Type => Color32::from_rgb(38, 127, 153),
            TokenKind::Intrinsic => Color32::from_rgb(121, 94, 38),
            TokenKind::Builtin => Color32::from_rgb(0, 16, 128),
            TokenKind::Identifier | TokenKind::Whitespace | TokenKind::Punctuation => Color32::from_rgb(30, 30, 30),
        }
    }
}

pub fn highlight(text: &str, dark: bool) -> LayoutJob {
    let mut job: LayoutJob = LayoutJob::default();
    let font: FontId = FontId::monospace(FONT_SIZE);
    for (range, kind) in tokenize(text) {
        job.append(&text[range], 0.0, TextFormat::simple(font.clone(), color(kind, dark)));
    }
    job
}

/// The char index of a 1-based (line, byte column) position, clamped to the text.
pub fn char_index(text: &str, line: u32, column: u32) -> usize {
    let mut chars: usize = 0;
    for (number, line_text) in text.split('\n').enumerate() {
        if number + 1 == line as usize {
            let byte: usize = (column.max(1) as usize - 1).min(line_text.len());
            let byte: usize =
                (0..=byte).rev().find(|candidate: &usize| line_text.is_char_boundary(*candidate)).unwrap_or(0);
            return chars + line_text[..byte].chars().count();
        }
        chars += line_text.chars().count() + 1;
    }
    text.chars().count()
}

/// The end (char index) of the word starting at `start`, at least one char further.
fn word_end(text: &str, start: usize) -> usize {
    let length: usize = text
        .chars()
        .skip(start)
        .take_while(|character: &char| character.is_alphanumeric() || *character == '_')
        .count();
    let available: usize = text.chars().count().saturating_sub(start);
    start + length.max(1).min(available.max(1))
}

fn squiggle(painter: &egui::Painter, left: f32, right: f32, baseline: f32, color: Color32) {
    let mut points: Vec<Pos2> = Vec::new();
    let mut x: f32 = left;
    let mut up: bool = true;
    while x < right {
        points.push(Pos2::new(x, baseline + if up { 0.0 } else { 2.0 }));
        x += 2.0;
        up = !up;
    }
    points.push(Pos2::new(right, baseline + if up { 0.0 } else { 2.0 }));
    painter.add(egui::Shape::line(points, Stroke::new(1.0, color)));
}

impl CodeEditor {
    pub fn request_cursor(&mut self, line: u32, column: u32) {
        self.cursor_request = Some((line, column));
    }

    fn apply_cursor_request(&mut self, ui: &Ui, id: egui::Id, code: &str) {
        let Some((line, column)) = self.cursor_request.take() else {
            return;
        };
        let mut state: egui::text_edit::TextEditState =
            egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
        let cursor: CCursor = CCursor::new(char_index(code, line, column));
        state.cursor.set_char_range(Some(egui::text::CCursorRange::one(cursor)));
        state.store(ui.ctx(), id);
        ui.memory_mut(|memory| memory.request_focus(id));
    }

    /// Shows `code` in an editor of `height` points; returns whether it changed.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        id: egui::Id,
        code: &mut String,
        diagnostics: &[EditorDiagnostic],
        height: f32,
        mut assist: Option<Assist>,
    ) -> bool {
        let dark: bool = ui.visuals().dark_mode;
        let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, wrap_width: f32| -> Arc<Galley> {
            let mut job: LayoutJob = highlight(text.as_str(), dark);
            job.wrap.max_width = wrap_width;
            ui.fonts_mut(|fonts| fonts.layout_job(job))
        };
        self.apply_cursor_request(ui, id, code);
        let keys: PopupKeys = if assist.is_some() { self.assist.take_keys(ui, id) } else { PopupKeys::default() };
        let mut changed: bool = false;
        egui::ScrollArea::both().id_salt(id.with("scroll")).max_height(height).auto_shrink([false, false]).show(
            ui,
            |ui: &mut Ui| {
                ui.horizontal_top(|ui: &mut Ui| {
                    let line_count: usize = code.split('\n').count();
                    let gutter_width: f32 = 8.0 + 8.0 * line_count.to_string().len() as f32;
                    let (gutter, _) = ui.allocate_exact_size(Vec2::new(gutter_width, 0.0), egui::Sense::hover());
                    let output: egui::text_edit::TextEditOutput = egui::TextEdit::multiline(code)
                        .id(id)
                        .code_editor()
                        .lock_focus(true)
                        .desired_width(f32::INFINITY)
                        .desired_rows(((height / (FONT_SIZE + 3.0)) as usize).max(4))
                        .layouter(&mut layouter)
                        .show(ui);
                    changed = output.response.changed();
                    self.paint_gutter(ui, &output, gutter, line_count);
                    self.paint_diagnostics(ui, &output, diagnostics);
                    if let Some(assist) = assist.as_mut() {
                        let cursor: Option<usize> = output.cursor_range.map(|range| range.primary.index.0);
                        if self.assist.update(ui, assist, id, code, cursor, changed, &keys) {
                            changed = true;
                        }
                        let pointer_char: Option<usize> = output
                            .response
                            .hover_pos()
                            .map(|position: Pos2| output.galley.cursor_from_pos(position - output.galley_pos).index.0);
                        self.assist.update_hover(assist, id, code, pointer_char);
                        let cursor_pos: Option<Pos2> = cursor.map(|index: usize| {
                            let rect: Rect = output.galley.pos_from_cursor(CCursor::new(index));
                            output.galley_pos + rect.left_bottom().to_vec2()
                        });
                        self.assist.paint(ui, id, code, cursor, cursor_pos);
                        if self.assist.wants_repaint() || assist.client.is_waiting() {
                            ui.ctx().request_repaint_after(std::time::Duration::from_millis(30));
                        }
                    }
                });
            },
        );
        changed
    }

    fn paint_gutter(&self, ui: &Ui, output: &egui::text_edit::TextEditOutput, gutter: Rect, line_count: usize) {
        let painter: &egui::Painter = ui.painter();
        let text: &str = output.galley.text();
        let mut char_offset: usize = 0;
        let color: Color32 = ui.visuals().weak_text_color();
        for (number, line) in text.split('\n').enumerate().take(line_count) {
            let row: Rect = output.galley.pos_from_cursor(CCursor::new(char_offset));
            let position: Pos2 = Pos2::new(gutter.right() - 4.0, output.galley_pos.y + row.min.y);
            painter.text(
                position,
                egui::Align2::RIGHT_TOP,
                (number + 1).to_string(),
                FontId::monospace(FONT_SIZE),
                color,
            );
            char_offset += line.chars().count() + 1;
        }
    }

    fn paint_diagnostics(&self, ui: &Ui, output: &egui::text_edit::TextEditOutput, diagnostics: &[EditorDiagnostic]) {
        let text: &str = output.galley.text();
        let painter: egui::Painter = ui.painter().with_clip_rect(output.text_clip_rect);
        let pointer: Option<Pos2> = ui.input(|input| input.pointer.hover_pos());
        for diagnostic in diagnostics {
            let start: usize = char_index(text, diagnostic.line, diagnostic.column);
            let end: usize = word_end(text, start);
            let left: Rect = output.galley.pos_from_cursor(CCursor::new(start));
            let right: Rect = output.galley.pos_from_cursor(CCursor::new(end));
            let origin: Vec2 = output.galley_pos.to_vec2();
            let right_x: f32 = if right.min.y == left.min.y { right.min.x } else { left.min.x + 8.0 };
            let color: Color32 =
                if diagnostic.is_error { ui.visuals().error_fg_color } else { ui.visuals().warn_fg_color };
            squiggle(
                &painter,
                origin.x + left.min.x,
                origin.x + right_x.max(left.min.x + 4.0),
                origin.y + left.max.y - 1.0,
                color,
            );
            let area: Rect = Rect::from_min_max(
                Pos2::new(origin.x + left.min.x, origin.y + left.min.y),
                Pos2::new(origin.x + right_x.max(left.min.x + 4.0), origin.y + left.max.y + 2.0),
            );
            if pointer.is_some_and(|position: Pos2| area.contains(position)) {
                output.response.response.clone().on_hover_text_at_pointer(&diagnostic.message);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_cover_the_text() {
        let text: &str =
            "#define X 1\nfloat4 c = Input.Sample(uv); // note\n/* a\n b */ return lerp(c, 2.5e-1, \"s\");";
        let tokens = tokenize(text);
        let rebuilt: String = tokens.iter().map(|(range, _)| &text[range.clone()]).collect();
        assert_eq!(rebuilt, text);
        let kind_of = |word: &str| tokens.iter().find(|(range, _)| &text[range.clone()] == word).map(|(_, kind)| *kind);
        assert_eq!(kind_of("#define X 1"), Some(TokenKind::Preprocessor));
        assert_eq!(kind_of("float4"), Some(TokenKind::Type));
        assert_eq!(kind_of("Input"), Some(TokenKind::Builtin));
        assert_eq!(kind_of("lerp"), Some(TokenKind::Intrinsic));
        assert_eq!(kind_of("return"), Some(TokenKind::Keyword));
        assert_eq!(kind_of("2.5e-1"), None, "the exponent sign splits the number");
        assert_eq!(kind_of("// note"), Some(TokenKind::Comment));
        assert_eq!(kind_of("\"s\""), Some(TokenKind::String));
    }

    #[test]
    fn line_and_column_to_char_index() {
        let text: &str = "ab\ncdé\nf";
        assert_eq!(char_index(text, 1, 1), 0);
        assert_eq!(char_index(text, 2, 3), 5);
        assert_eq!(char_index(text, 3, 1), 7);
        assert_eq!(char_index(text, 9, 1), 8);
    }
}
