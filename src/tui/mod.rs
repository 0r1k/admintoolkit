pub mod widgets;

mod clickhouse_screen;
mod cloudflare_screen;
mod config_check_screen;
mod create_db_modal;
mod easyssh_screen;
mod file_picker;
mod godaddy_screen;
mod home;
mod host_picker;
mod kerneltune_screen;
mod logs_screen;
mod mouse;
mod mysql_screen;
mod native_ssh;
mod postgresql_screen;
mod priv_picker;
mod sshuser_screen;
mod sslcert_screen;
mod theme;

use std::{io, sync::mpsc, time::{Duration, Instant}};

use crossterm::{
    event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEvent, KeyModifiers, MouseEvent},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use ratatui::{backend::CrosstermBackend, layout::Rect, style::Style, widgets::Block, Terminal};

use widgets::bg;

/// Enables only what this app actually handles: click press/release
/// (`1000`) and SGR-encoded coordinates for terminals wider than 223
/// columns (`1006`). Deliberately narrower than
/// `crossterm::event::EnableMouseCapture`, which also turns on
/// button-motion (`1002`) and any-motion (`1003`) tracking — those report
/// every pixel of mouse movement as its own event, and under real
/// mouse+keyboard use that floods the input stream badly enough that
/// keyboard presses queue up behind however many Moved events arrived
/// first, reading as "keyboard navigation stopped working". This app
/// never handles `Drag`/`Moved`, only `Down`/`Up`/`Scroll*`, so there's
/// nothing lost by leaving those two modes off.
struct EnableMouseCaptureMinimal;

impl crossterm::Command for EnableMouseCaptureMinimal {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1006h")
    }
}

struct DisableMouseCaptureMinimal;

impl crossterm::Command for DisableMouseCaptureMinimal {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1006l\x1b[?1000l")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    EasySsh,
    SshUser,
    GoDaddy,
    Cloudflare,
    Mysql,
    Postgresql,
    ClickHouse,
    Logs,
    KernelTune,
    SslCert,
    ConfigCheck,
}

/// An action a screen can't perform itself because it needs the terminal
/// taken out of TUI mode first (e.g. handing the real TTY to an interactive
/// `ssh` session).
pub enum PendingAction {
    /// Run this argv (program + args) with inherited stdio while the TUI is
    /// suspended, then resume. `alias` identifies which server this was for
    /// (so last-seen/SSH-count metadata can be recorded once control
    /// returns).
    RunInteractive { program: String, args: Vec<String>, alias: String },
}

struct App {
    screen: Screen,
    home: home::HomeState,
    easyssh: Option<easyssh_screen::EasySshScreen>,
    sshuser: Option<sshuser_screen::SshUserScreen>,
    godaddy: Option<godaddy_screen::GoDaddyScreen>,
    cloudflare: Option<cloudflare_screen::CloudflareScreen>,
    mysql: Option<mysql_screen::MysqlScreen>,
    postgresql: Option<postgresql_screen::PostgresqlScreen>,
    clickhouse: Option<clickhouse_screen::ClickHouseScreen>,
    logs: Option<logs_screen::LogsScreen>,
    kerneltune: Option<kerneltune_screen::KernelTuneScreen>,
    sslcert: Option<sslcert_screen::SslCertScreen>,
    config_check: Option<config_check_screen::ConfigCheckScreen>,
    should_quit: bool,
    /// Some real terminals (and some multiplexers sitting between one and
    /// us) report a single physical left-click as more than one `Down`
    /// event — with every screen treating `Down` as "act now", that turns
    /// one click into the same button firing several times in a row.
    /// Earlier this was debounced by requiring a matching `Up` before the
    /// next `Down` counted, but some terminals never send `Up` at all —
    /// that permanently wedged every click after the first. A short time
    /// window at the same position is a more robust signal that two
    /// `Down`s are really one physical click, since it doesn't depend on
    /// any other event ever arriving.
    last_click: Option<(u16, u16, Instant)>,
    /// Whether mouse-reporting escape sequences are currently turned on.
    /// Off by default: the app is keyboard-first, and with capture off the
    /// terminal handles clicks/drags itself, so native text selection and
    /// its usual copy shortcut (Ctrl+Shift+C, Cmd+C, right-click, ...) just
    /// work without the app's involvement. `F12` flips this on for anyone
    /// who wants click-to-select on tabs/buttons/table rows and
    /// wheel-scroll — every one of those is exactly what the equivalent
    /// keypress already does, so turning it on never adds a click-only
    /// capability, only a second way to reach one that already exists.
    /// `run_app` compares this against what the terminal is actually set
    /// to and (de)activates capture on change; it can't be done here since
    /// that needs the terminal handle, which `App` doesn't own.
    mouse_enabled: bool,
    /// The background "is there a newer release" check started on launch
    /// (see `updater::spawn_check`); its answer lands in `home.update`.
    update_rx: mpsc::Receiver<String>,
    /// `u` on the home screen: quit, then `main` runs `atk update`.
    update_requested: bool,
    /// Quitting was requested while native SSH sessions are still open;
    /// the next key decides.
    confirm_quit: bool,
}

/// `Down` events at the same cell within this long of each other are
/// treated as one physical click. Long enough to absorb a terminal's
/// repeat reports, short enough that no plausible double-click-on-purpose
/// gets eaten by it.
const CLICK_DEBOUNCE: Duration = Duration::from_millis(150);

impl App {
    fn new() -> Self {
        theme::load();
        Self {
            screen: Screen::Home,
            home: home::HomeState::new(),
            easyssh: None,
            sshuser: None,
            godaddy: None,
            cloudflare: None,
            mysql: None,
            postgresql: None,
            clickhouse: None,
            logs: None,
            kerneltune: None,
            sslcert: None,
            config_check: None,
            should_quit: false,
            last_click: None,
            mouse_enabled: false,
            update_rx: crate::updater::spawn_check(),
            update_requested: false,
            confirm_quit: false,
        }
    }

    fn enter(&mut self, screen: Screen) {
        match screen {
            Screen::EasySsh => {
                if self.easyssh.is_none() {
                    self.easyssh = Some(easyssh_screen::EasySshScreen::new());
                }
            }
            Screen::SshUser => {
                if self.sshuser.is_none() {
                    self.sshuser = Some(sshuser_screen::SshUserScreen::new());
                }
            }
            Screen::GoDaddy => {
                if self.godaddy.is_none() {
                    self.godaddy = Some(godaddy_screen::GoDaddyScreen::new());
                }
            }
            Screen::Cloudflare => {
                if self.cloudflare.is_none() {
                    self.cloudflare = Some(cloudflare_screen::CloudflareScreen::new());
                }
            }
            Screen::Mysql => {
                if self.mysql.is_none() {
                    self.mysql = Some(mysql_screen::MysqlScreen::new());
                }
            }
            Screen::Postgresql => {
                if self.postgresql.is_none() {
                    self.postgresql = Some(postgresql_screen::PostgresqlScreen::new());
                }
            }
            Screen::ClickHouse => {
                if self.clickhouse.is_none() {
                    self.clickhouse = Some(clickhouse_screen::ClickHouseScreen::new());
                }
            }
            Screen::Logs => {
                if self.logs.is_none() {
                    self.logs = Some(logs_screen::LogsScreen::new());
                }
            }
            Screen::KernelTune => {
                if self.kerneltune.is_none() {
                    self.kerneltune = Some(kerneltune_screen::KernelTuneScreen::new());
                }
            }
            Screen::SslCert => {
                if self.sslcert.is_none() {
                    self.sslcert = Some(sslcert_screen::SslCertScreen::new());
                }
            }
            Screen::ConfigCheck => {
                if self.config_check.is_none() {
                    self.config_check = Some(config_check_screen::ConfigCheckScreen::new());
                }
            }
            Screen::Home => {}
        }
        self.screen = screen;
    }

    fn tick(&mut self) {
        if let Ok(version) = self.update_rx.try_recv() {
            self.home.update = Some(version);
        }
        if let Some(s) = &mut self.easyssh {
            s.tick();
        }
        if let Some(s) = &mut self.sshuser {
            s.tick();
        }
        if let Some(s) = &mut self.godaddy {
            s.tick();
        }
        if let Some(s) = &mut self.cloudflare {
            s.tick();
        }
        if let Some(s) = &mut self.mysql {
            s.tick();
        }
        if let Some(s) = &mut self.postgresql {
            s.tick();
        }
        if let Some(s) = &mut self.clickhouse {
            s.tick();
        }
        if let Some(s) = &mut self.logs {
            s.tick();
        }
        if let Some(s) = &mut self.kerneltune {
            s.tick();
        }
        if let Some(s) = &mut self.sslcert {
            s.tick();
        }
        if let Some(s) = &mut self.config_check {
            s.tick();
        }
    }

    /// Drains a pending suspend-and-run request from the active screen, if
    /// any. Only the SSH Server Manager currently produces these (launching
    /// real `ssh`).
    fn take_pending_action(&mut self) -> Option<PendingAction> {
        self.easyssh.as_mut().and_then(|s| s.take_pending_action())
    }

    /// Bracketed-paste text arrives as one blob instead of individual key
    /// events, which matters for multi-line pastes: without bracketed
    /// paste, the terminal would deliver each line break as a real `Enter`
    /// keypress, which — on a single-line `Input` field — activates
    /// whatever button/action Enter means there instead of typing a
    /// newline. Normalizing line breaks to `", "` first means a pasted
    /// column of IPs behaves exactly like typing them comma-separated,
    /// which every "list of hosts" field already parses that way. Each
    /// character is then fed through the normal per-field key handling, so
    /// it lands exactly where typing would.
    fn handle_paste(&mut self, text: &str) {
        if self.confirm_quit {
            return;
        }
        // An embedded terminal wants the text verbatim, line breaks and all.
        if self.screen == Screen::EasySsh && self.easyssh.as_mut().is_some_and(|s| s.paste(text)) {
            return;
        }
        for c in normalize_paste(text).chars() {
            self.handle_key(KeyEvent::new(crossterm::event::KeyCode::Char(c), KeyModifiers::NONE));
        }
    }

    /// Terminal size as a `Rect`, the same shape every screen's `draw()`
    /// gets — mouse coordinates from crossterm are already relative to
    /// this, so screens can hit-test against it without any extra state
    /// threaded through from the render loop.
    fn term_area() -> Rect {
        let (cols, rows) = crossterm::terminal::size().unwrap_or((120, 40));
        Rect::new(0, 0, cols, rows)
    }

    fn handle_mouse(&mut self, me: MouseEvent) {
        use crossterm::event::{MouseButton, MouseEventKind};
        if self.confirm_quit {
            return;
        }
        match me.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let now = Instant::now();
                let is_repeat = self
                    .last_click
                    .is_some_and(|(x, y, t)| x == me.column && y == me.row && now.duration_since(t) < CLICK_DEBOUNCE);
                self.last_click = Some((me.column, me.row, now));
                if is_repeat {
                    return;
                }
            }
            MouseEventKind::Up(MouseButton::Left) => return,
            _ => {}
        }

        let area = Self::term_area();
        match self.screen {
            Screen::Home => {
                if let Some(target) = self.home.handle_mouse(me, area) {
                    self.enter(target);
                }
            }
            Screen::EasySsh => {
                if let Some(s) = &mut self.easyssh {
                    s.handle_mouse(me, area);
                }
            }
            Screen::SshUser => {
                if let Some(s) = &mut self.sshuser {
                    s.handle_mouse(me, area);
                }
            }
            Screen::GoDaddy => {
                if let Some(s) = &mut self.godaddy {
                    s.handle_mouse(me, area);
                }
            }
            Screen::Cloudflare => {
                if let Some(s) = &mut self.cloudflare {
                    s.handle_mouse(me, area);
                }
            }
            Screen::Mysql => {
                if let Some(s) = &mut self.mysql {
                    s.handle_mouse(me, area);
                }
            }
            Screen::Postgresql => {
                if let Some(s) = &mut self.postgresql {
                    s.handle_mouse(me, area);
                }
            }
            Screen::ClickHouse => {
                if let Some(s) = &mut self.clickhouse {
                    s.handle_mouse(me, area);
                }
            }
            Screen::Logs => {
                if let Some(s) = &mut self.logs {
                    s.handle_mouse(me, area);
                }
            }
            Screen::KernelTune => {
                if let Some(s) = &mut self.kerneltune {
                    s.handle_mouse(me, area);
                }
            }
            Screen::SslCert => {
                if let Some(s) = &mut self.sslcert {
                    s.handle_mouse(me, area);
                }
            }
            Screen::ConfigCheck => {
                if let Some(s) = &mut self.config_check {
                    s.handle_mouse(me, area);
                }
            }
        }
    }

    fn open_sessions(&self) -> usize {
        self.easyssh.as_ref().map_or(0, |s| s.open_sessions())
    }

    /// Quits, unless that would cut off open SSH sessions — then it asks.
    fn request_quit(&mut self) {
        if self.open_sessions() > 0 {
            self.confirm_quit = true;
        } else {
            self.should_quit = true;
        }
    }

    /// Whether a native SSH session is on screen, i.e. new content can show
    /// up at any moment rather than only in response to a key.
    fn shows_session(&self) -> bool {
        self.screen == Screen::EasySsh && self.easyssh.as_ref().is_some_and(|s| s.shows_session())
    }

    fn handle_key(&mut self, key: KeyEvent) {
        let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL) && key.code == crossterm::event::KeyCode::Char('c');

        if self.confirm_quit {
            self.confirm_quit = false;
            if ctrl_c || matches!(key.code, crossterm::event::KeyCode::Char('y') | crossterm::event::KeyCode::Enter) {
                self.should_quit = true;
            } else {
                self.update_requested = false;
            }
            return;
        }

        // An embedded terminal gets every key, atk's global ones included.
        if self.screen == Screen::EasySsh {
            if let Some(s) = self.easyssh.as_mut().filter(|s| s.captures_keys()) {
                s.handle_key(key);
                return;
            }
        }

        if ctrl_c {
            self.request_quit();
            return;
        }

        // Global, works from any screen: with mouse capture off, the
        // terminal handles drags itself again, so a plain click-drag
        // (no modifier key needed) selects text natively and the
        // terminal's own copy shortcut (Ctrl+Shift+C, Cmd+C, right-click,
        // ...) copies it — none of that is something this app can
        // implement itself, since native selection only exists when we
        // *aren't* consuming mouse events.
        if key.code == crossterm::event::KeyCode::F(12) {
            self.mouse_enabled = !self.mouse_enabled;
            return;
        }

        // Global, works from any screen: cycles the color theme (see
        // `theme.rs`) and persists the choice immediately. Shift+F9 goes
        // back a step, for whoever overshoots the one they wanted. F9
        // rather than F11 specifically — F11 is "toggle fullscreen" at the
        // terminal-emulator or window-manager level almost everywhere, so
        // it frequently never reaches the app at all.
        if key.code == crossterm::event::KeyCode::F(9) {
            theme::cycle(if key.modifiers.contains(KeyModifiers::SHIFT) { -1 } else { 1 });
            return;
        }

        match self.screen {
            Screen::Home => {
                if key.code == crossterm::event::KeyCode::Esc || key.code == crossterm::event::KeyCode::Char('q') {
                    self.request_quit();
                    return;
                }
                if key.code == crossterm::event::KeyCode::Char('u') && self.home.update.is_some() {
                    self.update_requested = true;
                    self.request_quit();
                    return;
                }
                if let Some(target) = self.home.handle_key(key) {
                    self.enter(target);
                }
            }
            Screen::EasySsh => {
                let back = self.easyssh.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::SshUser => {
                let back = self.sshuser.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::GoDaddy => {
                let back = self.godaddy.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::Cloudflare => {
                let back = self.cloudflare.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::Mysql => {
                let back = self.mysql.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::Postgresql => {
                let back = self.postgresql.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::ClickHouse => {
                let back = self.clickhouse.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::Logs => {
                let back = self.logs.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::KernelTune => {
                let back = self.kerneltune.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::SslCert => {
                let back = self.sslcert.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
            Screen::ConfigCheck => {
                let back = self.config_check.as_mut().map(|s| s.handle_key(key)).unwrap_or(true);
                if back {
                    self.screen = Screen::Home;
                }
            }
        }
    }

    fn draw(&self, f: &mut ratatui::Frame) {
        let area = f.area();
        f.render_widget(Block::default().style(Style::default().bg(bg())), area);
        match self.screen {
            Screen::Home => home::draw(f, &self.home, area),
            Screen::EasySsh => {
                if let Some(s) = &self.easyssh {
                    s.draw(f, area);
                }
            }
            Screen::SshUser => {
                if let Some(s) = &self.sshuser {
                    s.draw(f, area);
                }
            }
            Screen::GoDaddy => {
                if let Some(s) = &self.godaddy {
                    s.draw(f, area);
                }
            }
            Screen::Cloudflare => {
                if let Some(s) = &self.cloudflare {
                    s.draw(f, area);
                }
            }
            Screen::Mysql => {
                if let Some(s) = &self.mysql {
                    s.draw(f, area);
                }
            }
            Screen::Postgresql => {
                if let Some(s) = &self.postgresql {
                    s.draw(f, area);
                }
            }
            Screen::ClickHouse => {
                if let Some(s) = &self.clickhouse {
                    s.draw(f, area);
                }
            }
            Screen::Logs => {
                if let Some(s) = &self.logs {
                    s.draw(f, area);
                }
            }
            Screen::KernelTune => {
                if let Some(s) = &self.kerneltune {
                    s.draw(f, area);
                }
            }
            Screen::SslCert => {
                if let Some(s) = &self.sslcert {
                    s.draw(f, area);
                }
            }
            Screen::ConfigCheck => {
                if let Some(s) = &self.config_check {
                    s.draw(f, area);
                }
            }
        }
        if self.confirm_quit {
            draw_quit_confirm(f, self.open_sessions(), area);
        }
    }
}

fn draw_quit_confirm(f: &mut ratatui::Frame, sessions: usize, area: Rect) {
    use ratatui::widgets::{Clear, Paragraph};
    use widgets::{accent, bg2, centered_rect, fg, title_color};

    let modal_area = centered_rect(62, 6, area);
    f.render_widget(Clear, modal_area);
    f.render_widget(
        Paragraph::new(format!("Open SSH sessions: {sessions}. Quitting disconnects them\nand cancels their file transfers.\n\nEnter / y quit  \u{2022}  any other key cancel"))
            .block(Block::bordered().title(" Quit atk? ").title_style(Style::default().fg(title_color())).border_style(Style::default().fg(accent())))
            .style(Style::default().fg(fg()).bg(bg2())),
        modal_area,
    );
}

/// Waits for the next terminal event, up to the normal idle tick. While an
/// SSH session is on screen it also returns as soon as there's new output,
/// so typing in it feels immediate.
fn wait_for_event(app: &App) -> io::Result<bool> {
    const TICK: Duration = Duration::from_millis(100);
    const SESSION_POLL: Duration = Duration::from_millis(8);

    if !app.shows_session() {
        return event::poll(TICK);
    }
    let deadline = Instant::now() + TICK;
    loop {
        if event::poll(SESSION_POLL)? {
            return Ok(true);
        }
        if app.easyssh.as_ref().is_some_and(|s| s.take_dirty()) || Instant::now() >= deadline {
            return Ok(false);
        }
    }
}

/// Runs the TUI until the user quits. `Ok(true)` means they quit with `u`
/// to install a new release — the caller runs the update once the
/// terminal is back to normal.
pub fn run() -> io::Result<bool> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    // Mouse capture starts off (see `App::mouse_enabled`) — `run_app`'s
    // first iteration reconciles it against `App::new()`'s default, so
    // it's deliberately not requested here.
    execute!(stdout, EnterAlternateScreen, EnableBracketedPaste)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    let res = run_app(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), DisableBracketedPaste, LeaveAlternateScreen, DisableMouseCaptureMinimal)?;
    terminal.show_cursor()?;
    res.map(|_| app.update_requested)
}

fn run_app<B: ratatui::backend::Backend + io::Write>(terminal: &mut Terminal<B>, app: &mut App) -> io::Result<()> {
    let mut mouse_capture_active = false;
    loop {
        app.tick();
        terminal.draw(|f| app.draw(f))?;

        if wait_for_event(app)? {
            match event::read()? {
                Event::Key(key) => app.handle_key(key),
                Event::Paste(text) => app.handle_paste(&text),
                Event::Mouse(me) => app.handle_mouse(me),
                _ => {}
            }
        }

        if app.mouse_enabled != mouse_capture_active {
            mouse_capture_active = app.mouse_enabled;
            if mouse_capture_active {
                execute!(terminal.backend_mut(), EnableMouseCaptureMinimal)?;
            } else {
                execute!(terminal.backend_mut(), DisableMouseCaptureMinimal)?;
            }
        }

        if let Some(action) = app.take_pending_action() {
            run_pending_action(terminal, app, action)?;
        }

        if app.should_quit {
            break;
        }
    }
    Ok(())
}

/// Collapses a pasted block down to one line, joining what were separate
/// lines with `", "` (and dropping blank ones) so a column of pasted
/// values reads the same as a comma-separated list typed by hand.
fn normalize_paste(text: &str) -> String {
    text.split(['\n', '\r']).map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(", ")
}

/// Leaves TUI mode entirely — disables raw mode, drops the alternate
/// screen — runs `program` with the real terminal handed to it (so an
/// interactive `ssh` session behaves exactly like running it from a normal
/// shell), then restores the TUI and forces a full redraw.
fn run_pending_action<B: ratatui::backend::Backend + io::Write>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    action: PendingAction,
) -> io::Result<()> {
    match action {
        PendingAction::RunInteractive { program, args, alias } => {
            disable_raw_mode()?;
            execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCaptureMinimal)?;

            let status = run_interactive_child(&program, &args);

            enable_raw_mode()?;
            execute!(terminal.backend_mut(), EnterAlternateScreen)?;
            if app.mouse_enabled {
                execute!(terminal.backend_mut(), EnableMouseCaptureMinimal)?;
            }
            terminal.clear()?;

            if let Some(s) = &mut app.easyssh {
                s.on_interactive_done(&alias, status);
            }
        }
    }
    Ok(())
}

/// Runs `program` with the terminal handed over, protecting atk itself from
/// Ctrl+C while it does.
///
/// Outside raw mode (which is off for the whole duration this child owns
/// the tty) the terminal driver turns Ctrl+C into a real `SIGINT`, delivered
/// to the *entire foreground process group* — and since the child (e.g.
/// `ssh`) is never given its own process group, that group still includes
/// this process. With no handler installed, Rust's default disposition for
/// `SIGINT` is immediate termination: pressing Ctrl+C to back out of a
/// stuck/refused `ssh` connection was killing atk in the same instant,
/// which is why the app appeared to just vanish back to the shell instead
/// of returning to the SSH Server Manager. Ignoring `SIGINT` here for the
/// wait keeps atk alive; the child still gets the signal delivered with its
/// default disposition restored via `pre_exec` (ignoring a signal, unlike
/// installing a handler, survives `exec` — so without this reset the child
/// would inherit "ignore" too and become uninterruptible).
#[cfg(unix)]
fn run_interactive_child(program: &str, args: &[String]) -> io::Result<std::process::ExitStatus> {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            Ok(())
        });
    }

    let prev = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    let status = cmd.status();
    unsafe { libc::signal(libc::SIGINT, prev) };
    status
}

#[cfg(not(unix))]
fn run_interactive_child(program: &str, args: &[String]) -> io::Result<std::process::ExitStatus> {
    std::process::Command::new(program).args(args).status()
}
