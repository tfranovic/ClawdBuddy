//! A one-line text field: typing, Backspace, paste, a caret at the end.
//! Built from the hex colour field's pattern (a focusable div that reads
//! key-downs, no IME): enough for host names, user names and paths.
//!
//! The field doesn't move focus or submit by itself: it emits
//! [`TextInputEvent`]s (Tab, Shift-Tab, Enter, Escape, a change) and the
//! form that owns it decides.

use gpui::{div, prelude::*, px, Context, EventEmitter, FocusHandle, KeyDownEvent, SharedString, Window};

use super::theme::{Theme, FONT_MONO, R_ITEM};

/// What happened in a [`TextInput`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextInputEvent {
    /// The value changed (typing, Backspace, paste).
    Changed,
    /// Enter.
    Submit,
    /// Escape.
    Cancel,
    /// Tab: on to the next field.
    Next,
    /// Shift-Tab: back to the previous field.
    Prev,
}

/// Which characters a field takes, and how they are spelled there (`None`:
/// refused). A name field lower-cases what is typed, a port takes digits.
pub type CharFilter = fn(char) -> Option<char>;

/// The field.
pub struct TextInput {
    id: SharedString,
    focus: FocusHandle,
    value: String,
    placeholder: SharedString,
    max_len: Option<usize>,
    filter: Option<CharFilter>,
    mono: bool,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    /// An empty field; `id` is its element id and debug selector.
    pub fn new(id: impl Into<SharedString>, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        TextInput {
            id: id.into(),
            focus: cx.focus_handle(),
            value: String::new(),
            placeholder: placeholder.into(),
            max_len: None,
            filter: None,
            mono: false,
        }
    }

    /// Take at most `n` characters.
    pub fn max_len(mut self, n: usize) -> Self {
        self.max_len = Some(n);
        self
    }

    /// Take only what `f` lets through, as it spells it.
    pub fn filter(mut self, f: CharFilter) -> Self {
        self.filter = Some(f);
        self
    }

    /// Draw the value in the mono face (paths, addresses).
    pub fn mono(mut self) -> Self {
        self.mono = true;
        self
    }

    /// What has been typed.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Replace the value (filtered and cut like typing).
    pub fn set_value(&mut self, text: &str, cx: &mut Context<Self>) {
        self.value.clear();
        self.insert(text);
        cx.emit(TextInputEvent::Changed);
        cx.notify();
    }

    /// Its focus handle.
    pub fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    /// Give it the keyboard.
    pub fn focus(&self, window: &mut Window) {
        window.focus(&self.focus);
    }

    /// Add `text` at the end: its first line, each character through the
    /// filter, up to the length limit. Whether anything was added.
    fn insert(&mut self, text: &str) -> bool {
        let before = self.value.len();
        for c in text.lines().next().unwrap_or("").chars() {
            if self.max_len.is_some_and(|n| self.value.chars().count() >= n) {
                break;
            }
            let c = match self.filter {
                Some(f) => f(c),
                None => (!c.is_control()).then_some(c),
            };
            if let Some(c) = c {
                self.value.push(c);
            }
        }
        self.value.len() != before
    }

    fn key_down(&mut self, ev: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &ev.keystroke;
        let m = &k.modifiers;
        let event = if m.secondary() && k.key == "v" {
            let text = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
            self.insert(&text).then_some(TextInputEvent::Changed)
        } else {
            match k.key.as_str() {
                "backspace" => self.value.pop().map(|_| TextInputEvent::Changed),
                "enter" => Some(TextInputEvent::Submit),
                "escape" => Some(TextInputEvent::Cancel),
                "tab" if m.shift => Some(TextInputEvent::Prev),
                "tab" => Some(TextInputEvent::Next),
                // Ctrl+A and the like don't type.
                _ if m.control || m.platform || m.alt => None,
                key => {
                    let typed = k.key_char.as_deref().unwrap_or(key);
                    let mut chars = typed.chars();
                    match (chars.next(), chars.next()) {
                        (Some(_), None) => self.insert(typed).then_some(TextInputEvent::Changed),
                        _ => None, // a named key: arrows, F-keys, …
                    }
                }
            }
        };
        if let Some(e) = event {
            cx.emit(e);
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = Theme::for_appearance(window.appearance());
        let focused = self.focus.is_focused(window);
        let empty = self.value.is_empty();
        let id = self.id.clone();
        div()
            .id(self.id.clone())
            .debug_selector(move || id.to_string())
            .track_focus(&self.focus)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .h(px(28.))
            .px(px(8.))
            .overflow_hidden()
            .rounded(px(R_ITEM))
            .bg(t.surface)
            .border_1()
            .border_color(if focused { t.focus } else { t.line })
            .cursor_text()
            .when(self.mono && !empty, |d| d.font_family(FONT_MONO))
            .text_size(px(13.))
            .whitespace_nowrap()
            // Empty and focused: the caret before the placeholder.
            .when(focused && empty, |d| d.child(div().w(px(1.)).h(px(15.)).flex_shrink_0().bg(t.text)))
            .child(if empty {
                div().text_color(t.mute).child(self.placeholder.clone())
            } else {
                div().text_color(t.text).child(self.value.clone())
            })
            .when(focused && !empty, |d| d.child(div().w(px(1.)).h(px(15.)).flex_shrink_0().bg(t.text)))
            .on_click(cx.listener(|v, _, window, cx| {
                window.focus(&v.focus);
                cx.notify();
            }))
            .on_key_down(cx.listener(Self::key_down))
    }
}

/// [`CharFilter`] for a server name: `[a-z0-9-]`, capitals lower-cased.
pub fn name_char(c: char) -> Option<char> {
    let c = c.to_ascii_lowercase();
    (c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-').then_some(c)
}

/// [`CharFilter`] for a port: digits.
pub fn digit_char(c: char) -> Option<char> {
    c.is_ascii_digit().then_some(c)
}

/// [`CharFilter`] for a host or user name: anything printable but spaces.
pub fn word_char(c: char) -> Option<char> {
    (!c.is_whitespace() && !c.is_control()).then_some(c)
}

#[cfg(test)]
mod tests {
    use gpui::{ClipboardItem, Entity, TestAppContext, VisualTestContext};

    use super::*;

    /// Two fields in a window; the events the first one emitted.
    struct Form {
        a: Entity<TextInput>,
        b: Entity<TextInput>,
        events: Vec<TextInputEvent>,
    }

    impl Render for Form {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().flex().flex_col().w(px(300.)).child(self.a.clone()).child(self.b.clone())
        }
    }

    fn form(cx: &mut TestAppContext) -> (Entity<Form>, &mut VisualTestContext) {
        let (form, cx) = cx.add_window_view(|window, cx| {
            let a = cx.new(|cx| TextInput::new("a", "Name", cx).max_len(8).filter(name_char));
            let b = cx.new(|cx| TextInput::new("b", "Host", cx));
            cx.subscribe_in(&a, window, |f: &mut Form, _, e: &TextInputEvent, window, cx| {
                f.events.push(*e);
                match e {
                    TextInputEvent::Next => f.b.read(cx).focus(window),
                    TextInputEvent::Prev => f.a.read(cx).focus(window),
                    _ => {}
                }
            })
            .detach();
            cx.subscribe_in(&b, window, |f: &mut Form, _, e: &TextInputEvent, window, cx| {
                if *e == TextInputEvent::Prev {
                    f.a.read(cx).focus(window);
                }
            })
            .detach();
            a.read(cx).focus(window);
            Form { a, b, events: Vec::new() }
        });
        cx.run_until_parked();
        (form, cx)
    }

    fn value(form: &Entity<Form>, cx: &mut VisualTestContext, which: fn(&Form) -> &Entity<TextInput>) -> String {
        form.read_with(cx, |f, cx| which(f).read(cx).value().to_owned())
    }

    #[gpui::test]
    fn typing_backspace_and_the_filter(cx: &mut TestAppContext) {
        let (form, cx) = form(cx);
        cx.simulate_input("Work-1");
        assert_eq!(value(&form, cx, |f| &f.a), "work-1", "capitals are lower-cased");
        cx.simulate_keystrokes("backspace backspace");
        assert_eq!(value(&form, cx, |f| &f.a), "work");
        // Refused characters and the length limit.
        cx.simulate_input("_.x23456789");
        assert_eq!(value(&form, cx, |f| &f.a), "workx234");
        form.read_with(cx, |f, _| {
            assert!(f.events.iter().all(|e| *e == TextInputEvent::Changed));
            assert!(!f.events.is_empty());
        });
    }

    #[gpui::test]
    fn paste_takes_the_first_line(cx: &mut TestAppContext) {
        let (form, cx) = form(cx);
        cx.write_to_clipboard(ClipboardItem::new_string("GPU box\nsecond line".into()));
        cx.simulate_keystrokes("secondary-v");
        assert_eq!(value(&form, cx, |f| &f.a), "gpubox", "filtered, one line");
    }

    #[gpui::test]
    fn tab_moves_and_keys_go_to_the_focused_field(cx: &mut TestAppContext) {
        let (form, cx) = form(cx);
        cx.simulate_input("a");
        cx.simulate_keystrokes("tab");
        cx.simulate_input("host.lan");
        assert_eq!(value(&form, cx, |f| &f.a), "a");
        assert_eq!(value(&form, cx, |f| &f.b), "host.lan");
        cx.simulate_keystrokes("shift-tab");
        cx.simulate_input("b");
        assert_eq!(value(&form, cx, |f| &f.a), "ab");
        cx.simulate_keystrokes("enter escape");
        form.read_with(cx, |f, _| {
            let tail: Vec<_> = f.events.iter().rev().take(2).rev().copied().collect();
            assert_eq!(tail, [TextInputEvent::Submit, TextInputEvent::Cancel]);
            assert!(f.events.contains(&TextInputEvent::Next));
        });
        // Clicking a field focuses it.
        let b = cx.debug_bounds("b").unwrap();
        cx.simulate_click(b.center(), gpui::Modifiers::none());
        cx.simulate_input("x");
        assert_eq!(value(&form, cx, |f| &f.b), "host.lanx");
    }
}
