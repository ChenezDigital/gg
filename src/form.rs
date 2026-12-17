//! Forms: every question of a flow (clone, init, a profile) on one screen, built with ratatui.
//!
//! A form is a list of fields: text (with an optional default shown as a dimmed placeholder and a
//! check that runs as you type), a choice among options, a yes/no toggle, or a read-only note.
//! Tab or ↑/↓ move between fields, ←/→ or Space change a choice, Enter goes to the next field and,
//! on the button, submits; Esc or Ctrl-C cancel. An `on_change` callback sees every edit, so a
//! form can update defaults, notes and which fields are shown from the other answers.
//!
//! [`run`] draws the form inline, below whatever the terminal shows (command line, or an action
//! the dashboard runs), and replaces it with a one-line-per-answer summary when it is submitted.
//! [`run_over`] draws it as a panel over the dashboard.

use std::io::{self, Write};

use anyhow::Result;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{cursor, execute, terminal};
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use ratatui::{DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport};

use crate::ui;

const ACCENT: Color = Color::Cyan;
/// Widest a form gets; wider terminals leave the rest empty.
const MAX_WIDTH: u16 = 96;

pub type Check = Box<dyn Fn(&str) -> std::result::Result<(), String>>;

enum Kind {
    Text {
        value: String,
        /// In chars.
        cursor: usize,
        /// Used when the value is left empty; shown dimmed in its place.
        default: String,
        required: bool,
        check: Option<Check>,
    },
    Choice {
        options: Vec<String>,
        /// What each option stands for (a profile name, say); the option texts when not given.
        values: Vec<String>,
        selected: usize,
    },
    Toggle(bool),
    Note(String),
}

pub struct Field {
    key: &'static str,
    label: String,
    help: String,
    kind: Kind,
    hidden: bool,
    /// The user edited it.
    changed: bool,
    /// Focus has left it, or a submit was tried: its error shows from then on.
    visited: bool,
    error: Option<String>,
}

impl Field {
    fn new(key: &'static str, label: &str, kind: Kind) -> Self {
        Field {
            key,
            label: label.to_string(),
            help: String::new(),
            kind,
            hidden: false,
            changed: false,
            visited: false,
            error: None,
        }
    }

    pub fn text(key: &'static str, label: &str) -> Self {
        Self::new(
            key,
            label,
            Kind::Text {
                value: String::new(),
                cursor: 0,
                default: String::new(),
                required: true,
                check: None,
            },
        )
    }

    pub fn choice(key: &'static str, label: &str, options: Vec<String>, selected: usize) -> Self {
        let values = options.clone();
        Self::choice_of(key, label, options, values, selected)
    }

    /// A choice whose options stand for `values` (read back with [`Fields::chosen`]).
    pub fn choice_of(
        key: &'static str,
        label: &str,
        options: Vec<String>,
        values: Vec<String>,
        selected: usize,
    ) -> Self {
        let selected = selected.min(options.len().saturating_sub(1));
        Self::new(
            key,
            label,
            Kind::Choice {
                options,
                values,
                selected,
            },
        )
    }

    pub fn toggle(key: &'static str, label: &str, on: bool) -> Self {
        Self::new(key, label, Kind::Toggle(on))
    }

    pub fn note(key: &'static str, label: &str) -> Self {
        Self::new(key, label, Kind::Note(String::new()))
    }

    /// The text field's starting value (editable).
    pub fn value(mut self, v: &str) -> Self {
        if let Kind::Text { value, cursor, .. } = &mut self.kind {
            *value = v.to_string();
            *cursor = v.chars().count();
        }
        self
    }

    pub fn default(mut self, d: &str) -> Self {
        if let Kind::Text { default, .. } = &mut self.kind {
            *default = d.to_string();
        }
        self
    }

    pub fn optional(mut self) -> Self {
        if let Kind::Text { required, .. } = &mut self.kind {
            *required = false;
        }
        self
    }

    pub fn check(mut self, f: impl Fn(&str) -> std::result::Result<(), String> + 'static) -> Self {
        if let Kind::Text { check, .. } = &mut self.kind {
            *check = Some(Box::new(f));
        }
        self
    }

    pub fn help(mut self, h: &str) -> Self {
        self.help = h.to_string();
        self
    }

    pub fn hidden(mut self, h: bool) -> Self {
        self.hidden = h;
        self
    }

    fn focusable(&self) -> bool {
        !self.hidden && !matches!(self.kind, Kind::Note(_))
    }

    /// The answer: a text field's trimmed value, or its default when empty.
    fn effective(&self) -> String {
        match &self.kind {
            Kind::Text { value, default, .. } => {
                let v = value.trim();
                if v.is_empty() { default.trim() } else { v }.to_string()
            }
            Kind::Choice { options, selected, .. } => options.get(*selected).cloned().unwrap_or_default(),
            Kind::Toggle(on) => if *on { "yes" } else { "no" }.to_string(),
            Kind::Note(s) => s.clone(),
        }
    }

    fn validate(&mut self) {
        let v = self.effective();
        self.error = match &self.kind {
            Kind::Text { required: true, .. } if v.is_empty() => Some(format!("{} is required", self.label)),
            Kind::Text { check: Some(c), .. } if !v.is_empty() => c(&v).err(),
            _ => None,
        };
    }
}

/// A form's fields, looked up by key. Asking for a key the form doesn't have is a bug and panics.
pub struct Fields(Vec<Field>);

impl Fields {
    fn get(&self, key: &str) -> &Field {
        self.0
            .iter()
            .find(|f| f.key == key)
            .unwrap_or_else(|| panic!("form has no field '{key}'"))
    }

    fn get_mut(&mut self, key: &str) -> &mut Field {
        self.0
            .iter_mut()
            .find(|f| f.key == key)
            .unwrap_or_else(|| panic!("form has no field '{key}'"))
    }

    /// A text field's answer (its default when left empty), or a choice's option text.
    pub fn text(&self, key: &str) -> String {
        self.get(key).effective()
    }

    /// What the user typed into a text field, without its default.
    pub fn typed(&self, key: &str) -> String {
        match &self.get(key).kind {
            Kind::Text { value, .. } => value.trim().to_string(),
            _ => String::new(),
        }
    }

    pub fn choice(&self, key: &str) -> usize {
        match self.get(key).kind {
            Kind::Choice { selected, .. } => selected,
            _ => 0,
        }
    }

    /// The value the selected option stands for.
    pub fn chosen(&self, key: &str) -> String {
        match &self.get(key).kind {
            Kind::Choice { values, selected, .. } => values.get(*selected).cloned().unwrap_or_default(),
            _ => String::new(),
        }
    }

    pub fn toggle(&self, key: &str) -> bool {
        matches!(self.get(key).kind, Kind::Toggle(true))
    }

    pub fn changed(&self, key: &str) -> bool {
        self.get(key).changed
    }

    pub fn is_hidden(&self, key: &str) -> bool {
        self.get(key).hidden
    }

    pub fn set_hidden(&mut self, key: &str, hidden: bool) {
        self.get_mut(key).hidden = hidden;
    }

    pub fn set_default(&mut self, key: &str, d: &str) {
        if let Kind::Text { default, .. } = &mut self.get_mut(key).kind {
            *default = d.to_string();
        }
    }

    pub fn set_note(&mut self, key: &str, s: &str) {
        if let Kind::Note(n) = &mut self.get_mut(key).kind {
            *n = s.to_string();
        }
    }

    pub fn set_label(&mut self, key: &str, label: &str) {
        self.get_mut(key).label = label.to_string();
    }

    pub fn set_help(&mut self, key: &str, help: &str) {
        self.get_mut(key).help = help.to_string();
    }

    /// Replaces a choice's options, keeping the selection where it still exists.
    pub fn set_options(&mut self, key: &str, opts: Vec<String>) {
        if let Kind::Choice {
            options,
            values,
            selected,
        } = &mut self.get_mut(key).kind
        {
            *selected = (*selected).min(opts.len().saturating_sub(1));
            values.clone_from(&opts);
            *options = opts;
        }
    }

    pub fn select(&mut self, key: &str, i: usize) {
        if let Kind::Choice { options, selected, .. } = &mut self.get_mut(key).kind {
            *selected = i.min(options.len().saturating_sub(1));
        }
    }

    /// The answers, one line each: "✔ Label · value", as the old one-question prompts left them.
    pub fn print_summary(&self) {
        let g = ui::glyphs();
        for f in self.0.iter().filter(|f| !f.hidden && !matches!(f.kind, Kind::Note(_))) {
            let v = f.effective();
            let v = if v.is_empty() { ui::dim("(none)") } else { ui::bold(v) };
            println!(
                "{} {} {} {v}",
                console::style(g.check).green().bold(),
                f.label,
                ui::dim("·")
            );
        }
    }
}

pub type OnChange = Box<dyn FnMut(&mut Fields)>;

pub struct Form {
    title: String,
    submit: String,
    pub fields: Fields,
    /// A field index, or `fields.len()` for the submit button.
    focus: usize,
    on_change: Option<OnChange>,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Continue,
    Submit,
    Cancel,
}

impl Form {
    pub fn new(title: &str, submit: &str, fields: Vec<Field>) -> Self {
        let mut f = Form {
            title: title.to_string(),
            submit: submit.to_string(),
            fields: Fields(fields),
            focus: 0,
            on_change: None,
        };
        f.focus = f.next_focusable(0, 1, true);
        f
    }

    pub fn on_change(mut self, f: impl FnMut(&mut Fields) + 'static) -> Self {
        self.on_change = Some(Box::new(f));
        self.changed();
        // A field the callback hid may have had the focus.
        if self.focus < self.len() && !self.fields.0[self.focus].focusable() {
            self.focus = self.next_focusable(self.focus, 1, true);
        }
        self
    }

    fn len(&self) -> usize {
        self.fields.0.len()
    }

    fn changed(&mut self) {
        if let Some(cb) = self.on_change.as_mut() {
            cb(&mut self.fields);
        }
        for f in self.fields.0.iter_mut().filter(|f| f.visited) {
            f.validate();
        }
    }

    /// The first focusable position from `from` in direction `dir` (1 or -1), the button included;
    /// `inclusive` lets `from` itself count.
    fn next_focusable(&self, from: usize, dir: isize, inclusive: bool) -> usize {
        let n = self.len() as isize + 1;
        let mut i = from as isize;
        for step in 0..n {
            if step > 0 || !inclusive {
                i = (i + dir).rem_euclid(n);
            }
            if i as usize == self.len() || self.fields.0[i as usize].focusable() {
                return i as usize;
            }
        }
        self.len()
    }

    fn leave(&mut self) {
        if let Some(f) = self.fields.0.get_mut(self.focus) {
            f.visited = true;
            f.validate();
        }
    }

    fn move_focus(&mut self, dir: isize) {
        self.leave();
        self.focus = self.next_focusable(self.focus, dir, false);
    }

    /// Validates every shown field; focuses the first with an error, if any.
    fn try_submit(&mut self) -> Step {
        for f in self.fields.0.iter_mut().filter(|f| f.focusable()) {
            f.visited = true;
            f.validate();
        }
        match self.fields.0.iter().position(|f| f.focusable() && f.error.is_some()) {
            Some(i) => {
                self.focus = i;
                Step::Continue
            }
            None => Step::Submit,
        }
    }

    fn key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Char('c') if ctrl => return Step::Cancel,
            KeyCode::Esc => return Step::Cancel,
            KeyCode::Tab | KeyCode::Down => {
                self.move_focus(1);
                return Step::Continue;
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.move_focus(-1);
                return Step::Continue;
            }
            KeyCode::Enter if self.focus == self.len() => return self.try_submit(),
            KeyCode::Enter => {
                self.move_focus(1);
                return Step::Continue;
            }
            _ => {}
        }
        let Some(field) = self.fields.0.get_mut(self.focus) else {
            return Step::Continue;
        };
        if edit(&mut field.kind, k) {
            field.changed = true;
            self.changed();
        }
        Step::Continue
    }

    /// Rows of the form's box as it is now (shown fields only).
    fn height(&self) -> u16 {
        let shown = self.fields.0.iter().filter(|f| !f.hidden).count() as u16;
        // Borders, a blank line, the button, the message line.
        shown + 5
    }

    /// Rows the form can ever need: with every field shown.
    fn max_height(&self) -> u16 {
        self.len() as u16 + 5
    }

    fn render(&self, f: &mut Frame, area: Rect) {
        let g = ui::glyphs();
        let hints = Line::from(vec![
            " tab ".black().on_dark_gray(),
            " next  ".dark_gray(),
            " ←→ ".black().on_dark_gray(),
            " change  ".dark_gray(),
            format!(" {} ", g.enter).black().on_dark_gray(),
            " ok  ".dark_gray(),
            " esc ".black().on_dark_gray(),
            " cancel ".dark_gray(),
        ]);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(ACCENT))
            .title(Line::from(format!(" {} ", self.title)).style(Style::new().fg(ACCENT).bold()))
            .title_bottom(hints)
            .padding(Padding::horizontal(1));
        let inner = block.inner(area);
        f.render_widget(Clear, area);
        f.render_widget(block, area);

        let shown: Vec<(usize, &Field)> = self.fields.0.iter().enumerate().filter(|(_, f)| !f.hidden).collect();
        let label_w = shown.iter().map(|(_, f)| f.label.chars().count()).max().unwrap_or(0) + 2;
        let mut rows = Vec::new();
        let mut cursor = None;
        for (row, (i, field)) in shown.iter().enumerate() {
            let focused = *i == self.focus;
            let pointer = if focused {
                format!("{} ", g.pointer)
            } else {
                "  ".into()
            };
            let mut label_style = Style::new();
            if field.error.is_some() {
                label_style = label_style.fg(Color::LightRed);
            } else if focused {
                label_style = label_style.fg(ACCENT);
            }
            if focused {
                label_style = label_style.add_modifier(Modifier::BOLD);
            }
            if matches!(field.kind, Kind::Note(_)) {
                label_style = label_style.fg(Color::DarkGray);
            }
            let label = format!("{:<label_w$}", field.label);
            let value_x = inner.x + 2 + label_w as u16;
            let value_w = inner.width.saturating_sub(2 + label_w as u16) as usize;
            let mut spans = vec![
                Span::styled(pointer, Style::new().fg(ACCENT).bold()),
                Span::styled(label, label_style),
            ];
            let (value_spans, cur) = value_spans(field, focused, value_w);
            spans.extend(value_spans);
            if let Some(c) = cur {
                cursor = Some(Position::new(value_x + c as u16, inner.y + row as u16));
            }
            rows.push(Line::from(spans));
        }
        rows.push(Line::default());
        let button = format!(" {} ", self.submit);
        rows.push(Line::from(vec![
            "  ".into(),
            if self.focus == self.len() {
                button.black().on_cyan().bold()
            } else {
                Span::styled(
                    button,
                    Style::new()
                        .fg(ACCENT)
                        .add_modifier(Modifier::BOLD | Modifier::REVERSED | Modifier::DIM),
                )
            },
        ]));
        rows.push(self.message_line());
        f.render_widget(Paragraph::new(rows), inner);
        if let Some(p) = cursor {
            f.set_cursor_position(p);
        }
    }

    /// The focused field's error, else its help.
    fn message_line(&self) -> Line<'static> {
        let Some(field) = self.fields.0.get(self.focus) else {
            return Line::from(format!("  {} submits", ui::glyphs().enter).dark_gray());
        };
        match &field.error {
            Some(e) => Line::from(format!("{} {e}", ui::glyphs().cross).light_red()),
            None => Line::from(field.help.clone().dark_gray().italic()),
        }
    }
}

/// Applies a key to a field's value. Returns whether the value changed.
fn edit(kind: &mut Kind, k: KeyEvent) -> bool {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let alt = k.modifiers.contains(KeyModifiers::ALT);
    match kind {
        Kind::Text { value, cursor, .. } => {
            let len = value.chars().count();
            let byte = |s: &str, i: usize| s.char_indices().nth(i).map_or(s.len(), |(b, _)| b);
            match k.code {
                KeyCode::Char('u') if ctrl => {
                    let changed = !value.is_empty();
                    value.clear();
                    *cursor = 0;
                    return changed;
                }
                KeyCode::Char('a') if ctrl => *cursor = 0,
                KeyCode::Char('e') if ctrl => *cursor = len,
                KeyCode::Char(c) if !ctrl && !alt => {
                    let at = byte(value, *cursor);
                    value.insert(at, c);
                    *cursor += 1;
                    return true;
                }
                KeyCode::Backspace if *cursor > 0 => {
                    let at = byte(value, *cursor - 1);
                    value.remove(at);
                    *cursor -= 1;
                    return true;
                }
                KeyCode::Delete if *cursor < len => {
                    let at = byte(value, *cursor);
                    value.remove(at);
                    return true;
                }
                KeyCode::Left => *cursor = cursor.saturating_sub(1),
                KeyCode::Right => *cursor = (*cursor + 1).min(len),
                KeyCode::Home => *cursor = 0,
                KeyCode::End => *cursor = len,
                _ => {}
            }
            false
        }
        Kind::Choice { options, selected, .. } => {
            let n = options.len();
            if n < 2 {
                return false;
            }
            let before = *selected;
            match k.code {
                KeyCode::Left => *selected = (*selected + n - 1) % n,
                KeyCode::Right | KeyCode::Char(' ') => *selected = (*selected + 1) % n,
                KeyCode::Home => *selected = 0,
                KeyCode::End => *selected = n - 1,
                _ => {}
            }
            *selected != before
        }
        Kind::Toggle(on) => {
            let before = *on;
            match k.code {
                KeyCode::Left | KeyCode::Right | KeyCode::Char(' ') => *on = !*on,
                KeyCode::Char('y' | 'Y') => *on = true,
                KeyCode::Char('n' | 'N') => *on = false,
                _ => {}
            }
            *on != before
        }
        Kind::Note(_) => false,
    }
}

/// A field's value as spans fitting `width` cells, and the cursor's column in them when focused.
fn value_spans(field: &Field, focused: bool, width: usize) -> (Vec<Span<'static>>, Option<usize>) {
    match &field.kind {
        Kind::Text {
            value, cursor, default, ..
        } => {
            if value.is_empty() {
                let shown: String = default.chars().take(width.saturating_sub(1)).collect();
                return (vec![shown.dark_gray()], focused.then_some(0));
            }
            // Scroll so the cursor stays in view.
            let chars: Vec<char> = value.chars().collect();
            let room = width.saturating_sub(1).max(1);
            let start = cursor.saturating_sub(room - 1).min(chars.len());
            let shown: String = chars[start..].iter().take(room).collect();
            (vec![Span::raw(shown)], focused.then_some(cursor - start))
        }
        Kind::Choice { options, selected, .. } => (choice_spans(options, *selected, focused, width), None),
        Kind::Toggle(on) => (
            choice_spans(&["Yes".into(), "No".into()], usize::from(!*on), focused, width),
            None,
        ),
        Kind::Note(s) => (vec![s.clone().dark_gray()], None),
    }
}

/// All options in a row ("● SSH  ○ HTTPS") when they fit, else the selected one between arrows.
fn choice_spans(options: &[String], selected: usize, focused: bool, width: usize) -> Vec<Span<'static>> {
    let on = if focused {
        Style::new().fg(ACCENT).bold()
    } else {
        Style::new().bold()
    };
    let inline_w: usize = options.iter().map(|o| o.chars().count() + 4).sum();
    if inline_w <= width {
        let mut spans = Vec::new();
        for (i, o) in options.iter().enumerate() {
            if i == selected {
                spans.push(Span::styled(format!("● {o}"), on));
            } else {
                spans.push(format!("○ {o}").dark_gray());
            }
            spans.push("  ".into());
        }
        return spans;
    }
    let count = format!("  {}/{}", selected + 1, options.len());
    let room = width.saturating_sub(count.chars().count() + 4);
    let text: String = options
        .get(selected)
        .map(|o| o.chars().take(room).collect())
        .unwrap_or_default();
    vec![
        if focused { "‹ ".fg(ACCENT) } else { "‹ ".dark_gray() },
        Span::styled(text, on),
        if focused { " ›".fg(ACCENT) } else { " ›".dark_gray() },
        count.dark_gray(),
    ]
}

/// Keeps the terminal usable whatever happens: raw mode off, cursor visible.
struct RawGuard;

impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
        let _ = execute!(io::stdout(), cursor::Show);
    }
}

fn event_loop<B: Backend>(t: &mut Terminal<B>, form: &mut Form, draw: impl Fn(&mut Frame, &Form)) -> Result<Step>
where
    B::Error: std::error::Error + Send + Sync + 'static,
{
    loop {
        t.draw(|f| draw(f, form))?;
        if let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
        {
            match form.key(k) {
                Step::Continue => {}
                done => return Ok(done),
            }
        }
    }
}

/// Shows the form below the current output and waits for it. `None`: cancelled (Esc or Ctrl-C).
/// On submit the form gives way to a summary of the answers.
pub fn run(mut form: Form) -> Result<Option<Fields>> {
    let height = form.max_height();
    terminal::enable_raw_mode()?;
    let _guard = RawGuard;
    let mut t = Terminal::with_options(
        CrosstermBackend::new(io::stdout()),
        TerminalOptions {
            viewport: Viewport::Inline(height),
        },
    )?;
    let step = event_loop(&mut t, &mut form, |f, form| {
        let area = f.area();
        let area = Rect {
            width: area.width.min(MAX_WIDTH),
            height: form.height().min(area.height),
            ..area
        };
        form.render(f, area);
    })?;
    // Clear the form and continue from where it started.
    let top = t.get_frame().area().y;
    t.clear()?;
    t.set_cursor_position(Position::new(0, top))?;
    drop(t);
    drop(_guard);
    io::stdout().flush()?;
    Ok(match step {
        Step::Submit => {
            form.fields.print_summary();
            Some(form.fields)
        }
        _ => None,
    })
}

/// Shows the form as a panel over the dashboard (`background` draws it) and waits for it.
pub fn run_over(t: &mut DefaultTerminal, mut form: Form, background: impl Fn(&mut Frame)) -> Result<Option<Fields>> {
    let step = event_loop(t, &mut form, |f, form| {
        background(f);
        let area = f.area();
        let w = area.width.saturating_sub(4).min(MAX_WIDTH);
        let h = form.height().min(area.height);
        let [_, mid, _] =
            Layout::vertical([Constraint::Fill(1), Constraint::Length(h), Constraint::Fill(2)]).areas(area);
        let rect = mid.centered_horizontally(Constraint::Length(w));
        form.render(f, rect);
    })?;
    Ok((step == Step::Submit).then_some(form.fields))
}

/// The form as it would look `width` cells wide, one string per row (for tests).
#[cfg(test)]
pub(crate) fn snapshot(form: &Form, width: u16) -> Vec<String> {
    let mut t = Terminal::new(ratatui::backend::TestBackend::new(width, form.height())).unwrap();
    t.draw(|f| form.render(f, f.area())).unwrap();
    let buf = t.backend().buffer();
    (0..buf.area.height)
        .map(|y| {
            (0..buf.area.width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn typed(form: &mut Form, s: &str) {
        for c in s.chars() {
            form.key(key(KeyCode::Char(c)));
        }
    }

    fn sample() -> Form {
        Form::new(
            "Test",
            "Go",
            vec![
                Field::text("name", "Name").check(|v| {
                    if v.contains(' ') {
                        Err("no spaces".into())
                    } else {
                        Ok(())
                    }
                }),
                Field::text("dir", "Directory").optional().default("fallback"),
                Field::choice("conn", "Connection", vec!["SSH".into(), "HTTPS".into()], 0),
                Field::toggle("create", "Create", false),
                Field::choice("vis", "Visibility", vec!["Private".into(), "Public".into()], 0),
                Field::note("url", "URL"),
            ],
        )
        .on_change(|f| {
            let hide = !f.toggle("create");
            f.set_hidden("vis", hide);
            let url = format!("{}://{}", f.text("conn"), f.text("name"));
            f.set_note("url", &url);
        })
    }

    #[test]
    fn editing_and_defaults() {
        let mut f = sample();
        typed(&mut f, "repo");
        f.key(key(KeyCode::Left));
        f.key(key(KeyCode::Backspace));
        typed(&mut f, "X");
        assert_eq!(f.fields.text("name"), "reXo");
        assert_eq!(f.fields.text("dir"), "fallback");
        f.key(key(KeyCode::Tab));
        typed(&mut f, "  mine ");
        assert_eq!(f.fields.text("dir"), "mine");
        assert_eq!(f.fields.text("url"), "SSH://reXo");
        f.key(key(KeyCode::Tab));
        f.key(key(KeyCode::Right));
        assert_eq!(f.fields.choice("conn"), 1);
        assert_eq!(f.fields.text("url"), "HTTPS://reXo");
    }

    #[test]
    fn hidden_fields_are_skipped_and_shown_on_change() {
        let mut f = sample();
        assert!(f.fields.is_hidden("vis"));
        for _ in 0..3 {
            f.key(key(KeyCode::Tab));
        }
        assert_eq!(f.fields.0[f.focus].key, "create");
        f.key(key(KeyCode::Tab));
        assert_eq!(f.focus, f.len(), "skips the hidden field and the note, to the button");
        f.key(key(KeyCode::BackTab));
        f.key(key(KeyCode::Char('y')));
        assert!(!f.fields.is_hidden("vis"));
        f.key(key(KeyCode::Tab));
        assert_eq!(f.fields.0[f.focus].key, "vis");
    }

    #[test]
    fn submit_validates_and_focuses_the_first_error() {
        let mut f = sample();
        f.focus = f.len();
        assert_eq!(f.key(key(KeyCode::Enter)), Step::Continue);
        assert_eq!(f.focus, 0);
        assert_eq!(f.fields.0[0].error.as_deref(), Some("Name is required"));
        typed(&mut f, "a b");
        assert_eq!(
            f.fields.0[0].error.as_deref(),
            Some("no spaces"),
            "checked as you type once visited"
        );
        f.key(key(KeyCode::Backspace));
        f.key(key(KeyCode::Backspace));
        assert!(f.fields.0[0].error.is_none());
        f.focus = f.len();
        assert_eq!(f.key(key(KeyCode::Enter)), Step::Submit);
        assert_eq!(f.key(key(KeyCode::Esc)), Step::Cancel);
    }

    #[test]
    fn renders() {
        let mut f = sample();
        typed(&mut f, "repo");
        let mut t = Terminal::new(TestBackend::new(60, f.max_height())).unwrap();
        t.draw(|fr| f.render(fr, fr.area())).unwrap();
        let text: String = t.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("Test"));
        assert!(text.contains("repo"));
        assert!(text.contains("● SSH"));
        assert!(text.contains("SSH://repo"));
        assert!(!text.contains("Visibility"));
    }
}
