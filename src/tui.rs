//! The deploy TUI (ratatui). It is only a *viewer* of a detached remote session: leaving it
//! (detach) just drops the ssh stream, so no bandwidth is used while detached, and the build keeps
//! running on the host. `tapepack --attach` brings the view back at any time.

use crate::session::{self, Msg, Outcome, Remote, REPLAY_BYTES};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const MAX_LINES: usize = 20_000;
const AUTO_RECONNECT_EVERY: Duration = Duration::from_secs(5);
const AUTO_RECONNECT_MAX: u32 = 12;

// ---------------------------------------------------------------------------------------------
// Log buffer: turns raw build output into displayable lines
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Esc {
    None,
    Esc,
    Csi,
    Osc,
    OscEsc,
    Skip1,
}

/// Raw bytes in, plain lines out: ANSI escapes are dropped, `\r` rewrites the current line
/// (progress bars), tabs are expanded, and UTF-8 split across chunks is reassembled.
pub struct LogBuf {
    lines: Vec<String>,
    cur: String,
    pending: Vec<u8>,
    esc: Esc,
    cr: bool,
}

impl LogBuf {
    pub fn new() -> LogBuf {
        LogBuf { lines: vec![], cur: String::new(), pending: vec![], esc: Esc::None, cr: false }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        let valid = match std::str::from_utf8(&self.pending) {
            Ok(s) => s.len(),
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => self.pending.len(),
        };
        let chunk = String::from_utf8_lossy(&self.pending[..valid]).into_owned();
        self.pending.drain(..valid);
        for ch in chunk.chars() {
            self.push_char(ch);
        }
    }

    fn newline(&mut self) {
        self.lines.push(std::mem::take(&mut self.cur));
        self.cr = false;
        if self.lines.len() > MAX_LINES {
            self.lines.drain(..MAX_LINES / 4);
        }
    }

    fn push_char(&mut self, ch: char) {
        match self.esc {
            Esc::Esc => {
                self.esc = match ch {
                    '[' => Esc::Csi,
                    ']' => Esc::Osc,
                    '(' | ')' | '*' | '+' => Esc::Skip1,
                    _ => Esc::None,
                };
            }
            Esc::Csi => {
                if ('@'..='~').contains(&ch) {
                    self.esc = Esc::None;
                }
            }
            Esc::Osc => {
                if ch == '\x07' {
                    self.esc = Esc::None;
                } else if ch == '\x1b' {
                    self.esc = Esc::OscEsc;
                }
            }
            Esc::OscEsc | Esc::Skip1 => self.esc = Esc::None,
            Esc::None => match ch {
                '\x1b' => self.esc = Esc::Esc,
                '\n' => self.newline(),
                '\r' => self.cr = true,
                '\t' => self.put("    "),
                c if c.is_control() => {}
                c => {
                    let mut b = [0u8; 4];
                    self.put(c.encode_utf8(&mut b));
                }
            },
        }
    }

    fn put(&mut self, s: &str) {
        if self.cr {
            self.cur.clear();
            self.cr = false;
        }
        self.cur.push_str(s);
    }

    /// Completed lines plus the unfinished one.
    pub fn len(&self) -> usize {
        self.lines.len() + 1
    }

    pub fn line(&self, i: usize) -> &str {
        if i < self.lines.len() { &self.lines[i] } else { &self.cur }
    }

    pub fn last_lines(&self, n: usize) -> Vec<String> {
        let total = self.len();
        (total.saturating_sub(n)..total).map(|i| self.line(i).to_string()).filter(|l| !l.is_empty()).collect()
    }
}

fn wrap(line: &str, width: usize) -> Vec<&str> {
    if width == 0 || line.chars().count() <= width {
        return vec![line];
    }
    let mut out = vec![];
    let mut start = 0;
    let mut n = 0;
    for (i, _) in line.char_indices() {
        if n == width {
            out.push(&line[start..i]);
            start = i;
            n = 0;
        }
        n += 1;
    }
    out.push(&line[start..]);
    out
}

fn human(n: u64) -> String {
    const U: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{} B", n) } else { format!("{:.1} {}", v, U[i]) }
}

// ---------------------------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------------------------

#[derive(Clone, PartialEq, Debug)]
enum Conn {
    Connecting,
    Connected,
    Lost(String),
    Closed,
}

#[derive(Debug, PartialEq)]
enum Action {
    None,
    Detach,
    Reconnect,
    Cancel,
    Download,
    /// Send `App::pending_pw` to the host (taken, and wiped, by the event loop).
    SendPw,
    /// Refuse the pending sudo prompt.
    DenyPw,
    SetAuto(bool),
}

struct App {
    id: String,
    host: String,
    log: LogBuf,
    meta: Vec<(String, String)>,
    state: String,
    conn: Conn,
    done: bool,
    base_off: u64,
    received: u64,
    artifacts: Vec<(u64, String)>,
    scroll: usize,
    log_h: usize,
    note: Option<(String, Instant)>,
    confirm_cancel: bool,
    downloading: bool,
    downloaded: bool,
    auto_fetch: bool,
    auto_fetch_started: bool,
    gen: u32,
    lost_at: Option<Instant>,
    retries: u32,
    last_diag: String,
    /// sudo prompt the build is waiting on, while the password dialog is open.
    ask: Option<String>,
    /// What has been typed so far. Never rendered, only its length.
    input: String,
    /// Handed to the event loop by `Action::SendPw`.
    pending_pw: Option<String>,
    /// Auto-pass: the daemon on the host answers sudo from memory.
    auto: bool,
    /// "remember this password for auto-pass" checkbox of the dialog.
    remember: bool,
    confirm_auto: bool,
}

impl App {
    fn new(id: &str, host: &str, auto_fetch: bool) -> App {
        App {
            id: id.to_string(),
            host: host.to_string(),
            log: LogBuf::new(),
            meta: vec![],
            state: "connecting".into(),
            conn: Conn::Connecting,
            done: false,
            base_off: 0,
            received: 0,
            artifacts: vec![],
            scroll: 0,
            log_h: 20,
            note: None,
            confirm_cancel: false,
            downloading: false,
            downloaded: false,
            auto_fetch,
            auto_fetch_started: false,
            gen: 0,
            lost_at: None,
            retries: 0,
            last_diag: String::new(),
            ask: None,
            input: String::new(),
            pending_pw: None,
            auto: false,
            remember: false,
            confirm_auto: false,
        }
    }

    /// Overwrites the typed password before dropping it.
    fn wipe_input(&mut self) {
        let n = self.input.len();
        self.input.clear();
        self.input.extend(std::iter::repeat('\0').take(n));
        self.input.clear();
    }

    fn note(&mut self, s: impl Into<String>) {
        self.note = Some((s.into(), Instant::now()));
    }

    fn meta(&self, k: &str) -> &str {
        self.meta.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str()).unwrap_or("")
    }

    fn on_msg(&mut self, gen: u32, m: Msg) {
        match m {
            Msg::DownloadDone(r) => {
                self.downloading = false;
                match r {
                    Ok(_) => {
                        self.downloaded = true;
                        self.note("Artifacts downloaded.");
                    }
                    Err(e) => self.note(format!("Download failed: {}", e)),
                }
                return;
            }
            Msg::CancelDone(r) => {
                match r {
                    Ok(s) => self.note(format!("Cancel: {}", s)),
                    Err(e) => self.note(format!("Cancel failed: {}", e)),
                }
                return;
            }
            Msg::PwDone(r) => {
                match r {
                    Ok(s) => self.note(format!("sudo password {}.", s)),
                    Err(e) => self.note(format!("Password not delivered: {}", e)),
                }
                return;
            }
            Msg::AutoDone(r) => {
                match r {
                    Ok(on) => {
                        self.auto = on;
                        self.note(if on {
                            "Auto-pass ON: the host daemon answers sudo from memory (first time you are asked once)."
                        } else {
                            "Auto-pass OFF: the daemon forgot the password."
                        });
                    }
                    Err(e) => self.note(format!("Auto-pass: {}", e)),
                }
                return;
            }
            _ => {}
        }
        if gen != self.gen {
            return;
        }
        match m {
            Msg::Log(b) => {
                self.conn = Conn::Connected;
                self.received += b.len() as u64;
                self.log.feed(&b);
            }
            Msg::Meta(k, v) => {
                self.conn = Conn::Connected;
                self.meta.retain(|(a, _)| *a != k);
                self.meta.push((k, v));
            }
            Msg::Trunc(n) => self.base_off = n,
            Msg::State(s) => {
                self.conn = Conn::Connected;
                self.retries = 0;
                self.state = s;
            }
            Msg::Artifact(n, name) => self.artifacts.push((n, name)),
            Msg::Done => {
                self.done = true;
                self.conn = Conn::Closed;
            }
            Msg::Ask(p) => {
                self.conn = Conn::Connected;
                self.wipe_input();
                self.confirm_auto = false;
                self.remember = self.auto;
                self.ask = Some(p);
            }
            Msg::AskEnd => {
                self.ask = None;
                self.wipe_input();
            }
            Msg::Auto(on) => self.auto = on,
            Msg::Diag(d) => self.last_diag = d,
            Msg::Closed => {
                if !self.done {
                    let why = if self.last_diag.is_empty() { "connection closed".to_string() } else { self.last_diag.clone() };
                    self.conn = Conn::Lost(why);
                    self.lost_at = Some(Instant::now());
                }
            }
            _ => {}
        }
    }

    fn running(&self) -> bool {
        !self.done && (self.state == "running" || self.state == "connecting")
    }

    /// Absolute byte offset to resume streaming from.
    fn resume_offset(&self) -> i64 {
        (self.base_off + self.received) as i64
    }

    fn on_key(&mut self, code: KeyCode, mods: KeyModifiers) -> Action {
        // the sudo dialog owns the keyboard: everything typed is the password (only Ctrl-C detaches)
        if self.ask.is_some() {
            return match code {
                KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => Action::Detach,
                KeyCode::Char('u') if mods.contains(KeyModifiers::CONTROL) => {
                    self.wipe_input();
                    Action::None
                }
                KeyCode::Enter => {
                    self.ask = None;
                    if self.input.is_empty() {
                        Action::DenyPw
                    } else {
                        self.pending_pw = Some(std::mem::take(&mut self.input));
                        Action::SendPw
                    }
                }
                KeyCode::Esc => {
                    self.ask = None;
                    self.wipe_input();
                    self.note("Refused the sudo prompt; the build will see it fail.");
                    Action::DenyPw
                }
                KeyCode::Tab => {
                    self.remember = !self.remember;
                    Action::None
                }
                KeyCode::Backspace => {
                    self.input.pop();
                    Action::None
                }
                KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => {
                    self.input.push(c);
                    Action::None
                }
                _ => Action::None,
            };
        }
        if self.confirm_auto {
            self.confirm_auto = false;
            return if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                Action::SetAuto(true)
            } else {
                self.note("Auto-pass not enabled.");
                Action::None
            };
        }
        if self.confirm_cancel {
            self.confirm_cancel = false;
            return if matches!(code, KeyCode::Char('y') | KeyCode::Char('Y')) {
                self.note("Cancelling the build on the host...");
                Action::Cancel
            } else {
                self.note("Cancel aborted.");
                Action::None
            };
        }
        let page = self.log_h.saturating_sub(1).max(1);
        let max = self.log.len().saturating_sub(1);
        match code {
            KeyCode::Char('c') if mods.contains(KeyModifiers::CONTROL) => Action::Detach,
            KeyCode::Char('d') | KeyCode::Char('q') | KeyCode::Esc => Action::Detach,
            KeyCode::Char('p') | KeyCode::Char('P') => {
                if self.auto {
                    Action::SetAuto(false)
                } else if self.done {
                    self.note("The build has finished; nothing will ask for sudo any more.");
                    Action::None
                } else {
                    self.confirm_auto = true;
                    Action::None
                }
            }
            KeyCode::Char('x') => {
                if self.running() {
                    self.confirm_cancel = true;
                } else {
                    self.note("Nothing to cancel: the build is not running.");
                }
                Action::None
            }
            KeyCode::Char('s') => {
                if self.downloading {
                    self.note("Download already in progress.");
                    Action::None
                } else if self.artifacts.is_empty() {
                    self.note(if self.done { "This session produced no artifacts." } else { "No artifacts yet: the build has not finished." });
                    Action::None
                } else {
                    self.note("Downloading artifacts...");
                    Action::Download
                }
            }
            KeyCode::Char('r') => match self.conn {
                Conn::Lost(_) => Action::Reconnect,
                _ => {
                    self.note("Already connected.");
                    Action::None
                }
            },
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll = (self.scroll + 1).min(max);
                Action::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll = self.scroll.saturating_sub(1);
                Action::None
            }
            KeyCode::PageUp => {
                self.scroll = (self.scroll + page).min(max);
                Action::None
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(page);
                Action::None
            }
            KeyCode::Home | KeyCode::Char('g') => {
                self.scroll = max;
                Action::None
            }
            KeyCode::End | KeyCode::Char('G') | KeyCode::Char('f') => {
                self.scroll = 0;
                Action::None
            }
            _ => Action::None,
        }
    }

    fn tick(&mut self) -> Action {
        if let Some((_, t)) = &self.note {
            if t.elapsed() > Duration::from_secs(6) {
                self.note = None;
            }
        }
        if let (Conn::Lost(_), Some(t)) = (&self.conn, self.lost_at) {
            if !self.done && self.retries < AUTO_RECONNECT_MAX && t.elapsed() >= AUTO_RECONNECT_EVERY {
                self.retries += 1;
                return Action::Reconnect;
            }
        }
        if self.done && self.auto_fetch && !self.auto_fetch_started && !self.artifacts.is_empty() {
            self.auto_fetch_started = true;
            if self.state == "success" {
                self.note("Build succeeded; downloading artifacts...");
            } else {
                self.note("Build did not succeed; downloading its logs...");
            }
            return Action::Download;
        }
        Action::None
    }

    // ---- rendering ----

    fn state_style(&self) -> Style {
        let c = match self.state.split(' ').next().unwrap_or("") {
            "running" => Color::Yellow,
            "success" => Color::Green,
            "failed" | "lost" => Color::Red,
            "cancelled" => Color::Magenta,
            _ => Color::Gray,
        };
        Style::new().fg(c).add_modifier(Modifier::BOLD)
    }

    fn draw(&mut self, f: &mut Frame) {
        let [head, body, foot] =
            Layout::vertical([Constraint::Length(4), Constraint::Min(3), Constraint::Length(2)]).areas(f.area());

        // header
        let conn = match &self.conn {
            Conn::Connecting => Span::styled("connecting…", Style::new().fg(Color::Gray)),
            Conn::Connected => Span::styled("attached", Style::new().fg(Color::Green)),
            Conn::Closed => Span::styled("stream closed", Style::new().fg(Color::Gray)),
            Conn::Lost(why) => {
                let left = if self.retries < AUTO_RECONNECT_MAX {
                    self.lost_at.map(|t| AUTO_RECONNECT_EVERY.saturating_sub(t.elapsed()).as_secs() + 1).unwrap_or(0)
                } else {
                    0
                };
                let txt = if self.retries < AUTO_RECONNECT_MAX {
                    format!("connection lost ({}), retrying in {}s — build keeps running", why, left)
                } else {
                    format!("connection lost ({}) — press r to retry; build keeps running", why)
                };
                Span::styled(txt, Style::new().fg(Color::Red))
            }
        };
        let head_lines = vec![
            Line::from(vec![
                Span::styled(" tapepack ", Style::new().add_modifier(Modifier::BOLD | Modifier::REVERSED)),
                Span::raw(format!(" {}  on {}", self.id, self.host)),
            ]),
            Line::from(vec![
                Span::raw(" state: "),
                Span::styled(format!("● {}", self.state), self.state_style()),
                Span::raw("   "),
                conn,
                if self.auto {
                    Span::styled("   sudo auto-pass: ON", Style::new().fg(Color::Yellow))
                } else {
                    Span::raw("")
                },
            ]),
            Line::from(Span::styled(
                format!(
                    " started {}   log {}{}",
                    if self.meta("started").is_empty() { "?" } else { self.meta("started") },
                    human(self.base_off + self.received),
                    if self.base_off > 0 { format!(" (first {} skipped)", human(self.base_off)) } else { String::new() }
                ),
                Style::new().fg(Color::DarkGray),
            )),
        ];
        let mut head_lines = head_lines;
        if !self.artifacts.is_empty() {
            let art = self.artifacts.iter().map(|(n, name)| format!("{} ({})", name, human(*n))).collect::<Vec<_>>().join(", ");
            head_lines.push(Line::from(vec![
                Span::raw(" artifacts: "),
                Span::styled(art, Style::new().add_modifier(Modifier::BOLD)),
                if self.downloaded {
                    Span::styled("  ✔ downloaded", Style::new().fg(Color::Green))
                } else if self.downloading {
                    Span::styled("  downloading…", Style::new().fg(Color::Cyan))
                } else {
                    Span::styled("  (s to download)", Style::new().fg(Color::DarkGray))
                },
            ]));
        }
        f.render_widget(Paragraph::new(head_lines), head);

        // log
        let title = if self.scroll == 0 {
            " output (following) ".to_string()
        } else {
            format!(" output (scrolled {} lines up — End to follow) ", self.scroll)
        };
        let block = Block::bordered().title(title);
        let inner = block.inner(body);
        f.render_widget(block, body);
        self.log_h = inner.height as usize;
        let w = inner.width as usize;
        let h = inner.height as usize;
        let total = self.log.len();
        let end = total.saturating_sub(self.scroll.min(total - 1));
        let mut rows: Vec<(String, Style)> = vec![];
        let mut idx = end;
        while rows.len() < h && idx > 0 {
            idx -= 1;
            let l = self.log.line(idx);
            let style = line_style(l);
            for seg in wrap(l, w).into_iter().rev() {
                rows.push((seg.to_string(), style));
            }
        }
        rows.truncate(h);
        rows.reverse();
        let lines: Vec<Line> = rows.into_iter().map(|(s, st)| Line::from(Span::styled(s, st))).collect();
        f.render_widget(Paragraph::new(lines), inner);

        // footer
        let msg = if self.confirm_auto {
            Span::styled(
                " Let the host daemon type your sudo password automatically for this build? It is kept in memory only. (y/n) ",
                Style::new().fg(Color::Black).bg(Color::Yellow),
            )
        } else if self.confirm_cancel {
            Span::styled(" Cancel the build on the host? (y/n) ", Style::new().fg(Color::Black).bg(Color::Yellow))
        } else if let Some((n, _)) = &self.note {
            Span::styled(format!(" {}", n), Style::new().fg(Color::Cyan))
        } else if self.done && self.state == "success" {
            Span::styled(" ✔ Build succeeded.", Style::new().fg(Color::Green))
        } else if self.done {
            Span::styled(format!(" ✘ Build ended: {}", self.state), Style::new().fg(Color::Red))
        } else {
            Span::raw("")
        };
        let keys = if self.done {
            " s download   ↑/↓ PgUp/PgDn scroll   End follow   q quit"
        } else {
            " d detach   x cancel build   P sudo auto-pass   s download   ↑/↓ PgUp/PgDn scroll   End follow"
        };
        f.render_widget(
            Paragraph::new(vec![Line::from(msg), Line::from(Span::styled(keys, Style::new().fg(Color::DarkGray)))]),
            foot,
        );

        if let Some(prompt) = &self.ask {
            let area = f.area();
            let w = area.width.min(64);
            let h = 8u16.min(area.height);
            let r = Rect::new(area.x + (area.width.saturating_sub(w)) / 2, area.y + (area.height.saturating_sub(h)) / 2, w, h);
            f.render_widget(Clear, r);
            let block = Block::bordered()
                .title(" sudo password needed ")
                .border_style(Style::new().fg(Color::Yellow));
            let inner = block.inner(r);
            f.render_widget(block, r);
            let dots = "•".repeat(self.input.chars().count().min(inner.width.saturating_sub(4) as usize));
            let lines = vec![
                Line::from(Span::styled(prompt.clone(), Style::new().add_modifier(Modifier::BOLD))),
                Line::from(vec![Span::raw("> "), Span::styled(dots, Style::new().fg(Color::Cyan)), Span::styled("▏", Style::new().fg(Color::Cyan))]),
                Line::from(""),
                Line::from(Span::raw(format!(
                    "[{}] remember for auto-pass (Tab)",
                    if self.remember { "x" } else { " " }
                ))),
                Line::from(Span::styled("Enter send   Esc refuse   Ctrl-U clear", Style::new().fg(Color::DarkGray))),
            ];
            f.render_widget(Paragraph::new(lines), inner);
        }
    }
}

fn line_style(l: &str) -> Style {
    let t = l.trim_start();
    if t.starts_with("==>") {
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
    } else if t.starts_with("ERROR") || t.starts_with("error") || t.starts_with("Error") {
        Style::new().fg(Color::Red)
    } else if t.starts_with("warning") || t.starts_with("WARNING") || t.starts_with("Warning") {
        Style::new().fg(Color::Yellow)
    } else {
        Style::new()
    }
}

// ---------------------------------------------------------------------------------------------
// Event loop
// ---------------------------------------------------------------------------------------------

struct TermGuard;
impl Drop for TermGuard {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

pub struct Opts {
    pub remote: Remote,
    pub id: String,
    pub out_dir: PathBuf,
    pub auto_fetch: bool,
    pub full_log: bool,
}

fn connect(opts: &Opts, app: &mut App, tx: &Sender<(u32, Msg)>, child: &mut Option<std::process::Child>, offset: i64) {
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    app.gen += 1;
    app.conn = Conn::Connecting;
    app.last_diag.clear();
    match session::spawn_follow(&opts.remote, &opts.id, offset, REPLAY_BYTES, tx.clone(), app.gen) {
        Ok(c) => *child = Some(c),
        Err(e) => {
            app.conn = Conn::Lost(e);
            app.lost_at = Some(Instant::now());
        }
    }
}

/// Runs the TUI until the user detaches or quits. The build is never touched by leaving.
pub fn run(opts: Opts) -> Result<Outcome, String> {
    let (tx, rx): (Sender<(u32, Msg)>, Receiver<(u32, Msg)>) = mpsc::channel();
    let mut app = App::new(&opts.id, &opts.remote.host, opts.auto_fetch);
    let mut terminal = ratatui::try_init().map_err(|e| format!("cannot start the terminal UI: {}", e))?;
    let _guard = TermGuard;
    let mut child: Option<std::process::Child> = None;
    connect(&opts, &mut app, &tx, &mut child, if opts.full_log { 0 } else { -1 });

    let outcome = loop {
        while let Ok((g, m)) = rx.try_recv() {
            app.on_msg(g, m);
        }
        terminal.draw(|f| app.draw(f)).map_err(|e| e.to_string())?;

        let mut action = Action::None;
        if event::poll(Duration::from_millis(100)).map_err(|e| e.to_string())? {
            if let Event::Key(k) = event::read().map_err(|e| e.to_string())? {
                if k.kind == KeyEventKind::Press {
                    action = app.on_key(k.code, k.modifiers);
                }
            }
        }
        if action == Action::None {
            action = app.tick();
        }
        match action {
            Action::None => {}
            Action::Detach => {
                break if app.done {
                    Outcome::Finished { state: app.state.clone(), downloaded: app.downloaded, tail: app.log.last_lines(25) }
                } else {
                    Outcome::Detached
                };
            }
            Action::Reconnect => {
                let off = app.resume_offset();
                connect(&opts, &mut app, &tx, &mut child, off);
            }
            Action::Cancel => {
                let (remote, id, tx2) = (opts.remote.batch(), opts.id.clone(), tx.clone());
                thread::spawn(move || {
                    let _ = tx2.send((0, Msg::CancelDone(remote.cancel(&id))));
                });
            }
            Action::SendPw => {
                if let Some(pw) = app.pending_pw.take() {
                    let remember = app.remember;
                    let (remote, id, tx2) = (opts.remote.batch(), opts.id.clone(), tx.clone());
                    thread::spawn(move || {
                        let mut pw = pw;
                        let r = remote.send_password(&id, &pw, remember);
                        pw.clear();
                        let _ = tx2.send((0, Msg::PwDone(r)));
                    });
                }
            }
            Action::DenyPw => {
                let (remote, id) = (opts.remote.batch(), opts.id.clone());
                thread::spawn(move || {
                    let _ = remote.deny_password(&id);
                });
            }
            Action::SetAuto(on) => {
                let (remote, id, tx2) = (opts.remote.batch(), opts.id.clone(), tx.clone());
                thread::spawn(move || {
                    let _ = tx2.send((0, Msg::AutoDone(remote.set_auto(&id, on))));
                });
            }
            Action::Download => {
                app.downloading = true;
                let (remote, id, out, tx2) = (opts.remote.batch(), opts.id.clone(), opts.out_dir.clone(), tx.clone());
                thread::spawn(move || {
                    let _ = tx2.send((0, Msg::DownloadDone(remote.fetch(&id, &out))));
                });
            }
        }
    };

    // Detach = drop the ssh stream. Nothing else is sent to the host.
    if let Some(mut c) = child.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn screen(app: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        let buf = t.backend().buffer().clone();
        let mut s = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                s.push_str(buf[(x, y)].symbol());
            }
            s.push('\n');
        }
        s
    }

    #[test]
    fn logbuf_basics() {
        let mut b = LogBuf::new();
        b.feed(b"hello\nwor");
        b.feed(b"ld\n");
        assert_eq!(b.line(0), "hello");
        assert_eq!(b.line(1), "world");
    }

    #[test]
    fn logbuf_strips_ansi_and_handles_cr() {
        let mut b = LogBuf::new();
        b.feed(b"\x1b[1;32mgreen\x1b[0m\n");
        b.feed(b"progress 10%\rprogress 100%\n");
        b.feed(b"crlf line\r\nnext\n");
        b.feed(b"\x1b]0;title\x07after-osc\n");
        assert_eq!(b.line(0), "green");
        assert_eq!(b.line(1), "progress 100%");
        assert_eq!(b.line(2), "crlf line");
        assert_eq!(b.line(3), "next");
        assert_eq!(b.line(4), "after-osc");
    }

    #[test]
    fn logbuf_utf8_split_across_chunks() {
        let s = "héllo ✔\n".as_bytes();
        let mut b = LogBuf::new();
        for chunk in s.chunks(2) {
            b.feed(chunk);
        }
        assert_eq!(b.line(0), "héllo ✔");
    }

    #[test]
    fn wrap_keeps_everything() {
        let parts = wrap("abcdefghij", 4);
        assert_eq!(parts, vec!["abcd", "efgh", "ij"]);
        assert_eq!(wrap("ab", 4), vec!["ab"]);
    }

    #[test]
    fn renders_header_log_and_footer() {
        let mut app = App::new("pkg-1", "me@host", true);
        app.on_msg(0, Msg::Meta("started".into(), "2026-12-20T12:00:00Z".into()));
        app.on_msg(0, Msg::State("running".into()));
        app.on_msg(0, Msg::Log(b"==> [1/3] Executing remote build...\ncompiling foo\n".to_vec()));
        let s = screen(&mut app, 90, 14);
        assert!(s.contains("pkg-1") && s.contains("me@host"), "{}", s);
        assert!(s.contains("running") && s.contains("attached"), "{}", s);
        assert!(s.contains("compiling foo"), "{}", s);
        assert!(s.contains("d detach"), "{}", s);
    }

    #[test]
    fn success_offers_download_and_auto_fetches_once() {
        let mut app = App::new("p-1", "h", true);
        app.on_msg(0, Msg::State("success".into()));
        app.on_msg(0, Msg::Artifact(2048, "p.tar.zst".into()));
        app.on_msg(0, Msg::Done);
        assert_eq!(app.tick(), Action::Download);
        assert_eq!(app.tick(), Action::None);
        let s = screen(&mut app, 90, 10);
        assert!(s.contains("p.tar.zst"), "{}", s);
        app.on_msg(0, Msg::DownloadDone(Ok(String::new())));
        assert!(screen(&mut app, 90, 10).contains("downloaded"));
    }

    #[test]
    fn failed_build_still_downloads_its_logs() {
        let mut app = App::new("p-1", "h", true);
        app.on_msg(0, Msg::State("failed 2".into()));
        app.on_msg(0, Msg::Artifact(900, "p-issues.log".into()));
        app.on_msg(0, Msg::Done);
        assert_eq!(app.tick(), Action::Download);
    }

    #[test]
    fn attach_does_not_auto_download() {
        let mut app = App::new("p-1", "h", false);
        app.on_msg(0, Msg::State("success".into()));
        app.on_msg(0, Msg::Artifact(1, "p.tar.zst".into()));
        app.on_msg(0, Msg::Done);
        assert_eq!(app.tick(), Action::None);
        assert_eq!(app.on_key(KeyCode::Char('s'), KeyModifiers::NONE), Action::Download);
    }

    #[test]
    fn keys_detach_and_cancel_confirm() {
        let mut app = App::new("p-1", "h", false);
        app.on_msg(0, Msg::State("running".into()));
        assert_eq!(app.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL), Action::Detach);
        assert_eq!(app.on_key(KeyCode::Char('x'), KeyModifiers::NONE), Action::None);
        assert!(app.confirm_cancel);
        assert_eq!(app.on_key(KeyCode::Char('n'), KeyModifiers::NONE), Action::None);
        assert!(!app.confirm_cancel);
        app.on_key(KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.on_key(KeyCode::Char('y'), KeyModifiers::NONE), Action::Cancel);
    }

    #[test]
    fn lost_connection_reconnects_from_where_it_stopped() {
        let mut app = App::new("p-1", "h", false);
        app.on_msg(0, Msg::Trunc(1000));
        app.on_msg(0, Msg::State("running".into()));
        app.on_msg(0, Msg::Log(vec![b'x'; 50]));
        app.on_msg(0, Msg::Diag("ssh: connection reset".into()));
        app.on_msg(0, Msg::Closed);
        assert!(matches!(app.conn, Conn::Lost(_)));
        assert_eq!(app.resume_offset(), 1050);
        assert_eq!(app.on_key(KeyCode::Char('r'), KeyModifiers::NONE), Action::Reconnect);
        assert!(screen(&mut app, 100, 10).contains("connection lost"));
    }

    #[test]
    fn stale_stream_messages_are_ignored() {
        let mut app = App::new("p-1", "h", false);
        app.gen = 2;
        app.on_msg(1, Msg::Log(b"old\n".to_vec()));
        assert_eq!(app.received, 0);
        app.on_msg(2, Msg::Log(b"new\n".to_vec()));
        assert_eq!(app.received, 4);
    }

    #[test]
    fn sudo_prompt_captures_keys_and_never_shows_the_password() {
        let mut app = App::new("s", "h", false);
        app.on_msg(0, Msg::Ask("[sudo] password for me:".into()));
        assert_eq!(app.on_key(KeyCode::Char('q'), KeyModifiers::NONE), Action::None); // typed, not "quit"
        assert_eq!(app.on_key(KeyCode::Char('P'), KeyModifiers::NONE), Action::None); // typed, not auto-pass
        for c in "w0rd".chars() {
            app.on_key(KeyCode::Char(c), KeyModifiers::NONE);
        }
        let shown = screen(&mut app, 100, 30);
        assert!(shown.contains("sudo password needed") && shown.contains("[sudo] password for me:"));
        assert!(!shown.contains("qPw0rd") && !shown.contains("w0rd"));
        assert!(shown.contains("••••••"));
        assert_eq!(app.on_key(KeyCode::Enter, KeyModifiers::NONE), Action::SendPw);
        assert_eq!(app.pending_pw.as_deref(), Some("qPw0rd"));
        assert!(app.ask.is_none() && app.input.is_empty());
    }

    #[test]
    fn sudo_prompt_escape_denies_and_ctrl_c_still_detaches() {
        let mut app = App::new("s", "h", false);
        app.on_msg(0, Msg::Ask("pw:".into()));
        app.on_key(KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.on_key(KeyCode::Esc, KeyModifiers::NONE), Action::DenyPw);
        assert!(app.pending_pw.is_none() && app.input.is_empty());
        app.on_msg(0, Msg::Ask("pw:".into()));
        assert_eq!(app.on_key(KeyCode::Char('c'), KeyModifiers::CONTROL), Action::Detach);
        app.on_msg(0, Msg::Ask("pw:".into()));
        assert_eq!(app.on_key(KeyCode::Enter, KeyModifiers::NONE), Action::DenyPw); // empty = refuse
    }

    #[test]
    fn p_toggles_auto_pass_with_confirmation() {
        let mut app = App::new("s", "h", false);
        app.state = "running".into();
        assert_eq!(app.on_key(KeyCode::Char('p'), KeyModifiers::NONE), Action::None);
        assert!(app.confirm_auto);
        assert!(screen(&mut app, 140, 20).contains("automatically"));
        assert_eq!(app.on_key(KeyCode::Char('y'), KeyModifiers::NONE), Action::SetAuto(true));
        app.on_msg(0, Msg::AutoDone(Ok(true)));
        assert!(screen(&mut app, 100, 20).contains("auto-pass: ON"));
        assert_eq!(app.on_key(KeyCode::Char('P'), KeyModifiers::NONE), Action::SetAuto(false));
        app.on_msg(0, Msg::AutoDone(Ok(false)));
        app.on_key(KeyCode::Char('P'), KeyModifiers::NONE);
        assert_eq!(app.on_key(KeyCode::Char('n'), KeyModifiers::NONE), Action::None);
        assert!(!app.auto);
    }

    #[test]
    fn scrolling_clamps() {
        let mut app = App::new("p-1", "h", false);
        app.on_msg(0, Msg::Log(b"a\nb\nc\n".to_vec()));
        for _ in 0..50 {
            app.on_key(KeyCode::Up, KeyModifiers::NONE);
        }
        assert!(app.scroll <= app.log.len() - 1);
        app.on_key(KeyCode::End, KeyModifiers::NONE);
        assert_eq!(app.scroll, 0);
        screen(&mut app, 60, 10); // must not panic when scrolled past the top
    }
}
