//! The interface's icons: Lucide (lucide.dev), as in MatterLess, from the `lucide-icons` crate's font. ISC, with an MIT
//! notice for the icons derived from Feather: `LUCIDE-LICENSE` ships next to the exe.

use egui::{Response, RichText, Ui};
pub use lucide_icons::Icon;

const FAMILY: &str = "lucide";
/// Icon size in buttons and rows (points).
pub const SIZE: f32 = 16.0;

/// Registers the font: its own family, and a fallback after the text fonts so an icon can sit inline in any label.
pub fn install(context: &egui::Context) {
    let mut fonts: egui::FontDefinitions = egui::FontDefinitions::default();
    fonts
        .font_data
        .insert(FAMILY.into(), std::sync::Arc::new(egui::FontData::from_static(lucide_icons::LUCIDE_FONT_BYTES)));
    fonts.families.insert(egui::FontFamily::Name(FAMILY.into()), vec![FAMILY.into()]);
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts.families.entry(family).or_default().push(FAMILY.into());
    }
    context.set_fonts(fonts);
}

/// The icon alone, at the icon size.
pub fn text(icon: Icon) -> RichText {
    RichText::new(icon.unicode().to_string()).size(SIZE)
}

/// An icon followed by words (menus, labelled buttons).
pub fn labelled(icon: Icon, label: &str) -> String {
    format!("{}  {label}", icon.unicode())
}

/// An icon button with a tooltip.
pub fn button(ui: &mut Ui, icon: Icon, tooltip: &str) -> Response {
    ui.add(egui::Button::new(text(icon)).frame_when_inactive(false)).on_hover_text(tooltip)
}

/// An icon button that can be disabled, with a tooltip.
pub fn button_enabled(ui: &mut Ui, enabled: bool, icon: Icon, tooltip: &str) -> Response {
    ui.add_enabled(enabled, egui::Button::new(text(icon)).frame_when_inactive(false))
        .on_hover_text(tooltip)
        .on_disabled_hover_text(tooltip)
}

/// A selectable icon (a tool, a mode, a toggle), with a tooltip.
pub fn toggle(ui: &mut Ui, selected: bool, icon: Icon, tooltip: &str) -> Response {
    ui.add(egui::Button::selectable(selected, text(icon))).on_hover_text(tooltip)
}
