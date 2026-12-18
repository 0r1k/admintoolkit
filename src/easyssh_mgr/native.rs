//! "Native" SSH sessions: the real `ssh` binary running on a PTY that atk
//! owns, with a terminal emulator in between, so the session can be drawn
//! as a window inside the TUI instead of taking the whole terminal over.
//!
//! Every session is also an OpenSSH *connection master* (`ControlMaster`)
//! on a private socket. Remote directory listings and scp/rsync transfers
//! ride on that already-authenticated connection, which is what lets them
//! run in the background without ever asking for a password, passphrase or
//! 2FA code a second time.

use std::cell::Cell;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{native_pty_system, Child, ChildKiller, CommandBuilder, MasterPty, PtySize};
use rand::Rng;

/// Set by background threads whenever there's something new to draw, so the
/// event loop can repaint right away instead of on its next idle tick.
pub type Dirty = Arc<AtomicBool>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ── Connection sharing ──────────────────────────────────────────────────

/// How to reach a session's already-open connection from another process.
#[derive(Clone)]
pub struct Mux {
    alias: String,
    /// `None` where connection sharing isn't available (no Unix sockets, or
    /// the socket directory couldn't be created); transfers then open their
    /// own connection, which works for hosts that need no prompt.
    socket: Option<PathBuf>,
}

impl Mux {
    fn new(alias: &str) -> Self {
        Self { alias: alias.to_string(), socket: create_socket_dir().map(|d| d.join("s")) }
    }

    /// The master only creates its socket once authentication succeeded.
    fn is_up(&self) -> bool {
        self.socket.as_ref().is_some_and(|s| s.exists())
    }

    /// Options for a non-interactive client of this connection.
    fn client_options(&self) -> Vec<String> {
        let mut opts = vec![
            "BatchMode=yes".to_string(),
            "ConnectTimeout=10".to_string(),
            "ClearAllForwardings=yes".to_string(),
            "RemoteCommand=none".to_string(),
            "RequestTTY=no".to_string(),
            "ControlMaster=no".to_string(),
        ];
        if let Some(s) = &self.socket {
            opts.push(format!("ControlPath={}", s.display()));
        }
        opts.into_iter().flat_map(|o| ["-o".to_string(), o]).collect()
    }

    /// `alias:path`, bracketed when the alias is a bare IPv6 address.
    fn remote(&self, path: &str) -> String {
        if self.alias.contains(':') {
            format!("[{}]:{path}", self.alias)
        } else {
            format!("{}:{path}", self.alias)
        }
    }

    fn cleanup(&self) {
        if let Some(dir) = self.socket.as_ref().and_then(|s| s.parent()) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// A fresh directory only this user can enter — anyone who can open the
/// control socket can use the connection behind it. Kept short: a Unix
/// socket path is limited to about 100 bytes, and `ssh` appends its own
/// temporary suffix. Whitespace and `%` mean something to `ssh -o`, so a
/// runtime dir containing them is passed over.
#[cfg(unix)]
fn create_socket_dir() -> Option<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;

    let base = std::env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|d| d.len() < 50 && d.starts_with('/') && !d.contains(|c: char| c.is_whitespace() || "%'\"\\".contains(c)))
        .map(PathBuf::from)
        .filter(|d| d.is_dir())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let dir = base.join(format!("atk-{:016x}", rand::thread_rng().gen::<u64>()));
    // `create` fails if the path already exists, so nobody can plant it.
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    Some(dir)
}

#[cfg(not(unix))]
fn create_socket_dir() -> Option<PathBuf> {
    None
}

// ── Session ─────────────────────────────────────────────────────────────

/// Answers the queries remote programs send to "the terminal" (cursor
/// position, device attributes, ...) — some shells block until they get one.
#[derive(Clone)]
pub struct Replies(mpsc::Sender<Vec<u8>>);

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let _ = self.0.send(text.into_bytes());
        }
    }
}

struct Size {
    rows: u16,
    cols: u16,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows as usize
    }
    fn screen_lines(&self) -> usize {
        self.rows as usize
    }
    fn columns(&self) -> usize {
        self.cols as usize
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum State {
    /// Dialing or authenticating; prompts are answered in the terminal.
    Connecting,
    Connected,
    Closed(String),
}

pub struct Session {
    pub alias: String,
    pub state: State,
    pub mux: Mux,
    term: Arc<Mutex<Term<Replies>>>,
    input: mpsc::Sender<Vec<u8>>,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    got_output: Arc<AtomicBool>,
    /// Interior-mutable because the size is only known while drawing.
    size: Cell<(u16, u16)>,
}

const INITIAL_SIZE: (u16, u16) = (24, 80);

impl Session {
    pub fn open(alias: &str, dirty: &Dirty) -> Result<Self, String> {
        let mux = Mux::new(alias);
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = &mux.socket {
            for o in ["ControlMaster=yes".to_string(), format!("ControlPath={}", s.display()), "ControlPersist=no".to_string()] {
                args.extend(["-o".to_string(), o]);
            }
        }
        args.push(alias.to_string());
        Self::spawn(alias, mux, "ssh", &args, dirty)
    }

    fn spawn(alias: &str, mux: Mux, program: &str, args: &[String], dirty: &Dirty) -> Result<Self, String> {
        let (rows, cols) = INITIAL_SIZE;
        let (master, child) = spawn_on_pty(program, args, rows, cols).inspect_err(|_| mux.cleanup())?;
        let mut reader = master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut writer = master.take_writer().map_err(|e| e.to_string())?;

        // Writing happens on its own thread: a big paste into a stalled
        // connection fills the PTY buffer and would freeze the whole UI.
        let (input, input_rx) = mpsc::channel::<Vec<u8>>();
        thread::spawn(move || {
            while let Ok(bytes) = input_rx.recv() {
                if writer.write_all(&bytes).and_then(|_| writer.flush()).is_err() {
                    break;
                }
            }
        });

        let term = Arc::new(Mutex::new(Term::new(Config::default(), &Size { rows, cols }, Replies(input.clone()))));
        let got_output = Arc::new(AtomicBool::new(false));
        {
            let (term, dirty, got_output) = (term.clone(), dirty.clone(), got_output.clone());
            thread::spawn(move || {
                let mut parser: Processor = Processor::new();
                let mut buf = [0u8; 16 * 1024];
                // A closed PTY reads as EOF or as an error, depending on the OS.
                while let Ok(n) = reader.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    parser.advance(&mut *lock(&term), &buf[..n]);
                    got_output.store(true, Ordering::Relaxed);
                    dirty.store(true, Ordering::Relaxed);
                }
                dirty.store(true, Ordering::Relaxed);
            });
        }

        Ok(Self { alias: alias.to_string(), state: State::Connecting, mux, term, input, master, child, got_output, size: Cell::new(INITIAL_SIZE) })
    }

    pub fn is_open(&self) -> bool {
        !matches!(self.state, State::Closed(_))
    }

    /// Advances `state`; true if it changed.
    pub fn poll(&mut self) -> bool {
        if !self.is_open() {
            return false;
        }
        if let Ok(Some(status)) = self.child.try_wait() {
            self.state = State::Closed(if status.success() { "session ended".to_string() } else { status.to_string().to_lowercase() });
            return true;
        }
        let up = self.mux.is_up() || (self.mux.socket.is_none() && self.got_output.load(Ordering::Relaxed));
        if self.state == State::Connecting && up {
            self.state = State::Connected;
            return true;
        }
        false
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        let (rows, cols) = (rows.max(1), cols.max(2));
        if self.size.get() == (rows, cols) {
            return;
        }
        self.size.set((rows, cols));
        lock(&self.term).resize(Size { rows, cols });
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }

    pub fn term(&self) -> MutexGuard<'_, Term<Replies>> {
        lock(&self.term)
    }

    pub fn send_key(&self, key: &KeyEvent) {
        let app_cursor = {
            let mut term = self.term();
            term.scroll_display(Scroll::Bottom);
            term.mode().contains(TermMode::APP_CURSOR)
        };
        if let Some(bytes) = encode_key(key, app_cursor) {
            let _ = self.input.send(bytes);
        }
    }

    pub fn paste(&self, text: &str) {
        let bracketed = {
            let mut term = self.term();
            term.scroll_display(Scroll::Bottom);
            term.mode().contains(TermMode::BRACKETED_PASTE)
        };
        let _ = self.input.send(encode_paste(text, bracketed));
    }

    /// Positive scrolls back into history, negative towards the present.
    pub fn scroll(&self, lines: i32) {
        self.term().scroll_display(Scroll::Delta(lines));
    }

    pub fn page_rows(&self) -> i32 {
        i32::from(self.size.get().0.saturating_sub(1).max(1))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.mux.cleanup();
    }
}

type Spawned = (Box<dyn MasterPty + Send>, Box<dyn Child + Send + Sync>);

fn spawn_on_pty(program: &str, args: &[String], rows: u16, cols: u16) -> Result<Spawned, String> {
    let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 }).map_err(|e| e.to_string())?;
    let mut cmd = CommandBuilder::new(program);
    cmd.args(args);
    cmd.env("TERM", "xterm-256color");
    // Otherwise it would start in $HOME rather than where atk was started.
    if let Ok(dir) = std::env::current_dir() {
        cmd.cwd(dir);
    }
    let child = pair.slave.spawn_command(cmd).map_err(|e| format!("couldn't start {program}: {e}"))?;
    Ok((pair.master, child))
}

// ── Keyboard encoding ───────────────────────────────────────────────────

/// What an xterm would send for `key`. `app_cursor` is DECCKM, which
/// full-screen programs turn on to get `ESC O A` style arrows.
fn encode_key(key: &KeyEvent, app_cursor: bool) -> Option<Vec<u8>> {
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);

    let letter = |c: char, ss3: bool| match (modifier, ss3) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        (m, _) => format!("\x1b[1;{m}{c}"),
    };
    let tilde = |n: u8| if modifier == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{modifier}~") };
    let with_alt = |s: String| if alt { format!("\x1b{s}") } else { s };

    let seq = match key.code {
        KeyCode::Char(c) if ctrl => with_alt(ctrl_char(c).to_string()),
        KeyCode::Char(c) => with_alt(c.to_string()),
        KeyCode::Enter => with_alt("\r".to_string()),
        KeyCode::Tab => with_alt("\t".to_string()),
        KeyCode::BackTab => "\x1b[Z".to_string(),
        KeyCode::Backspace => with_alt(if ctrl { "\x08" } else { "\x7f" }.to_string()),
        KeyCode::Esc => with_alt("\x1b".to_string()),
        KeyCode::Up => letter('A', app_cursor),
        KeyCode::Down => letter('B', app_cursor),
        KeyCode::Right => letter('C', app_cursor),
        KeyCode::Left => letter('D', app_cursor),
        KeyCode::Home => letter('H', app_cursor),
        KeyCode::End => letter('F', app_cursor),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) => letter((b'P' + n - 1) as char, true),
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5]),
        _ => return None,
    };
    Some(seq.into_bytes())
}

/// The control character behind Ctrl+`c`. The digits are how legacy
/// terminals (and so crossterm) spell Ctrl+Space, `[`, `\`, `]`, `^`, `_`.
fn ctrl_char(c: char) -> char {
    match c.to_ascii_lowercase() {
        c @ 'a'..='z' => (c as u8 & 0x1f) as char,
        ' ' | '@' | '2' => '\0',
        '[' | '3' => '\x1b',
        '\\' | '4' => '\x1c',
        ']' | '5' => '\x1d',
        '^' | '6' => '\x1e',
        '_' | '7' | '/' => '\x1f',
        '?' | '8' => '\x7f',
        _ => c,
    }
}

fn encode_paste(text: &str, bracketed: bool) -> Vec<u8> {
    if bracketed {
        // Dropping ESC keeps pasted text from closing the bracket early.
        format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', "")).into_bytes()
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

// ── Directory listings ──────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listing {
    /// Absolute path of the directory listed.
    pub cwd: String,
    pub entries: Vec<Entry>,
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_by_cached_key(|e| (!e.is_dir, e.name.to_lowercase()));
}

pub fn list_local(dir: &Path) -> Result<Listing, String> {
    let cwd = dir.canonicalize().map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut entries: Vec<Entry> = std::fs::read_dir(&cwd)
        .map_err(|e| format!("{}: {e}", cwd.display()))?
        .flatten()
        .map(|e| Entry { name: e.file_name().to_string_lossy().into_owned(), is_dir: e.path().is_dir() })
        .collect();
    sort_entries(&mut entries);
    Ok(Listing { cwd: cwd.to_string_lossy().into_owned(), entries })
}

/// Separates the listing from anything a chatty shell startup file prints.
const LIST_MARKER: &str = "__ATK_LISTING__";

/// Lists `dir` on the session's host (the login directory if empty).
/// Blocking — call it from a worker thread.
pub fn list_remote(mux: &Mux, dir: &str) -> Result<Listing, String> {
    // The script goes in on stdin, so the user's login shell (which may not
    // be POSIX at all) only ever has to run the word `sh`.
    let mut child = Command::new("ssh")
        .args(mux.client_options())
        .args(["--", &mux.alias, "sh"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("couldn't start ssh: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(list_script(dir).as_bytes());
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if let Some(listing) = parse_listing(&String::from_utf8_lossy(&out.stdout)) {
        return Ok(listing);
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let reason = err.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("no answer from the server");
    // "sh: line 1: cd: /x: No such file or directory" — drop the plumbing.
    Err(reason.split_once(" cd: ").map_or(reason, |(_, rest)| rest).to_string())
}

fn list_script(dir: &str) -> String {
    let cd = match dir.strip_prefix('~') {
        _ if dir.is_empty() => "cd".to_string(),
        Some("") => "cd".to_string(),
        Some(rest) if rest.starts_with('/') => format!("cd -- \"$HOME\"{}", sh_quote(rest)),
        _ => format!("cd -- {}", sh_quote(dir)),
    };
    format!("{cd} || exit 1\necho {LIST_MARKER}\npwd\nLC_ALL=C ls -1ApL 2>/dev/null\nexit 0\n")
}

fn parse_listing(out: &str) -> Option<Listing> {
    let mut lines = out.lines().skip_while(|l| *l != LIST_MARKER).skip(1);
    let cwd = lines.next()?.to_string();
    let mut entries: Vec<Entry> = lines
        .filter(|l| !l.is_empty())
        .map(|l| match l.strip_suffix('/') {
            Some(name) => Entry { name: name.to_string(), is_dir: true },
            None => Entry { name: l.to_string(), is_dir: false },
        })
        .collect();
    sort_entries(&mut entries);
    Some(Listing { cwd, entries })
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ── Transfers ───────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Scp,
    Rsync,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Method::Scp => "scp",
            Method::Rsync => "rsync",
        }
    }
    pub fn toggle(self) -> Self {
        match self {
            Method::Scp => Method::Rsync,
            Method::Rsync => Method::Scp,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, Debug)]
pub struct Spec {
    pub method: Method,
    pub direction: Direction,
    /// File or directory name inside `from_dir`; copied under the same name.
    pub name: String,
    pub from_dir: String,
    pub to_dir: String,
}

impl Spec {
    pub fn describe(&self) -> String {
        let arrow = match self.direction {
            Direction::Upload => "\u{2191}",
            Direction::Download => "\u{2193}",
        };
        format!("{} {arrow} {} \u{2192} {}", self.method.label(), self.name, self.to_dir)
    }

    /// Error output with the directories cut out of every path: they're
    /// known from context, and long ones push the actual reason out of view.
    fn shorten(&self, error: &str) -> String {
        error.replace(&join_path(&self.from_dir, ""), "").replace(&join_path(&self.to_dir, ""), "")
    }

    fn argv(&self, mux: &Mux) -> Vec<String> {
        let source = join_path(&self.from_dir, &self.name);
        // The trailing slash makes a vanished target directory an error
        // instead of a file created under the directory's name.
        let target = join_path(&self.to_dir, "");
        let (source, target) = match (self.direction, self.method) {
            (Direction::Upload, _) => (source, mux.remote(&target)),
            (Direction::Download, Method::Scp) => (mux.remote(&escape_glob(&source)), target),
            (Direction::Download, Method::Rsync) => (mux.remote(&source), target),
        };
        let mut args = match self.method {
            Method::Scp => {
                let mut a = mux.client_options();
                a.push("-r".to_string());
                a
            }
            // `-a` minus owner/group/devices: copying as root must not hand
            // the files to whoever happens to share the local numeric uid.
            Method::Rsync => {
                let shell = format!("ssh {}", mux.client_options().join(" "));
                ["-rlptz", "--partial", "--progress", "-e", &shell].map(str::to_string).to_vec()
            }
        };
        args.extend(["--".to_string(), source, target]);
        args
    }
}

pub fn join_path(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

/// scp expands wildcards in remote source paths even when they arrive
/// quoted, so a file literally called `a[1].txt` needs escaping.
fn escape_glob(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if "*?[]{}\\".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[derive(Default)]
struct Progress {
    line: String,
    /// Last few complete output lines, the place to look for an error.
    tail: VecDeque<String>,
    done: Option<Result<(), String>>,
}

pub struct Transfer {
    pub spec: Spec,
    progress: Arc<Mutex<Progress>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    cancelled: bool,
    /// Whether the outcome was already reported to the user.
    pub reported: bool,
}

impl Transfer {
    /// Runs on a PTY because scp only draws its progress meter on one.
    pub fn start(spec: Spec, mux: &Mux, dirty: &Dirty) -> Result<Self, String> {
        let (master, mut child) = spawn_on_pty(spec.method.label(), &spec.argv(mux), 24, 100)?;
        let mut reader = master.try_clone_reader().map_err(|e| e.to_string())?;
        let killer = child.clone_killer();
        let progress = Arc::new(Mutex::new(Progress::default()));
        let (shared, dirty) = (progress.clone(), dirty.clone());
        thread::spawn(move || {
            let _master = master;
            let mut splitter = LineSplitter::default();
            let mut buf = [0u8; 4096];
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut p = lock(&shared);
                splitter.feed(&buf[..n], &mut p);
                dirty.store(true, Ordering::Relaxed);
            }
            let status = child.wait();
            let mut p = lock(&shared);
            p.done = Some(match status {
                Ok(s) if s.success() => Ok(()),
                Ok(s) if p.tail.is_empty() => Err(s.to_string()),
                Ok(_) => Err(p.tail.iter().cloned().collect::<Vec<_>>().join(" | ")),
                Err(e) => Err(e.to_string()),
            });
            dirty.store(true, Ordering::Relaxed);
        });
        Ok(Self { spec, progress, killer, cancelled: false, reported: false })
    }

    pub fn progress_line(&self) -> String {
        lock(&self.progress).line.clone()
    }

    pub fn outcome(&self) -> Option<Result<(), String>> {
        let done = lock(&self.progress).done.clone()?;
        Some(match done {
            Err(_) if self.cancelled => Err("cancelled".to_string()),
            done => done.map_err(|e| self.spec.shorten(&e)),
        })
    }

    pub fn is_running(&self) -> bool {
        lock(&self.progress).done.is_none()
    }

    pub fn cancel(&mut self) {
        if self.is_running() {
            self.cancelled = true;
            let _ = self.killer.kill();
        }
    }
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Turns raw scp/rsync output into "the line currently on display" —
/// progress meters redraw theirs with a bare carriage return.
#[derive(Default)]
struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    fn feed(&mut self, bytes: &[u8], out: &mut Progress) {
        for &b in bytes {
            if b != b'\r' && b != b'\n' {
                self.pending.push(b);
                continue;
            }
            let text: String = String::from_utf8_lossy(&std::mem::take(&mut self.pending)).chars().filter(|c| !c.is_control()).collect();
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            if line.is_empty() {
                continue;
            }
            // Progress lines say nothing about why a transfer failed.
            if !line.contains('%') {
                out.tail.push_back(line.clone());
                if out.tail.len() > 3 {
                    out.tail.pop_front();
                }
            }
            out.line = line;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn mux(alias: &str) -> Mux {
        Mux { alias: alias.to_string(), socket: Some(PathBuf::from("/run/x/s")) }
    }

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    fn enc(code: KeyCode, mods: KeyModifiers) -> String {
        String::from_utf8(encode_key(&key(code, mods), false).unwrap()).unwrap()
    }

    #[test]
    fn encodes_keys_like_xterm() {
        let none = KeyModifiers::NONE;
        assert_eq!(enc(KeyCode::Char('ж'), none), "ж");
        assert_eq!(enc(KeyCode::Char('c'), KeyModifiers::CONTROL), "\x03");
        assert_eq!(enc(KeyCode::Char(' '), KeyModifiers::CONTROL), "\0");
        assert_eq!(enc(KeyCode::Char('b'), KeyModifiers::ALT), "\x1bb");
        assert_eq!(enc(KeyCode::Enter, none), "\r");
        assert_eq!(enc(KeyCode::Backspace, none), "\x7f");
        assert_eq!(enc(KeyCode::Up, none), "\x1b[A");
        assert_eq!(enc(KeyCode::Left, KeyModifiers::CONTROL), "\x1b[1;5D");
        assert_eq!(enc(KeyCode::Delete, none), "\x1b[3~");
        assert_eq!(enc(KeyCode::F(1), none), "\x1bOP");
        assert_eq!(enc(KeyCode::F(5), none), "\x1b[15~");
        assert_eq!(enc(KeyCode::F(12), none), "\x1b[24~");
        assert_eq!(encode_key(&key(KeyCode::Up, none), true).unwrap(), b"\x1bOA");
    }

    #[test]
    fn paste_cannot_escape_its_brackets() {
        assert_eq!(encode_paste("a\nb", false), b"a\rb");
        assert_eq!(encode_paste("a\nb", true), b"\x1b[200~a\nb\x1b[201~");
        assert_eq!(encode_paste("a\x1b[201~rm", true), b"\x1b[200~a[201~rm\x1b[201~");
    }

    #[test]
    fn parses_listing_after_shell_noise() {
        let out = "Welcome!\n__ATK_LISTING__\n/srv\nzeta\nAlpha dir/\n.env\nbeta/\n";
        let l = parse_listing(out).unwrap();
        assert_eq!(l.cwd, "/srv");
        let names: Vec<_> = l.entries.iter().map(|e| (e.name.as_str(), e.is_dir)).collect();
        assert_eq!(names, [("Alpha dir", true), ("beta", true), (".env", false), ("zeta", false)]);
        assert!(parse_listing("permission denied\n").is_none());
    }

    #[test]
    fn list_script_quotes_the_directory() {
        assert!(list_script("").starts_with("cd || "));
        assert!(list_script("~").starts_with("cd || "));
        assert!(list_script("~/my dir").starts_with("cd -- \"$HOME\"'/my dir' || "));
        assert!(list_script("/a'; rm -rf /").starts_with("cd -- '/a'\\''; rm -rf /' || "));
    }

    #[test]
    fn builds_transfer_commands() {
        let mut spec =
            Spec { method: Method::Scp, direction: Direction::Upload, name: "my file".into(), from_dir: "/home/me".into(), to_dir: "/srv/".into() };
        let args = spec.argv(&mux("web"));
        assert_eq!(args[args.len() - 3..], ["--", "/home/me/my file", "web:/srv/"]);
        assert!(args.contains(&"ControlPath=/run/x/s".to_string()));

        spec.direction = Direction::Download;
        spec.name = "a[1]".into();
        let args = spec.argv(&mux("::1"));
        assert_eq!(args[args.len() - 2..], ["[::1]:/home/me/a\\[1\\]", "/srv/"]);

        spec.method = Method::Rsync;
        let args = spec.argv(&mux("web"));
        assert_eq!(args[args.len() - 2..], ["web:/home/me/a[1]", "/srv/"]);
        assert!(args.iter().any(|a| a.starts_with("ssh -o BatchMode=yes")));
    }

    #[test]
    fn shortened_errors_keep_the_reason() {
        let spec = Spec { method: Method::Scp, direction: Direction::Upload, name: "a".into(), from_dir: "/home/me".into(), to_dir: "/srv".into() };
        assert_eq!(spec.shorten("scp: dest open \"/srv/a\": Permission denied"), "scp: dest open \"a\": Permission denied");
    }

    #[test]
    fn progress_keeps_the_latest_line_and_the_errors() {
        let mut p = Progress::default();
        let mut s = LineSplitter::default();
        s.feed(b"a.iso   1% 1MB\ra.iso  5", &mut p);
        assert_eq!(p.line, "a.iso 1% 1MB");
        s.feed(b"0% 9MB\r\nscp: disk full\r\n", &mut p);
        assert_eq!(p.line, "scp: disk full");
        assert_eq!(p.tail, ["scp: disk full"]);
    }

    /// Drives a real PTY end to end: output shows up on the emulated
    /// screen, typed keys reach the program, terminal queries get answered,
    /// and the exit is noticed.
    #[cfg(unix)]
    #[test]
    fn session_round_trip_on_a_pty() {
        let dirty = Dirty::default();
        let script = r#"stty -echo; printf 'ready\033[6n'; IFS= read -rd R pos; IFS= read -r line; printf '\ngot:%s' "$line"; sleep 0.2; exit 3"#;
        let none = Mux { alias: "t".into(), socket: None };
        let mut s = Session::spawn("t", none, "bash", &["-c".to_string(), script.to_string()], &dirty).unwrap();
        let wait = |s: &mut Session, what: &dyn Fn(&mut Session) -> bool| {
            let start = Instant::now();
            while !what(s) {
                assert!(start.elapsed() < Duration::from_secs(10), "timed out; screen: {}", screen(s));
                thread::sleep(Duration::from_millis(5));
            }
        };
        fn screen(s: &Session) -> String {
            s.term().grid().display_iter().map(|c| c.c).collect()
        }
        wait(&mut s, &|s| screen(s).contains("ready"));
        for c in "hi".chars() {
            s.send_key(&key(KeyCode::Char(c), KeyModifiers::NONE));
        }
        s.send_key(&key(KeyCode::Enter, KeyModifiers::NONE));
        wait(&mut s, &|s| screen(s).contains("got:hi"));
        wait(&mut s, &|s| {
            s.poll();
            !s.is_open()
        });
        assert!(dirty.load(Ordering::Relaxed));
    }
}
