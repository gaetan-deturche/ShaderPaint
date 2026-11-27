//! DXC IntelliSense port on the real dxcompiler.dll (third_party/dxc via SHADERPAINT_DXC_DIR).

use std::time::{Duration, Instant};

use shaderpaint_core::intellisense::{
    Completion, Diagnostic, DiagnosticSeverity, Hover, Intellisense, Signature, TranslationUnit,
};

const PATH: &str = "document.hlsl";

const PRELUDE: &str = "\
struct Image { uint __Slot; float2 Size; float2 TexelSize; float4 Sample(float2 uv) { return 0; } float4 Load(int2 pixel) { return 0; } };
static Image Input;
static float Gain;
float4 Brighten(float4 color, float amount) { return color * amount; }
float4 Main(uint2 pixel, float2 uv)
{
";

/// The prelude (lines 1-6), then `body` as line 7, then the closing brace.
fn document(body: &str) -> String {
    format!("{PRELUDE}{body}\n}}\n")
}

fn arguments() -> Vec<String> {
    ["-HV", "2021", "-T", "cs_6_6", "-E", "__Kernel"].iter().map(|argument| argument.to_string()).collect()
}

fn parse(intellisense: &Intellisense, text: &str) -> TranslationUnit {
    intellisense.parse(PATH, text, &arguments()).expect("parse")
}

fn labels(completions: &[Completion]) -> Vec<&str> {
    completions.iter().map(|completion| completion.label.as_str()).collect()
}

fn errors(diagnostics: &[Diagnostic]) -> Vec<&Diagnostic> {
    diagnostics.iter().filter(|diagnostic| diagnostic.severity >= DiagnosticSeverity::Error).collect()
}

#[test]
fn member_completion() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    let body: &str = "    float4 color = Input.";
    let unit: TranslationUnit = parse(&intellisense, &document(body));
    let completions: Vec<Completion> = unit.complete(7, body.len() as u32 + 1).unwrap();
    let names: Vec<&str> = labels(&completions);
    for expected in ["Sample", "Load", "Size", "TexelSize"] {
        assert!(names.contains(&expected), "{expected} missing from {names:?}");
    }
    let sample: &Completion = completions.iter().find(|completion| completion.label == "Sample").unwrap();
    assert!(sample.detail.contains("float2 uv"), "{sample:?}");
}

#[test]
fn global_completion() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    let unit: TranslationUnit = parse(&intellisense, &document("    "));
    let completions: Vec<Completion> = unit.complete(7, 5).unwrap();
    let names: Vec<&str> = labels(&completions);
    // HLSL intrinsics (lerp, saturate...) are not enumerated: DXC resolves them lazily by name.
    for expected in ["Gain", "Brighten", "Input", "pixel", "Image", "float4", "Texture2D"] {
        assert!(names.contains(&expected), "{expected} missing from {names:?}");
    }
}

#[test]
fn diagnostics_and_reparse() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    let good: String = document("    return Brighten(Input.Load(pixel), Gain);");
    let mut unit: TranslationUnit = parse(&intellisense, &good);
    assert!(errors(&unit.diagnostics().unwrap()).is_empty(), "{:?}", unit.diagnostics().unwrap());

    let broken: String = document("    return Brighten(Input.Load(pixel), Gian);");
    unit.reparse(&broken).unwrap();
    let diagnostics: Vec<Diagnostic> = unit.diagnostics().unwrap();
    let broken_errors: Vec<&Diagnostic> = errors(&diagnostics);
    assert_eq!(broken_errors.len(), 1, "{diagnostics:?}");
    let error: &Diagnostic = broken_errors[0];
    assert!(error.message.contains("'Gian'"), "{error:?}");
    assert_eq!((error.location.path.as_str(), error.location.line, error.location.column), (PATH, 7, 40));
    assert_eq!(error.source, "dxc");

    unit.reparse(&good).unwrap();
    assert!(errors(&unit.diagnostics().unwrap()).is_empty());
}

#[test]
fn diagnostics_on_unfinished_code_and_ranges() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    // Undeclared members and assignments in conditions report source ranges (GetRangeAt crashes on those).
    let body: &str = "    float4 color = Input.;\n    if (pixel.x = 1) { return Input.Missing; }\n    return color";
    let unit: TranslationUnit = parse(&intellisense, &document(body));
    let diagnostics: Vec<Diagnostic> = unit.diagnostics().unwrap();
    assert!(!errors(&diagnostics).is_empty());
    for diagnostic in &diagnostics {
        assert_eq!(diagnostic.location.path, PATH, "{diagnostic:?}");
        assert!((7..=10).contains(&diagnostic.location.line), "{diagnostic:?}");
        assert!(diagnostic.location.column >= 1, "{diagnostic:?}");
    }
    assert!(diagnostics.iter().any(|diagnostic| diagnostic.message.contains("Missing")), "{diagnostics:?}");
}

#[test]
fn hover() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    let body: &str = "    return Input.Load(pixel) * Gain;";
    let unit: TranslationUnit = parse(&intellisense, &document(body));

    let use_column: u32 = body.find("Gain").unwrap() as u32 + 2;
    let hover: Hover = unit.hover_at(7, use_column).unwrap().expect("hover on a use of Gain");
    assert_eq!((hover.name.as_str(), hover.type_.as_str()), ("Gain", "float"), "{hover:?}");
    assert_eq!(hover.declaration_location.line, 3, "{hover:?}");
    let offset: usize = document(body).find("* Gain").unwrap() + 2;
    assert_eq!((hover.start_offset as usize, hover.end_offset as usize), (offset, offset + 4));

    let declaration: Hover = unit.hover_at(3, 14).unwrap().expect("hover on the declaration of Gain");
    assert_eq!(declaration.type_, "float", "{declaration:?}");

    let method: Hover = unit.hover_at(7, body.find("Load").unwrap() as u32 + 1).unwrap().expect("hover on Load");
    assert_eq!(method.qualified_name, "Image::Load", "{method:?}");

    assert!(unit.hover_at(7, 1).unwrap().is_none(), "whitespace has no hover");
}

#[test]
fn signature_help() {
    let intellisense: Intellisense = Intellisense::new().unwrap();
    let body: &str = "    return Brighten(Input.Load(pixel), ";
    let unit: TranslationUnit = parse(&intellisense, &document(body));
    let signatures: Vec<Signature> = unit.signatures_at(7, body.find("Brighten").unwrap() as u32 + 1).unwrap();
    assert_eq!(signatures.len(), 1, "{signatures:?}");
    let signature: &Signature = &signatures[0];
    assert_eq!(signature.label, "float4 Brighten(float4 color, float amount)");
    let parameters: Vec<&str> = signature.parameters.iter().map(|parameter| parameter.name.as_str()).collect();
    assert_eq!(parameters, ["color", "amount"]);
    assert_eq!(signature.parameters[1].type_, "float");
}

#[test]
fn timing_on_a_150_line_document() {
    let mut text: String = PRELUDE.replace("float4 Main(uint2 pixel, float2 uv)\n{\n", "");
    for index in 0..35 {
        text += &format!(
            "float4 Helper{index}(float4 value, float scale)\n{{\n    float4 result = value * scale + Gain;\n    return Brighten(result, {index}.0);\n}}\n"
        );
    }
    text += "float4 Main(uint2 pixel, float2 uv)\n{\n    float4 color = Input.\n}\n";
    let line_count: usize = text.lines().count();
    let completion_line: u32 = line_count as u32 - 1;

    let intellisense: Intellisense = Intellisense::new().unwrap();
    let start: Instant = Instant::now();
    let mut unit: TranslationUnit = parse(&intellisense, &text);
    let parsed: Duration = start.elapsed();
    let completions: Vec<Completion> = unit.complete(completion_line, 26).unwrap();
    let completed: Duration = start.elapsed() - parsed;
    unit.reparse(&text).unwrap();
    let reparsed: Duration = start.elapsed() - parsed - completed;
    let diagnostics: Vec<Diagnostic> = unit.diagnostics().unwrap();
    eprintln!(
        "{line_count} lines: parse {parsed:?}, complete {completed:?} ({} items), reparse {reparsed:?}, {} diagnostics",
        completions.len(),
        diagnostics.len()
    );
    assert!(labels(&completions).contains(&"TexelSize"));
}
