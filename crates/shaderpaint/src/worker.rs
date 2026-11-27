//! `shaderpaint --worker`: the IntelliSense worker process (see `language`). Reads one JSON `Request` per line on
//! stdin, answers one JSON `Response` per line on stdout. Translation units stay alive per document and are
//! reparsed when their text changes.

use std::collections::HashMap;
use std::io::{BufRead, Write};

use anyhow::Result;
use shaderpaint_core::intellisense::{self, Intellisense, TranslationUnit};

use crate::code_editor::INTRINSICS;
use shaderpaint_core::language::{
    Answer, CompletionItem, DiagnosticInfo, HoverInfo, Position, Query, Request, Response, SignatureInfo,
};

struct Unit {
    text: String,
    arguments: Vec<String>,
    unit: TranslationUnit,
}

fn unit<'a>(
    intellisense: &Intellisense,
    units: &'a mut HashMap<String, Unit>,
    request: &Request,
) -> Result<&'a mut TranslationUnit> {
    let reusable: bool = units.get(&request.document).is_some_and(|unit: &Unit| unit.arguments == request.arguments);
    if reusable {
        let entry: &mut Unit = units.get_mut(&request.document).expect("checked");
        if entry.text != request.text {
            entry.unit.reparse(&request.text)?;
            entry.text = request.text.clone();
        }
    } else {
        let path: String = format!("{}.hlsl", request.document.replace(['/', '\\', ':'], "_"));
        let parsed: TranslationUnit = intellisense.parse(&path, &request.text, &request.arguments)?;
        units.insert(
            request.document.clone(),
            Unit { text: request.text.clone(), arguments: request.arguments.clone(), unit: parsed },
        );
    }
    Ok(&mut units.get_mut(&request.document).expect("inserted").unit)
}

fn answer(intellisense: &Intellisense, units: &mut HashMap<String, Unit>, request: &Request) -> Result<Answer> {
    match &request.query {
        Query::Crash => std::process::abort(),
        Query::Hang => loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        },
        Query::Complete(Position { line, column }) => {
            let completions: Vec<intellisense::Completion> =
                unit(intellisense, units, request)?.complete(*line, *column)?;
            let mut items: Vec<CompletionItem> = completions.into_iter().map(completion_item).collect();
            // DXC resolves intrinsics lazily by name: CodeCompleteAt never lists them
            if !is_member_access(&request.text, *line, *column) {
                items.extend(INTRINSICS.iter().map(|name: &&str| CompletionItem {
                    label: name.to_string(),
                    detail: "intrinsic".into(),
                    kind: 0,
                }));
            }
            Ok(Answer::Completions(items))
        }
        Query::Hover(Position { line, column }) => {
            let hover: Option<intellisense::Hover> = unit(intellisense, units, request)?.hover_at(*line, *column)?;
            Ok(Answer::Hover(hover.map(hover_info)))
        }
        Query::Signatures(Position { line, column }) => {
            let signatures: Vec<intellisense::Signature> =
                unit(intellisense, units, request)?.signatures_at(*line, *column)?;
            Ok(Answer::Signatures(signatures.into_iter().map(signature_info).collect()))
        }
        Query::Diagnostics => {
            let diagnostics: Vec<intellisense::Diagnostic> = unit(intellisense, units, request)?.diagnostics()?;
            Ok(Answer::Diagnostics(diagnostics.into_iter().map(diagnostic_info).collect()))
        }
    }
}

/// The worker's main loop; returns when stdin closes (the app exited or dropped the worker).
pub fn run_worker() -> Result<()> {
    let intellisense: Intellisense = Intellisense::new()?;
    let mut units: HashMap<String, Unit> = HashMap::new();
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line: String = line?;
        let response: Response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => {
                let result: std::result::Result<Answer, String> =
                    answer(&intellisense, &mut units, &request).map_err(|error| format!("{error:#}"));
                if result.is_err() {
                    // A unit that failed may be in a bad state: parse it again next time
                    units.remove(&request.document);
                }
                Response { id: request.id, result }
            }
            Err(error) => Response { id: 0, result: Err(format!("bad request: {error}")) },
        };
        serde_json::to_writer(&mut stdout, &response)?;
        stdout.write_all(b"\n")?;
        stdout.flush()?;
    }
    Ok(())
}

/// Whether the completion position follows a `.` (member completion).
fn is_member_access(text: &str, line: u32, column: u32) -> bool {
    let Some(line_text) = text.split('\n').nth(line.saturating_sub(1) as usize) else {
        return false;
    };
    let end: usize = (column.saturating_sub(1) as usize).min(line_text.len());
    line_text.is_char_boundary(end) && line_text[..end].trim_end().ends_with('.')
}

/// DXC's completion strings concatenate the result type and the name ("float4Load(int2 pixel)"): separate them.
fn spaced_detail(label: &str, detail: &str) -> String {
    match detail.find(label) {
        Some(position) if position > 0 && !detail[..position].ends_with([' ', ':', '&', '*']) => {
            format!("{} {}", &detail[..position], &detail[position..])
        }
        _ => detail.to_string(),
    }
}

fn completion_item(completion: intellisense::Completion) -> CompletionItem {
    let detail: String = spaced_detail(&completion.label, &completion.detail);
    CompletionItem { label: completion.label, detail, kind: completion.cursor_kind }
}

fn hover_info(hover: intellisense::Hover) -> HoverInfo {
    HoverInfo { display_name: hover.display_name, type_name: hover.type_, declaration: hover.declaration }
}

fn signature_info(signature: intellisense::Signature) -> SignatureInfo {
    SignatureInfo {
        label: signature.label,
        parameters: signature.parameters.into_iter().map(|parameter| parameter.label).collect(),
        // The C++ computes none: the editor counts commas
        active_parameter: None,
    }
}

fn diagnostic_info(diagnostic: intellisense::Diagnostic) -> DiagnosticInfo {
    DiagnosticInfo {
        line: diagnostic.location.line,
        column: diagnostic.location.column,
        is_error: matches!(
            diagnostic.severity,
            intellisense::DiagnosticSeverity::Error | intellisense::DiagnosticSeverity::Fatal
        ),
        message: diagnostic.message,
    }
}
