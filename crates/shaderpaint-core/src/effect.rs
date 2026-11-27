//! Effects: a typed parameter table, a Common tab and pass tabs that hold only `main`'s body. The app generates
//! every pass's HLSL (prelude + kernel); `#line` directives map DXC's messages back to the tab and line.

use std::collections::HashSet;

use crate::compute::KERNEL_ROOT_SIGNATURE;
use crate::gpu::SHADER_VISIBLE_DESCRIPTORS;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum ParamType {
    Float,
    Float2,
    Float3,
    Float4,
    Int,
    Bool,
    Image,
}

impl ParamType {
    pub const ALL: [ParamType; 7] = [
        ParamType::Float,
        ParamType::Float2,
        ParamType::Float3,
        ParamType::Float4,
        ParamType::Int,
        ParamType::Bool,
        ParamType::Image,
    ];

    pub fn hlsl(self) -> &'static str {
        match self {
            ParamType::Float => "float",
            ParamType::Float2 => "float2",
            ParamType::Float3 => "float3",
            ParamType::Float4 => "float4",
            ParamType::Int => "int",
            ParamType::Bool => "bool",
            ParamType::Image => "Image",
        }
    }

    pub fn components(self) -> usize {
        match self {
            ParamType::Float | ParamType::Int | ParamType::Bool | ParamType::Image => 1,
            ParamType::Float2 => 2,
            ParamType::Float3 => 3,
            ParamType::Float4 => 4,
        }
    }

    /// The widgets that can edit this type; the first is the default.
    pub fn widgets(self) -> &'static [Widget] {
        match self {
            ParamType::Float => &[Widget::Slider, Widget::Drag],
            ParamType::Float2 => &[Widget::Drag],
            ParamType::Float3 | ParamType::Float4 => &[Widget::Color, Widget::Drag],
            ParamType::Int => &[Widget::Slider, Widget::Drag, Widget::Enum],
            ParamType::Bool => &[Widget::Checkbox],
            ParamType::Image => &[Widget::ImageInput],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum Widget {
    Slider,
    Drag,
    Color,
    Checkbox,
    Enum,
    ImageInput,
}

impl Widget {
    pub fn label(self) -> &'static str {
        match self {
            Widget::Slider => "slider",
            Widget::Drag => "drag",
            Widget::Color => "color",
            Widget::Checkbox => "checkbox",
            Widget::Enum => "enum",
            Widget::ImageInput => "image input",
        }
    }
}

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Param {
    pub name: String,
    pub ty: ParamType,
    pub widget: Widget,
    /// Components used per `ty` (ints and bools stored as floats).
    pub default: [f32; 4],
    pub min: f32,
    pub max: f32,
    /// Enum labels, comma separated (value = index).
    pub options: String,
}

impl Param {
    pub fn new(name: &str, ty: ParamType) -> Param {
        Param {
            name: name.to_string(),
            ty,
            widget: ty.widgets()[0],
            default: if matches!(ty, ParamType::Float3 | ParamType::Float4) { [1.0; 4] } else { [0.0; 4] },
            min: 0.0,
            max: 1.0,
            options: String::new(),
        }
    }

    pub fn has_range(&self) -> bool {
        matches!(self.widget, Widget::Slider | Widget::Drag) && !matches!(self.ty, ParamType::Image | ParamType::Bool)
    }
}

#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub enum PassSize {
    /// The canvas size times a scale.
    Canvas(f32),
    Fixed(u32, u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
pub enum PassFormat {
    Rgba16F,
    Rgba32F,
}

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Pass {
    pub name: String,
    pub code: String,
    pub size: PassSize,
    pub format: PassFormat,
}

impl Pass {
    pub fn new(name: &str, code: &str) -> Pass {
        Pass {
            name: name.to_string(),
            code: code.to_string(),
            size: PassSize::Canvas(1.0),
            format: PassFormat::Rgba16F,
        }
    }

    pub fn resolve_size(&self, canvas: [u32; 2]) -> [u32; 2] {
        match self.size {
            PassSize::Canvas(scale) => {
                [((canvas[0] as f32 * scale).round() as u32).max(1), ((canvas[1] as f32 * scale).round() as u32).max(1)]
            }
            PassSize::Fixed(width, height) => [width.max(1), height.max(1)],
        }
    }
}

#[derive(Clone, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Effect {
    pub name: String,
    pub params: Vec<Param>,
    /// Helper functions shared by every pass (`#include` allowed).
    pub common: String,
    /// In order; the last one is the layer's output.
    pub passes: Vec<Pass>,
}

pub const COMMON_TAB: &str = "Common";
/// Where messages about generated code (not a tab) point.
pub const GENERATED_FILE: &str = "generated";
/// Images every pass sees besides the params and the earlier passes.
pub const INPUT_IMAGE: &str = "Input";
pub const MAX_IMAGES: usize = 32;

const RESERVED: [&str; 10] = [
    INPUT_IMAGE,
    COMMON_TAB,
    "uv",
    "pixel",
    "main",
    "Image",
    "OutputSize",
    "LinearClamp",
    "PointClamp",
    GENERATED_FILE,
];

const HLSL_KEYWORDS: [&str; 62] = [
    "bool",
    "int",
    "uint",
    "float",
    "half",
    "double",
    "float2",
    "float3",
    "float4",
    "int2",
    "int3",
    "int4",
    "uint2",
    "uint3",
    "uint4",
    "float2x2",
    "float3x3",
    "float4x4",
    "void",
    "return",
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
    "struct",
    "cbuffer",
    "static",
    "const",
    "in",
    "out",
    "inout",
    "true",
    "false",
    "discard",
    "groupshared",
    "uniform",
    "Texture2D",
    "RWTexture2D",
    "SamplerState",
    "register",
    "matrix",
    "vector",
    "sampler",
    "typedef",
    "namespace",
    "class",
    "template",
    "export",
    "precise",
    "row_major",
    "column_major",
    "nointerpolation",
    "linear",
    "centroid",
    "sample",
    "string",
];

/// Where a problem in the effect's definition is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ProblemLocation {
    ParamName(usize),
    ParamRange(usize),
    ParamOptions(usize),
    PassName(usize),
    PassSize(usize),
    Effect,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Problem {
    pub location: ProblemLocation,
    pub message: String,
}

pub fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    match characters.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    characters.all(|character: char| character.is_ascii_alphanumeric() || character == '_')
}

fn name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("empty name".to_string());
    }
    if !is_identifier(name) {
        return Some(format!("'{name}' is not an identifier (letters, digits, _; not starting with a digit)"));
    }
    if name.starts_with("__") {
        return Some("names starting with __ are reserved".to_string());
    }
    if RESERVED.contains(&name) || HLSL_KEYWORDS.contains(&name) {
        return Some(format!("'{name}' is reserved"));
    }
    None
}

/// Checks the parameter table and the passes; the effect only compiles without problems.
/// The first identifier starting with `__` in code (comments skipped): the generated code's own names (`__Slot`,
/// `__Values`), which user code must not reach.
fn reserved_in_code(code: &str) -> Option<String> {
    let bytes: &[u8] = code.as_bytes();
    let mut index: usize = 0;
    let mut line: usize = 1;
    while index < bytes.len() {
        let byte: u8 = bytes[index];
        if code[index..].starts_with("//") {
            index = code[index..].find('\n').map_or(bytes.len(), |end: usize| index + end);
        } else if code[index..].starts_with("/*") {
            let end: usize = code[index + 2..].find("*/").map_or(bytes.len(), |end: usize| index + 2 + end + 2);
            line += code[index..end].matches('\n').count();
            index = end;
        } else if byte.is_ascii_alphabetic() || byte == b'_' {
            let start: usize = index;
            while index < bytes.len() && (bytes[index].is_ascii_alphanumeric() || bytes[index] == b'_') {
                index += 1;
            }
            let word: &str = &code[start..index];
            if word.starts_with("__") {
                return Some(format!("line {line}: '{word}' is reserved (names starting with __)"));
            }
        } else {
            if byte == b'\n' {
                line += 1;
            }
            index += 1;
        }
    }
    None
}

pub fn validate(effect: &Effect) -> Vec<Problem> {
    let mut problems: Vec<Problem> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (index, param) in effect.params.iter().enumerate() {
        if let Some(message) = name_problem(&param.name) {
            problems.push(Problem { location: ProblemLocation::ParamName(index), message });
        } else if !seen.insert(&param.name) {
            problems.push(Problem {
                location: ProblemLocation::ParamName(index),
                message: format!("'{}' is already a parameter", param.name),
            });
        }
        if !param.ty.widgets().contains(&param.widget) {
            problems.push(Problem {
                location: ProblemLocation::ParamName(index),
                message: format!("a {} can't use a {} widget", param.ty.hlsl(), param.widget.label()),
            });
        }
        if param.has_range() {
            if !(param.min.is_finite() && param.max.is_finite()) {
                problems.push(Problem {
                    location: ProblemLocation::ParamRange(index),
                    message: "range must be finite".into(),
                });
            } else if param.min > param.max {
                problems.push(Problem {
                    location: ProblemLocation::ParamRange(index),
                    message: format!("min {} > max {}", param.min, param.max),
                });
            } else if param.widget == Widget::Slider && (param.default[0] < param.min || param.default[0] > param.max) {
                problems.push(Problem {
                    location: ProblemLocation::ParamRange(index),
                    message: format!("default {} is outside {}..{}", param.default[0], param.min, param.max),
                });
            }
        }
        if param.ty == ParamType::Int && param.default[0].fract() != 0.0 {
            problems.push(Problem {
                location: ProblemLocation::ParamRange(index),
                message: format!("default {} is not an int", param.default[0]),
            });
        }
        if param.widget == Widget::Enum {
            let count: usize = enum_labels(&param.options).len();
            if count == 0 {
                problems.push(Problem { location: ProblemLocation::ParamOptions(index), message: "no options".into() });
            } else if param.default[0] < 0.0 || param.default[0] as usize >= count {
                problems.push(Problem {
                    location: ProblemLocation::ParamOptions(index),
                    message: format!("default {} is not an option index (0..{})", param.default[0], count - 1),
                });
            }
        }
    }
    let image_count: usize = 1 + effect.params.iter().filter(|param| param.ty == ParamType::Image).count();
    if image_count + effect.passes.len() > MAX_IMAGES {
        problems.push(Problem { location: ProblemLocation::Effect, message: format!("more than {MAX_IMAGES} images") });
    }
    if effect.passes.is_empty() {
        problems.push(Problem { location: ProblemLocation::Effect, message: "an effect needs a pass".into() });
    }
    if let Some(message) = reserved_in_code(&effect.common) {
        problems.push(Problem { location: ProblemLocation::Effect, message: format!("Common: {message}") });
    }
    for (index, pass) in effect.passes.iter().enumerate() {
        if let Some(message) = reserved_in_code(&pass.code) {
            problems.push(Problem { location: ProblemLocation::PassName(index), message });
        }
        if let Some(message) = name_problem(&pass.name) {
            problems.push(Problem { location: ProblemLocation::PassName(index), message });
        } else if !seen.insert(&pass.name) {
            problems.push(Problem {
                location: ProblemLocation::PassName(index),
                message: format!("'{}' is already a parameter or pass name", pass.name),
            });
        }
        let is_output: bool = index + 1 == effect.passes.len();
        match pass.size {
            PassSize::Canvas(scale) if is_output && scale != 1.0 => problems.push(Problem {
                location: ProblemLocation::PassSize(index),
                message: "the last pass is the layer: it must be canvas-sized".into(),
            }),
            PassSize::Fixed(..) if is_output => problems.push(Problem {
                location: ProblemLocation::PassSize(index),
                message: "the last pass is the layer: it must be canvas-sized".into(),
            }),
            PassSize::Canvas(scale) if !(scale > 0.0 && scale <= 4.0) => problems.push(Problem {
                location: ProblemLocation::PassSize(index),
                message: format!("scale {scale} is outside (0, 4]"),
            }),
            PassSize::Fixed(width, height) if width == 0 || height == 0 || width > 16384 || height > 16384 => problems
                .push(Problem { location: ProblemLocation::PassSize(index), message: "size must be 1..16384".into() }),
            _ => {}
        }
    }
    problems
}

pub fn enum_labels(options: &str) -> Vec<&str> {
    options.split(',').map(str::trim).filter(|label: &&str| !label.is_empty()).collect()
}

/// The images a pass sees, in `__Images` order: Input, the image params, then the earlier passes.
pub fn pass_images(effect: &Effect, pass_index: usize) -> Vec<String> {
    let mut images: Vec<String> = vec![INPUT_IMAGE.to_string()];
    images.extend(effect.params.iter().filter(|param| param.ty == ParamType::Image).map(|param| param.name.clone()));
    images.extend(effect.passes[..pass_index].iter().map(|pass| pass.name.clone()));
    images
}

/// The non-image params, in `__Params` order (one uint4 register each).
pub fn value_params(effect: &Effect) -> impl Iterator<Item = (usize, &Param)> {
    effect.params.iter().enumerate().filter(|(_, param)| param.ty != ParamType::Image)
}

pub const KERNEL_ENTRY: &str = "__Kernel";

/// A pass's HLSL. Pass bodies and Common start at line 1 of their tab (`#line`).
pub fn generate(effect: &Effect, pass_index: usize) -> String {
    let pass: &Pass = &effect.passes[pass_index];
    let images: Vec<String> = pass_images(effect, pass_index);
    let values: Vec<(usize, &Param)> = value_params(effect).collect();
    let mut hlsl: String = String::new();
    let mut line = |text: &str| {
        hlsl.push_str(text);
        hlsl.push('\n');
    };
    line(&format!("#line 1 \"{GENERATED_FILE}\""));
    line("// Generated by ShaderPaint: read only");
    line(&format!("#define KERNEL_ROOT_SIGNATURE \"{KERNEL_ROOT_SIGNATURE}\""));
    line("SamplerState LinearClamp : register(s0);");
    line("SamplerState PointClamp : register(s1);");
    line("");
    line(&format!("static const uint __DescriptorCount = {SHADER_VISIBLE_DESCRIPTORS};"));
    line("// An image: Input, an image parameter or an earlier pass. uv is 0..1 over the image.");
    line("struct Image");
    line("{");
    line("    uint __Slot;");
    line("    float2 Size;");
    line("    float2 TexelSize;");
    line(
        "    float4 Sample(float2 uv) { if (__Slot >= __DescriptorCount) return 0.0; Texture2D<float4> image = ResourceDescriptorHeap[__Slot]; return image.SampleLevel(LinearClamp, uv, 0.0); }",
    );
    line(
        "    float4 SamplePoint(float2 uv) { if (__Slot >= __DescriptorCount) return 0.0; Texture2D<float4> image = ResourceDescriptorHeap[__Slot]; return image.SampleLevel(PointClamp, uv, 0.0); }",
    );
    line(
        "    float4 Load(int2 pixel) { if (__Slot >= __DescriptorCount) return 0.0; Texture2D<float4> image = ResourceDescriptorHeap[__Slot]; return image.Load(int3(clamp(pixel, 0, int2(Size) - 1), 0)); }",
    );
    line("};");
    line("");
    line(&format!("cbuffer __Params : register(b0) {{ uint4 __Values[{}]; }};", values.len().max(1)));
    line(&format!(
        "cbuffer __System : register(b1) {{ uint4 __Output; uint4 __Tile; uint4 __Images[{}]; }};",
        images.len()
    ));
    line("");
    line("// Pass output size in pixels");
    line("static float2 OutputSize;");
    for name in &images {
        line(&format!("static Image {name};"));
    }
    for (_, param) in &values {
        line(&format!("static {} {};", param.ty.hlsl(), param.name));
    }
    line("");
    line("void __Init()");
    line("{");
    line("    OutputSize = float2(__Output.yz);");
    for (index, name) in images.iter().enumerate() {
        line(&format!(
            "    {name}.__Slot = __Images[{index}].x; {name}.Size = float2(__Images[{index}].yz); {name}.TexelSize = 1.0 / {name}.Size;"
        ));
    }
    for (register, (_, param)) in values.iter().enumerate() {
        let swizzle: &str = ["x", "xy", "xyz", "xyzw"][param.ty.components() - 1];
        let value: String = match param.ty {
            ParamType::Int => format!("asint(__Values[{register}].x)"),
            ParamType::Bool => format!("__Values[{register}].x != 0"),
            _ => format!("asfloat(__Values[{register}].{swizzle})"),
        };
        line(&format!("    {} = {value};", param.name));
    }
    line("}");
    line(&format!("#line 1 \"{COMMON_TAB}\""));
    line(&effect.common);
    line(&format!("#line {} \"{GENERATED_FILE}\"", 1));
    line("float4 __PassMain(uint2 pixel, float2 uv)");
    line("{");
    line(&format!("#line 1 \"{}\"", pass.name));
    line(&pass.code);
    line(&format!("#line 1 \"{GENERATED_FILE}\""));
    line("}");
    line("");
    line("[RootSignature(KERNEL_ROOT_SIGNATURE)]");
    line("[numthreads(8, 8, 1)]");
    line(&format!("void {KERNEL_ENTRY}(uint3 __id : SV_DispatchThreadID)"));
    line("{");
    line("    uint2 pixel = __Tile.xy + __id.xy;");
    line("    if (any(__id.xy >= __Tile.zw) || any(pixel >= __Output.yz)) return;");
    line("    __Init();");
    line("    float2 uv = (float2(pixel) + 0.5) / OutputSize;");
    line("    RWTexture2D<float4> __output = ResourceDescriptorHeap[__Output.x];");
    line("    __output[pixel] = __PassMain(pixel, uv);");
    line("}");
    hlsl
}

/// The 1-based line of `hlsl` (a `generate` output) where the tab's line 1 is, from its `#line 1 "<tab>"`.
pub fn tab_first_line(hlsl: &str, tab: &str) -> Option<u32> {
    let directive: String = format!("#line 1 \"{tab}\"");
    hlsl.lines().position(|line: &str| line == directive).map(|index: usize| index as u32 + 2)
}

/// DXC arguments for IntelliSense on a generated pass (as the compile uses).
pub fn service_arguments() -> Vec<String> {
    ["-HV", "2021", "-T", crate::compute::KERNEL_TARGET, "-E", KERNEL_ENTRY].map(String::from).to_vec()
}

/// A DXC message mapped to a tab ("Common", a pass name or `GENERATED_FILE`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Diagnostic {
    pub tab: String,
    /// 1-based, as DXC reports.
    pub line: u32,
    pub column: u32,
    pub is_error: bool,
    pub message: String,
}

/// Parses `file:line:column: error|warning: message` lines (DXC's clang format). Notes are skipped; a message
/// without a location becomes a generated-code error.
pub fn parse_diagnostics(output: &str) -> Vec<Diagnostic> {
    let mut diagnostics: Vec<Diagnostic> = Vec::new();
    for text in output.lines() {
        let Some((location, rest)) = split_location(text) else {
            continue;
        };
        let (is_error, message) = if let Some(message) = rest.strip_prefix("error: ") {
            (true, message)
        } else if let Some(message) = rest.strip_prefix("fatal error: ") {
            (true, message)
        } else if let Some(message) = rest.strip_prefix("warning: ") {
            (false, message)
        } else {
            continue;
        };
        diagnostics.push(Diagnostic {
            tab: location.0,
            line: location.1,
            column: location.2,
            is_error,
            message: message.to_string(),
        });
    }
    if diagnostics.is_empty() && !output.trim().is_empty() {
        diagnostics.push(Diagnostic {
            tab: GENERATED_FILE.to_string(),
            line: 1,
            column: 1,
            is_error: true,
            message: output.lines().next().unwrap_or("").to_string(),
        });
    }
    diagnostics
}

/// `tab:12:5: rest` → ((tab, 12, 5), rest).
fn split_location(text: &str) -> Option<((String, u32, u32), &str)> {
    let mut search_from: usize = 0;
    // The file name may contain ':' (drive letters): find ":<digits>:<digits>: "
    while let Some(offset) = text[search_from..].find(':') {
        let colon: usize = search_from + offset;
        let after: &str = &text[colon + 1..];
        let line_digits: usize = after.chars().take_while(char::is_ascii_digit).count();
        if line_digits > 0 && after[line_digits..].starts_with(':') {
            let column_part: &str = &after[line_digits + 1..];
            let column_digits: usize = column_part.chars().take_while(char::is_ascii_digit).count();
            if column_digits > 0 && column_part[column_digits..].starts_with(": ") {
                let line: u32 = after[..line_digits].parse().ok()?;
                let column: u32 = column_part[..column_digits].parse().ok()?;
                let file: String = text[..colon].trim().to_string();
                return Some(((file, line, column), &column_part[column_digits + 2..]));
            }
        }
        search_from = colon + 1;
    }
    None
}

/// Starting points for new layers.
pub mod presets {
    use super::*;

    pub fn adjustment() -> Effect {
        let mut gain: Param = Param::new("Gain", ParamType::Float);
        gain.default[0] = 1.0;
        gain.max = 4.0;
        Effect {
            name: "Tint".into(),
            params: vec![gain, Param::new("Tint", ParamType::Float3)],
            common: String::new(),
            passes: vec![Pass::new(
                "Output",
                "float4 color = Input.Load(pixel);\nreturn float4(color.rgb * Tint * Gain, color.a);",
            )],
        }
    }

    pub fn generator() -> Effect {
        let mut low: Param = Param::new("Low", ParamType::Float3);
        low.default = [0.0, 0.0, 0.0, 1.0];
        Effect {
            name: "Gradient".into(),
            params: vec![low, Param::new("High", ParamType::Float3)],
            common: String::new(),
            passes: vec![Pass::new("Output", "return float4(lerp(Low, High, uv.x), 1.0);")],
        }
    }

    pub fn blur() -> Effect {
        let mut radius: Param = Param::new("Radius", ParamType::Int);
        radius.default[0] = 4.0;
        radius.max = 32.0;
        let mut horizontal: Pass = Pass::new("BlurH", "return BoxBlur(Input, uv, float2(Input.TexelSize.x, 0.0));");
        horizontal.size = PassSize::Canvas(1.0);
        Effect {
            name: "Box blur".into(),
            params: vec![radius],
            common: "float4 BoxBlur(Image image, float2 uv, float2 step)\n{\n    float4 sum = 0.0;\n    for (int offset = -Radius; offset <= Radius; ++offset)\n        sum += image.Sample(uv + step * offset);\n    return sum / (2 * Radius + 1);\n}".into(),
            passes: vec![
                horizontal,
                Pass::new("Output", "return BoxBlur(BlurH, uv, float2(0.0, BlurH.TexelSize.y));"),
            ],
        }
    }
}
