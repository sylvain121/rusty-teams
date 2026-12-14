//! LanguageTool proofreading for the application's text inputs.
//!
//! The service is off by default: enabling it sends what you type to the
//! public LanguageTool API. Secrets (passwords, tokens, API keys, meeting
//! passcodes) are never registered with it.

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use futures_util::AsyncReadExt as _;
use gpui_kit::component::input::{
    Copy, Cut, Input, InputEvent, InputMode, InputState, Paste, SelectAll, TextDecoration,
    TextDecorationCollection, Textarea, TextareaMode, TextareaState,
};
use gpui_kit::component::native_menu::NativeMenu;
use gpui_kit::{
    App, AppContext as _, Context, Entity, Global, HighlightStyle, SharedString, Subscription,
    Task, UnderlineStyle, WeakEntity, Window, hsla, px,
};
use serde::Deserialize;

/// Public LanguageTool API. No credentials are sent.
const CHECK_URL: &str = "https://api.languagetoolplus.com/v2/check";
/// The free API accepts at most 20,000 characters per request.
const MAX_CHARS: usize = 20_000;
const MIN_WORDS: usize = 2;
const DEBOUNCE: Duration = Duration::from_secs(3);
/// The free API allows 20 requests per minute.
const MIN_REQUEST_INTERVAL: Duration = Duration::from_millis(3_100);
const SETTINGS_KEY: &str = "languagetool.enabled";
const MENU_LIMIT: usize = 6;

#[derive(Clone, PartialEq, gpui_kit::Action)]
#[action(namespace = languagetool, no_json)]
pub struct ApplySuggestion {
    pub field: u64,
    pub index: u32,
    pub replacement: u32,
}

#[derive(Clone, Debug)]
struct Suggestion {
    range: Range<usize>,
    message: SharedString,
    replacements: Vec<SharedString>,
}

#[derive(Deserialize)]
struct CheckResponse {
    matches: Vec<Match>,
}

#[derive(Deserialize)]
struct Match {
    offset: usize,
    length: usize,
    message: String,
    #[serde(default)]
    short_message: Option<String>,
    #[serde(default)]
    replacements: Vec<Replacement>,
}

#[derive(Deserialize)]
struct Replacement {
    value: String,
}

enum Field {
    Input {
        state: WeakEntity<InputState>,
        decorations: TextDecorationCollection<InputMode>,
        _edits: Subscription,
    },
    Textarea {
        state: WeakEntity<TextareaState>,
        decorations: TextDecorationCollection<TextareaMode>,
        _edits: Subscription,
    },
}

struct FieldState {
    field: Field,
    text: String,
    version: u64,
    suggestions: Vec<Suggestion>,
    pending: Option<Task<()>>,
}

struct LanguageTool {
    enabled: bool,
    fields: HashMap<u64, FieldState>,
    next_request: Instant,
}

impl Default for LanguageTool {
    fn default() -> Self {
        Self {
            enabled: false,
            fields: HashMap::new(),
            next_request: Instant::now() - MIN_REQUEST_INTERVAL,
        }
    }
}

struct Handle(Entity<LanguageTool>);

impl Global for Handle {}

/// Install the service. Call after the application's globals are in place.
pub fn init(cx: &mut App) {
    let enabled = stored_enabled(cx);
    let instance = cx.new(|_| LanguageTool {
        enabled,
        ..LanguageTool::default()
    });
    cx.set_global(Handle(instance));
    cx.on_action(|action: &ApplySuggestion, cx| {
        let Some(service) = service(cx) else {
            return;
        };
        service.update(cx, |service, cx| service.apply(action, cx));
    });
}

fn stored_enabled(cx: &App) -> bool {
    let Some(app) = cx.try_global::<crate::app_state::AppHandle>() else {
        return false;
    };
    let store = &app.0.read(cx).store;
    store
        .meta(SETTINGS_KEY)
        .ok()
        .flatten()
        .is_some_and(|value| value == "true")
}

pub fn is_enabled(cx: &App) -> bool {
    cx.try_global::<Handle>()
        .is_some_and(|handle| handle.0.read(cx).enabled)
}

pub fn set_enabled(enabled: bool, cx: &mut App) {
    if let Some(app) = cx.try_global::<crate::app_state::AppHandle>() {
        let store = app.0.read(cx).store.clone();
        let _ = store.set_meta(SETTINGS_KEY, if enabled { "true" } else { "false" });
    }
    let Some(service) = service(cx) else {
        return;
    };
    service.update(cx, |service, cx| service.set_enabled(enabled, cx));
}

/// Build a single-line input wired to the proofreader.
pub fn input(state: &Entity<InputState>, cx: &mut App) -> Input {
    ensure_input(state, cx);
    let field = state.entity_id().as_u64();
    Input::new(state).context_menu(move |menu, window, cx| build_menu(field, menu, window, cx))
}

/// Build a textarea wired to the proofreader.
pub fn textarea(state: &Entity<TextareaState>, cx: &mut App) -> Textarea {
    ensure_textarea(state, cx);
    let field = state.entity_id().as_u64();
    Textarea::new(state).context_menu(move |menu, window, cx| build_menu(field, menu, window, cx))
}

fn service(cx: &mut App) -> Option<Entity<LanguageTool>> {
    let handle = cx.try_global::<Handle>()?;
    let instance = handle.0.clone();
    instance.update(cx, |this, _| this.prune());
    Some(instance)
}

fn ensure_input(state: &Entity<InputState>, cx: &mut App) {
    let Some(service) = service(cx) else {
        return;
    };
    let field = state.entity_id().as_u64();
    service.update(cx, |this, cx| {
        if this.fields.contains_key(&field) {
            return;
        }
        let decorations = cx.update_entity(state, |state, cx| {
            state.create_decorations_collection(Vec::new(), cx)
        });
        let edits = cx.subscribe(state, move |this, state, event, cx| {
            if matches!(event, InputEvent::Change) {
                let text = state.read(cx).text().to_string();
                this.schedule(field, text, cx);
            }
        });
        this.fields.insert(
            field,
            FieldState {
                field: Field::Input {
                    state: state.downgrade(),
                    decorations,
                    _edits: edits,
                },
                text: String::new(),
                version: 0,
                suggestions: Vec::new(),
                pending: None,
            },
        );
    });
}

fn ensure_textarea(state: &Entity<TextareaState>, cx: &mut App) {
    let Some(service) = service(cx) else {
        return;
    };
    let field = state.entity_id().as_u64();
    service.update(cx, |this, cx| {
        if this.fields.contains_key(&field) {
            return;
        }
        let decorations = cx.update_entity(state, |state, cx| {
            state.create_decorations_collection(Vec::new(), cx)
        });
        let edits = cx.subscribe(state, move |this, state, event, cx| {
            if matches!(event, InputEvent::Change) {
                let text = state.read(cx).text().to_string();
                this.schedule(field, text, cx);
            }
        });
        this.fields.insert(
            field,
            FieldState {
                field: Field::Textarea {
                    state: state.downgrade(),
                    decorations,
                    _edits: edits,
                },
                text: String::new(),
                version: 0,
                suggestions: Vec::new(),
                pending: None,
            },
        );
    });
}

impl LanguageTool {
    fn prune(&mut self) {
        self.fields.retain(|_, field| match &field.field {
            Field::Input { state, .. } => state.upgrade().is_some(),
            Field::Textarea { state, .. } => state.upgrade().is_some(),
        });
    }

    fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.enabled = enabled;
        for field in self.fields.values_mut() {
            field.pending = None;
            field.suggestions.clear();
            field.version = field.version.wrapping_add(1);
            match &field.field {
                Field::Input { decorations, .. } => decorations.set(Vec::new(), cx),
                Field::Textarea { decorations, .. } => decorations.set(Vec::new(), cx),
            }
        }
        cx.notify();
    }

    fn schedule(&mut self, field: u64, text: String, cx: &mut Context<Self>) {
        let Some(entry) = self.fields.get_mut(&field) else {
            return;
        };
        entry.version = entry.version.wrapping_add(1);
        let version = entry.version;
        entry.pending = None;
        entry.suggestions.clear();
        match &entry.field {
            Field::Input { decorations, .. } => decorations.set(Vec::new(), cx),
            Field::Textarea { decorations, .. } => decorations.set(Vec::new(), cx),
        }
        if !self.enabled
            || text.trim().split_whitespace().count() < MIN_WORDS
            || text.len() > MAX_CHARS
        {
            return;
        }
        entry.text = text.clone();
        let client = cx.http_client();
        entry.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(DEBOUNCE).await;
            let allowed = this
                .update(cx, |this, _| {
                    if Instant::now() < this.next_request {
                        return false;
                    }
                    this.next_request = Instant::now() + MIN_REQUEST_INTERVAL;
                    true
                })
                .unwrap_or(false);
            if !allowed {
                return;
            }
            let result = check(&client, &text).await;
            let _ = this.update(cx, |this, cx| this.apply_result(field, version, result, cx));
        }));
    }

    fn apply_result(
        &mut self,
        field: u64,
        version: u64,
        result: Result<Vec<Suggestion>, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.fields.get_mut(&field) else {
            return;
        };
        if entry.version != version || !self.enabled {
            return;
        }
        let suggestions = match result {
            Ok(suggestions) => suggestions,
            Err(error) => {
                log::debug!("LanguageTool check failed: {error}");
                Vec::new()
            }
        };
        entry.suggestions = suggestions.clone();
        let decorations = suggestions
            .into_iter()
            .filter(|suggestion| !suggestion.replacements.is_empty())
            .map(|suggestion| {
                TextDecoration::new(
                    suggestion.range,
                    HighlightStyle {
                        underline: Some(UnderlineStyle {
                            color: Some(hsla(0.02, 0.75, 0.52, 1.)),
                            thickness: px(1.),
                            wavy: true,
                        }),
                        ..Default::default()
                    },
                )
            })
            .collect();
        match &entry.field {
            Field::Input {
                decorations: set, ..
            } => set.set(decorations, cx),
            Field::Textarea {
                decorations: set, ..
            } => set.set(decorations, cx),
        }
        cx.notify();
    }

    fn apply(&mut self, action: &ApplySuggestion, cx: &mut App) {
        let Some(entry) = self.fields.get(&action.field) else {
            return;
        };
        let Some(suggestion) = entry
            .suggestions
            .get(action.index as usize)
            .filter(|suggestion| {
                suggestion
                    .replacements
                    .get(action.replacement as usize)
                    .is_some()
            })
        else {
            return;
        };
        let replacement = suggestion.replacements[action.replacement as usize].to_string();
        let range = suggestion.range.clone();
        let target = match &entry.field {
            Field::Input { state, .. } => state.upgrade().map(PendingEdit::Input),
            Field::Textarea { state, .. } => state.upgrade().map(PendingEdit::Textarea),
        };
        let Some(target) = target else {
            return;
        };
        let id = match &target {
            PendingEdit::Input(state) => state.entity_id(),
            PendingEdit::Textarea(state) => state.entity_id(),
        };
        // A native-menu action is dispatched while the window is checked out
        // for an update, so both `update_window` and `with_window` would fail
        // here. Wait for the effect cycle, then find the entity's current
        // window (a handle captured when the menu opened may be stale).
        cx.defer(move |cx| {
            cx.with_window(id, |window, cx| match target {
                PendingEdit::Input(state) => state.update(cx, |state, cx| {
                    state.apply_edits(&[(range, replacement)], window, cx)
                }),
                PendingEdit::Textarea(state) => state.update(cx, |state, cx| {
                    state.apply_edits(&[(range, replacement)], window, cx)
                }),
            });
        });
    }
}

enum PendingEdit {
    Input(Entity<InputState>),
    Textarea(Entity<TextareaState>),
}

fn build_menu(field: u64, menu: NativeMenu, _window: &mut Window, cx: &mut App) -> NativeMenu {
    let menu = menu
        .menu(crate::i18n::tr("languagetool.cut"), Box::new(Cut))
        .menu(crate::i18n::tr("languagetool.copy"), Box::new(Copy))
        .menu(crate::i18n::tr("languagetool.paste"), Box::new(Paste))
        .separator()
        .menu(
            crate::i18n::tr("languagetool.select_all"),
            Box::new(SelectAll),
        );
    let Some(service) = service(cx) else {
        return menu;
    };
    service.update(cx, |this, cx| {
        let Some(entry) = this.fields.get_mut(&field) else {
            return menu;
        };
        let cursor = match &entry.field {
            Field::Input { state, .. } => state.upgrade().map(|state| state.read(cx).cursor()),
            Field::Textarea { state, .. } => state.upgrade().map(|state| state.read(cx).cursor()),
        };
        let mut menu = menu;
        let choices = correction_choices(field, &entry.suggestions, cursor, Some(MENU_LIMIT));
        if choices.is_empty() {
            return menu;
        }
        menu = menu.separator();
        for (label, action) in choices {
            menu = menu.menu(label, Box::new(action));
        }
        menu
    })
}

fn correction_choices(
    field: u64,
    suggestions: &[Suggestion],
    cursor: Option<usize>,
    limit: Option<usize>,
) -> Vec<(String, ApplySuggestion)> {
    let mut choices = Vec::new();
    for (index, suggestion) in suggestions.iter().enumerate() {
        if cursor.is_some_and(|offset| {
            !suggestion.range.contains(&offset) && suggestion.range.end != offset
        }) {
            continue;
        }
        for (replacement_index, replacement) in suggestion.replacements.iter().enumerate() {
            if limit.is_some_and(|limit| choices.len() >= limit) {
                return choices;
            }
            let label = if suggestion.message.is_empty() {
                replacement.to_string()
            } else {
                format!("{}: {}", suggestion.message, replacement)
            };
            choices.push((
                label,
                ApplySuggestion {
                    field,
                    index: index as u32,
                    replacement: replacement_index as u32,
                },
            ));
        }
    }
    choices
}

async fn check(
    client: &std::sync::Arc<dyn gpui_kit::http_client::HttpClient>,
    text: &str,
) -> Result<Vec<Suggestion>, String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("text", text)
        .append_pair("language", "auto")
        .finish();
    let request = gpui_kit::http_client::Request::builder()
        .method(gpui_kit::http_client::Method::POST)
        .uri(CHECK_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body.into())
        .map_err(|error| error.to_string())?;
    let mut response = client
        .send(request)
        .await
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let mut bytes = Vec::new();
    response
        .body_mut()
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| error.to_string())?;
    let parsed: CheckResponse =
        serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
    let mut suggestions = Vec::new();
    for matched in parsed.matches {
        let Some(range) = byte_range(text, matched.offset, matched.length) else {
            continue;
        };
        let replacements = matched
            .replacements
            .into_iter()
            .map(|replacement| SharedString::from(replacement.value))
            .collect();
        let message = matched
            .short_message
            .filter(|message| !message.is_empty())
            .unwrap_or(matched.message);
        suggestions.push(Suggestion {
            range,
            message: SharedString::from(message),
            replacements,
        });
    }
    Ok(suggestions)
}

/// LanguageTool offsets count UTF-16 code units. Convert them to Rope byte offsets.
fn byte_range(text: &str, offset: usize, length: usize) -> Option<Range<usize>> {
    let start = byte_index(text, offset)?;
    let end = byte_index(text, offset.saturating_add(length)).unwrap_or(text.len());
    Some(start..end.max(start))
}

fn byte_index(text: &str, offset: usize) -> Option<usize> {
    let mut units = 0usize;
    for (index, character) in text.char_indices() {
        if units == offset {
            return Some(index);
        }
        units += character.len_utf16();
        if units == offset {
            return Some(index + character.len_utf8());
        }
        if units > offset {
            return None;
        }
    }
    (units == offset).then_some(text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::{Context, IntoElement, ParentElement as _, Render, TestAppContext, Window, div};

    struct Harness {
        input: Entity<TextareaState>,
    }

    impl Render for Harness {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().child(crate::languagetool::textarea(&self.input, cx))
        }
    }

    #[gpui_kit::test]
    fn applying_a_suggestion_replaces_the_text(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.update(init);

        let (harness, window_cx) = cx.add_window_view(|window, cx| Harness {
            input: cx.new(|cx| TextareaState::new(window, cx)),
        });
        window_cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            harness.update(cx, |this, cx| {
                this.input.update(cx, |input, cx| {
                    input.set_value("This is a testt with a mistke.", window, cx)
                });
            });
        });

        let field = window_cx.update(|_, cx| harness.read(cx).input.entity_id().as_u64());
        window_cx.update(|_, cx| {
            service(cx).unwrap().update(cx, |this, _| {
                this.fields.get_mut(&field).unwrap().suggestions = vec![Suggestion {
                    range: 10..15,
                    message: "Spelling mistake".into(),
                    replacements: vec!["test".into(), "testing".into()],
                }];
            });
        });

        // The action arrives on the global listener, which defers the edit
        // until the window is back in the app's window map.
        window_cx.dispatch_action(ApplySuggestion {
            field,
            index: 0,
            replacement: 1,
        });
        window_cx.run_until_parked();

        let value = window_cx.update(|_, cx| harness.read(cx).input.read(cx).value().to_string());
        assert_eq!(value, "This is a testing with a mistke.");
    }

    #[test]
    fn proofing_waits_three_seconds_after_the_last_edit() {
        assert_eq!(DEBOUNCE, Duration::from_secs(3));
    }

    #[test]
    fn right_click_popup_only_shows_the_clicked_match_and_separates_replacements() {
        let suggestions = vec![
            Suggestion {
                range: 4..8,
                message: "Spelling".into(),
                replacements: vec!["word".into(), "world".into()],
            },
            Suggestion {
                range: 12..17,
                message: "Grammar".into(),
                replacements: vec!["phrase".into()],
            },
        ];

        let choices = correction_choices(7, &suggestions, Some(6), Some(MENU_LIMIT));

        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].0, "Spelling: word");
        assert_eq!(choices[1].0, "Spelling: world");
        assert_eq!(choices[0].1.index, 0);
        assert_eq!(choices[1].1.index, 0);
        assert_eq!(choices[0].1.replacement, 0);
        assert_eq!(choices[1].1.replacement, 1);

        let other_choices = correction_choices(7, &suggestions, Some(14), None);
        assert_eq!(other_choices.len(), 1);
        assert_eq!(other_choices[0].0, "Grammar: phrase");
    }

    #[test]
    fn offsets_follow_utf16_units() {
        let text = "hé 😀 là";
        // 'h' 0, 'é' 1, ' ' 1, '😀' 2, ' ' 1, 'l' 1, 'à' 1 => 8 units
        let range = byte_range(text, 3, 2).unwrap();
        assert_eq!(&text[range], "😀");
    }

    #[test]
    fn an_offset_after_an_accent_still_lands_on_the_next_character() {
        let text = "é là";
        // 'é' is one UTF-16 unit, so the space starts at unit 1.
        let range = byte_range(text, 1, 1).unwrap();
        assert_eq!(&text[range], " ");
    }

    #[test]
    fn an_offset_past_the_text_is_dropped() {
        assert_eq!(byte_range("short", 20, 2), None);
    }

    #[test]
    fn a_match_without_replacements_parses() {
        let json = r#"{"language":{"code":"en-US"},"matches":[{"offset":0,"length":3,"message":"typo","replacements":[]}]}"#;
        let parsed: CheckResponse = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.matches.len(), 1);
        assert!(parsed.matches[0].replacements.is_empty());
    }
}
