//! DXC IntelliSense (diagnostics, completion, hover, signature help) on in-memory HLSL documents.
//!
//! Translated from HLSL-LSP, https://github.com/KStocky/HLSL-LSP at commit
//! bb71964b67e3f2cd4d008ccb25ff2de18dfdb694, MIT licence (Copyright (c) 2026 KStocky; full text in
//! `LICENSE-HLSL-LSP.txt` next to this file):
//! - `src/dxc/intellisense.cpp` + `include/hlsl_intellisense/dxc/intellisense.h`: `Intellisense::parse`,
//!   `TranslationUnit::{reparse, diagnostics, complete, hover_at, signatures_at}`, the result structs, and the
//!   helpers they call (string/BSTR/CoTaskMem owners, `make_source_location`, `map_severity`,
//!   `supports_descriptor_heaps`, `is_missing_descriptor_heap_diagnostic`, `is_null_cursor`,
//!   `safe_diagnostic_location`, `safe_source_range`, `safe_diagnostic_fix_its`, `symbol_container`,
//!   `identifier_at`, `cursor_spelling`, `cursor_display_name`, `cursor_qualified_symbol_name`,
//!   `cursor_formatted_name`, `declaration_header`, `cursor_type`, `cursor_kind`, `callable_cursor`,
//!   `type_cursor`, `trim`, `signature_parameter`, `append_template_parameters`, `signature_from_cursor`,
//!   `append_signature`, `append_named_callables`, `Impl::{rebuild_unsaved_files, unsaved_file_pointers,
//!   parse_translation_unit}`).
//! - `src/workspace/text_position.cpp` → [`text_position`].
//!
//! Not ported: the FXC backend branches, the token-paste diagnostic rewrite (it needs HLSL-LSP's
//! `compilation_info` preprocessing), runtime selection/version info, include resolution (one document per
//! translation unit), and the Linux-only Reparse workaround.

mod bindings;
pub mod text_position;

use std::borrow::Cow;
use std::ffi::{CStr, CString, c_void};
use std::rc::Rc;

use anyhow::{Result, anyhow, bail};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{BOOL, BSTR, HRESULT, Interface, PCSTR, PSTR};

use bindings::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiagnosticSeverity {
    Ignored,
    Note,
    Warning,
    Error,
    Fatal,
}

/// `line`/`column` are 1-based, `column` and `offset` in UTF-8 bytes (DXC's convention).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SourceLocation {
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub offset: u32,
}

/// `start` and `end` are always in the same file.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct SourceRange {
    pub start: SourceLocation,
    pub end: SourceLocation,
}

/// A replacement DXC itself proposes for a diagnostic (rare: some "expected ';'" and "did you mean" errors).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixIt {
    pub range: SourceRange,
    pub replacement_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub location: SourceLocation,
    // IDxcDiagnostic::GetNumRanges/GetRangeAt ranges are never surfaced: GetRangeAt access-violates whenever
    // GetNumRanges is non-zero (seen on DXC 1.9 for several unrelated diagnostics); fix-it ranges are safe.
    pub fix_its: Vec<FixIt>,
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Completion {
    /// The typed text (what to insert).
    pub label: String,
    /// Every chunk concatenated, e.g. "float4 Sample(float2 uv)".
    pub detail: String,
    /// A DXC cursor kind (`DxcCursor_*` in dxcisense.h).
    pub cursor_kind: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hover {
    pub name: String,
    pub qualified_name: String,
    pub display_name: String,
    pub type_: String,
    pub declaration: String,
    pub cursor_kind: u32,
    pub declaration_location: SourceLocation,
    /// Byte offsets of the hovered identifier in the document.
    pub start_offset: u32,
    pub end_offset: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SignatureParameter {
    pub label: String,
    pub name: String,
    pub type_: String,
}

/// One overload. HLSL-LSP computes no active parameter here (the caller counts commas).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signature {
    /// e.g. "float4 Brighten(float4 color, float amount)".
    pub label: String,
    pub qualified_name: String,
    pub cursor_kind: u32,
    pub parameters: Vec<SignatureParameter>,
}

struct SourceFile {
    path: String,
    text: String,
}

// ----------------------------------------------------------------------------------------------------------------
// COM helpers

fn check(result: HRESULT, operation: &str) -> Result<()> {
    if result.is_err() {
        bail!("{operation} failed with HRESULT 0x{:08X}", result.0 as u32);
    }
    Ok(())
}

/// DXC returned success but no object (the C++ dereferences these unchecked).
fn required<T>(value: Option<T>, operation: &str) -> Result<T> {
    value.ok_or_else(|| anyhow!("{operation} returned null"))
}

/// A CoTaskMem-allocated C string (C++ `TaskString`).
struct TaskString(PSTR);

impl TaskString {
    fn view(&self) -> Cow<'_, str> {
        if self.0.is_null() {
            return Cow::Borrowed("");
        }
        String::from_utf8_lossy(unsafe { CStr::from_ptr(self.0.0 as *const _) }.to_bytes())
    }
}

impl Drop for TaskString {
    fn drop(&mut self) {
        unsafe { CoTaskMemFree(Some(self.0.0 as *const c_void)) };
    }
}

// C++ `bstr_to_utf8`: lone surrogates become U+FFFD. (`BSTR` frees itself, so `TaskBstr` is not needed.)
fn bstr_to_utf8(value: &BSTR) -> String {
    let units: &[u16] = value;
    let mut result: String = String::with_capacity(units.len());
    let mut index: usize = 0;
    while index < units.len() {
        let mut code_point: u32 = units[index] as u32;
        if (0xD800..=0xDBFF).contains(&code_point) && index + 1 < units.len() {
            let low: u32 = units[index + 1] as u32;
            if (0xDC00..=0xDFFF).contains(&low) {
                code_point = 0x10000 + ((code_point - 0xD800) << 10) + (low - 0xDC00);
                index += 1;
            } else {
                code_point = 0xFFFD;
            }
        } else if (0xD800..=0xDFFF).contains(&code_point) {
            code_point = 0xFFFD;
        }
        result.push(char::from_u32(code_point).unwrap_or(char::REPLACEMENT_CHARACTER));
        index += 1;
    }
    result
}

/// A CoTaskMem-allocated array of cursors, each released on drop (C++ `TaskCursors`).
struct TaskCursors {
    cursors: *mut Option<IDxcCursor>,
    count: u32,
}

impl TaskCursors {
    fn get(&self, index: u32) -> Option<&IDxcCursor> {
        if self.cursors.is_null() || index >= self.count {
            return None;
        }
        unsafe { (*self.cursors.add(index as usize)).as_ref() }
    }
}

impl Drop for TaskCursors {
    fn drop(&mut self) {
        if self.cursors.is_null() {
            return;
        }
        for index in 0..self.count as usize {
            unsafe { std::ptr::drop_in_place(self.cursors.add(index)) };
        }
        unsafe { CoTaskMemFree(Some(self.cursors as *const c_void)) };
    }
}

fn cursor_children(cursor: &IDxcCursor, skip: u32, top: u32) -> Result<TaskCursors> {
    let mut count: u32 = 0;
    let mut raw_children: *mut Option<IDxcCursor> = std::ptr::null_mut();
    check(unsafe { cursor.GetChildren(skip, top, &mut count, &mut raw_children) }, "GetChildren")?;
    Ok(TaskCursors { cursors: raw_children, count })
}

// ----------------------------------------------------------------------------------------------------------------
// Ported helpers (intellisense.cpp anonymous namespace)

// make_source_location
fn make_source_location(location: &IDxcSourceLocation) -> Result<SourceLocation> {
    let mut file: Option<IDxcFile> = None;
    let mut line: u32 = 0;
    let mut column: u32 = 0;
    let mut offset: u32 = 0;
    check(
        unsafe { location.GetSpellingLocation(&mut file, &mut line, &mut column, &mut offset) },
        "GetSpellingLocation",
    )?;

    let mut file_name: PSTR = PSTR::null();
    if let Some(file) = &file {
        check(unsafe { file.GetName(&mut file_name) }, "GetName")?;
    }
    let owned_file_name: TaskString = TaskString(file_name);

    Ok(SourceLocation { path: owned_file_name.view().into_owned(), line, column, offset })
}

// map_severity
#[allow(non_upper_case_globals)]
fn map_severity(severity: DxcDiagnosticSeverity) -> Result<DiagnosticSeverity> {
    match severity {
        DxcDiagnostic_Ignored => Ok(DiagnosticSeverity::Ignored),
        DxcDiagnostic_Note => Ok(DiagnosticSeverity::Note),
        DxcDiagnostic_Warning => Ok(DiagnosticSeverity::Warning),
        DxcDiagnostic_Error => Ok(DiagnosticSeverity::Error),
        DxcDiagnostic_Fatal => Ok(DiagnosticSeverity::Fatal),
        _ => bail!("DXC returned an unknown diagnostic severity"),
    }
}

// supports_descriptor_heaps: the regex ^[A-Za-z]+_([0-9]+)_([0-9]+|x)$ by hand.
fn supports_descriptor_heaps(target_profile: &str) -> bool {
    let parts: Vec<&str> = target_profile.split('_').collect();
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if parts.len() != 3
        || parts[0].is_empty()
        || !parts[0].bytes().all(|byte| byte.is_ascii_alphabetic())
        || !is_number(parts[1])
        || !(parts[2] == "x" || is_number(parts[2]))
    {
        return false;
    }

    let Ok(major) = parts[1].parse::<u32>() else {
        return false;
    };
    if major > 6 || parts[2] == "x" {
        return true;
    }
    major == 6 && parts[2].parse::<u32>().is_ok_and(|minor| minor >= 6)
}

// is_missing_descriptor_heap_diagnostic
fn is_missing_descriptor_heap_diagnostic(message: &str) -> bool {
    message == "use of undeclared identifier 'ResourceDescriptorHeap'"
        || message == "use of undeclared identifier 'SamplerDescriptorHeap'"
}

// is_null_cursor
fn is_null_cursor(cursor: Option<&IDxcCursor>) -> Result<bool> {
    let Some(cursor) = cursor else {
        return Ok(true);
    };
    let mut is_null: BOOL = BOOL(0);
    check(unsafe { cursor.IsNull(&mut is_null) }, "IsNull")?;
    Ok(is_null.as_bool())
}

/// `cursor` unless it is absent or a null cursor (the C++ `is_null_cursor(x) ? a : x` pattern).
fn non_null_cursor(cursor: Option<IDxcCursor>) -> Result<Option<IDxcCursor>> {
    Ok(if is_null_cursor(cursor.as_ref())? { None } else { cursor })
}

// safe_diagnostic_location: the C++ regex ^(.+):([0-9]+):([0-9]+): on the first line (greedy path: last match).
fn safe_diagnostic_location(diagnostic: &IDxcDiagnostic, fallback_path: &str) -> SourceLocation {
    let fallback = || SourceLocation { path: fallback_path.to_string(), ..SourceLocation::default() };
    let mut formatted: PSTR = PSTR::null();
    let options: DxcDiagnosticDisplayOptions = DxcDiagnostic_DisplaySourceLocation | DxcDiagnostic_DisplayColumn;
    if unsafe { diagnostic.FormatDiagnostic(options, &mut formatted) }.is_err() {
        return fallback();
    }
    let owned_formatted: TaskString = TaskString(formatted);
    let text: Cow<'_, str> = owned_formatted.view();

    let first_line: &str = text.split(['\r', '\n']).next().unwrap_or("");
    let is_number = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    for (colon, _) in first_line.match_indices(':').collect::<Vec<(usize, &str)>>().into_iter().rev() {
        if colon == 0 {
            break;
        }
        let mut fields = first_line[colon + 1..].splitn(3, ':');
        let (Some(line), Some(column), Some(_)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if !is_number(line) || !is_number(column) {
            continue;
        }
        return match (line.parse::<u32>(), column.parse::<u32>()) {
            (Ok(line), Ok(column)) => SourceLocation { path: first_line[..colon].to_string(), line, column, offset: 0 },
            _ => fallback(),
        };
    }
    fallback()
}

// safe_source_range: only ever called on IDxcDiagnostic::GetFixItAt ranges. IDxcDiagnostic::GetRangeAt is never
// called: DXC 1.9 access-violates inside it whenever GetNumRanges reports a non-zero count (reproduced for
// undeclared-member and assignment-in-condition diagnostics); GetNumRanges itself and GetFixItAt's range are safe.
fn safe_source_range(range: Option<&IDxcSourceRange>) -> Result<Option<SourceRange>> {
    let Some(range) = range else {
        return Ok(None);
    };
    let mut is_null: BOOL = BOOL(0);
    check(unsafe { range.IsNull(&mut is_null) }, "IsNull")?;
    if is_null.as_bool() {
        return Ok(None);
    }

    let mut start_location: Option<IDxcSourceLocation> = None;
    let mut end_location: Option<IDxcSourceLocation> = None;
    check(unsafe { range.GetStart(&mut start_location) }, "GetStart")?;
    check(unsafe { range.GetEnd(&mut end_location) }, "GetEnd")?;
    let (Some(start_location), Some(end_location)) = (start_location, end_location) else {
        return Ok(None);
    };

    let start: SourceLocation = make_source_location(&start_location)?;
    let end: SourceLocation = make_source_location(&end_location)?;
    if start.path.is_empty() || end.path.is_empty() || start.path != end.path || end.offset < start.offset {
        return Ok(None);
    }
    Ok(Some(SourceRange { start, end }))
}

// safe_diagnostic_fix_its
fn safe_diagnostic_fix_its(diagnostic: &IDxcDiagnostic) -> Result<Vec<FixIt>> {
    let mut count: u32 = 0;
    check(unsafe { diagnostic.GetNumFixIts(&mut count) }, "GetNumFixIts")?;

    let mut result: Vec<FixIt> = Vec::with_capacity(count as usize);
    for index in 0..count {
        let mut range: Option<IDxcSourceRange> = None;
        let mut text: PSTR = PSTR::null();
        check(unsafe { diagnostic.GetFixItAt(index, &mut range, &mut text) }, "GetFixItAt")?;
        let owned_text: TaskString = TaskString(text);
        let Some(safe_range) = safe_source_range(range.as_ref())? else {
            continue;
        };
        result.push(FixIt { range: safe_range, replacement_text: owned_text.view().into_owned() });
    }
    Ok(result)
}

// symbol_container
fn symbol_container(kind: DxcCursorKind) -> bool {
    kind == DxcCursor_StructDecl
        || kind == DxcCursor_UnionDecl
        || kind == DxcCursor_ClassDecl
        || kind == DxcCursor_EnumDecl
        || kind == DxcCursor_Namespace
        || kind == DxcCursor_ClassTemplate
        || kind == DxcCursor_ClassTemplatePartialSpecialization
}

// is_identifier_character
fn is_identifier_character(character: u8) -> bool {
    character.is_ascii_alphanumeric() || character == b'_'
}

struct IdentifierExtent<'a> {
    name: &'a str,
    start: usize,
    end: usize,
}

fn find_first_line_break(text: &[u8], from: usize) -> Option<usize> {
    text.get(from..)?.iter().position(|&byte| byte == b'\r' || byte == b'\n').map(|index| from + index)
}

// identifier_at: line and column are 1-based, column in bytes.
fn identifier_at<'a>(sources: &'a [SourceFile], path: &str, line: u32, column: u32) -> Option<IdentifierExtent<'a>> {
    let source: &SourceFile = sources.iter().find(|source| source.path == path)?;
    if line == 0 || column == 0 {
        return None;
    }
    let text: &[u8] = source.text.as_bytes();

    let mut line_start: usize = 0;
    for _ in 1..line {
        let line_end: usize = find_first_line_break(text, line_start)?;
        line_start = line_end + 1;
        if text[line_end] == b'\r' && line_start < text.len() && text[line_start] == b'\n' {
            line_start += 1;
        }
    }

    let line_end: usize = find_first_line_break(text, line_start).unwrap_or(text.len());
    let position: usize = line_start + column as usize - 1;
    if position >= line_end || !is_identifier_character(text[position]) {
        return None;
    }

    let mut start: usize = position;
    while start > line_start && is_identifier_character(text[start - 1]) {
        start -= 1;
    }
    let mut end: usize = position + 1;
    while end < line_end && is_identifier_character(text[end]) {
        end += 1;
    }
    Some(IdentifierExtent { name: &source.text[start..end], start, end })
}

// cursor_spelling
fn cursor_spelling(cursor: &IDxcCursor) -> Result<String> {
    let mut spelling: PSTR = PSTR::null();
    check(unsafe { cursor.GetSpelling(&mut spelling) }, "GetSpelling")?;
    Ok(TaskString(spelling).view().into_owned())
}

// cursor_display_name
fn cursor_display_name(cursor: &IDxcCursor) -> Result<String> {
    let mut display_name: BSTR = BSTR::new();
    check(unsafe { cursor.GetDisplayName(&mut display_name) }, "GetDisplayName")?;
    Ok(bstr_to_utf8(&display_name))
}

// cursor_qualified_symbol_name
fn cursor_qualified_symbol_name(cursor: &IDxcCursor) -> Result<String> {
    let mut components: Vec<String> = Vec::new();
    let spelling: String = cursor_spelling(cursor)?;
    if !spelling.is_empty() {
        components.push(spelling);
    }

    let mut current: Option<IDxcCursor> = None;
    check(unsafe { cursor.GetSemanticParent(&mut current) }, "GetSemanticParent")?;
    let mut depth: u32 = 0;
    while depth < 64 {
        let Some(node) = non_null_cursor(current)? else {
            break;
        };
        let kind: DxcCursorKind = cursor_kind(&node)?;
        if symbol_container(kind) || callable_cursor(kind) {
            let spelling: String = cursor_spelling(&node)?;
            if !spelling.is_empty() {
                components.push(spelling);
            }
        }
        let mut parent: Option<IDxcCursor> = None;
        check(unsafe { node.GetSemanticParent(&mut parent) }, "GetSemanticParent")?;
        current = parent;
        depth += 1;
    }

    components.reverse();
    Ok(components.join("::"))
}

// cursor_formatted_name
fn cursor_formatted_name(cursor: &IDxcCursor) -> Result<String> {
    let mut formatted_name: BSTR = BSTR::new();
    check(
        unsafe { cursor.GetFormattedName(DxcCursorFormatting_UseLanguageOptions, &mut formatted_name) },
        "GetFormattedName",
    )?;
    Ok(bstr_to_utf8(&formatted_name))
}

// declaration_header
fn declaration_header(cursor: &IDxcCursor) -> Result<String> {
    let mut result: String = cursor_formatted_name(cursor)?;
    let kind: DxcCursorKind = cursor_kind(cursor)?;
    if (callable_cursor(kind) || symbol_container(kind))
        && let Some(body) = result.find('{')
    {
        result.truncate(body);
    }
    Ok(trim(&result))
}

// cursor_type
fn cursor_type(cursor: &IDxcCursor) -> Result<String> {
    let mut type_: Option<IDxcType> = None;
    check(unsafe { cursor.GetCursorType(&mut type_) }, "GetCursorType")?;
    let Some(type_) = type_ else {
        return Ok(String::new());
    };
    let mut spelling: PSTR = PSTR::null();
    check(unsafe { type_.GetSpelling(&mut spelling) }, "GetSpelling")?;
    Ok(TaskString(spelling).view().into_owned())
}

// cursor_kind
fn cursor_kind(cursor: &IDxcCursor) -> Result<DxcCursorKind> {
    let mut kind: DxcCursorKind = DxcCursor_UnexposedDecl;
    check(unsafe { cursor.GetKind(&mut kind) }, "GetKind")?;
    Ok(kind)
}

// callable_cursor
fn callable_cursor(kind: DxcCursorKind) -> bool {
    kind == DxcCursor_FunctionDecl
        || kind == DxcCursor_CXXMethod
        || kind == DxcCursor_Constructor
        || kind == DxcCursor_ConversionFunction
        || kind == DxcCursor_FunctionTemplate
}

// type_cursor
fn type_cursor(kind: DxcCursorKind) -> bool {
    kind == DxcCursor_StructDecl
        || kind == DxcCursor_UnionDecl
        || kind == DxcCursor_ClassDecl
        || kind == DxcCursor_ClassTemplate
        || kind == DxcCursor_ClassTemplatePartialSpecialization
}

// trim: spaces and tabs only.
fn trim(value: &str) -> String {
    value.trim_matches([' ', '\t']).to_string()
}

// signature_parameter
fn signature_parameter(cursor: &IDxcCursor) -> Result<SignatureParameter> {
    let name: String = cursor_spelling(cursor)?;
    let type_: String = cursor_type(cursor)?;
    let mut label: String = cursor_formatted_name(cursor)?;
    if label.is_empty() {
        label = type_.clone();
        if !name.is_empty() {
            if !label.is_empty() {
                label.push(' ');
            }
            label += &name;
        }
    }
    Ok(SignatureParameter { label, name, type_ })
}

const PAGE_SIZE: u32 = 256;

// append_template_parameters
fn append_template_parameters(cursor: &IDxcCursor, parameters: &mut Vec<SignatureParameter>) -> Result<bool> {
    let mut skip: u32 = 0;
    loop {
        let children: TaskCursors = cursor_children(cursor, skip, PAGE_SIZE)?;
        for index in 0..children.count {
            if let Some(child) = children.get(index)
                && cursor_kind(child)? == DxcCursor_ParmDecl
            {
                parameters.push(signature_parameter(child)?);
            }
        }
        if children.count < PAGE_SIZE {
            return Ok(true);
        }
        let Some(next) = skip.checked_add(PAGE_SIZE) else {
            return Ok(false);
        };
        skip = next;
    }
}

// signature_from_cursor
fn signature_from_cursor(cursor: &IDxcCursor) -> Result<Option<Signature>> {
    let kind: DxcCursorKind = cursor_kind(cursor)?;
    let mut qualified_name: String = cursor_qualified_symbol_name(cursor)?;
    if qualified_name.is_empty() {
        qualified_name = cursor_spelling(cursor)?;
    }
    let mut parameters: Vec<SignatureParameter> = Vec::new();

    let mut argument_count: i32 = 0;
    check(unsafe { cursor.GetNumArguments(&mut argument_count) }, "GetNumArguments")?;
    if argument_count < 0 {
        if kind != DxcCursor_FunctionTemplate || !append_template_parameters(cursor, &mut parameters)? {
            return Ok(None);
        }
    } else {
        parameters.reserve(argument_count as usize);
        for index in 0..argument_count {
            let mut argument: Option<IDxcCursor> = None;
            check(unsafe { cursor.GetArgumentAt(index, &mut argument) }, "GetArgumentAt")?;
            let Some(argument) = non_null_cursor(argument)? else {
                return Ok(None);
            };
            parameters.push(signature_parameter(&argument)?);
        }
    }

    let mut return_type: String = String::new();
    if kind != DxcCursor_Constructor {
        let type_: String = cursor_type(cursor)?;
        if let Some(open) = type_.find('(') {
            return_type = trim(&type_[..open]);
        }
    }
    let mut label: String = String::new();
    if !return_type.is_empty() {
        label = return_type;
        label.push(' ');
    }
    label += &qualified_name;
    label.push('(');
    let parameter_labels: Vec<&str> = parameters.iter().map(|parameter| parameter.label.as_str()).collect();
    label += &parameter_labels.join(", ");
    label.push(')');
    Ok(Some(Signature { label, qualified_name, cursor_kind: kind, parameters }))
}

// append_signature
fn append_signature(result: &mut Vec<Signature>, cursor: &IDxcCursor) -> Result<()> {
    let Some(signature) = signature_from_cursor(cursor)? else {
        return Ok(());
    };
    if !result.iter().any(|existing| existing.label == signature.label) {
        result.push(signature);
    }
    Ok(())
}

// append_named_callables
fn append_named_callables(
    parent: &IDxcCursor,
    name: &str,
    result: &mut Vec<Signature>,
    depth: u32,
    recursive: bool,
) -> Result<()> {
    if depth >= 64 {
        return Ok(());
    }
    let mut skip: u32 = 0;
    loop {
        let children: TaskCursors = cursor_children(parent, skip, PAGE_SIZE)?;
        for index in 0..children.count {
            let Some(child) = children.get(index) else {
                continue;
            };
            let kind: DxcCursorKind = cursor_kind(child)?;
            if callable_cursor(kind) && cursor_spelling(child)? == name {
                append_signature(result, child)?;
            }
            if recursive && !callable_cursor(kind) {
                append_named_callables(child, name, result, depth + 1, true)?;
            }
        }
        if children.count < PAGE_SIZE {
            return Ok(());
        }
        let Some(next) = skip.checked_add(PAGE_SIZE) else {
            return Ok(());
        };
        skip = next;
    }
}

/// The `-T` profile among DXC arguments (the C++ reads it from `CompilerOptions::target_profile`).
fn target_profile(arguments: &[String]) -> &str {
    for (index, argument) in arguments.iter().enumerate() {
        if argument == "-T" {
            return arguments.get(index + 1).map(String::as_str).unwrap_or("");
        }
        if let Some(profile) = argument.strip_prefix("-T") {
            return profile;
        }
    }
    ""
}

// ----------------------------------------------------------------------------------------------------------------
// Intellisense / TranslationUnit

// Intellisense::Impl (runtime selection and version query not ported: dxc.rs loads the DLL).
struct IntellisenseImpl {
    intellisense: IDxcIntelliSense,
    index: IDxcIndex,
}

/// DXC's IntelliSense component and one index. Single-threaded: create and use on one thread.
pub struct Intellisense {
    implementation: Rc<IntellisenseImpl>,
}

/// One parsed in-memory document.
pub struct TranslationUnit {
    owner: Rc<IntellisenseImpl>,
    root_path: String,
    sources: Vec<SourceFile>,
    arguments: Vec<String>,
    descriptor_heaps_supported: bool,
    unsaved_files: Vec<IDxcUnsavedFile>,
    translation_unit: Option<IDxcTranslationUnit>,
}

impl Intellisense {
    pub fn new() -> Result<Intellisense> {
        let intellisense: IDxcIntelliSense = crate::dxc::create_instance(&CLSID_DxcIntelliSense)?;
        let mut index: Option<IDxcIndex> = None;
        check(unsafe { intellisense.CreateIndex(&mut index) }, "CreateIndex")?;
        let index: IDxcIndex = required(index, "CreateIndex")?;
        Ok(Intellisense { implementation: Rc::new(IntellisenseImpl { intellisense, index }) })
    }

    /// One in-memory document; `arguments` are DXC command-line args (e.g. ["-HV","2021","-T","cs_6_6","-E","__Kernel"]).
    pub fn parse(&self, path: &str, text: &str, arguments: &[String]) -> Result<TranslationUnit> {
        let mut implementation: TranslationUnit = TranslationUnit {
            owner: self.implementation.clone(),
            root_path: path.to_string(),
            sources: vec![SourceFile { path: path.to_string(), text: text.to_string() }],
            arguments: arguments.to_vec(),
            descriptor_heaps_supported: supports_descriptor_heaps(target_profile(arguments)),
            unsaved_files: Vec::new(),
            translation_unit: None,
        };
        implementation.rebuild_unsaved_files()?;

        // The IntelliSense index (IDxcIndex::ParseTranslationUnit) fails outright when an explicit entry point is
        // present, separated ("-E" "entry") or joined ("-Eentry"), so both are stripped, along with the SPIR-V
        // flags, "-Qstrip_reflect" and "-force-rootsig-ver" (which the parsing index does not recognize either).
        let mut stripped: Vec<String> = Vec::with_capacity(implementation.arguments.len());
        let mut iterator = implementation.arguments.drain(..).peekable();
        while let Some(argument) = iterator.next() {
            if (argument == "-E" || argument == "-force-rootsig-ver") && iterator.peek().is_some() {
                iterator.next();
            } else {
                stripped.push(argument);
            }
        }
        drop(iterator);
        stripped.retain(|argument| {
            !(argument == "-spirv"
                || argument == "-Qstrip_reflect"
                || argument.starts_with("-fspv-")
                || (argument.starts_with("-E") && argument.len() > 2))
        });
        implementation.arguments = stripped;
        implementation.parse_translation_unit()?;
        Ok(implementation)
    }
}

impl TranslationUnit {
    fn translation_unit(&self) -> Result<&IDxcTranslationUnit> {
        self.translation_unit.as_ref().ok_or_else(|| anyhow!("the translation unit was not parsed"))
    }

    // Impl::rebuild_unsaved_files (DXC copies the name and contents)
    fn rebuild_unsaved_files(&mut self) -> Result<()> {
        self.unsaved_files.clear();
        self.unsaved_files.reserve(self.sources.len());
        for source in &self.sources {
            let path: CString = CString::new(source.path.as_str())?;
            let length: u32 = u32::try_from(source.text.len()).map_err(|_| anyhow!("the document is too large"))?;
            let mut unsaved_file: Option<IDxcUnsavedFile> = None;
            check(
                unsafe {
                    self.owner.intellisense.CreateUnsavedFile(
                        PCSTR(path.as_ptr() as *const u8),
                        PCSTR(source.text.as_ptr()),
                        length,
                        &mut unsaved_file,
                    )
                },
                "CreateUnsavedFile",
            )?;
            self.unsaved_files.push(required(unsaved_file, "CreateUnsavedFile")?);
        }
        Ok(())
    }

    // Impl::unsaved_file_pointers
    fn unsaved_file_pointers(&self) -> Vec<*mut c_void> {
        self.unsaved_files.iter().map(|file| file.as_raw()).collect()
    }

    // Impl::parse_translation_unit
    fn parse_translation_unit(&mut self) -> Result<()> {
        let arguments: Vec<CString> =
            self.arguments.iter().map(|argument| CString::new(argument.as_str())).collect::<Result<_, _>>()?;
        let argument_pointers: Vec<PCSTR> =
            arguments.iter().map(|argument| PCSTR(argument.as_ptr() as *const u8)).collect();
        let file_pointers: Vec<*mut c_void> = self.unsaved_file_pointers();
        let root_path: CString = CString::new(self.root_path.as_str())?;

        let mut translation_unit: Option<IDxcTranslationUnit> = None;
        check(
            unsafe {
                self.owner.index.ParseTranslationUnit(
                    PCSTR(root_path.as_ptr() as *const u8),
                    argument_pointers.as_ptr(),
                    argument_pointers.len() as i32,
                    file_pointers.as_ptr(),
                    file_pointers.len() as u32,
                    DxcTranslationUnitFlags_UseCallerThread | DxcTranslationUnitFlags_DetailedPreprocessingRecord,
                    &mut translation_unit,
                )
            },
            "ParseTranslationUnit",
        )?;
        self.translation_unit = Some(required(translation_unit, "ParseTranslationUnit")?);
        Ok(())
    }

    /// Replaces the document's text and reparses it in place (DXC's native Reparse: the Windows path in the C++;
    /// its Linux workaround, a full re-parse, is not ported).
    pub fn reparse(&mut self, text: &str) -> Result<()> {
        self.sources = vec![SourceFile { path: self.root_path.clone(), text: text.to_string() }];
        self.rebuild_unsaved_files()?;
        let pointers: Vec<*mut c_void> = self.unsaved_file_pointers();
        check(unsafe { self.translation_unit()?.Reparse(pointers.as_ptr(), pointers.len() as u32) }, "Reparse")
    }

    pub fn diagnostics(&self) -> Result<Vec<Diagnostic>> {
        let translation_unit: &IDxcTranslationUnit = self.translation_unit()?;
        let mut count: u32 = 0;
        check(unsafe { translation_unit.GetNumDiagnostics(&mut count) }, "GetNumDiagnostics")?;

        let mut result: Vec<Diagnostic> = Vec::with_capacity(count as usize);
        for index in 0..count {
            let mut diagnostic: Option<IDxcDiagnostic> = None;
            check(unsafe { translation_unit.GetDiagnostic(index, &mut diagnostic) }, "GetDiagnostic")?;
            let diagnostic: IDxcDiagnostic = required(diagnostic, "GetDiagnostic")?;

            let mut severity: DxcDiagnosticSeverity = 0;
            check(unsafe { diagnostic.GetSeverity(&mut severity) }, "GetSeverity")?;

            let mut spelling: PSTR = PSTR::null();
            check(unsafe { diagnostic.GetSpelling(&mut spelling) }, "GetSpelling")?;
            let owned_spelling: TaskString = TaskString(spelling);
            if self.descriptor_heaps_supported && is_missing_descriptor_heap_diagnostic(&owned_spelling.view()) {
                continue;
            }

            result.push(Diagnostic {
                severity: map_severity(severity)?,
                message: owned_spelling.view().into_owned(),
                location: safe_diagnostic_location(&diagnostic, &self.root_path),
                fix_its: safe_diagnostic_fix_its(&diagnostic)?,
                source: "dxc".to_string(),
            });
        }
        Ok(result)
    }

    /// line and column 1-based; column is a UTF-8 byte column (as DXC uses).
    pub fn complete(&self, line: u32, column: u32) -> Result<Vec<Completion>> {
        let translation_unit: &IDxcTranslationUnit = self.translation_unit()?;
        let unsaved_files: Vec<*mut c_void> = self.unsaved_file_pointers();
        let owned_path: CString = CString::new(self.root_path.as_str())?;
        let mut results: Option<IDxcCodeCompleteResults> = None;
        check(
            unsafe {
                translation_unit.CodeCompleteAt(
                    PCSTR(owned_path.as_ptr() as *const u8),
                    line,
                    column,
                    unsaved_files.as_ptr(),
                    unsaved_files.len() as u32,
                    DxcCodeCompleteFlags_None,
                    &mut results,
                )
            },
            "CodeCompleteAt",
        )?;
        let results: IDxcCodeCompleteResults = required(results, "CodeCompleteAt")?;

        let mut result_count: u32 = 0;
        check(unsafe { results.GetNumResults(&mut result_count) }, "GetNumResults")?;

        let mut completions: Vec<Completion> = Vec::with_capacity(result_count as usize);
        for result_index in 0..result_count {
            let mut result: Option<IDxcCompletionResult> = None;
            check(unsafe { results.GetResultAt(result_index, &mut result) }, "GetResultAt")?;
            let result: IDxcCompletionResult = required(result, "GetResultAt")?;

            let mut cursor_kind: DxcCursorKind = DxcCursor_UnexposedDecl;
            check(unsafe { result.GetCursorKind(&mut cursor_kind) }, "GetCursorKind")?;

            let mut completion_string: Option<IDxcCompletionString> = None;
            check(unsafe { result.GetCompletionString(&mut completion_string) }, "GetCompletionString")?;
            let completion_string: IDxcCompletionString = required(completion_string, "GetCompletionString")?;

            let mut chunk_count: u32 = 0;
            check(unsafe { completion_string.GetNumCompletionChunks(&mut chunk_count) }, "GetNumCompletionChunks")?;

            let mut completion: Completion = Completion { label: String::new(), detail: String::new(), cursor_kind };
            for chunk_index in 0..chunk_count {
                let mut chunk_kind: DxcCompletionChunkKind = 0;
                check(
                    unsafe { completion_string.GetCompletionChunkKind(chunk_index, &mut chunk_kind) },
                    "GetCompletionChunkKind",
                )?;

                let mut chunk_text: PSTR = PSTR::null();
                check(
                    unsafe { completion_string.GetCompletionChunkText(chunk_index, &mut chunk_text) },
                    "GetCompletionChunkText",
                )?;
                let owned_chunk_text: TaskString = TaskString(chunk_text);
                completion.detail += &owned_chunk_text.view();
                if chunk_kind == DxcCompletionChunk_TypedText {
                    completion.label = owned_chunk_text.view().into_owned();
                }
            }
            if !completion.label.is_empty() {
                completions.push(completion);
            }
        }
        Ok(completions)
    }

    /// The cursor under (1-based line, byte column) and its referenced declaration, if it is a reference.
    fn target_at(&self, line: u32, column: u32) -> Result<Option<IDxcCursor>> {
        let translation_unit: &IDxcTranslationUnit = self.translation_unit()?;
        let owned_path: CString = CString::new(self.root_path.as_str())?;
        let mut file: Option<IDxcFile> = None;
        check(unsafe { translation_unit.GetFile(PCSTR(owned_path.as_ptr() as *const u8), &mut file) }, "GetFile")?;
        let file: IDxcFile = required(file, "GetFile")?;
        let mut location: Option<IDxcSourceLocation> = None;
        check(unsafe { translation_unit.GetLocation(file.as_raw(), line, column, &mut location) }, "GetLocation")?;
        let location: IDxcSourceLocation = required(location, "GetLocation")?;
        let mut cursor: Option<IDxcCursor> = None;
        check(
            unsafe { translation_unit.GetCursorForLocation(location.as_raw(), &mut cursor) },
            "GetCursorForLocation",
        )?;
        let Some(cursor) = non_null_cursor(cursor)? else {
            return Ok(None);
        };

        let mut referenced: Option<IDxcCursor> = None;
        check(unsafe { cursor.GetReferencedCursor(&mut referenced) }, "GetReferencedCursor")?;
        Ok(Some(non_null_cursor(referenced)?.unwrap_or(cursor)))
    }

    /// line and column 1-based (UTF-8 byte column); `None` off an identifier.
    pub fn hover_at(&self, line: u32, column: u32) -> Result<Option<Hover>> {
        let Some(identifier) = identifier_at(&self.sources, &self.root_path, line, column) else {
            return Ok(None);
        };
        let (Ok(start_offset), Ok(end_offset)) = (u32::try_from(identifier.start), u32::try_from(identifier.end))
        else {
            bail!("The hover source file is too large");
        };

        let Some(target) = self.target_at(line, column)? else {
            return Ok(None);
        };
        let name: String = cursor_spelling(&target)?;
        if name.is_empty() {
            return Ok(None);
        }

        let mut declaration_location: SourceLocation = SourceLocation::default();
        let mut target_location: Option<IDxcSourceLocation> = None;
        check(unsafe { target.GetLocation(&mut target_location) }, "GetLocation")?;
        if let Some(target_location) = &target_location {
            let mut location_is_null: BOOL = BOOL(0);
            check(unsafe { target_location.IsNull(&mut location_is_null) }, "IsNull")?;
            if !location_is_null.as_bool() {
                declaration_location = make_source_location(target_location)?;
            }
        }

        Ok(Some(Hover {
            name,
            qualified_name: cursor_qualified_symbol_name(&target)?,
            display_name: cursor_display_name(&target)?,
            type_: cursor_type(&target)?,
            declaration: declaration_header(&target)?,
            cursor_kind: cursor_kind(&target)?,
            declaration_location,
            start_offset,
            end_offset,
        }))
    }

    /// The overloads of the callable (or constructors of the type) named by the identifier at (1-based line,
    /// byte column): point it at the callee's name, not inside the argument list.
    pub fn signatures_at(&self, line: u32, column: u32) -> Result<Vec<Signature>> {
        let Some(identifier) = identifier_at(&self.sources, &self.root_path, line, column) else {
            return Ok(Vec::new());
        };
        let Some(target) = self.target_at(line, column)? else {
            return Ok(Vec::new());
        };
        let target_kind: DxcCursorKind = cursor_kind(&target)?;

        let mut result: Vec<Signature> = Vec::new();
        if callable_cursor(target_kind) {
            append_signature(&mut result, &target)?;
            let mut parent: Option<IDxcCursor> = None;
            check(unsafe { target.GetSemanticParent(&mut parent) }, "GetSemanticParent")?;
            if let Some(parent) = non_null_cursor(parent)? {
                append_named_callables(&parent, identifier.name, &mut result, 0, false)?;
            }
        } else if type_cursor(target_kind) {
            append_named_callables(&target, identifier.name, &mut result, 0, false)?;
        }

        if result.is_empty() {
            let mut root: Option<IDxcCursor> = None;
            check(unsafe { self.translation_unit()?.GetCursor(&mut root) }, "GetCursor")?;
            let root: IDxcCursor = required(root, "GetCursor")?;
            append_named_callables(&root, identifier.name, &mut result, 0, true)?;
        }
        Ok(result)
    }
}
