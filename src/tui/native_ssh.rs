//! The SSH Server Manager's Sessions tab: live `ssh` sessions drawn as a
//! window inside atk, with a two-pane (local | server) file browser under
//! it for scp/rsync transfers. See `crate::easyssh_mgr::native` for the PTY,
//! connection sharing and transfer mechanics.
//!
//! While the terminal has focus every key belongs to the remote side, F-keys
//! and Ctrl+C included. The exception is moving focus: Ctrl+Down goes to the
//! file panel and Ctrl+Up back, or Ctrl+] either way.

use std::path::Path;
use std::sync::{atomic::Ordering, mpsc};
use std::thread;

use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color as AnsiColor, CursorShape, NamedColor};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent};
use ratatui::{
    buffer::Buffer,
    layout::{Constraint, Direction as LayoutDirection, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
    Frame,
};

use crate::easyssh_mgr::native::{self, Dirty, Direction, Entry, Listing, Method, Session, Spec, State, Transfer};

use super::mouse;
use super::widgets::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Terminal,
    Files,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Local,
    Remote,
}

impl Side {
    fn other(self) -> Self {
        match self {
            Side::Local => Side::Remote,
            Side::Remote => Side::Local,
        }
    }
}

/// Something the rest of the SSH Server Manager should know about.
pub enum Notice {
    /// Authentication went through.
    Connected(String),
    History(bool, String),
}

// ── One side of the file browser ────────────────────────────────────────

#[derive(Default)]
struct Pane {
    cwd: String,
    entries: Vec<Entry>,
    selected: usize,
    error: Option<String>,
    loading: bool,
    /// Identifies the newest listing request, so a slow answer to an older
    /// one can't overwrite where the user has navigated since.
    request: u64,
}

impl Pane {
    /// Shows a new listing. An error only takes over the pane if there's
    /// nothing in it yet; otherwise (a mistyped path, say) the current
    /// listing stays and the error is returned for the status line.
    fn apply(&mut self, result: Result<Listing, String>) -> Option<String> {
        self.loading = false;
        match result {
            Ok(listing) => {
                // Keep the cursor on the same entry after a refresh, and on
                // the directory just left after going up.
                let keep = if listing.cwd == self.cwd {
                    self.current().map(|e| e.name.clone())
                } else {
                    Path::new(&self.cwd)
                        .strip_prefix(&listing.cwd)
                        .ok()
                        .and_then(|rest| rest.components().next())
                        .map(|c| c.as_os_str().to_string_lossy().into_owned())
                };
                self.cwd = listing.cwd;
                self.entries = listing.entries;
                if self.cwd != "/" {
                    self.entries.insert(0, Entry { name: "..".to_string(), is_dir: true });
                }
                self.selected = keep.and_then(|name| self.entries.iter().position(|e| e.name == name)).unwrap_or(0);
                self.error = None;
            }
            Err(e) if self.entries.is_empty() => self.error = Some(e),
            Err(e) => return Some(e),
        }
        None
    }

    fn current(&self) -> Option<&Entry> {
        self.entries.get(self.selected)
    }

    fn move_by(&mut self, delta: isize) {
        self.selected = self.selected.saturating_add_signed(delta).min(self.entries.len().saturating_sub(1));
    }

    fn parent(&self) -> Option<String> {
        Path::new(&self.cwd).parent().map(|p| p.to_string_lossy().into_owned())
    }

    /// Resolves what was typed into the "go to" prompt.
    fn resolve(&self, typed: &str) -> String {
        if typed.starts_with('/') || typed == "~" || typed.starts_with("~/") {
            typed.to_string()
        } else {
            native::join_path(&self.cwd, typed)
        }
    }
}

enum Confirm {
    Overwrite(Spec),
    Disconnect,
}

// ── One session with its file browser and transfers ─────────────────────

struct View {
    // Declared before `session`: running transfers are stopped before the
    // connection they run over is torn down.
    transfers: Vec<Transfer>,
    session: Session,
    local: Pane,
    remote: Pane,
    side: Side,
    method: Method,
    confirm: Option<Confirm>,
    goto: Option<Input>,
    /// Feedback for the last action in the file panel.
    message: Option<(bool, String)>,
    tx: mpsc::Sender<(u64, Result<Listing, String>)>,
    rx: mpsc::Receiver<(u64, Result<Listing, String>)>,
    dirty: Dirty,
}

impl View {
    fn open(alias: &str, dirty: &Dirty) -> Result<Self, String> {
        let session = Session::open(alias, dirty)?;
        let (tx, rx) = mpsc::channel();
        let mut view = Self {
            transfers: Vec::new(),
            session,
            local: Pane::default(),
            remote: Pane { loading: true, ..Pane::default() },
            side: Side::Local,
            method: Method::Scp,
            confirm: None,
            goto: None,
            message: None,
            tx,
            rx,
            dirty: dirty.clone(),
        };
        view.load(Side::Local, ".".to_string());
        Ok(view)
    }

    fn pane(&self, side: Side) -> &Pane {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote,
        }
    }

    fn pane_mut(&mut self, side: Side) -> &mut Pane {
        match side {
            Side::Local => &mut self.local,
            Side::Remote => &mut self.remote,
        }
    }

    fn load(&mut self, side: Side, dir: String) {
        match side {
            Side::Local => {
                let result = native::list_local(Path::new(&crate::config::expand_path(&dir)));
                if let Some(e) = self.local.apply(result) {
                    self.message = Some((false, e));
                }
            }
            Side::Remote if self.session.state == State::Connected => {
                self.remote.request += 1;
                self.remote.loading = true;
                let (id, mux, tx, dirty) = (self.remote.request, self.session.mux.clone(), self.tx.clone(), self.dirty.clone());
                thread::spawn(move || {
                    let _ = tx.send((id, native::list_remote(&mux, &dir)));
                    dirty.store(true, Ordering::Relaxed);
                });
            }
            Side::Remote => self.message = Some((false, "Not connected".to_string())),
        }
    }

    fn reload(&mut self, side: Side) {
        let dir = self.pane(side).cwd.clone();
        self.load(side, dir);
    }

    fn tick(&mut self, notices: &mut Vec<Notice>) {
        if self.session.poll() {
            let alias = self.session.alias.clone();
            match &self.session.state {
                State::Connected => {
                    notices.push(Notice::Connected(alias));
                    self.load(Side::Remote, String::new());
                }
                State::Closed(why) => {
                    notices.push(Notice::History(*why == "session ended", format!("ssh {alias}: {why}")));
                    self.remote.loading = false;
                }
                State::Connecting => {}
            }
        }

        while let Ok((id, result)) = self.rx.try_recv() {
            if id == self.remote.request {
                if let Some(e) = self.remote.apply(result) {
                    self.message = Some((false, e));
                }
            }
        }

        let mut changed = Vec::new();
        for t in self.transfers.iter_mut().filter(|t| !t.reported) {
            let Some(outcome) = t.outcome() else { continue };
            t.reported = true;
            let (side, cwd) = match t.spec.direction {
                Direction::Upload => (Side::Remote, &self.remote.cwd),
                Direction::Download => (Side::Local, &self.local.cwd),
            };
            if *cwd == t.spec.to_dir && !changed.contains(&side) {
                changed.push(side);
            }
            let what = format!("{}: {}", self.session.alias, t.spec.describe());
            notices.push(match outcome {
                Ok(()) => Notice::History(true, format!("{what}: done")),
                Err(e) => Notice::History(false, format!("{what}: {e}")),
            });
        }
        for side in changed {
            if side == Side::Local || self.session.state == State::Connected {
                self.reload(side);
            }
        }
    }

    /// Copies the selected entry into the other pane's directory, asking
    /// first if something by that name is already there.
    fn copy_selected(&mut self) {
        if self.session.state != State::Connected {
            self.message = Some((false, "Not connected".to_string()));
            return;
        }
        let (from, to) = (self.pane(self.side), self.pane(self.side.other()));
        let Some(entry) = from.current().filter(|e| e.name != "..") else {
            self.message = Some((false, "Select a file or directory to copy".to_string()));
            return;
        };
        if from.loading || to.loading || to.cwd.is_empty() {
            self.message = Some((false, "Directory listing isn't ready yet".to_string()));
            return;
        }
        let spec = Spec {
            method: self.method,
            direction: if self.side == Side::Local { Direction::Upload } else { Direction::Download },
            name: entry.name.clone(),
            from_dir: from.cwd.clone(),
            to_dir: to.cwd.clone(),
        };
        if to.entries.iter().any(|e| e.name == spec.name) {
            self.confirm = Some(Confirm::Overwrite(spec));
        } else {
            self.start_transfer(spec);
        }
    }

    fn start_transfer(&mut self, spec: Spec) {
        match Transfer::start(spec, &self.session.mux, &self.dirty) {
            Ok(t) => {
                self.transfers.push(t);
                self.message = None;
            }
            Err(e) => self.message = Some((false, e)),
        }
    }

    fn running(&self) -> usize {
        self.transfers.iter().filter(|t| t.is_running()).count()
    }

    /// A one-line summary per transfer, newest last.
    fn transfer_lines(&self, max: usize) -> Vec<Line<'static>> {
        let skip = self.transfers.len().saturating_sub(max);
        self.transfers[skip..]
            .iter()
            .map(|t| {
                // Status first: a long target path must not push it off screen.
                let (status, color) = match t.outcome() {
                    None => (t.progress_line(), accent()),
                    Some(Ok(())) => ("done".to_string(), green()),
                    Some(Err(e)) => (e, red()),
                };
                Line::from(vec![Span::styled(format!("{status}  "), Style::default().fg(color)), Span::styled(t.spec.describe(), Style::default().fg(fg()))])
            })
            .collect()
    }
}

// ── The tab ─────────────────────────────────────────────────────────────

pub struct NativeSsh {
    views: Vec<View>,
    active: usize,
    focus: Focus,
    dirty: Dirty,
}

struct Areas {
    terminal: Rect,
    /// Zero-height when the panel is hidden.
    local: Rect,
    remote: Rect,
    status: Rect,
    transfers: Rect,
    footer: Rect,
}

/// With at least this many rows there's room to keep the file panel on
/// screen permanently; below it, it only shows up while focused.
const ROOMY_HEIGHT: u16 = 34;

impl NativeSsh {
    pub fn new() -> Self {
        Self { views: Vec::new(), active: 0, focus: Focus::Terminal, dirty: Dirty::default() }
    }

    pub fn open(&mut self, alias: &str) -> Result<(), String> {
        self.views.push(View::open(alias, &self.dirty)?);
        self.active = self.views.len() - 1;
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub fn len(&self) -> usize {
        self.views.len()
    }

    pub fn is_empty(&self) -> bool {
        self.views.is_empty()
    }

    /// Sessions that quitting atk would cut off.
    pub fn open_sessions(&self) -> usize {
        self.views.iter().filter(|v| v.session.is_open()).count()
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::Relaxed)
    }

    /// True while keystrokes belong to the remote side, so atk's own
    /// shortcuts (Ctrl+C included) must stay out of the way.
    pub fn captures_keys(&self) -> bool {
        self.focus == Focus::Terminal && !self.is_empty()
    }

    pub fn focus_terminal(&mut self) {
        self.focus = Focus::Terminal;
    }

    pub fn tick(&mut self) -> Vec<Notice> {
        let mut notices = Vec::new();
        for v in &mut self.views {
            v.tick(&mut notices);
        }
        notices
    }

    fn close_active(&mut self) {
        if self.active < self.views.len() {
            self.views.remove(self.active);
        }
        self.active = self.active.min(self.views.len().saturating_sub(1));
        self.focus = Focus::Terminal;
    }

    // ── Input ────────────────────────────────────────────────────────

    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind == KeyEventKind::Release || self.is_empty() {
            return;
        }
        let view = &mut self.views[self.active];

        if let Some(focus) = focus_change(&key, self.focus) {
            view.confirm = None;
            view.goto = None;
            self.focus = focus;
            return;
        }

        if self.focus == Focus::Files {
            self.handle_files_key(key);
            return;
        }

        if !view.session.is_open() {
            let ctrl_c = key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if matches!(key.code, KeyCode::Enter | KeyCode::Esc) || ctrl_c {
                self.close_active();
            }
            return;
        }
        match key.code {
            KeyCode::PageUp if key.modifiers == KeyModifiers::SHIFT => view.session.scroll(view.session.page_rows()),
            KeyCode::PageDown if key.modifiers == KeyModifiers::SHIFT => view.session.scroll(-view.session.page_rows()),
            _ => view.session.send_key(&key),
        }
    }

    fn handle_files_key(&mut self, mut key: KeyEvent) {
        let view = &mut self.views[self.active];
        if view.goto.is_none() {
            if let KeyCode::Char(c) = key.code {
                key.code = KeyCode::Char(latin_key(c));
            }
        }

        if let Some(confirm) = view.confirm.take() {
            if matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                match confirm {
                    Confirm::Overwrite(spec) => view.start_transfer(spec),
                    Confirm::Disconnect => self.close_active(),
                }
            }
            return;
        }

        if let Some(input) = view.goto.as_mut() {
            match key.code {
                KeyCode::Esc => view.goto = None,
                KeyCode::Enter => {
                    let typed = input.value().trim().to_string();
                    view.goto = None;
                    if !typed.is_empty() {
                        let side = view.side;
                        let dir = view.pane(side).resolve(&typed);
                        view.load(side, dir);
                    }
                }
                KeyCode::Char(c) => input.insert(c),
                KeyCode::Backspace => input.backspace(),
                KeyCode::Delete => input.delete(),
                KeyCode::Left => input.left(),
                KeyCode::Right => input.right(),
                KeyCode::Home => input.home(),
                KeyCode::End => input.end_of_line(),
                _ => {}
            }
            return;
        }

        view.message = None;
        let side = view.side;
        match key.code {
            KeyCode::Esc => self.focus = Focus::Terminal,
            KeyCode::Tab | KeyCode::BackTab => view.side = side.other(),
            KeyCode::Left => view.side = Side::Local,
            KeyCode::Right => view.side = Side::Remote,
            KeyCode::Up | KeyCode::Char('k') => view.pane_mut(side).move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => view.pane_mut(side).move_by(1),
            KeyCode::PageUp => view.pane_mut(side).move_by(-10),
            KeyCode::PageDown => view.pane_mut(side).move_by(10),
            KeyCode::Home => view.pane_mut(side).selected = 0,
            KeyCode::End => view.pane_mut(side).move_by(isize::MAX),
            KeyCode::Enter => self.open_selected(),
            KeyCode::Backspace => {
                if let Some(dir) = view.pane(side).parent() {
                    view.load(side, dir);
                }
            }
            KeyCode::Char('c') | KeyCode::F(5) => view.copy_selected(),
            KeyCode::Char('m') => view.method = view.method.toggle(),
            KeyCode::Char('g') => view.goto = Some(Input::default()),
            KeyCode::Char('r') => view.reload(side),
            KeyCode::Char('x') => match view.transfers.iter_mut().rev().find(|t| t.is_running()) {
                Some(t) => t.cancel(),
                None => view.message = Some((false, "No transfer is running".to_string())),
            },
            KeyCode::Char('d') => {
                if view.session.is_open() {
                    view.confirm = Some(Confirm::Disconnect);
                } else {
                    self.close_active();
                }
            }
            KeyCode::Char(']') => self.active = (self.active + 1) % self.views.len(),
            KeyCode::Char('[') => self.active = (self.active + self.views.len() - 1) % self.views.len(),
            _ => {}
        }
    }

    fn open_selected(&mut self) {
        let view = &mut self.views[self.active];
        let side = view.side;
        let pane = view.pane(side);
        let target = match pane.current() {
            Some(e) if e.name == ".." => pane.parent(),
            Some(e) if e.is_dir => Some(native::join_path(&pane.cwd, &e.name)),
            Some(_) => {
                view.message = Some((true, "That's a file \u{2014} press c to copy it to the other side".to_string()));
                None
            }
            None => None,
        };
        if let Some(dir) = target {
            view.load(side, dir);
        }
    }

    /// Pasted text only ever goes to the terminal or the "go to" prompt:
    /// fed through as keystrokes it would trigger the panel's shortcuts.
    pub fn paste(&mut self, text: &str) {
        let Some(view) = self.views.get_mut(self.active) else { return };
        if self.focus == Focus::Terminal {
            view.session.paste(text);
        } else if let Some(input) = view.goto.as_mut() {
            text.trim().chars().filter(|c| !c.is_control()).for_each(|c| input.insert(c));
        }
    }

    pub fn handle_mouse(&mut self, me: MouseEvent, area: Rect) {
        let areas = self.areas(area);
        let Some(view) = self.views.get_mut(self.active) else { return };
        let pane_hit = [(Side::Local, areas.local), (Side::Remote, areas.remote)].into_iter().find(|(_, r)| mouse::in_rect(*r, me.column, me.row));

        if let Some(delta) = mouse::scroll_delta(&me) {
            if mouse::in_rect(areas.terminal, me.column, me.row) {
                view.session.scroll(-delta * 3);
            } else if let Some((side, _)) = pane_hit {
                view.pane_mut(side).move_by(delta as isize);
            }
            return;
        }

        let Some((x, y)) = mouse::left_click(&me) else { return };
        view.confirm = None;
        if mouse::in_rect(areas.terminal, x, y) {
            view.goto = None;
            self.focus = Focus::Terminal;
        } else if let Some((side, rect)) = pane_hit {
            view.goto = None;
            view.side = side;
            self.focus = Focus::Files;
            let pane = view.pane_mut(side);
            if let Some(i) = mouse::table_row_hit(x, y, rect, 0, pane.entries.len(), pane.selected) {
                // First click selects, a click on the selection opens it —
                // so picking a directory to copy doesn't descend into it.
                if pane.selected == i {
                    self.open_selected();
                } else {
                    pane.selected = i;
                }
            }
        }
    }

    // ── Drawing ──────────────────────────────────────────────────────

    fn areas(&self, area: Rect) -> Areas {
        let files_focused = self.focus == Focus::Files;
        let files_height = if files_focused || area.height >= ROOMY_HEIGHT { (area.height * 2 / 5).clamp(8, 18) } else { 0 };
        let footer_height = if files_focused { 2 } else { 1 };
        let v = Layout::default()
            .direction(LayoutDirection::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(files_height), Constraint::Length(footer_height)])
            .split(area);
        let transfers = self.views.get(self.active).map_or(0, |v| v.transfers.len().min(2)) as u16;
        let files = Layout::default()
            .direction(LayoutDirection::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(1), Constraint::Length(transfers)])
            .split(v[1]);
        let panes = Layout::default().direction(LayoutDirection::Horizontal).constraints([Constraint::Percentage(50), Constraint::Percentage(50)]).split(files[0]);
        Areas { terminal: v[0], local: panes[0], remote: panes[1], status: files[1], transfers: files[2], footer: v[2] }
    }

    pub fn draw(&self, f: &mut Frame, area: Rect) {
        let Some(view) = self.views.get(self.active) else {
            f.render_widget(
                Paragraph::new("No open sessions.\n\nPick a server on the Servers tab (F1), press Enter and choose \"Native ATK SSH Connect\".")
                    .style(lbl())
                    .wrap(Wrap { trim: true })
                    .block(theme_block(" Sessions ")),
                area,
            );
            return;
        };
        let areas = self.areas(area);
        self.draw_terminal(f, view, areas.terminal);
        if areas.local.height > 0 {
            let focused_side = (self.focus == Focus::Files).then_some(view.side);
            draw_pane(f, &view.local, " Local", focused_side == Some(Side::Local), areas.local);
            draw_pane(f, &view.remote, &format!(" {}", view.session.alias), focused_side == Some(Side::Remote), areas.remote);
            draw_status(f, view, areas.status);
            f.render_widget(Paragraph::new(view.transfer_lines(areas.transfers.height as usize)), areas.transfers);
        }
        self.draw_footer(f, view, areas);
    }

    fn draw_terminal(&self, f: &mut Frame, view: &View, area: Rect) {
        let has_focus = self.focus == Focus::Terminal;
        let state = match &view.session.state {
            State::Connecting => Span::styled("connecting\u{2026}", Style::default().fg(yellow())),
            State::Connected => Span::styled("connected", Style::default().fg(green())),
            State::Closed(why) => Span::styled(format!("{why} \u{2014} Enter closes this window"), Style::default().fg(red())),
        };
        let mut title = vec![Span::styled(format!(" {} \u{2014} ", view.session.alias), Style::default().fg(title_color())), state, Span::raw(" ")];
        if self.views.len() > 1 {
            title.push(Span::styled(format!("({}/{}) ", self.active + 1, self.views.len()), lbl()));
        }
        let block = Block::bordered()
            .title(Line::from(title))
            .border_style(Style::default().fg(if has_focus { accent() } else { border() }))
            .style(Style::default().bg(bg()));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.is_empty() {
            return;
        }
        view.session.resize(inner.height, inner.width);
        let cursor = render_term(&view.session, inner, f.buffer_mut());
        if let Some(pos) = cursor.filter(|_| has_focus && view.session.is_open()) {
            f.set_cursor_position(pos);
        }
    }

    fn draw_footer(&self, f: &mut Frame, view: &View, areas: Areas) {
        let hint = if self.focus == Focus::Files {
            let mut s = format!(
                "c copy to other side  m method ({})  Enter open  Backspace up  Tab switch side  g go to path  r refresh  x cancel transfer  d disconnect",
                view.method.label()
            );
            if self.views.len() > 1 {
                s.push_str("  [ ] switch session");
            }
            s.push_str("  Ctrl+\u{2191} terminal  F12 mouse on/off");
            s
        } else {
            "Shift+PgUp/PgDn scroll back".to_string()
        };
        let mut line = Line::default();
        if self.focus == Focus::Terminal {
            line.push_span(Span::styled(" Ctrl+\u{2193} go to files ", focused()));
            line.push_span(Span::raw("  "));
        }
        line.push_span(Span::styled(hint, lbl()));
        // With the panel hidden this is the only place progress can show.
        if areas.local.height == 0 && view.running() > 0 {
            line.push_span(Span::raw("  \u{2502} "));
            view.transfer_lines(1).into_iter().flatten().for_each(|s| line.push_span(s));
        }
        f.render_widget(Paragraph::new(line).wrap(Wrap { trim: true }), areas.footer);
    }
}

/// Where `key` moves the focus, if it's one of the keys for that.
///
/// Ctrl+] alone isn't enough: what a terminal sends for it depends on the
/// keyboard layout, and on a Cyrillic one it may be nothing usable. Arrows
/// are the same everywhere, and the file panel really is below the terminal.
fn focus_change(key: &KeyEvent, focus: Focus) -> Option<Focus> {
    if !key.modifiers.contains(KeyModifiers::CONTROL) {
        return None;
    }
    match (key.code, focus) {
        (KeyCode::Down, Focus::Terminal) => Some(Focus::Files),
        (KeyCode::Up, Focus::Files) => Some(Focus::Terminal),
        // Without the kitty protocol Ctrl+] arrives as byte 0x1D, which
        // crossterm reports as Ctrl+5.
        (KeyCode::Char(']' | '5' | 'ъ' | 'ї'), Focus::Terminal) => Some(Focus::Files),
        (KeyCode::Char(']' | '5' | 'ъ' | 'ї'), Focus::Files) => Some(Focus::Terminal),
        _ => None,
    }
}

/// The US-layout key at the position that types `c` on a Russian or
/// Ukrainian layout, so the panel's shortcuts work without switching.
fn latin_key(c: char) -> char {
    match c {
        'с' => 'c',
        'ь' => 'm',
        'п' => 'g',
        'к' => 'r',
        'ч' => 'x',
        'в' => 'd',
        'о' => 'j',
        'л' => 'k',
        'н' | 'Н' => 'y',
        'х' => '[',
        'ъ' | 'ї' => ']',
        _ => c,
    }
}

fn draw_pane(f: &mut Frame, pane: &Pane, label: &str, has_focus: bool, area: Rect) {
    let suffix = if pane.loading { " (loading\u{2026}) " } else { " " };
    let room = (area.width as usize).saturating_sub(2 + label.chars().count() + 2 + suffix.chars().count());
    let title = format!("{label}: {}{suffix}", keep_end(&pane.cwd, room));
    let block = theme_block(&title).border_style(Style::default().fg(if has_focus { accent() } else { border() }));
    if let Some(e) = &pane.error {
        f.render_widget(Paragraph::new(e.as_str()).style(Style::default().fg(red())).wrap(Wrap { trim: true }).block(block), area);
        return;
    }
    let items: Vec<ListItem> = pane
        .entries
        .iter()
        .map(|e| if e.is_dir { ListItem::new(format!("{}/", e.name)).style(Style::default().fg(accent())) } else { ListItem::new(e.name.as_str()) })
        .collect();
    let highlight = if has_focus { focused() } else { normal() };
    let list = List::new(items).block(block).style(Style::default().fg(fg()).bg(bg())).highlight_style(highlight);
    let mut state = ListState::default().with_selected((!pane.entries.is_empty()).then_some(pane.selected));
    f.render_stateful_widget(list, area, &mut state);
}

/// Cuts `path` down to `width` characters, keeping the end — the part that
/// tells directories apart.
fn keep_end(path: &str, width: usize) -> String {
    let len = path.chars().count();
    if len <= width {
        return path.to_string();
    }
    std::iter::once('\u{2026}').chain(path.chars().skip(len + 1 - width.max(1))).collect()
}

/// The line under the panes: a pending question, the "go to" prompt, or
/// feedback on the last action.
fn draw_status(f: &mut Frame, view: &View, area: Rect) {
    let ask = Style::default().fg(yellow());
    let line = if let Some(confirm) = &view.confirm {
        let question = match confirm {
            Confirm::Overwrite(spec) => format!("Overwrite? (y/N)  {} already exists in {}", spec.name, spec.to_dir),
            Confirm::Disconnect => match view.running() {
                0 => format!("Disconnect from {}? (y/N)", view.session.alias),
                n => format!("Disconnect from {} and cancel {n} running transfer(s)? (y/N)", view.session.alias),
            },
        };
        Line::from(Span::styled(question, ask))
    } else if let Some(input) = &view.goto {
        Line::from(vec![Span::styled("Go to: ", lbl()), input_span(input, true, false, area.width.saturating_sub(8) as usize)])
    } else if let Some((ok, msg)) = &view.message {
        Line::from(Span::styled(msg.as_str(), Style::default().fg(if *ok { fg2() } else { red() })))
    } else {
        Line::default()
    };
    f.render_widget(Paragraph::new(line), area);
}

/// Paints the emulated screen into `area` and returns where its cursor is,
/// if it's visible.
fn render_term(session: &Session, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
    let term = session.term();
    let content = term.renderable_content();
    let offset = content.display_offset as i32;
    let place = |line: i32, column: usize| {
        let (row, col) = (u16::try_from(line + offset).ok()?, u16::try_from(column).ok()?);
        (row < area.height && col < area.width).then_some((area.x + col, area.y + row))
    };

    for item in content.display_iter {
        let Some(pos) = place(item.point.line.0, item.point.column.0) else { continue };
        let target = &mut buf[pos];
        let flags = item.flags;
        let hidden = item.c.is_control() || flags.intersects(Flags::HIDDEN | Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER);
        if hidden {
            target.set_symbol(" ");
        } else {
            target.set_char(item.c);
            if let Some(marks) = item.zerowidth() {
                let symbol: String = std::iter::once(item.c).chain(marks.iter().copied()).collect();
                target.set_symbol(&symbol);
            }
        }
        let (fg_color, dim) = convert_color(item.fg);
        let (bg_color, _) = convert_color(item.bg);
        let mut modifier = Modifier::empty();
        modifier.set(Modifier::BOLD, flags.contains(Flags::BOLD));
        modifier.set(Modifier::ITALIC, flags.contains(Flags::ITALIC));
        modifier.set(Modifier::DIM, dim || flags.contains(Flags::DIM));
        modifier.set(Modifier::UNDERLINED, flags.intersects(Flags::ALL_UNDERLINES));
        modifier.set(Modifier::CROSSED_OUT, flags.contains(Flags::STRIKEOUT));
        modifier.set(Modifier::REVERSED, flags.contains(Flags::INVERSE));
        target.set_style(Style::default().fg(fg_color).bg(bg_color).add_modifier(modifier));
    }

    if content.cursor.shape == CursorShape::Hidden {
        return None;
    }
    place(content.cursor.point.line.0, content.cursor.point.column.0)
}

/// The color to paint with, and whether it's a "dim" variant. The remote
/// side's default colors are atk's own, so the window follows the theme.
fn convert_color(color: AnsiColor) -> (Color, bool) {
    match color {
        AnsiColor::Spec(rgb) => (Color::Rgb(rgb.r, rgb.g, rgb.b), false),
        AnsiColor::Indexed(i) => (Color::Indexed(i), false),
        AnsiColor::Named(named) => match named {
            NamedColor::Background => (bg(), false),
            NamedColor::DimForeground => (fg(), true),
            _ => match named as usize {
                i @ 0..=15 => (Color::Indexed(i as u8), false),
                i if (NamedColor::DimBlack as usize..=NamedColor::DimWhite as usize).contains(&i) => {
                    (Color::Indexed((i - NamedColor::DimBlack as usize) as u8), true)
                }
                _ => (fg(), false),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(cwd: &str, names: &[&str]) -> Listing {
        Listing { cwd: cwd.to_string(), entries: names.iter().map(|n| Entry { name: n.to_string(), is_dir: true }).collect() }
    }

    #[test]
    fn pane_keeps_its_place_across_listings() {
        let mut p = Pane::default();
        p.apply(Ok(listing("/srv/www", &["a", "b"])));
        p.selected = 2;
        // Refresh with a new entry sorted in front of the selected one.
        p.apply(Ok(listing("/srv/www", &["a", "aa", "b"])));
        assert_eq!(p.current().unwrap().name, "b");
        // Going up lands on the directory just left.
        p.apply(Ok(listing("/srv", &["git", "www"])));
        assert_eq!(p.current().unwrap().name, "www");
        // The root has nowhere further up to go.
        p.apply(Ok(listing("/", &["srv"])));
        assert_eq!(p.entries.len(), 1);
        assert_eq!(p.current().unwrap().name, "srv");
        // A failed listing leaves the old location in place.
        assert_eq!(p.apply(Err("denied".to_string())).as_deref(), Some("denied"));
        assert_eq!((p.cwd.as_str(), p.entries.len(), &p.error), ("/", 1, &None));
    }

    #[test]
    fn pane_movement_stays_in_bounds() {
        let mut p = Pane::default();
        p.move_by(1);
        assert_eq!(p.selected, 0);
        p.apply(Ok(listing("/", &["a", "b"])));
        p.move_by(isize::MAX);
        assert_eq!(p.selected, 1);
        p.move_by(-10);
        assert_eq!(p.selected, 0);
    }

    #[test]
    fn focus_keys_work_on_any_layout() {
        let ctrl = |code| KeyEvent::new(code, KeyModifiers::CONTROL);
        for code in [KeyCode::Down, KeyCode::Char('5'), KeyCode::Char(']'), KeyCode::Char('ъ'), KeyCode::Char('ї')] {
            assert!(focus_change(&ctrl(code), Focus::Terminal) == Some(Focus::Files));
        }
        assert!(focus_change(&ctrl(KeyCode::Up), Focus::Files) == Some(Focus::Terminal));
        // Everything else still belongs to the server.
        assert!(focus_change(&ctrl(KeyCode::Up), Focus::Terminal).is_none());
        assert!(focus_change(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), Focus::Terminal).is_none());
        assert_eq!("сьпкчвн".chars().map(latin_key).collect::<String>(), "cmgrxdy");
    }

    #[test]
    fn long_paths_keep_their_end() {
        assert_eq!(keep_end("/srv/www", 8), "/srv/www");
        assert_eq!(keep_end("/srv/www", 5), "\u{2026}/www");
        assert_eq!(keep_end("/srv/www", 0), "\u{2026}");
    }

    #[test]
    fn goto_resolves_relative_paths_against_the_pane() {
        let p = Pane { cwd: "/srv".to_string(), ..Pane::default() };
        assert_eq!(p.resolve("www"), "/srv/www");
        assert_eq!(p.resolve("/etc"), "/etc");
        assert_eq!(p.resolve("~/x"), "~/x");
    }
}
