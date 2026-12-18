//! The Effect panel for the selected shader/generator layer: parameter values, the parameter table, the Common and
//! pass tabs (code editor + pass settings), errors, and the generated HLSL (read only).

use std::collections::HashMap;

use egui::{Color32, RichText, Ui};
use shaderpaint_core::effect::{
    self, COMMON_TAB, Diagnostic, Effect, Param, ParamType, Pass, PassFormat, PassSize, Problem, ProblemLocation,
    Widget,
};
use shaderpaint_core::layers::{EffectLayer, ImageSource, Layer, LayerContent};

use crate::code_assist::{Assist, ServiceDocument};
use crate::code_editor::{CodeEditor, EditorDiagnostic};
use crate::document::Document;
use crate::editor::Action;
use crate::icons::{self, Icon};
use shaderpaint_core::language::LanguageClient;

/// Per-layer UI state.
#[derive(Default)]
pub struct EffectUiState {
    /// 0 = Common, n = pass n - 1.
    pub tab: usize,
    pub show_generated: bool,
    pub show_table: bool,
}

#[derive(Default)]
pub struct EffectPanel {
    pub states: HashMap<u64, EffectUiState>,
    pub editor: CodeEditor,
}

fn problems_for<'a>(problems: &'a [Problem], location: &ProblemLocation) -> impl Iterator<Item = &'a Problem> {
    let location: ProblemLocation = location.clone();
    problems.iter().filter(move |problem: &&Problem| problem.location == location)
}

fn error_text(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).color(ui.visuals().error_fg_color));
}

/// The values column's narrowest width (points): a vector parameter's fields wrap under its swatch, never off it.
const VALUES_MIN_WIDTH: f32 = 200.0;
/// The widest a parameter name's column gets (longer names are truncated, the full name in the tooltip).
const NAME_MAX_WIDTH: f32 = 110.0;

/// The tab names: Common, then the passes.
fn tab_names(effect: &Effect) -> Vec<String> {
    std::iter::once(COMMON_TAB.to_string()).chain(effect.passes.iter().map(|pass: &Pass| pass.name.clone())).collect()
}

impl EffectPanel {
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        document: &mut Document,
        actions: &mut Vec<Action>,
        language: Option<&mut LanguageClient>,
    ) {
        let Some(index) = document.selected.and_then(|selected: u64| document.stack.index_of(selected)) else {
            if document.stack.layers.is_empty() {
                ui.horizontal(|ui: &mut Ui| {
                    ui.weak("No layers yet.");
                    if ui
                        .button(icons::labelled(Icon::Sparkles, "Generator layer"))
                        .on_hover_text("A shader that draws an image from nothing, to write here")
                        .clicked()
                    {
                        actions.push(Action::AddLayer(crate::layers_ui::NewLayer::Generator));
                    }
                });
            } else {
                ui.weak("Select a shader or generator layer in Layers (click its name) to edit its code here");
            }
            return;
        };
        // Layers below the selected one, for image inputs
        let below: Vec<(u64, String)> =
            document.stack.layers[..index].iter().map(|layer: &Layer| (layer.id, layer.name.clone())).collect();
        let layer: &mut Layer = &mut document.stack.layers[index];
        let layer_id: u64 = layer.id;
        let layer_name: String = layer.name.clone();
        let LayerContent::Effect(effect_layer) = &mut layer.content else {
            ui.horizontal(|ui: &mut Ui| {
                ui.weak("Pixel layer");
                if ui
                    .button(icons::labelled(Icon::Plus, "Shader layer"))
                    .on_hover_text("A shader layer above it, to edit here")
                    .clicked()
                {
                    actions.push(Action::AddLayer(crate::layers_ui::NewLayer::Shader));
                }
            });
            return;
        };
        let state: &mut EffectUiState = self
            .states
            .entry(layer_id)
            .or_insert_with(|| EffectUiState { tab: effect_layer.effect.passes.len(), ..Default::default() });
        state.tab = state.tab.min(effect_layer.effect.passes.len());

        let mut values_changed: bool = false;
        let mut reset: bool = false;
        ui.horizontal(|ui: &mut Ui| {
            ui.label(icons::text(Icon::SquareFunction));
            ui.strong(&layer_name);
            compile_status(ui, effect_layer);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui: &mut Ui| {
                if icons::toggle(ui, state.show_generated, Icon::FileCode, "Show the generated HLSL (read only)")
                    .clicked()
                {
                    state.show_generated = !state.show_generated;
                }
                if icons::toggle(
                    ui,
                    state.show_table,
                    Icon::Table,
                    "Edit the parameters: names, types, widgets, ranges",
                )
                .clicked()
                {
                    state.show_table = !state.show_table;
                }
                let has_params: bool = !effect_layer.effect.params.is_empty();
                reset = icons::button_enabled(ui, has_params, Icon::RotateCcw, "Reset the values to their defaults")
                    .clicked();
            });
        });
        for problem in problems_for(&effect_layer.problems, &ProblemLocation::Effect) {
            error_text(ui, &problem.message);
        }
        ui.separator();
        // Values (or the parameter table) on the left, the passes' code on the right
        egui::Panel::left("effect values").resizable(true).default_size(380.0).min_size(VALUES_MIN_WIDTH).show(
            ui,
            |ui: &mut Ui| {
                // Values wrap to the column (no sideways scroll); the table is wider than any column
                let scroll: egui::ScrollArea =
                    if state.show_table { egui::ScrollArea::both() } else { egui::ScrollArea::vertical() };
                scroll.auto_shrink([false, false]).id_salt(("values", layer_id, state.show_table)).show(
                    ui,
                    |ui: &mut Ui| {
                        if state.show_table {
                            table_ui(ui, effect_layer);
                        } else {
                            values_changed = values_ui(ui, effect_layer, &below, layer_id, actions);
                        }
                    },
                );
            },
        );
        if reset {
            for (value, param) in effect_layer.values.iter_mut().zip(&effect_layer.effect.params) {
                *value = param.default;
            }
            values_changed = true;
        }
        self.tabs_ui(ui, effect_layer, layer_id, language);
        if values_changed {
            layer.changed();
        }
    }

    fn tabs_ui(
        &mut self,
        ui: &mut Ui,
        effect_layer: &mut EffectLayer,
        layer_id: u64,
        language: Option<&mut LanguageClient>,
    ) {
        let names: Vec<String> = tab_names(&effect_layer.effect);
        let state: &mut EffectUiState = self.states.get_mut(&layer_id).expect("created by ui");
        ui.horizontal_wrapped(|ui: &mut Ui| {
            for (tab, name) in names.iter().enumerate() {
                let errors: usize =
                    effect_layer.diagnostics.iter().filter(|diagnostic| &diagnostic.tab == name).count();
                let badge: RichText = if errors > 0 {
                    RichText::new(format!(" {errors}")).color(ui.visuals().error_fg_color).strong()
                } else {
                    RichText::new("")
                };
                if ui.add(egui::Button::selectable(state.tab == tab, (name.as_str(), badge))).clicked() {
                    state.tab = tab;
                }
            }
            if icons::button(ui, Icon::Plus, "Add a pass before the output").clicked() {
                let mut name: String = "Pass".to_string();
                let mut number: usize = 1;
                while names.contains(&name) {
                    number += 1;
                    name = format!("Pass{number}");
                }
                let position: usize = effect_layer.effect.passes.len().saturating_sub(1);
                effect_layer.effect.passes.insert(position, Pass::new(&name, "return Input.Sample(uv);"));
                effect_layer.edited();
                state.tab = position + 1;
            }
            if state.tab > 0 {
                let (response, _) = egui::containers::menu::MenuButton::new(icons::text(Icon::Settings))
                    .config(
                        egui::containers::menu::MenuConfig::new()
                            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                    )
                    .ui(ui, |ui: &mut Ui| pass_settings_ui(ui, effect_layer, state.tab - 1, &mut state.tab));
                response.on_hover_text("This pass: name, size, format, order");
            }
        });
        if state.tab > 0 {
            for location in [ProblemLocation::PassName(state.tab - 1), ProblemLocation::PassSize(state.tab - 1)] {
                for problem in problems_for(&effect_layer.problems, &location) {
                    error_text(ui, &problem.message);
                }
            }
        }
        let tab: usize = state.tab;
        let tab_name: String = tab_names(&effect_layer.effect)[tab].clone();
        let diagnostics: Vec<EditorDiagnostic> = effect_layer
            .diagnostics
            .iter()
            .filter(|diagnostic: &&Diagnostic| diagnostic.tab == tab_name)
            .map(|diagnostic: &Diagnostic| EditorDiagnostic {
                line: diagnostic.line,
                column: diagnostic.column,
                is_error: diagnostic.is_error,
                message: diagnostic.message.clone(),
            })
            .collect();
        let show_generated: bool = state.show_generated;
        // Every message of the effect, below the code (always visible): click one to go to its tab
        let all_names: Vec<String> = tab_names(&effect_layer.effect);
        let mut go_to: Option<usize> = None;
        if !effect_layer.diagnostics.is_empty() {
            egui::Panel::bottom(("effect errors", layer_id)).resizable(true).default_size(60.0).show(
                ui,
                |ui: &mut Ui| {
                    egui::ScrollArea::vertical().id_salt(("errors", layer_id)).show(ui, |ui: &mut Ui| {
                        for diagnostic in &effect_layer.diagnostics {
                            let color: Color32 = if diagnostic.is_error {
                                ui.visuals().error_fg_color
                            } else {
                                ui.visuals().warn_fg_color
                            };
                            let text: String = format!(
                                "{} {}:{}:{}: {}",
                                Icon::TriangleAlert.unicode(),
                                diagnostic.tab,
                                diagnostic.line,
                                diagnostic.column,
                                diagnostic.message
                            );
                            let label = egui::Label::new(RichText::new(text).color(color).monospace())
                                .sense(egui::Sense::click());
                            if ui.add(label).on_hover_text("Go to its tab").clicked() {
                                go_to = all_names.iter().position(|name: &String| *name == diagnostic.tab);
                            }
                        }
                    });
                },
            );
        }
        let code_height: f32 = ui.available_height().max(120.0);
        if show_generated {
            let pass_index: usize = tab.saturating_sub(1);
            let mut generated: String = effect_layer.generated(pass_index).unwrap_or_default();
            egui::ScrollArea::both().id_salt(("generated", layer_id)).max_height(code_height).show(
                ui,
                |ui: &mut Ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut generated)
                            .code_editor()
                            .interactive(false)
                            .desired_width(f32::INFINITY),
                    );
                },
            );
        } else {
            // IntelliSense sees the pass's generated HLSL (Common: the output pass's) with this tab's current code
            let snapshot: Effect = effect_layer.effect.clone();
            let service_document = |code: &str| -> ServiceDocument {
                let mut effect: Effect = snapshot.clone();
                let pass_index: usize = if tab == 0 {
                    effect.common = code.to_string();
                    effect.passes.len() - 1
                } else {
                    effect.passes[tab - 1].code = code.to_string();
                    tab - 1
                };
                let text: String = effect::generate(&effect, pass_index);
                let tab_name: &str = if tab == 0 { COMMON_TAB } else { &effect.passes[tab - 1].name };
                let first_line: u32 = effect::tab_first_line(&text, tab_name).unwrap_or(1);
                ServiceDocument {
                    key: format!("layer{layer_id}/pass{pass_index}"),
                    text,
                    first_line,
                    arguments: effect::service_arguments(),
                }
            };
            let assist: Option<Assist> =
                language.map(|client: &mut LanguageClient| Assist { client, document: &service_document });
            let code: &mut String =
                if tab == 0 { &mut effect_layer.effect.common } else { &mut effect_layer.effect.passes[tab - 1].code };
            let editor_id: egui::Id = egui::Id::unique(("code", layer_id, tab));
            if self.editor.show(ui, editor_id, code, &diagnostics, code_height, assist) {
                effect_layer.edited();
            }
        }
        if let Some(position) = go_to {
            self.states.get_mut(&layer_id).expect("state").tab = position;
        }
    }
}

/// The compile state as an icon; the tooltip says it in words.
fn compile_status(ui: &mut Ui, effect_layer: &EffectLayer) {
    let errors: usize = effect_layer.diagnostics.iter().filter(|diagnostic| diagnostic.is_error).count();
    let warning = |ui: &mut Ui, count: Option<usize>, tooltip: String| {
        let red: Color32 = ui.visuals().error_fg_color;
        let text: RichText = match count {
            Some(count) => RichText::new(format!("{} {count}", Icon::TriangleAlert.unicode())).size(icons::SIZE),
            None => icons::text(Icon::TriangleAlert),
        };
        ui.label(text.color(red)).on_hover_text(tooltip);
    };
    if let Some(hang) = &effect_layer.hang {
        warning(ui, None, format!("Disabled: {hang}"));
    } else if !effect_layer.problems.is_empty() {
        warning(ui, Some(effect_layer.problems.len()), "Problems in the parameter table or the passes".into());
    } else if errors > 0 {
        let note: &str = if effect_layer.is_compiled() { ", showing the last good version" } else { "" };
        warning(ui, Some(errors), format!("{errors} error(s){note}"));
    } else if effect_layer.compiled_version() == effect_layer.edit_version {
        ui.label(icons::text(Icon::CircleCheck).color(Color32::from_rgb(110, 190, 110))).on_hover_text("Compiled");
    } else {
        ui.add(egui::Spinner::new()).on_hover_text("Compiling…");
    }
}

/// The parameter values (what the user tweaks). Returns whether a value changed.
fn values_ui(
    ui: &mut Ui,
    effect_layer: &mut EffectLayer,
    below: &[(u64, String)],
    layer_id: u64,
    actions: &mut Vec<Action>,
) -> bool {
    let mut changed: bool = false;
    if effect_layer.effect.params.is_empty() {
        ui.weak(format!("No parameters: add some in the parameter table ({})", Icon::Table.unicode()));
    }
    let name_width: f32 = effect_layer
        .effect
        .params
        .iter()
        .map(|param: &Param| {
            egui::WidgetText::from(param.name.as_str())
                .into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, egui::TextStyle::Body)
                .size()
                .x
        })
        .fold(0.0, f32::max)
        .min(NAME_MAX_WIDTH);
    for (index, param) in effect_layer.effect.params.iter().enumerate() {
        ui.horizontal_top(|ui: &mut Ui| {
            let row_height: f32 = ui.spacing().interact_size.y;
            ui.allocate_ui_with_layout(
                egui::vec2(name_width, row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui: &mut Ui| {
                    ui.add(egui::Label::new(&param.name).truncate()).on_hover_text(&param.name);
                },
            );
            // The widgets wrap to the next line rather than past the column's edge
            ui.horizontal_wrapped(|ui: &mut Ui| {
                ui.spacing_mut().slider_width = (ui.available_width() - 60.0).clamp(40.0, 160.0);
                let value: &mut [f32; 4] = &mut effect_layer.values[index];
                match (param.ty, param.widget) {
                    (ParamType::Image, _) => {
                        let source: &mut ImageSource = &mut effect_layer.images[index];
                        changed |= image_source_ui(ui, source, below, (layer_id, index), actions);
                    }
                    (ParamType::Bool, _) => {
                        let mut flag: bool = value[0] != 0.0;
                        if ui.checkbox(&mut flag, "").changed() {
                            value[0] = flag as u32 as f32;
                            changed = true;
                        }
                    }
                    (ParamType::Int, Widget::Enum) => {
                        let labels: Vec<&str> = effect::enum_labels(&param.options);
                        let current: usize = value[0].max(0.0) as usize;
                        egui::ComboBox::from_id_salt(("enum", layer_id, index))
                            .selected_text(labels.get(current).copied().unwrap_or("?"))
                            .show_ui(ui, |ui: &mut Ui| {
                                for (option, label) in labels.iter().enumerate() {
                                    if ui.selectable_label(current == option, *label).clicked() {
                                        value[0] = option as f32;
                                        changed = true;
                                    }
                                }
                            });
                    }
                    (ParamType::Int, Widget::Slider) => {
                        let mut number: i32 = value[0] as i32;
                        if ui.add(egui::Slider::new(&mut number, param.min as i32..=param.max as i32)).changed() {
                            value[0] = number as f32;
                            changed = true;
                        }
                    }
                    (ParamType::Int, _) => {
                        let mut number: i32 = value[0] as i32;
                        if ui
                            .add(egui::DragValue::new(&mut number).range(param.min as i32..=param.max as i32))
                            .changed()
                        {
                            value[0] = number as f32;
                            changed = true;
                        }
                    }
                    (ParamType::Float, Widget::Slider) => {
                        changed |= ui.add(egui::Slider::new(&mut value[0], param.min..=param.max)).changed();
                    }
                    (ty, Widget::Color) => {
                        if ty == ParamType::Float4 {
                            let mut rgba: egui::Rgba =
                                egui::Rgba::from_rgba_unmultiplied(value[0], value[1], value[2], value[3]);
                            if egui::color_picker::color_edit_button_rgba(
                                ui,
                                &mut rgba,
                                egui::color_picker::Alpha::OnlyBlend,
                            )
                            .changed()
                            {
                                *value = rgba.to_rgba_unmultiplied();
                                changed = true;
                            }
                        } else {
                            let mut rgb: [f32; 3] = [value[0], value[1], value[2]];
                            if ui.color_edit_button_rgb(&mut rgb).changed() {
                                value[..3].copy_from_slice(&rgb);
                                changed = true;
                            }
                        }
                        // Linear values, HDR allowed: the picker clamps to 0..1, the drags don't
                        for component in value.iter_mut().take(ty.components()) {
                            changed |= ui.add(egui::DragValue::new(component).speed(0.01)).changed();
                        }
                    }
                    (ty, _) => {
                        for component in value.iter_mut().take(ty.components()) {
                            let range = param.min..=param.max;
                            changed |= ui.add(egui::DragValue::new(component).speed(0.01).range(range)).changed();
                        }
                    }
                }
            });
        });
    }
    changed
}

fn image_source_ui(
    ui: &mut Ui,
    source: &mut ImageSource,
    below: &[(u64, String)],
    id: (u64, usize),
    actions: &mut Vec<Action>,
) -> bool {
    let label: String = match source {
        ImageSource::None => "none".into(),
        ImageSource::Layer(layer) => below
            .iter()
            .find(|(candidate, _)| candidate == layer)
            .map(|(_, name)| format!("layer {name}"))
            .unwrap_or("missing layer".into()),
        ImageSource::File(file) if file.bytes.is_none() => format!("{} (missing)", file.name()),
        ImageSource::File(file) => file.name(),
    };
    let mut changed: bool = false;
    egui::ComboBox::from_id_salt(("image source", id.0, id.1)).selected_text(label).show_ui(ui, |ui: &mut Ui| {
        if ui.selectable_label(*source == ImageSource::None, "none").clicked() {
            *source = ImageSource::None;
            changed = true;
        }
        for (layer, name) in below.iter().rev() {
            if ui.selectable_label(*source == ImageSource::Layer(*layer), format!("layer {name}")).clicked() {
                *source = ImageSource::Layer(*layer);
                changed = true;
            }
        }
        if ui.selectable_label(false, icons::labelled(Icon::FolderOpen, "File…")).clicked() {
            actions.push(Action::PickImageInput { layer: id.0, param: id.1, path: None });
        }
    });
    // The file is embedded: reading it again from disk is the user's call
    if let ImageSource::File(file) = source
        && icons::button(
            ui,
            Icon::RefreshCw,
            &format!("Read {} again (the project keeps its own copy)", file.path.display()),
        )
        .clicked()
    {
        actions.push(Action::PickImageInput { layer: id.0, param: id.1, path: Some(file.path.clone()) });
    }
    changed
}

/// The typed parameter table (validated as the user types).
fn table_ui(ui: &mut Ui, effect_layer: &mut EffectLayer) {
    let mut edited: bool = false;
    let mut remove: Option<usize> = None;
    let problems: Vec<Problem> = effect_layer.problems.clone();
    egui::Grid::new("param table").num_columns(8).spacing([6.0, 4.0]).striped(true).show(ui, |ui: &mut Ui| {
        for (header, tooltip) in [
            ("Name", "The name the code uses"),
            ("Type", "Its HLSL type"),
            ("Widget", "How the value is edited on the left"),
            ("Default", "The value Reset goes back to"),
            ("Min", "Slider and drag limits"),
            ("Max", "Slider and drag limits"),
            ("Options", "An enum's choices, comma-separated (0, 1, 2… in the code)"),
            ("", ""),
        ] {
            ui.strong(header).on_hover_text(tooltip);
        }
        ui.end_row();
        for (index, param) in effect_layer.effect.params.iter_mut().enumerate() {
            edited |= param_row_ui(ui, param, index);
            if icons::button(ui, Icon::Trash2, "Remove the parameter").clicked() {
                remove = Some(index);
            }
            ui.end_row();
            let row_problems: Vec<&Problem> = [
                ProblemLocation::ParamName(index),
                ProblemLocation::ParamRange(index),
                ProblemLocation::ParamOptions(index),
            ]
            .iter()
            .flat_map(|location: &ProblemLocation| problems_for(&problems, location).collect::<Vec<_>>())
            .collect();
            if !row_problems.is_empty() {
                ui.label("");
                let text: String =
                    row_problems.iter().map(|problem| problem.message.as_str()).collect::<Vec<_>>().join("; ");
                error_text(ui, &text);
                ui.end_row();
            }
        }
    });
    if let Some(index) = remove {
        effect_layer.effect.params.remove(index);
        effect_layer.values.remove(index);
        effect_layer.images.remove(index);
        edited = true;
    }
    if icons::button(ui, Icon::Plus, "Add a parameter").clicked() {
        let mut name: String = "Value".to_string();
        let mut number: usize = 1;
        while effect_layer.effect.params.iter().any(|param: &Param| param.name == name) {
            number += 1;
            name = format!("Value{number}");
        }
        effect_layer.effect.params.push(Param::new(&name, ParamType::Float));
        edited = true;
    }
    if edited {
        effect_layer.edited();
    }
}

fn param_row_ui(ui: &mut Ui, param: &mut Param, index: usize) -> bool {
    let mut edited: bool = false;
    edited |= ui.add(egui::TextEdit::singleline(&mut param.name).desired_width(90.0)).changed();
    egui::ComboBox::from_id_salt(("param type", index)).selected_text(param.ty.hlsl()).show_ui(ui, |ui: &mut Ui| {
        for ty in ParamType::ALL {
            if ui.selectable_label(param.ty == ty, ty.hlsl()).clicked() && param.ty != ty {
                let name: String = std::mem::take(&mut param.name);
                *param = Param::new(&name, ty);
                edited = true;
            }
        }
    });
    egui::ComboBox::from_id_salt(("param widget", index)).selected_text(param.widget.label()).show_ui(
        ui,
        |ui: &mut Ui| {
            for widget in param.ty.widgets() {
                edited |= ui.selectable_value(&mut param.widget, *widget, widget.label()).changed();
            }
        },
    );
    ui.horizontal(|ui: &mut Ui| {
        let components: usize = if param.ty == ParamType::Image { 0 } else { param.ty.components() };
        for component in param.default.iter_mut().take(components) {
            edited |= ui.add(egui::DragValue::new(component).speed(0.01)).changed();
        }
    });
    if param.has_range() {
        edited |= ui.add(egui::DragValue::new(&mut param.min).speed(0.01)).changed();
        edited |= ui.add(egui::DragValue::new(&mut param.max).speed(0.01)).changed();
    } else {
        ui.label("");
        ui.label("");
    }
    if param.widget == Widget::Enum {
        edited |=
            ui.add(egui::TextEdit::singleline(&mut param.options).hint_text("a, b, c").desired_width(90.0)).changed();
    } else {
        ui.label("");
    }
    edited
}

/// Name, size, format and order of a pass; removing it (the gear popover). `tab` follows the pass when it moves.
fn pass_settings_ui(ui: &mut Ui, effect_layer: &mut EffectLayer, pass_index: usize, tab: &mut usize) {
    let count: usize = effect_layer.effect.passes.len();
    let is_output: bool = pass_index + 1 == count;
    let mut edited: bool = false;
    let mut remove: bool = false;
    let mut swap_with: Option<usize> = None;
    let pass: &mut Pass = &mut effect_layer.effect.passes[pass_index];
    ui.horizontal(|ui: &mut Ui| {
        ui.label("Name");
        edited |= ui.add(egui::TextEdit::singleline(&mut pass.name).desired_width(110.0)).changed();
    });
    ui.horizontal(|ui: &mut Ui| {
        ui.label("Size");
        if is_output {
            ui.weak("the canvas (the output pass)");
        } else {
            let mut fixed: bool = matches!(pass.size, PassSize::Fixed(..));
            egui::ComboBox::from_id_salt(("pass size", pass_index))
                .selected_text(if fixed { "fixed" } else { "canvas ×" })
                .show_ui(ui, |ui: &mut Ui| {
                    edited |= ui.selectable_value(&mut fixed, false, "canvas ×").changed();
                    edited |= ui.selectable_value(&mut fixed, true, "fixed").changed();
                });
            match (&mut pass.size, fixed) {
                (PassSize::Canvas(scale), false) => {
                    edited |= ui.add(egui::DragValue::new(scale).speed(0.01).range(0.01..=4.0)).changed();
                }
                (PassSize::Fixed(width, height), true) => {
                    edited |= ui.add(egui::DragValue::new(width).range(1..=16384)).changed();
                    ui.label("×");
                    edited |= ui.add(egui::DragValue::new(height).range(1..=16384)).changed();
                }
                (_, true) => pass.size = PassSize::Fixed(256, 256),
                (_, false) => pass.size = PassSize::Canvas(1.0),
            }
            egui::ComboBox::from_id_salt(("pass format", pass_index))
                .selected_text(match pass.format {
                    PassFormat::Rgba16F => "RGBA16F",
                    PassFormat::Rgba32F => "RGBA32F",
                })
                .show_ui(ui, |ui: &mut Ui| {
                    edited |= ui.selectable_value(&mut pass.format, PassFormat::Rgba16F, "RGBA16F").changed();
                    edited |= ui.selectable_value(&mut pass.format, PassFormat::Rgba32F, "RGBA32F").changed();
                });
        }
    });
    ui.separator();
    if ui
        .add_enabled(pass_index > 0 && !is_output, egui::Button::new(icons::labelled(Icon::ArrowLeft, "Move left")))
        .clicked()
    {
        swap_with = Some(pass_index - 1);
    }
    if ui
        .add_enabled(pass_index + 2 < count, egui::Button::new(icons::labelled(Icon::ArrowRight, "Move right")))
        .clicked()
    {
        swap_with = Some(pass_index + 1);
    }
    if ui.add_enabled(count > 1, egui::Button::new(icons::labelled(Icon::Trash2, "Remove the pass"))).clicked() {
        remove = true;
    }
    if let Some(other) = swap_with {
        effect_layer.effect.passes.swap(pass_index, other);
        *tab = other + 1;
        edited = true;
    }
    if remove {
        effect_layer.effect.passes.remove(pass_index);
        *tab = (*tab).min(effect_layer.effect.passes.len());
        edited = true;
    }
    if edited {
        effect_layer.edited();
    }
}
