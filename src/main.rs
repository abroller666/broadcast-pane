//! Herdr plugin popup that broadcasts every keystroke typed into it to the
//! panes of the current tab, much like tmux `synchronize-panes`.
//!
//! - `broadcast-pane open` (the plugin action) opens the console popup.
//! - `broadcast-pane` is the console: type here to broadcast.
//! - `broadcast-pane picker` is the target picker popup (Ctrl+] in the
//!   console), listing the tab's panes one per row.
//!
//! Herdr shows one popup at a time and cannot resize it, so the console and
//! the taller picker replace each other: the closing one saves the state and
//! starts `broadcast-pane reopen`, which opens the other once it is gone.

mod echo;
mod herdr;
mod input;
mod picker;
mod state;
mod targets;

use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::termios::{self, SetArg, Termios};
use unicode_width::UnicodeWidthStr;

use echo::Echo;
use herdr::Herdr;
use input::Decoder;
use picker::{Pick, Picker};
use state::State;
use targets::Target;

/// Restores the terminal settings when dropped, including on panic.
struct RawMode(Termios);

impl RawMode {
    fn enable() -> Result<Self, String> {
        let stdin = std::io::stdin();
        let saved = termios::tcgetattr(stdin.as_fd()).map_err(|e| format!("tcgetattr: {e}"))?;
        let mut raw = saved.clone();
        termios::cfmakeraw(&mut raw);
        // TCSANOW keeps keys typed while the popup was opening.
        termios::tcsetattr(stdin.as_fd(), SetArg::TCSANOW, &raw)
            .map_err(|e| format!("tcsetattr: {e}"))?;
        Ok(Self(saved))
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(std::io::stdin().as_fd(), SetArg::TCSADRAIN, &self.0);
    }
}

/// Terminal size as (columns, rows), or 80x3 if it cannot be read.
fn terminal_size() -> (usize, usize) {
    let mut ws: nix::libc::winsize = unsafe { std::mem::zeroed() };
    // SAFETY: TIOCGWINSZ only writes into the winsize struct we pass.
    let ok =
        unsafe { nix::libc::ioctl(nix::libc::STDOUT_FILENO, nix::libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_col > 0 && ws.ws_row > 0 {
        (usize::from(ws.ws_col), usize::from(ws.ws_row))
    } else {
        (80, 3)
    }
}

/// How long to wait for the rest of an escape sequence cut off at the end of
/// a read before taking it as a lone Esc. Terminals send a key's sequence in
/// one write, so a split is rare and the rest follows almost at once.
const ESCAPE_TIMEOUT_MS: i32 = 50;

/// Whether stdin has input within `ms` milliseconds.
fn readable_within(ms: i32) -> bool {
    let mut fds = nix::libc::pollfd {
        fd: nix::libc::STDIN_FILENO,
        events: nix::libc::POLLIN,
        revents: 0,
    };
    // SAFETY: poll only reads and writes the one pollfd we pass.
    unsafe { nix::libc::poll(&mut fds, 1, ms) != 0 }
}

/// Popup width, as in herdr-plugin.toml.
const POPUP_WIDTH: &str = "60%";
/// Console popup height, as in herdr-plugin.toml.
const CONSOLE_HEIGHT: usize = 5;

/// Picker popup height: border, header, and a row per pane, capped at half
/// the screen.
fn picker_height(panes: usize, screen_rows: usize) -> usize {
    (panes + 3)
        .max(CONSOLE_HEIGHT)
        .min((screen_rows / 2).max(CONSOLE_HEIGHT))
}

/// Number key for the pane at `i`; panes past 9 have none.
fn number(i: usize) -> String {
    if i < 9 {
        (i + 1).to_string()
    } else {
        " ".into()
    }
}

/// The console's first line: where keystrokes go.
fn console_header(targets: &[Target]) -> String {
    let chosen: Vec<String> = targets
        .iter()
        .enumerate()
        .filter(|(_, t)| t.selected)
        .map(|(i, t)| format!("{} {}", number(i), t.label))
        .collect();
    let to = if chosen.is_empty() {
        "\x1b[31mno panes\x1b[0m".to_string()
    } else {
        format!("{}/{} ({})", chosen.len(), targets.len(), chosen.join(", "))
    };
    format!("\x1b[1;33mbroadcast\x1b[0m → {to}  \x1b[2mC-]: select  Esc: quit\x1b[0m")
}

/// Header, the previous line (dim), and the row of the input holding the cursor.
fn draw_console(targets: &[Target], echo: &Echo) {
    const PROMPT: &str = "› ";
    // Leave a column for the cursor at the end of the input line.
    let width = terminal_size().0.saturating_sub(PROMPT.width() + 1);
    let (row, cursor) = echo.cursor_row();
    let (line, col) = echo::view(row, cursor, width);
    let mut out = std::io::stdout().lock();
    let _ = write!(
        out,
        // Autowrap off: a long header is clipped instead of pushing lines down.
        "\x1b[?7l\x1b[2J\x1b[H{}\r\n\x1b[2m  {}\x1b[0m\r\n\x1b[1m{PROMPT}\x1b[0m{line}\x1b[3;{}H",
        console_header(targets),
        echo::tail(&echo.last, width),
        PROMPT.width() + col + 1,
    );
    let _ = out.flush();
}

/// Columns kept for the cwd on a narrow screen, by shortening pane names and
/// then agents.
const CWD_ROOM: usize = 12;
/// What is left of a long agent on a narrow screen, in columns.
const MIN_AGENT_WIDTH: usize = 6;
/// Columns taken by the mark and number at the start of a row.
const ROW_START: usize = 4;
/// Columns between the parts of a row.
const GAP: usize = 2;

/// Column widths of the picker, the same for every row. They come from all
/// panes, not just the shown ones, so scrolling keeps them.
struct Columns {
    /// The most the id and name may take.
    id_room: usize,
    id: usize,
    /// 0 when no pane has an agent: the column is left out.
    agent: usize,
}

impl Columns {
    fn new(targets: &[Target], screen_cols: usize) -> Self {
        let widest =
            |width: &dyn Fn(&Target) -> usize| targets.iter().map(width).max().unwrap_or(0);
        let cwd = widest(&|t| t.cwd.width()).min(CWD_ROOM);
        let room = screen_cols.saturating_sub(ROW_START + GAP + cwd);
        // The agent may take what the shortest names leave.
        let agent = widest(&|t| t.agent.width());
        let agent_room = room.saturating_sub(widest(&|t| t.id_and_name(0).width()) + GAP);
        let agent = agent.min(agent_room.max(MIN_AGENT_WIDTH));
        let id_room = match agent {
            0 => room,
            _ => room.saturating_sub(agent + GAP),
        };
        let id = widest(&|t| t.id_and_name(id_room).width());
        Self { id_room, id, agent }
    }
}

/// `s` padded to `width` columns. `{:<width$}` counts characters instead.
fn pad(s: &str, width: usize) -> String {
    format!("{s}{}", " ".repeat(width.saturating_sub(s.width())))
}

/// One pane of the picker: selected mark, number key, pane id and name,
/// agent, cwd.
fn list_row(i: usize, t: &Target, columns: &Columns, highlighted: bool) -> String {
    let style = match (highlighted, t.selected) {
        (true, _) => "\x1b[7m",
        (false, true) => "",
        (false, false) => "\x1b[90m",
    };
    let mark = if t.selected {
        "\x1b[32m●\x1b[39m"
    } else {
        "○"
    };
    let id = pad(&t.id_and_name(columns.id_room), columns.id + GAP);
    let agent = match columns.agent {
        0 => String::new(),
        width => pad(&targets::truncate(&t.agent, width), width + GAP),
    };
    format!("{style}{mark} {} {id}{agent}{}\x1b[0m", number(i), t.cwd)
}

/// The picker's keys, then one row per pane, scrolled to the cursor.
fn picker_screen(targets: &[Target], picker: &mut Picker, (cols, rows): (usize, usize)) -> String {
    let shown = picker.window(targets.len(), rows.saturating_sub(1).max(1));
    let scroll = if shown.len() < targets.len() {
        format!(
            "  \x1b[2m({}-{}/{})\x1b[0m",
            shown.start + 1,
            shown.end,
            targets.len()
        )
    } else {
        String::new()
    };
    // Autowrap off: long rows are clipped; cursor hidden: the highlight shows it.
    let mut screen = format!(
        "\x1b[?7l\x1b[?25l\x1b[2J\x1b[H\x1b[1;36mselect\x1b[0m{scroll}  \x1b[2m↑↓: move  ␣: toggle  a: all  ⏎: done\x1b[0m"
    );
    let columns = Columns::new(targets, cols);
    for i in shown {
        screen.push_str("\r\n");
        screen.push_str(&list_row(i, &targets[i], &columns, i == picker.cursor));
    }
    screen
}

fn draw_picker(targets: &[Target], picker: &mut Picker) {
    let screen = picker_screen(targets, picker, terminal_size());
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(screen.as_bytes());
    let _ = out.flush();
}

/// Shows an error until a key is pressed; otherwise the popup would close before it can be read.
fn fail(msg: &str) -> ! {
    print!(
        "\x1b[2J\x1b[H\x1b[31mbroadcast-pane: {msg}\x1b[0m\r\n\x1b[2mpress any key to close\x1b[0m"
    );
    let _ = std::io::stdout().flush();
    let _ = std::io::stdin().read(&mut [0u8; 1]);
    std::process::exit(1);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // Commands that run outside a popup report errors on stderr.
    let detached = match args.as_slice() {
        ["open"] => Some(open()),
        ["reopen", entrypoint, height] => Some(reopen(entrypoint, height)),
        _ => None,
    };
    if let Some(result) = detached {
        if let Err(e) = result {
            eprintln!("broadcast-pane: {e}");
            std::process::exit(1);
        }
        return;
    }
    // Raw mode stays on inside `fail`, so a single key press closes the popup.
    let _raw = RawMode::enable().unwrap_or_else(|e| fail(&e));
    let result = match args.as_slice() {
        ["picker"] => run_picker(),
        _ => run_console(),
    };
    if let Err(e) = result {
        state::clear();
        fail(&e);
    }
}

/// The tab the popup was opened over.
fn current_tab(panes: &[targets::PaneInfo]) -> Result<String, String> {
    if let Ok(id) = std::env::var("HERDR_TAB_ID") {
        return Ok(id);
    }
    let ctx = std::env::var("HERDR_PLUGIN_CONTEXT_JSON").unwrap_or_default();
    let ctx = serde_json::from_str(&ctx).unwrap_or_default();
    let pane_id = targets::context_pane_id(&ctx).ok_or("could not find the current pane")?;
    panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .map(|p| p.tab_id.clone())
        .ok_or_else(|| format!("could not find the tab of {pane_id}"))
}

/// The layout of `tab`, if it has panes and Herdr can tell.
fn tab_layout(herdr: &Herdr, panes: &[targets::PaneInfo], tab: &str) -> Option<targets::Layout> {
    let pane = panes.iter().find(|p| p.tab_id == tab)?;
    herdr.layout(&pane.pane_id).ok()
}

fn plugin_id() -> Result<String, String> {
    std::env::var("HERDR_PLUGIN_ID").map_err(|_| "HERDR_PLUGIN_ID is not set".into())
}

/// The plugin action: opens a fresh console popup.
fn open() -> Result<(), String> {
    state::clear();
    Herdr::from_env()?.open_popup(
        &plugin_id()?,
        "console",
        POPUP_WIDTH.into(),
        CONSOLE_HEIGHT.into(),
    )
}

/// Opens the `entrypoint` popup as soon as the current popup has closed.
fn reopen(entrypoint: &str, height: &str) -> Result<(), String> {
    let herdr = Herdr::from_env()?;
    let plugin_id = plugin_id()?;
    let height: usize = height
        .parse()
        .map_err(|_| format!("bad height: {height}"))?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match herdr.open_popup(&plugin_id, entrypoint, POPUP_WIDTH.into(), height.into()) {
            Ok(()) => return Ok(()),
            // Most likely the closing popup is still open.
            Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(30)),
            Err(e) => return Err(e),
        }
    }
}

/// Saves `state` and hands over to the `entrypoint` popup: starts
/// `broadcast-pane reopen` outside this popup, so it survives the popup
/// closing when this process exits.
fn switch_to(state: &State, entrypoint: &str, height: usize) -> Result<(), String> {
    state::save(state)?;
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut cmd = Command::new(exe);
    cmd.args(["reopen", entrypoint, &height.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe. A new session detaches the child
    // from the popup's terminal, so closing the popup does not hang it up.
    unsafe {
        cmd.pre_exec(|| {
            nix::libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map(drop).map_err(|e| format!("spawn: {e}"))
}

/// The two popups that hand over to each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Popup {
    Console,
    Picker,
}

/// What a popup starts with.
struct Session {
    targets: Vec<Target>,
    state: State,
    screen_rows: usize,
}

/// The session `popup` starts with, or None when it takes over from the other
/// popup and none of its panes are left.
fn load(herdr: &Herdr, popup: Popup) -> Result<Option<Session>, String> {
    let saved = state::load()?;
    let panes = herdr.list_panes()?;
    let tab = match &saved {
        Some(state) => state.tab.clone(),
        None => current_tab(&panes)?,
    };
    let layout = tab_layout(herdr, &panes, &tab);
    let screen_rows = layout.as_ref().map_or(24, |l| l.area.height as usize);
    // Without the layout, panes keep list order.
    let places = layout.map_or_else(Vec::new, |l| l.panes);
    let home = std::env::var("HOME").unwrap_or_default();
    let mut targets = targets::select(&panes, &tab, &places, &home);
    restore(&mut targets, saved.as_ref(), popup)?;
    if targets.is_empty() {
        return match saved {
            Some(_) => Ok(None),
            None => Err("no panes in this tab".into()),
        };
    }
    let state = saved.unwrap_or_else(|| State {
        tab,
        ..Default::default()
    });
    Ok(Some(Session {
        targets,
        state,
        screen_rows,
    }))
}

/// Applies the selection `saved` by the other popup to the tab's panes. The
/// picker lists them all, with panes opened since selected. The console keeps
/// only those the picker listed: one opened while it was up must not receive
/// keys the user never aimed at it.
fn restore(targets: &mut Vec<Target>, saved: Option<&State>, popup: Popup) -> Result<(), String> {
    let Some(saved) = saved else {
        return Ok(()); // opened afresh: every pane
    };
    for t in targets.iter_mut() {
        t.selected = !saved.deselected.contains(&t.pane_id);
    }
    if popup == Popup::Console {
        // Missing when the plugin was updated while the picker was open.
        let listed = saved
            .listed
            .as_ref()
            .ok_or("the saved selection is incomplete; open the popup again")?;
        targets.retain(|t| listed.contains(&t.pane_id));
    }
    Ok(())
}

/// Records the selection in `state` for `next` to `restore`.
fn record(state: &mut State, targets: &[Target], next: Popup) {
    let ids = |keep: &dyn Fn(&Target) -> bool| -> Vec<String> {
        let kept = targets.iter().filter(|t| keep(t));
        kept.map(|t| t.pane_id.clone()).collect()
    };
    state.deselected = ids(&|t| !t.selected);
    state.listed = (next == Popup::Console).then(|| ids(&|_| true));
}

fn run_console() -> Result<(), String> {
    let herdr = Herdr::from_env()?;
    let Some(session) = load(&herdr, Popup::Console)? else {
        state::clear();
        return Ok(());
    };
    let Session {
        mut targets,
        mut state,
        screen_rows,
    } = session;
    let mut echo = std::mem::take(&mut state.echo);
    draw_console(&targets, &echo);

    let mut decoder = Decoder::default();
    let mut buf = [0u8; 4096];
    let mut stdin = std::io::stdin().lock();
    loop {
        if echo.has_pending() && !readable_within(ESCAPE_TIMEOUT_MS) {
            // A lone Esc closes the console.
            if echo.expire() {
                state::clear();
                return Ok(());
            }
            continue;
        }
        let n = stdin.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            state::clear();
            return Ok(());
        }
        let (keys, reserved, _) = input::split_reserved(&buf[..n]);
        let mut text = decoder.feed(keys);
        if reserved.is_some() {
            text.push_str(&decoder.flush());
        }
        if !text.is_empty() {
            let text = echo.feed(&text);
            if !text.is_empty() {
                // A pane that fails (closed, moved away) leaves the list.
                targets.retain(|t| !t.selected || herdr.send_text(&t.pane_id, &text).is_ok());
                if targets.is_empty() {
                    state::clear();
                    return Ok(());
                }
            }
        }
        match reserved {
            Some(input::PICK) => {
                record(&mut state, &targets, Popup::Picker);
                state.echo = echo;
                let height = picker_height(targets.len(), screen_rows);
                return switch_to(&state, "picker", height);
            }
            Some(_) => {
                state::clear();
                return Ok(());
            }
            None => {}
        }
        draw_console(&targets, &echo);
    }
}

fn run_picker() -> Result<(), String> {
    let herdr = Herdr::from_env()?;
    let Some(session) = load(&herdr, Popup::Picker)? else {
        state::clear();
        return Ok(());
    };
    let Session {
        mut targets,
        mut state,
        ..
    } = session;
    let mut picker = Picker::default();
    draw_picker(&targets, &mut picker);

    let mut buf = [0u8; 4096];
    let mut stdin = std::io::stdin().lock();
    loop {
        let pick = if picker.has_pending() && !readable_within(ESCAPE_TIMEOUT_MS) {
            picker.expire()
        } else {
            let n = stdin.read(&mut buf).map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                state::clear();
                return Ok(());
            }
            picker.feed(&mut targets, &buf[..n])
        };
        match pick {
            Pick::Stay => draw_picker(&targets, &mut picker),
            Pick::Done => {
                record(&mut state, &targets, Popup::Console);
                return switch_to(&state, "console", CONSOLE_HEIGHT);
            }
            Pick::Quit => {
                state::clear();
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_fits_the_panes_up_to_half_the_screen() {
        assert_eq!(picker_height(1, 50), 5); // never below the console
        assert_eq!(picker_height(4, 50), 7);
        assert_eq!(picker_height(30, 50), 25);
        assert_eq!(picker_height(4, 6), 5);
    }

    fn target(id: &str, name: &str, agent: &str, cwd: &str) -> Target {
        Target {
            pane_id: id.into(),
            name: name.into(),
            label: "title".into(),
            agent: agent.into(),
            cwd: cwd.into(),
            selected: true,
        }
    }

    /// The picker's rows as seen: styles removed, clipped to `cols`
    /// characters (the tests that clip use single-width ones only).
    fn picker_rows(targets: &[Target], cursor: usize, cols: usize, rows: usize) -> Vec<String> {
        let mut picker = Picker::default();
        picker.cursor = cursor;
        let mut screen = picker_screen(targets, &mut picker, (cols, rows));
        for style in ["\x1b[0m", "\x1b[7m", "\x1b[90m", "\x1b[32m", "\x1b[39m"] {
            screen = screen.replace(style, "");
        }
        screen
            .split("\r\n")
            .skip(1)
            .map(|row| row.chars().take(cols).collect())
            .collect()
    }

    #[test]
    fn picker_aligns_columns_across_ids_names_and_agents() {
        let targets = [
            target("w1:p1", "日本", "claude", "/a"),
            target("w1:p100", "", "antigravity", "/b"),
            target("w1:p2", "", "", "/c"),
        ];
        assert_eq!(
            picker_rows(&targets, 0, 80, 10),
            [
                "● 1 w1:p1 (日本)  claude       /a",
                "● 2 w1:p100       antigravity  /b",
                "● 3 w1:p2                      /c",
            ]
        );
    }

    #[test]
    fn scrolling_keeps_the_columns() {
        let targets = [
            target("w1:p1", "", "claude", "/a"),
            target("w1:p2", "", "claude", "/b"),
            target("w1:p3", "long name", "claude", "/c"),
        ];
        let top = picker_rows(&targets, 0, 80, 3);
        let bottom = picker_rows(&targets, 2, 80, 3);
        assert_eq!(top.len(), 2);
        assert_eq!(top[1], bottom[0]);
        assert_eq!(top[0].find("claude"), bottom[1].find("claude"));
    }

    #[test]
    fn a_long_name_leaves_room_for_the_cwd_on_a_narrow_screen() {
        let targets = [
            target("w1:p1", "", "claude", "/srv/prod"),
            target("w1:p2", "", "claude", "/srv/test"),
            target("w1:p10", "1234567890123456", "claude", "/srv/prod"),
        ];
        let rows = picker_rows(&targets, 0, 38, 10);
        assert!(rows[0].ends_with("/srv/prod"), "{rows:?}");
        assert!(rows[2].contains("w1:p10 (12345…)"), "{rows:?}");
        assert!(rows[2].ends_with("/srv/prod"), "{rows:?}");
        // Too narrow for everything: the id and the start of the name stay.
        let rows = picker_rows(&targets, 0, 20, 10);
        assert_eq!(rows[2], "● 3 w1:p10 (123…)  c");
    }

    #[test]
    fn a_long_agent_is_shortened_for_the_cwd_on_a_narrow_screen() {
        let targets = [
            target("w1:p1", "test", "claude", "/srv/prod"),
            target("w1:p2", "", "abcdefghijklmnop", "/srv/test"),
        ];
        assert_eq!(
            picker_rows(&targets, 0, 36, 10),
            [
                "● 1 w1:p1 (test)  claude   /srv/prod",
                "● 2 w1:p2         abcdef…  /srv/test",
            ]
        );
    }

    #[test]
    fn the_agent_column_is_left_out_when_no_pane_has_one() {
        let targets = [
            target("w1:p1", "abcdefgh", "", "/srv/prod"),
            target("w1:p2", "", "", "/srv/test"),
        ];
        assert_eq!(
            picker_rows(&targets, 0, 27, 10),
            ["● 1 w1:p1 (abc…)  /srv/prod", "● 2 w1:p2         /srv/test"]
        );
    }

    fn panes(ids: &[&str]) -> Vec<Target> {
        ids.iter().map(|id| target(id, "", "", "")).collect()
    }

    /// Hands `targets` over to `next` through the saved JSON, finding the
    /// panes `now` in the tab.
    fn hand_over(targets: &[Target], next: Popup, now: &[&str]) -> Vec<Target> {
        let mut state = State::default();
        record(&mut state, targets, next);
        let json = serde_json::to_string(&state).unwrap();
        let state: State = serde_json::from_str(&json).unwrap();
        let mut targets = panes(now);
        restore(&mut targets, Some(&state), next).unwrap();
        targets
    }

    fn chosen(targets: &[Target]) -> Vec<&str> {
        let chosen = targets.iter().filter(|t| t.selected);
        chosen.map(|t| t.pane_id.as_str()).collect()
    }

    #[test]
    fn a_pane_opened_during_the_picker_waits_for_the_next_one() {
        let mut picker = panes(&["p1", "p2"]);
        for t in &mut picker {
            t.selected = false;
        }
        // p3 opens before the console is back.
        let console = hand_over(&picker, Popup::Console, &["p3", "p1", "p2"]);
        assert_eq!(console.len(), 2);
        assert!(chosen(&console).is_empty());
        // The next picker adds it, selected.
        let picker = hand_over(&console, Popup::Picker, &["p3", "p1", "p2"]);
        assert_eq!(picker.len(), 3);
        assert_eq!(chosen(&picker), ["p3"]);
        let console = hand_over(&picker, Popup::Console, &["p3", "p1", "p2"]);
        assert_eq!(chosen(&console), ["p3"]);
    }

    #[test]
    fn the_console_is_left_with_nothing_when_its_panes_are_gone() {
        assert!(hand_over(&panes(&["p1"]), Popup::Console, &["p2"]).is_empty());
    }

    #[test]
    fn a_fresh_console_sends_to_every_pane() {
        let mut targets = panes(&["p1", "p2"]);
        restore(&mut targets, None, Popup::Console).unwrap();
        assert_eq!(chosen(&targets), ["p1", "p2"]);
    }

    #[test]
    fn the_console_refuses_a_selection_without_the_listed_panes() {
        // As saved by the picker of v0.1.6.
        let old = r#"{"tab":"t","deselected":["p1"],"echo":{"last":[],"line":[],"cursor":0}}"#;
        let old: State = serde_json::from_str(old).unwrap();
        let mut targets = panes(&["p1", "p2"]);
        assert!(restore(&mut targets, Some(&old), Popup::Console).is_err());
        assert!(restore(&mut targets, Some(&old), Popup::Picker).is_ok());
    }
}
