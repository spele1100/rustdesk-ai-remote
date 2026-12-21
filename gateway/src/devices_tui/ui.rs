//! The terminal UI: the list of devices, the add / edit form, the delete confirmation.
//!
//! [`App`] holds the state and turns keys into actions (unit-tested without a terminal, against
//! a store in a temp directory); [`view`] draws it. The password is only ever drawn as `*`
//! (while it is typed) or as a fixed marker (in the list).

use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Clear, Paragraph, Row, Table, Wrap};
use crate::devices::{Device, Store};

use super::form::{FIELDS, Form, Mode};

/// What the list shows in place of a password. Never anything derived from the password.
pub const PASSWORD_MARKER: &str = "••••••";

/// Key hints of each screen (the last line).
pub const LIST_HINTS: &str = "↑/↓ or j/k move · a add · e edit · d delete · q or Esc quit";
pub const FORM_HINTS: &str = "Tab/↑/↓ next field · type to edit · Backspace erase · Ctrl+U clear field · Enter save · Esc cancel without saving";
pub const CONFIRM_HINTS: &str = "y delete · any other key cancels";

/// Width of the label column of the form (the longest label plus a space).
const LABEL_WIDTH: u16 = 11;
/// Modifier keys that stop a key from being an editing key (Shift alone does not: it is how an
/// uppercase letter arrives).
fn combos() -> KeyModifiers {
    KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META
}

/// What the program should do after a key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Draw again.
    Continue,
    /// Leave the TUI normally (exit code 0).
    Quit,
}

/// The screen shown. No `Debug`: it would print a form's password.
pub enum Screen {
    List,
    Form(Form),
    /// `d` was pressed on the device of that name; `y` deletes it.
    Confirm(String),
}

/// The state of the TUI.
pub struct App {
    pub devices: Vec<Device>,
    pub selected: usize,
    pub screen: Screen,
    /// A line under the list: `(text, is_error)`.
    pub message: Option<(String, bool)>,
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

impl App {
    /// A fresh app; call [`App::load`] before the first draw.
    pub fn new() -> Self {
        App { devices: Vec::new(), selected: 0, screen: Screen::List, message: None }
    }

    /// Read the devices from the store. A failure is shown, not fatal (the store may become
    /// usable again, and `q` always works).
    pub fn load(&mut self, store: &Store) -> Result<(), String> {
        match store.list() {
            Ok(devices) => {
                self.devices = devices;
                self.selected = self.selected.min(self.devices.len().saturating_sub(1));
                Ok(())
            }
            Err(e) => {
                self.devices.clear();
                self.selected = 0;
                let msg = e.message().to_string();
                self.message = Some((msg.clone(), true));
                Err(msg)
            }
        }
    }

    /// Select the device of that name (after add / edit, so the changed row is visible).
    pub fn select_name(&mut self, name: &str) {
        if let Some(i) = self.devices.iter().position(|d| d.name == name) {
            self.selected = i;
        }
    }

    /// The device under the cursor.
    pub fn selected_device(&self) -> Option<&Device> {
        self.devices.get(self.selected)
    }

    fn move_by(&mut self, dy: i64) {
        let n = self.devices.len() as i64;
        if n > 0 {
            self.selected = (self.selected as i64 + dy).clamp(0, n - 1) as usize;
        }
    }

    /// A key press without Ctrl / Alt / Super: the plain character keys (`a`, `e`, `j`, `y`) act
    /// only on these, so `Ctrl+a` or a dead-key sequence cannot add or delete a device.
    fn is_plain(key: &KeyEvent) -> bool {
        matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) && !key.modifiers.intersects(combos())
    }

    /// Turn one key into an action. Store errors become a message on the screen; nothing panics.
    pub fn handle_key(&mut self, key: KeyEvent, store: &Store) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Continue;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Quit;
        }
        // The form and the confirmation own a part of the screen, so they are taken out first
        // and put back (as a form still open, or as the list) by the free functions below.
        match std::mem::replace(&mut self.screen, Screen::List) {
            Screen::List => self.key_list(key),
            Screen::Form(form) => form_key(self, form, key, store),
            Screen::Confirm(name) => confirm_key(self, &name, key, store),
        }
    }

    fn key_list(&mut self, key: KeyEvent) -> Outcome {
        if !Self::is_plain(&key) {
            return Outcome::Continue;
        }
        if matches!(key.code, KeyCode::Char('q') | KeyCode::Esc) {
            return Outcome::Quit;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::Home | KeyCode::PageUp => self.selected = 0,
            KeyCode::End | KeyCode::PageDown => self.selected = self.devices.len().saturating_sub(1),
            KeyCode::Char('a') => self.open_form(Form::new_add()),
            KeyCode::Char('e') => {
                if let Some(d) = self.selected_device().cloned() {
                    self.open_form(Form::new_edit(&d));
                }
            }
            KeyCode::Char('d') => {
                let name = self.selected_device().map(|d| d.name.clone());
                if let Some(name) = name {
                    self.message = None;
                    self.screen = Screen::Confirm(name);
                }
            }
            _ => {}
        }
        Outcome::Continue
    }

    /// Show a form: add or edit. The last message goes away with it.
    fn open_form(&mut self, form: Form) {
        self.message = None;
        self.screen = Screen::Form(form);
    }

    fn hint(&self) -> &'static str {
        match &self.screen {
            Screen::List => LIST_HINTS,
            Screen::Form(_) => FORM_HINTS,
            Screen::Confirm(_) => CONFIRM_HINTS,
        }
    }
}

fn form_key(app: &mut App, mut form: Form, key: KeyEvent, store: &Store) -> Outcome {
    // Whether the form is still open after this key.
    let mut open = true;
    if key.code == KeyCode::Char('u') && key.modifiers.contains(KeyModifiers::CONTROL) {
        form.clear_focused();
    } else if !key.modifiers.intersects(combos()) {
        match key.code {
            // Cancelled: nothing is written; the typed password is dropped with the form.
            KeyCode::Esc => open = false,
            KeyCode::Enter => match form.save(store) {
                Ok(name) => {
                    let verb = if form.mode() == Mode::Add { "added" } else { "saved" };
                    open = false;
                    app.message = Some((format!("{verb} device '{name}'"), false));
                    if let Err(msg) = app.load(store) {
                        app.message = Some((msg, true));
                    }
                    app.select_name(&name);
                }
                Err(msg) => form.error = Some(msg),
            },
            KeyCode::Tab | KeyCode::Down => form.focus_next(),
            KeyCode::BackTab | KeyCode::Up => form.focus_prev(),
            KeyCode::Backspace => form.backspace(),
            KeyCode::Char(c) => form.push_char(c),
            _ => {}
        }
    }
    // Still open (just typing, or an error to be read): back onto the screen.
    app.screen = if open { Screen::Form(form) } else { Screen::List };
    Outcome::Continue
}

fn confirm_key(app: &mut App, name: &str, key: KeyEvent, store: &Store) -> Outcome {
    if !App::is_plain(&key) {
        // Not a key press the prompt answers: the prompt stays.
        app.screen = Screen::Confirm(name.to_string());
        return Outcome::Continue;
    }
    if key.code == KeyCode::Char('y') {
        app.message = Some(match store.delete(name) {
            Ok(()) => (format!("removed device '{name}'"), false),
            Err(e) => (e.message().to_string(), true),
        });
    }
    app.screen = Screen::List;
    if let Err(msg) = app.load(store) {
        app.message = Some((msg, true));
    }
    Outcome::Continue
}


/// The line under the list: the last message, or (until there is one) the store in use.
fn status_line(app: &App, db_path: &Path) -> Line<'static> {
    let (text, style) = match &app.message {
        Some((text, true)) => (text.clone(), Style::new().red()),
        Some((text, false)) => (text.clone(), Style::new().green()),
        None => (format!("store: {}", db_path.display()), Style::new().dark_gray()),
    };
    Line::styled(text, style)
}

/// The list's server column: `public` for a device that uses RustDesk's public server.
pub const PUBLIC_SERVER_LABEL: &str = "public";

fn server_cell(server: &str) -> String {
    if server.is_empty() { PUBLIC_SERVER_LABEL.to_string() } else { server.to_string() }
}

fn device_row(d: &Device, selected: bool) -> Row<'static> {
    let key = if d.key.is_empty() { "—".to_string() } else { d.key.clone() };
    // The marker keeps the name readable when the row is highlighted.
    let name = if selected { format!("▶ {}", d.name) } else { d.name.clone() };
    let cells = vec![
        Cell::from(name),
        Cell::from(d.target_id.clone()),
        Cell::from(server_cell(&d.server)),
        Cell::from(key),
        // `Device` has no password field: this marker is all there is to show.
        Cell::from(PASSWORD_MARKER),
        Cell::from(d.created_at.clone()),
        Cell::from(d.updated_at.clone()),
    ];
    let style = if selected { Style::new().bg(Color::DarkGray).add_modifier(Modifier::BOLD) } else { Style::new() };
    Row::new(cells).style(style)
}

fn view_list(app: &App, frame: &mut Frame, area: Rect) {
    let mut rows: Vec<Row> = app.devices.iter().enumerate().map(|(i, d)| device_row(d, i == app.selected)).collect();
    if rows.is_empty() {
        rows.push(Row::new([Cell::from(Span::styled("no devices yet: press a to add one", Style::new().fg(Color::DarkGray)))])
            .style(Style::new().fg(Color::DarkGray)));
    }
    let widths = [
        Constraint::Min(14),
        Constraint::Length(14),
        Constraint::Min(22),
        Constraint::Length(8),
        Constraint::Length(8),
        Constraint::Length(23),
        Constraint::Length(23),
    ];
    let table = Table::new(rows, widths)
        .header(Row::new(["name", "target ID", "server", "key", "password", "created", "updated"]).style(Style::new().add_modifier(Modifier::BOLD)))
        .column_spacing(2)
        .block(Block::default().borders(Borders::ALL).title(" rd-mcp devices "));
    frame.render_widget(table, area);
}

/// A centred popup of `w` x `h`, never wider or taller than the screen.
fn popup(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    let band = Layout::vertical([Constraint::Min(0), Constraint::Length(h), Constraint::Min(0)]).split(area);
    Layout::horizontal([Constraint::Min(0), Constraint::Length(w), Constraint::Min(0)]).split(band[1])[1]
}

fn view_confirm(frame: &mut Frame, area: Rect, name: &str) {
    let area = popup(area, 72, 5);
    let text = vec![
        Line::from(""),
        Line::from(format!("Delete device '{name}' and its stored password?").yellow()),
        Line::from("This cannot be undone."),
    ];
    let block = Block::default().borders(Borders::ALL).border_style(Style::new().fg(Color::Yellow)).title(" delete ");
    frame.render_widget(Clear, area);
    frame.render_widget(Paragraph::new(text).block(block), area);
}

fn view_form(frame: &mut Frame, area: Rect, form: &Form) {
    let area = popup(area, 84, 13);
    let title = if form.mode() == Mode::Add { " add a device " } else { " edit a device " };
    let block = Block::default().borders(Borders::ALL).border_style(Style::new().fg(Color::Cyan)).title(title);
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    let n = FIELDS.len() as u16;
    let cols = Layout::vertical([Constraint::Length(n), Constraint::Length(2), Constraint::Length(1), Constraint::Length(1)]).split(inner);
    let lines = Layout::vertical(vec![Constraint::Length(1); FIELDS.len()]).split(cols[0]);
    for (i, field) in FIELDS.iter().enumerate() {
        let parts = Layout::horizontal([Constraint::Length(LABEL_WIDTH), Constraint::Min(1)]).split(lines[i]);
        let editable = form.is_editable(*field);
        let focused = form.focus == i && editable;
        let label = format!("{:>width$} ", field.label(), width = LABEL_WIDTH as usize - 1);
        let label = if editable { Span::from(label) } else { Span::styled(label, Style::new().fg(Color::DarkGray)) };
        frame.render_widget(Paragraph::new(Line::from(label)), parts[0]);
        let mut spans = vec![Span::from(form.display(*field))];
        if focused {
            // The cursor: a reversed blank after the text (after the `*`s for the password).
            spans.push(Span::styled(" ", Style::new().bg(Color::Gray).fg(Color::Black)));
        }
        let style = match (focused, editable) {
            (true, _) => Style::new().bg(Color::DarkGray),
            (false, false) => Style::new().fg(Color::DarkGray),
            (false, true) => Style::new(),
        };
        frame.render_widget(Paragraph::new(Line::from(spans)).style(style), parts[1]);
    }
    // What the focused field means; wraps onto the second line when long.
    frame.render_widget(Paragraph::new(form.focused().hint(form.mode())).wrap(Wrap { trim: false }).dim(), cols[1]);
    match &form.error {
        Some(text) => frame.render_widget(Paragraph::new(text.as_str().red()).wrap(Wrap { trim: false }), cols[2]),
        None => frame.render_widget(Paragraph::new(""), cols[2]),
    }
    let note = if form.mode() == Mode::Edit && form.password.is_empty() { "password: empty = the current password is kept" } else { "password: hidden while you type; never shown afterwards" };
    frame.render_widget(Paragraph::new(note.dim()), cols[3]);
}

/// Draw the whole screen.
pub fn view(app: &App, frame: &mut Frame, db_path: &Path) {
    let area = frame.area();
    let parts = Layout::vertical([Constraint::Min(1), Constraint::Length(1), Constraint::Length(1)]).split(area);
    view_list(app, frame, parts[0]);
    frame.render_widget(Paragraph::new(status_line(app, db_path)), parts[1]);
    frame.render_widget(Paragraph::new(app.hint()).dim(), parts[2]);
    match &app.screen {
        Screen::List => {}
        Screen::Confirm(name) => view_confirm(frame, area, name),
        Screen::Form(form) => view_form(frame, area, form),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    use super::super::form::Field;
    use crate::devices::DeviceInput;

    const PW: &str = "test-pw-1";
    const DB: &str = "/tmp/rd-mcp-devices-test/devices.db";

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("devices.db"), &dir.path().join("devices.key")).unwrap();
        (dir, store)
    }

    fn press(app: &mut App, store: &Store, code: KeyCode) -> Outcome {
        app.handle_key(KeyEvent::new(code, KeyModifiers::empty()), store)
    }

    fn ctrl_u(app: &mut App, store: &Store) {
        press_with(app, store, KeyCode::Char('u'), KeyModifiers::CONTROL);
    }

    fn press_with(app: &mut App, store: &Store, code: KeyCode, modifiers: KeyModifiers) -> Outcome {
        app.handle_key(KeyEvent::new(code, modifiers), store)
    }

    fn type_text(app: &mut App, store: &Store, text: &str) {
        for c in text.chars() {
            let modifiers = if c.is_uppercase() { KeyModifiers::SHIFT } else { KeyModifiers::empty() };
            press_with(app, store, KeyCode::Char(c), modifiers);
        }
    }

    fn tab(app: &mut App, store: &Store) {
        press(app, store, KeyCode::Tab);
    }

    /// Press `a` and fill the form; the cursor ends in the password field.
    fn fill_add_form(app: &mut App, store: &Store, name: &str, id: &str, server: &str, key: &str) {
        press(app, store, KeyCode::Char('a'));
        type_text(app, store, name);
        tab(app, store);
        type_text(app, store, id);
        tab(app, store);
        type_text(app, store, server);
        tab(app, store);
        type_text(app, store, key);
        tab(app, store);
    }

    /// The screen as one string per row.
    fn screen(app: &App) -> Vec<String> {
        let (w, h) = (120, 24);
        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
        terminal.draw(|f| view(app, f, Path::new(DB))).unwrap();
        let buf = terminal.backend().buffer();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>()).collect()
    }

    fn text(app: &App) -> String {
        screen(app).join("\n")
    }

    /// `a` → fill → `Enter`: the same keys the PTY smoke test sends.
    fn add_by_keys(store: &Store, name: &str, id: &str, server: &str, key: &str, password: &str) -> App {
        let mut app = App::new();
        app.load(store).unwrap();
        fill_add_form(&mut app, store, name, id, server, key);
        type_text(&mut app, store, password);
        press(&mut app, store, KeyCode::Enter);
        app
    }

    fn seeded() -> (tempfile::TempDir, Store, App) {
        let (dir, store) = temp_store();
        store.insert("office-pc", &DeviceInput { target_id: "123456789".into(), server: "rd.example.com:21116".into(), key: "k1".into() }, PW).unwrap();
        store.insert("home-pc", &DeviceInput { target_id: "987654321".into(), server: "home.example.net:21116".into(), key: String::new() }, "test-pw-2").unwrap();
        let mut app = App::new();
        app.load(&store).unwrap();
        (dir, store, app)
    }

    #[test]
    fn list_shows_name_target_id_server_timestamps_and_never_the_password() {
        let (_dir, _store, app) = seeded();
        let rows = screen(&app);
        let text = rows.join("\n");
        for want in ["name", "target ID", "server", "created", "updated", "office-pc", "home-pc", "123456789", "987654321", "rd.example.com:21116", "home.example.net:21116"] {
            assert!(text.contains(want), "the list should show {want:?}:\n{text}");
        }
        // Both rows are there, each with the marker in its place and a timestamp.
        for name in ["office-pc", "home-pc"] {
            let row = rows.iter().find(|r| r.contains(name)).unwrap_or_else(|| panic!("{name} not in the list:\n{text}"));
            assert!(row.contains(PASSWORD_MARKER), "{name}: {row}");
            assert!(row.contains("20"), "timestamp: {row}");
        }
        assert!(!text.contains(PW));
        assert!(!text.contains("test-pw-2"));
        // The first row (by name) is the one under the cursor.
        assert!(rows.iter().any(|r| r.contains("▶ home-pc")));
        assert!(!rows.iter().any(|r| r.contains("▶ office-pc")));
    }

    #[test]
    fn an_empty_server_is_shown_as_public() {
        let (_dir, store) = temp_store();
        store.insert("laptop", &DeviceInput { target_id: "555001234".into(), server: String::new(), key: String::new() }, PW).unwrap();
        // Typed by keys with the server field left empty; then a bare host.
        let app = add_by_keys(&store, "desktop", "555001235", "", "", "test-pw-2");
        assert_eq!(store.get("desktop").unwrap().server, "");
        let row = screen(&app).into_iter().find(|r| r.contains("desktop")).unwrap();
        assert!(row.contains("public"), "{row}");
        let app = add_by_keys(&store, "nas", "555001236", "nas.example", "", "test-pw-3");
        assert_eq!(store.get("nas").unwrap().server, "nas.example:21116");
        let t = text(&app);
        assert!(t.contains("nas.example:21116"), "{t}");
        // The hint says the field is optional.
        let mut app = App::new();
        app.load(&store).unwrap();
        press(&mut app, &store, KeyCode::Char('a'));
        tab(&mut app, &store);
        tab(&mut app, &store);
        assert!(text(&app).contains("empty = RustDesk public server"), "{}", text(&app));
        // A server with a colon and nothing after it is still refused.
        let mut app = App::new();
        app.load(&store).unwrap();
        fill_add_form(&mut app, &store, "bad", "555001237", "host:", "");
        type_text(&mut app, &store, PW);
        press(&mut app, &store, KeyCode::Enter);
        assert!(text(&app).contains("the server is not valid"), "{}", text(&app));
        assert!(store.get("bad").is_err());
    }

    #[test]
    fn footer_hints_present_on_every_screen() {
        let (_dir, store, mut app) = seeded();
        let t = text(&app);
        assert!(t.contains(LIST_HINTS), "{t}");
        assert!(t.contains(DB), "the store in use is shown: {t}");
        press(&mut app, &store, KeyCode::Char('a'));
        let t = text(&app);
        assert!(t.contains(FORM_HINTS), "{t}");
        press(&mut app, &store, KeyCode::Esc);
        press(&mut app, &store, KeyCode::Char('d'));
        let t = text(&app);
        assert!(t.contains(CONFIRM_HINTS), "{t}");
        assert!(t.contains("Delete device 'home-pc'"), "{t}");
    }

    #[test]
    fn password_field_is_masked() {
        let (_dir, store) = temp_store();
        let mut app = App::new();
        app.load(&store).unwrap();
        fill_add_form(&mut app, &store, "pc", "123456789", "rd.example.com:21116", "k1");
        type_text(&mut app, &store, PW);
        let Screen::Form(form) = &app.screen else { panic!("not in the form") };
        assert_eq!(form.password, PW);
        assert_eq!(form.display(Field::Password), "*********");
        let rows = screen(&app);
        let t = rows.join("\n");
        // (The header row has the same label; it is the one that also says "created".)
        let row = rows.iter().find(|r| r.contains("password ") && !r.contains("created")).unwrap_or_else(|| panic!("password field not drawn:\n{t}"));
        assert!(row.contains("*********"), "{row}");
        assert!(!row.contains(PW), "{row}");
        assert!(!t.contains(PW), "the typed password is nowhere on the screen");
        // The other fields are shown as typed.
        assert!(t.contains("rd.example.com:21116") && t.contains("123456789") && t.contains("pc"));
    }

    #[test]
    fn edit_starts_with_an_empty_password_and_says_how_to_keep_it() {
        let (_dir, store, mut app) = seeded();
        press(&mut app, &store, KeyCode::Char('j'));
        press(&mut app, &store, KeyCode::Char('e'));
        let Screen::Form(form) = &app.screen else { panic!("not in the form") };
        assert_eq!(form.mode(), Mode::Edit);
        assert!(form.password.is_empty());
        assert_eq!(form.focused(), Field::TargetId);
        assert_eq!((form.name.as_str(), form.target_id.as_str()), ("office-pc", "123456789"));
        let Screen::Form(form) = &mut app.screen else { unreachable!() };
        for _ in 0..3 {
            form.focus_next();
        }
        let t = text(&app);
        assert!(t.contains("leave empty to keep the current password"), "{t}");
        assert!(t.contains("current password is kept"), "{t}");
        assert!(!t.contains(PW));
    }

    #[test]
    fn add_by_keys_writes_through_the_store_and_shows_the_row() {
        let (_dir, store) = temp_store();
        // An empty store says so.
        let mut empty = App::new();
        empty.load(&store).unwrap();
        let t = text(&empty);
        assert!(t.contains("no devices yet"), "{t}");
        let app = add_by_keys(&store, "laptop", "555001234", "rd.example.com:21116", "k9", PW);
        assert!(matches!(app.screen, Screen::List));
        let t = text(&app);
        assert!(t.contains("added device 'laptop'"), "{t}");
        let row = screen(&app).into_iter().find(|r| r.contains("laptop")).expect("the new row");
        assert!(row.contains("555001234") && row.contains("rd.example.com:21116") && row.contains(PASSWORD_MARKER), "{row}");
        assert!(!t.contains(PW));
        let d = store.get("laptop").unwrap();
        assert_eq!((d.target_id.as_str(), d.server.as_str(), d.key.as_str()), ("555001234", "rd.example.com:21116", "k9"));
        assert_eq!(store.password(&d).unwrap().as_str(), PW);
    }

    #[test]
    fn an_invalid_form_shows_the_error_inside_the_tui_and_saves_nothing() {
        let (_dir, store) = temp_store();
        // Empty name, empty password: the first error is the name.
        let mut app = App::new();
        app.load(&store).unwrap();
        press(&mut app, &store, KeyCode::Char('a'));
        press(&mut app, &store, KeyCode::Enter);
        let t = text(&app);
        assert!(matches!(app.screen, Screen::Form(_)), "stays in the form");
        assert!(t.contains("the name must not be empty"), "{t}");
        assert!(store.list().unwrap().is_empty());
        // Duplicate name.
        add_by_keys(&store, "laptop", "555001234", "rd.example.com:21116", "", PW);
        let mut app = App::new();
        app.load(&store).unwrap();
        fill_add_form(&mut app, &store, "laptop", "1", "h.example:21116", "");
        type_text(&mut app, &store, PW);
        press(&mut app, &store, KeyCode::Enter);
        assert!(text(&app).contains("already a device named 'laptop'"), "{}", text(&app));
        assert_eq!(store.list().unwrap().len(), 1);
        // Non-digit target ID.
        for (id, want) in [("12a3", "1..=32 digits"), ("", "target ID must not be empty")] {
            let mut app = App::new();
            app.load(&store).unwrap();
            fill_add_form(&mut app, &store, "other", id, "h.example:21116", "");
            type_text(&mut app, &store, PW);
            press(&mut app, &store, KeyCode::Enter);
            let t = text(&app);
            assert!(t.contains(want), "{want:?} not in:\n{t}");
        }
        // Empty password on add.
        let mut app = App::new();
        app.load(&store).unwrap();
        fill_add_form(&mut app, &store, "other", "777", "h.example:21116", "");
        press(&mut app, &store, KeyCode::Enter);
        assert!(text(&app).contains("the password must not be empty"), "{}", text(&app));
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn escape_cancels_without_saving_and_drops_the_password() {
        let (_dir, store) = temp_store();
        let mut app = App::new();
        app.load(&store).unwrap();
        fill_add_form(&mut app, &store, "laptop", "555001234", "rd.example.com:21116", "");
        type_text(&mut app, &store, PW);
        press(&mut app, &store, KeyCode::Esc);
        assert!(matches!(app.screen, Screen::List));
        assert!(store.list().unwrap().is_empty());
        let t = text(&app);
        assert!(!t.contains(PW) && !t.contains("laptop"), "{t}");
    }

    #[test]
    fn backspace_and_field_navigation() {
        let (_dir, store) = temp_store();
        let mut app = App::new();
        app.load(&store).unwrap();
        press(&mut app, &store, KeyCode::Char('a'));
        type_text(&mut app, &store, "laptoX");
        press(&mut app, &store, KeyCode::Backspace);
        tab(&mut app, &store);
        type_text(&mut app, &store, "123");
        // Backtab goes back; Up and Down move too; Tab from the last field wraps to the first.
        press(&mut app, &store, KeyCode::BackTab);
        type_text(&mut app, &store, "p");
        press(&mut app, &store, KeyCode::Down);
        type_text(&mut app, &store, "4");
        press(&mut app, &store, KeyCode::Up);
        let Screen::Form(form) = &app.screen else { panic!() };
        assert_eq!((form.name.as_str(), form.target_id.as_str()), ("laptop", "1234"));
        press(&mut app, &store, KeyCode::End);
        assert!(matches!(app.screen, Screen::Form(_)), "End does not leave the form");
        let Screen::Form(form) = &mut app.screen else { unreachable!() };
        form.focus = FIELDS.len() - 1;
        tab(&mut app, &store);
        let Screen::Form(form) = &app.screen else { unreachable!() };
        assert_eq!(form.focused(), Field::Name);
    }

    #[test]
    fn delete_needs_y_and_any_other_key_cancels() {
        let (_dir, store, mut app) = seeded();
        press(&mut app, &store, KeyCode::Char('d'));
        press(&mut app, &store, KeyCode::Char('n'));
        assert!(matches!(app.screen, Screen::List));
        assert_eq!(store.list().unwrap().len(), 2);
        press(&mut app, &store, KeyCode::Char('d'));
        press(&mut app, &store, KeyCode::Esc);
        assert_eq!(store.list().unwrap().len(), 2);
        press(&mut app, &store, KeyCode::Char('d'));
        press(&mut app, &store, KeyCode::Char('y'));
        assert!(matches!(app.screen, Screen::List));
        let names: Vec<String> = store.list().unwrap().into_iter().map(|d| d.name).collect();
        assert_eq!(names, ["office-pc"]);
        assert!(text(&app).contains("removed device 'home-pc'"));
        // `y` on the list is not a confirmation: nothing is deleted.
        let mut app = App::new();
        app.load(&store).unwrap();
        press(&mut app, &store, KeyCode::Char('y'));
        assert!(matches!(app.screen, Screen::List));
        assert_eq!(store.list().unwrap().len(), 1);
        // `d` on an empty list does nothing.
        store.delete("office-pc").unwrap();
        let mut app = App::new();
        app.load(&store).unwrap();
        press(&mut app, &store, KeyCode::Char('d'));
        press(&mut app, &store, KeyCode::Char('e'));
        assert!(matches!(app.screen, Screen::List));
        assert!(app.devices.is_empty());
    }

    #[test]
    fn edit_changes_the_other_fields_and_keeps_the_password() {
        let (_dir, store, mut app) = seeded();
        // Move down to office-pc, edit its target ID and server, save (empty password: kept).
        assert_eq!(press(&mut app, &store, KeyCode::Char('j')), Outcome::Continue);
        assert_eq!(app.selected_device().unwrap().name, "office-pc");
        press(&mut app, &store, KeyCode::Char('k'));
        press(&mut app, &store, KeyCode::Down);
        assert_eq!(app.selected_device().unwrap().name, "office-pc");
        press(&mut app, &store, KeyCode::Char('e'));
        type_text(&mut app, &store, "42");
        tab(&mut app, &store);
        // Replace the server: clear the field, then type the new value.
        ctrl_u(&mut app, &store);
        type_text(&mut app, &store, "new.example.org:21116");
        press(&mut app, &store, KeyCode::Enter);
        let t = text(&app);
        assert!(t.contains("saved device 'office-pc'"), "{t}");
        assert_eq!(app.selected_device().unwrap().name, "office-pc");
        let d = store.get("office-pc").unwrap();
        assert_eq!((d.target_id.as_str(), d.server.as_str()), ("12345678942", "new.example.org:21116"));
        assert_eq!(store.password(&d).unwrap().as_str(), PW);
    }

    #[test]
    fn moving_and_quitting() {
        let (_dir, store, mut app) = seeded();
        press(&mut app, &store, KeyCode::Down);
        assert_eq!(app.selected, 1);
        press(&mut app, &store, KeyCode::Down);
        assert_eq!(app.selected, 1, "stops at the end");
        press(&mut app, &store, KeyCode::Up);
        press(&mut app, &store, KeyCode::Up);
        assert_eq!(app.selected, 0);
        press(&mut app, &store, KeyCode::End);
        assert_eq!(app.selected, 1);
        assert_eq!(press(&mut app, &store, KeyCode::Char('q')), Outcome::Quit);
        assert_eq!(press(&mut app, &store, KeyCode::Esc), Outcome::Quit);
        // Ctrl+Q is not `q`; Ctrl+C quits; Ctrl+A does not open the form.
        assert_eq!(press_with(&mut app, &store, KeyCode::Char('q'), KeyModifiers::CONTROL), Outcome::Continue);
        assert_eq!(press_with(&mut app, &store, KeyCode::Char('a'), KeyModifiers::CONTROL), Outcome::Continue);
        assert!(matches!(app.screen, Screen::List));
        assert_eq!(press_with(&mut app, &store, KeyCode::Char('c'), KeyModifiers::CONTROL), Outcome::Quit);
        // A key release is not a key press.
        let mut app = App::new();
        app.load(&store).unwrap();
        app.handle_key(KeyEvent::new_with_kind(KeyCode::Char('a'), KeyModifiers::empty(), KeyEventKind::Release), &store);
        assert!(matches!(app.screen, Screen::List));
    }

    #[test]
    fn the_form_draws_in_a_small_terminal() {
        let (_dir, store) = temp_store();
        let mut app = add_by_keys(&store, "laptop", "555001234", "rd.example.com:21116", "", PW);
        press(&mut app, &store, KeyCode::Char('e'));
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        terminal.draw(|f| view(&app, f, Path::new(DB))).unwrap();
        press(&mut app, &store, KeyCode::Esc);
        press(&mut app, &store, KeyCode::Char('d'));
        terminal.draw(|f| view(&app, f, Path::new(DB))).unwrap();
        press(&mut app, &store, KeyCode::Char('n'));
        terminal.draw(|f| view(&app, f, Path::new(DB))).unwrap();
    }

    #[test]
    fn a_store_error_is_shown_inside_the_form() {
        let (_dir, store, mut app) = seeded();
        // The device is removed behind the form's back: saving reports the store's message.
        press(&mut app, &store, KeyCode::Char('e'));
        store.delete("home-pc").unwrap();
        type_text(&mut app, &store, "9");
        press(&mut app, &store, KeyCode::Enter);
        let t = text(&app);
        assert!(t.contains("no such device"), "{t}");
        assert!(matches!(app.screen, Screen::Form(_)));
        press(&mut app, &store, KeyCode::Esc);
        app.load(&store).unwrap();
        assert_eq!(app.devices.len(), 1);
    }
}
