//! Completion popup, signature help and hover for the code editor, answered by the IntelliSense worker.

use std::time::{Duration, Instant};

use egui::text::{CCursor, CCursorRange};
use egui::{Color32, Id, Key, Modifiers, Pos2, RichText, Ui};

use shaderpaint_core::language::{Answer, CompletionItem, HoverInfo, LanguageClient, Position, Query, SignatureInfo};

/// The text IntelliSense sees for a tab: the generated pass HLSL with the tab's code at `first_line`.
pub struct ServiceDocument {
    pub key: String,
    pub text: String,
    /// The 1-based line of `text` holding the tab's line 1 (the tab's code is copied verbatim).
    pub first_line: u32,
    pub arguments: Vec<String>,
}

/// What the editor needs to ask IntelliSense: the client and the document for the current code.
pub struct Assist<'a> {
    pub client: &'a mut LanguageClient,
    pub document: &'a dyn Fn(&str) -> ServiceDocument,
}

const HOVER_DELAY: Duration = Duration::from_millis(400);
const MAX_ITEMS: usize = 60;

struct CompletionPopup {
    editor: Id,
    request: Option<u64>,
    /// Char index where the completed word starts.
    word_start: usize,
    items: Vec<CompletionItem>,
    selected: usize,
}

struct SignaturePopup {
    editor: Id,
    request: Option<u64>,
    /// Char index of the '(' the call starts at.
    open_paren: usize,
    signatures: Vec<SignatureInfo>,
}

struct HoverState {
    editor: Id,
    char_index: usize,
    since: Instant,
    request: Option<u64>,
    info: Option<HoverInfo>,
}

#[derive(Default)]
pub struct AssistState {
    completion: Option<CompletionPopup>,
    signature: Option<SignaturePopup>,
    hover: Option<HoverState>,
    /// What the completion popup showed last (for test logs).
    pub last_items: Vec<String>,
}

/// Keys the completion popup takes from the editor this frame.
#[derive(Default)]
pub struct PopupKeys {
    up: bool,
    down: bool,
    accept: bool,
    close: bool,
    /// Ctrl+Space: open completion here.
    open: bool,
}

pub fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// 1-based (line, UTF-8 byte column) of a char index.
pub fn line_column(text: &str, char_index: usize) -> (u32, u32) {
    let mut line: u32 = 1;
    let mut column: u32 = 1;
    for character in text.chars().take(char_index) {
        if character == '\n' {
            line += 1;
            column = 1;
        } else {
            column += character.len_utf8() as u32;
        }
    }
    (line, column)
}

fn byte_index(text: &str, char_index: usize) -> usize {
    text.char_indices().nth(char_index).map(|(byte, _)| byte).unwrap_or(text.len())
}

fn identifier_start(text: &str, cursor: usize) -> usize {
    let chars: Vec<char> = text.chars().take(cursor).collect();
    let mut start: usize = cursor;
    while start > 0 && is_identifier_char(chars[start - 1]) {
        start -= 1;
    }
    start
}

/// Whether the call opened at `open_paren` is still open at `cursor` (its `)` not typed yet).
pub fn call_is_open(text: &str, open_paren: usize, cursor: usize) -> bool {
    let mut depth: i32 = 0;
    for character in text.chars().skip(open_paren + 1).take(cursor.saturating_sub(open_paren + 1)) {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            ';' if depth == 0 => return false,
            _ => {}
        }
    }
    true
}

/// Which argument the cursor is in: commas at depth 0 between the '(' and the cursor.
pub fn active_argument(text: &str, open_paren: usize, cursor: usize) -> u32 {
    let mut depth: i32 = 0;
    let mut argument: u32 = 0;
    for character in text.chars().skip(open_paren + 1).take(cursor.saturating_sub(open_paren + 1)) {
        match character {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => argument += 1,
            _ => {}
        }
    }
    argument
}

/// The items matching what has been typed, best first: prefix matches, then other matches; no `__` internals.
pub fn filter_items(items: &[CompletionItem], typed: &str) -> Vec<CompletionItem> {
    let typed_lower: String = typed.to_lowercase();
    let mut prefixed: Vec<CompletionItem> = Vec::new();
    let mut containing: Vec<CompletionItem> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for item in items {
        // Internals, and the C++ members DXC lists for structs (destructor, assignment operator)
        let hidden: bool =
            item.label.starts_with("__") || item.label.starts_with('~') || item.label.starts_with("operator");
        if hidden || !seen.insert(item.label.clone()) {
            continue;
        }
        let label: String = item.label.to_lowercase();
        if label.starts_with(&typed_lower) {
            prefixed.push(item.clone());
        } else if !typed.is_empty() && label.contains(&typed_lower) {
            containing.push(item.clone());
        }
    }
    prefixed.sort_by_key(|item: &CompletionItem| (item.label.len(), item.label.to_lowercase()));
    prefixed.extend(containing);
    prefixed.truncate(MAX_ITEMS);
    prefixed
}

impl AssistState {
    pub fn completion_open(&self, editor: Id) -> bool {
        self.completion
            .as_ref()
            .is_some_and(|popup: &CompletionPopup| popup.editor == editor && !popup.items.is_empty())
    }

    /// Before the TextEdit runs: takes the keys the popup handles.
    pub fn take_keys(&self, ui: &Ui, editor: Id) -> PopupKeys {
        let focused: bool = ui.memory(|memory| memory.has_focus(editor));
        let mut keys: PopupKeys = PopupKeys::default();
        if !focused {
            return keys;
        }
        keys.open = ui.input_mut(|input| input.consume_key(Modifiers::COMMAND, Key::Space));
        if self.completion_open(editor) {
            ui.input_mut(|input| {
                keys.up = input.consume_key(Modifiers::NONE, Key::ArrowUp);
                keys.down = input.consume_key(Modifiers::NONE, Key::ArrowDown);
                keys.accept =
                    input.consume_key(Modifiers::NONE, Key::Enter) || input.consume_key(Modifiers::NONE, Key::Tab);
                keys.close = input.consume_key(Modifiers::NONE, Key::Escape);
            });
        }
        keys
    }

    fn send(assist: &mut Assist, code: &str, char_index: usize, query: impl Fn(Position) -> Query) -> u64 {
        let document: ServiceDocument = (assist.document)(code);
        let (line, column): (u32, u32) = line_column(code, char_index);
        let position: Position = Position { line: document.first_line + line - 1, column };
        assist.client.request(&document.key, &document.text, &document.arguments, query(position))
    }

    fn open_completion(&mut self, assist: &mut Assist, editor: Id, code: &str, word_start: usize) {
        let request: u64 = AssistState::send(assist, code, word_start, Query::Complete);
        self.completion =
            Some(CompletionPopup { editor, request: Some(request), word_start, items: Vec::new(), selected: 0 });
    }

    /// After the TextEdit ran: reacts to typing, keys and answers. Returns the new code if a completion was
    /// accepted (the caller stores it and moves the cursor).
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &mut self,
        ui: &Ui,
        assist: &mut Assist,
        editor: Id,
        code: &mut String,
        cursor: Option<usize>,
        changed: bool,
        keys: &PopupKeys,
    ) -> bool {
        // Answers
        for (id, result) in assist.client.poll() {
            match result {
                Ok(Answer::Completions(items)) => {
                    if let Some(popup) = &mut self.completion
                        && popup.request == Some(id)
                    {
                        popup.items = items;
                        popup.request = None;
                    }
                }
                Ok(Answer::Signatures(signatures)) => {
                    if let Some(popup) = &mut self.signature
                        && popup.request == Some(id)
                    {
                        popup.signatures = signatures;
                        popup.request = None;
                    }
                }
                Ok(Answer::Hover(info)) => {
                    if let Some(hover) = &mut self.hover
                        && hover.request == Some(id)
                    {
                        hover.info = info;
                        hover.request = None;
                    }
                }
                Ok(Answer::Diagnostics(_)) => {}
                Err(_) => {
                    // A dead or late worker: drop what waited for it (the client restarts on the next request)
                    if self.completion.as_ref().is_some_and(|popup| popup.request == Some(id)) {
                        self.completion = None;
                    }
                    if self.signature.as_ref().is_some_and(|popup| popup.request == Some(id)) {
                        self.signature = None;
                    }
                }
            }
        }
        let Some(cursor) = cursor else {
            if !ui.memory(|memory| memory.has_focus(editor)) {
                self.completion = None;
                self.signature = None;
            }
            return false;
        };
        let chars: Vec<char> = code.chars().collect();
        let before: Option<char> = cursor.checked_sub(1).and_then(|index: usize| chars.get(index).copied());

        // Completion: keys, then typing
        let mut accepted: bool = false;
        if self.completion_open(editor) {
            let popup: &mut CompletionPopup = self.completion.as_mut().expect("open");
            let typed: String = chars[popup.word_start.min(cursor)..cursor].iter().collect();
            let visible: Vec<CompletionItem> = filter_items(&popup.items, &typed);
            if keys.close {
                self.completion = None;
            } else if keys.up && !visible.is_empty() {
                popup.selected = (popup.selected + visible.len() - 1) % visible.len();
            } else if keys.down && !visible.is_empty() {
                popup.selected = (popup.selected + 1) % visible.len();
            } else if keys.accept
                && let Some(item) = visible.get(popup.selected.min(visible.len().saturating_sub(1)))
            {
                let start: usize = byte_index(code, popup.word_start);
                let end: usize = byte_index(code, cursor);
                code.replace_range(start..end, &item.label);
                let new_cursor: usize = popup.word_start + item.label.chars().count();
                let mut state: egui::text_edit::TextEditState =
                    egui::text_edit::TextEditState::load(ui.ctx(), editor).unwrap_or_default();
                state.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(new_cursor))));
                state.store(ui.ctx(), editor);
                self.completion = None;
                accepted = true;
            }
        }
        if !accepted && (changed || keys.open) {
            match before {
                Some('.') => self.open_completion(assist, editor, code, cursor),
                Some(character) if is_identifier_char(character) => {
                    let word_start: usize = identifier_start(code, cursor);
                    let reuse: bool = self.completion.as_ref().is_some_and(|popup: &CompletionPopup| {
                        popup.editor == editor && popup.word_start == word_start
                    });
                    let starts_with_digit: bool = chars[word_start].is_ascii_digit();
                    if !reuse && !starts_with_digit {
                        self.open_completion(assist, editor, code, word_start);
                    }
                }
                _ if keys.open => {
                    let word_start: usize = identifier_start(code, cursor);
                    self.open_completion(assist, editor, code, word_start);
                }
                _ => self.completion = None,
            }
            match before {
                Some('(') if cursor >= 2 && is_identifier_char(chars[cursor - 2]) => {
                    // DXC's signature help wants the callee name's position, not the caret
                    let name_start: usize = identifier_start(code, cursor - 1);
                    let request: u64 = AssistState::send(assist, code, name_start, Query::Signatures);
                    self.signature = Some(SignaturePopup {
                        editor,
                        request: Some(request),
                        open_paren: cursor - 1,
                        signatures: Vec::new(),
                    });
                }
                Some(')') => self.signature = None,
                _ => {}
            }
        }
        if let Some(popup) = &self.completion
            && (cursor < popup.word_start || popup.editor != editor)
        {
            self.completion = None;
        }
        if let Some(popup) = &self.signature
            && (cursor <= popup.open_paren
                || popup.editor != editor
                || code.chars().nth(popup.open_paren) != Some('(')
                || !call_is_open(code, popup.open_paren, cursor))
        {
            self.signature = None;
        }
        accepted
    }

    /// Hover: asks for the identifier the pointer rests on.
    pub fn update_hover(&mut self, assist: &mut Assist, editor: Id, code: &str, pointer_char: Option<usize>) {
        let Some(index) = pointer_char.filter(|index: &usize| code.chars().nth(*index).is_some_and(is_identifier_char))
        else {
            self.hover = None;
            return;
        };
        let word_start: usize = identifier_start(code, index + 1);
        let same: bool = self
            .hover
            .as_ref()
            .is_some_and(|hover: &HoverState| hover.editor == editor && hover.char_index == word_start);
        if !same {
            self.hover =
                Some(HoverState { editor, char_index: word_start, since: Instant::now(), request: None, info: None });
            return;
        }
        let hover: &mut HoverState = self.hover.as_mut().expect("same");
        if hover.request.is_none() && hover.info.is_none() && hover.since.elapsed() >= HOVER_DELAY {
            hover.request = Some(AssistState::send(assist, code, word_start, Query::Hover));
        }
    }

    /// IntelliSense answered: no request in flight, and a completion list or a signature is shown (scripts wait on it).
    pub fn answered(&self) -> bool {
        let completion: bool =
            self.completion.as_ref().is_some_and(|popup| popup.request.is_none() && !popup.items.is_empty());
        let signature: bool =
            self.signature.as_ref().is_some_and(|popup| popup.request.is_none() && !popup.signatures.is_empty());
        let waiting: bool = self.completion.as_ref().is_some_and(|popup| popup.request.is_some())
            || self.signature.as_ref().is_some_and(|popup| popup.request.is_some());
        !waiting && (completion || signature)
    }

    pub fn wants_repaint(&self) -> bool {
        self.completion.as_ref().is_some_and(|popup| popup.request.is_some())
            || self.signature.as_ref().is_some_and(|popup| popup.request.is_some())
            || self.hover.as_ref().is_some_and(|hover| hover.info.is_none())
    }

    /// Draws the popups; `cursor_pos` is the screen position under the text cursor.
    pub fn paint(&mut self, ui: &Ui, editor: Id, code: &str, cursor: Option<usize>, cursor_pos: Option<Pos2>) {
        let Some(cursor) = cursor else {
            return;
        };
        let Some(anchor) = cursor_pos else {
            return;
        };
        if let Some(popup) = &mut self.completion
            && popup.editor == editor
        {
            let typed: String =
                code.chars().skip(popup.word_start).take(cursor.saturating_sub(popup.word_start)).collect();
            let visible: Vec<CompletionItem> = filter_items(&popup.items, &typed);
            self.last_items = visible.iter().map(|item| item.label.clone()).collect();
            if !visible.is_empty() {
                popup.selected = popup.selected.min(visible.len() - 1);
                let selected: usize = popup.selected;
                egui::Area::new(editor.with("completion"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(anchor + egui::vec2(0.0, 4.0))
                    .show(ui.ctx(), |ui: &mut Ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui: &mut Ui| {
                            egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui: &mut Ui| {
                                for (index, item) in visible.iter().enumerate() {
                                    let text: RichText =
                                        RichText::new(format!("{}   {}", item.label, item.detail)).monospace();
                                    let response = ui.selectable_label(index == selected, text);
                                    if index == selected {
                                        response.scroll_to_me(None);
                                    }
                                }
                            });
                        });
                    });
            }
        }
        if let Some(popup) = &self.signature
            && popup.editor == editor
            && let Some(signature) = popup.signatures.first()
        {
            let active: usize = active_argument(code, popup.open_paren, cursor) as usize;
            egui::Area::new(editor.with("signature"))
                .order(egui::Order::Foreground)
                .fixed_pos(anchor - egui::vec2(0.0, 28.0))
                .show(ui.ctx(), |ui: &mut Ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui: &mut Ui| {
                        ui.horizontal(|ui: &mut Ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            paint_signature(ui, signature, active);
                        });
                    });
                });
        }
        if let Some(hover) = &self.hover
            && hover.editor == editor
            && let Some(info) = &hover.info
            && let Some(pointer) = ui.input(|input| input.pointer.hover_pos())
        {
            egui::Area::new(editor.with("hover"))
                .order(egui::Order::Tooltip)
                .fixed_pos(pointer + egui::vec2(12.0, 16.0))
                .show(ui.ctx(), |ui: &mut Ui| {
                    egui::Frame::popup(ui.style()).show(ui, |ui: &mut Ui| {
                        ui.label(RichText::new(&info.declaration).monospace());
                        if !info.type_name.is_empty() && !info.declaration.contains(&info.type_name) {
                            ui.weak(&info.type_name);
                        }
                    });
                });
        }
    }
}

/// The signature with the active parameter highlighted.
fn paint_signature(ui: &mut Ui, signature: &SignatureInfo, active: usize) {
    let mut rest: &str = &signature.label;
    for (index, parameter) in signature.parameters.iter().enumerate() {
        let Some(found) = rest.find(parameter.as_str()) else {
            continue;
        };
        ui.label(RichText::new(&rest[..found]).monospace());
        let text: RichText = RichText::new(parameter).monospace();
        ui.label(if index == active { text.strong().color(Color32::from_rgb(255, 210, 120)) } else { text });
        rest = &rest[found + parameter.len()..];
    }
    ui.label(RichText::new(rest).monospace());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(label: &str) -> CompletionItem {
        CompletionItem { label: label.into(), detail: String::new(), kind: 0 }
    }

    #[test]
    fn filtering_prefers_prefixes_and_hides_internals() {
        let items: Vec<CompletionItem> =
            ["SampleLevel", "Sample", "__Slot", "TexelSize", "Load", "Sample", "lerp"].map(item).to_vec();
        let labels =
            |typed: &str| -> Vec<String> { filter_items(&items, typed).into_iter().map(|item| item.label).collect() };
        assert_eq!(labels("Sa"), ["Sample", "SampleLevel"]);
        assert_eq!(labels("el"), ["SampleLevel", "TexelSize"]);
        assert_eq!(labels("").len(), 5);
    }

    #[test]
    fn positions_and_arguments() {
        let text: &str = "a\nbé(x, f(1, 2), |";
        assert_eq!(line_column(text, 2), (2, 1));
        assert_eq!(line_column(text, 5), (2, 5));
        let open: usize = text.find('(').map(|byte| text[..byte].chars().count()).unwrap();
        assert_eq!(active_argument(text, open, text.chars().count()), 2);
        assert_eq!(identifier_start("float4 color", 12), 7);
        assert!(call_is_open("f(a, g(b), ", 1, 11));
        assert!(!call_is_open("f(a);\nx", 1, 7));
        assert!(!call_is_open("f(a)", 1, 4));
    }
}
