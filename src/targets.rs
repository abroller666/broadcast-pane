//! Decides which panes receive the broadcast.

use serde::Deserialize;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PaneInfo {
    pub pane_id: String,
    pub tab_id: String,
    /// The pane's name, set with `herdr pane rename` (prefix+P).
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub terminal_title_stripped: Option<String>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// A tab's layout, from `pane.layout`.
#[derive(Debug, Clone, Deserialize)]
pub struct Layout {
    pub area: Area,
    pub panes: Vec<PanePlace>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Area {
    pub height: u32,
}

/// Where a pane sits on screen.
#[derive(Debug, Clone, Deserialize)]
pub struct PanePlace {
    pub pane_id: String,
    pub rect: Rect,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
}

/// A pane the console can broadcast to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub pane_id: String,
    /// The name set by the user, or empty.
    pub name: String,
    /// Short name shown in the console.
    pub label: String,
    /// The agent running in it, or empty.
    pub agent: String,
    /// Its working directory, with the home directory shown as `~`.
    pub cwd: String,
    /// Whether keystrokes are sent to it.
    pub selected: bool,
}

impl Target {
    /// The pane id, followed by the name in parentheses if one is set. The
    /// name is shortened to fit `room` columns, but never below
    /// `MIN_NAME_WIDTH`; the id is always whole.
    pub fn id_and_name(&self, room: usize) -> String {
        if self.name.is_empty() {
            return self.pane_id.clone();
        }
        let room = room.saturating_sub(self.pane_id.width() + " ()".len());
        let name = truncate(&self.name, room.max(MIN_NAME_WIDTH));
        format!("{} ({name})", self.pane_id)
    }
}

/// Longest name, label or agent, in columns.
const LABEL_WIDTH: usize = 16;
/// What is left of a long name on a narrow screen, in columns.
const MIN_NAME_WIDTH: usize = 4;

/// Every pane in `tab_id`, all selected. The popup console is not a pane, so
/// the pane it was opened from is included. Panes are in reading order on
/// screen (top to bottom, then left to right) when `places` has them, so the
/// numbers shown in the console follow the layout.
pub fn select(panes: &[PaneInfo], tab_id: &str, places: &[PanePlace], home: &str) -> Vec<Target> {
    let mut panes: Vec<&PaneInfo> = panes.iter().filter(|p| p.tab_id == tab_id).collect();
    let place = |p: &PaneInfo| {
        places
            .iter()
            .find(|pl| pl.pane_id == p.pane_id)
            .map(|pl| (pl.rect.y, pl.rect.x))
    };
    // Stable sort: panes missing from the layout keep list order, at the end.
    panes.sort_by_key(|p| place(p).map_or((1, 0, 0), |(y, x)| (0, y, x)));
    panes
        .into_iter()
        .map(|p| Target {
            pane_id: p.pane_id.clone(),
            name: truncate(&printable(&p.label).unwrap_or_default(), LABEL_WIDTH),
            label: truncate(&label(p), LABEL_WIDTH),
            agent: truncate(&printable(&p.agent).unwrap_or_default(), LABEL_WIDTH),
            cwd: tilde(&printable(&p.cwd).unwrap_or_default(), home),
            selected: true,
        })
        .collect()
}

/// `s` made safe to draw on one line: control characters (line breaks,
/// escape sequences) become spaces. None if nothing visible is left.
fn printable(s: &Option<String>) -> Option<String> {
    let s = s.as_deref()?.replace(char::is_control, " ");
    let s = s.trim();
    (s.width() > 0).then(|| s.to_string())
}

/// The pane's name, else the terminal title, else the agent, else the last
/// part of the cwd, else the id.
fn label(p: &PaneInfo) -> String {
    if let Some(name) = printable(&p.label) {
        return name;
    }
    if let Some(title) = printable(&p.terminal_title_stripped) {
        return title;
    }
    if let Some(agent) = printable(&p.agent) {
        return agent;
    }
    if let Some(cwd) = printable(&p.cwd) {
        let base = cwd.trim_end_matches('/').rsplit('/').next().unwrap_or(&cwd);
        if !base.is_empty() {
            return base.to_string();
        }
    }
    p.pane_id.clone()
}

/// `path` with a leading `home` replaced by `~`.
fn tilde(path: &str, home: &str) -> String {
    match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_string(),
    }
}

/// `s` cut to `width` columns, ending in "…" when cut. Cuts between grapheme
/// clusters, so emoji and accented letters stay whole. Measures whole strings:
/// the width of an emoji sequence is not the sum of its characters'.
fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    s.grapheme_indices(true)
        .map(|(end, _)| format!("{}…", &s[..end]))
        .take_while(|cut| cut.width() <= width)
        .last()
        .unwrap_or_default()
}

/// The first pane id in `HERDR_PLUGIN_CONTEXT_JSON`: the tiled pane under the popup.
pub fn context_pane_id(ctx: &Value) -> Option<String> {
    let Value::Object(map) = ctx else {
        return None;
    };
    for key in ["pane_id", "focused_pane_id"] {
        if let Some(Value::String(id)) = map.get(key) {
            return Some(id.clone());
        }
    }
    for key in ["pane", "focused_pane"] {
        if let Some(id) = map.get(key).and_then(context_pane_id) {
            return Some(id);
        }
    }
    map.values().find_map(context_pane_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pane(pane_id: &str, tab_id: &str) -> PaneInfo {
        PaneInfo {
            pane_id: pane_id.into(),
            tab_id: tab_id.into(),
            ..Default::default()
        }
    }

    fn place(pane_id: &str, x: u32, y: u32) -> PanePlace {
        PanePlace {
            pane_id: pane_id.into(),
            rect: Rect { x, y },
        }
    }

    fn ids(targets: &[Target]) -> Vec<&str> {
        targets.iter().map(|t| t.pane_id.as_str()).collect()
    }

    #[test]
    fn selects_every_pane_in_the_tab() {
        let panes = [
            pane("w1:p1", "w1:t1"),
            pane("w1:p2", "w1:t1"),
            pane("w1:p3", "w1:t2"),
        ];
        let targets = select(&panes, "w1:t1", &[], "");
        assert_eq!(ids(&targets), ["w1:p1", "w1:p2"]);
        assert!(targets.iter().all(|t| t.selected));
    }

    #[test]
    fn orders_panes_by_screen_position() {
        let panes = [
            pane("w1:pB", "w1:t1"), // bottom right
            pane("w1:pX", "w1:t1"), // not in the layout
            pane("w1:pR", "w1:t1"), // top right
            pane("w1:pL", "w1:t1"), // left, full height
        ];
        let places = [
            place("w1:pB", 87, 26),
            place("w1:pR", 87, 0),
            place("w1:pL", 0, 0),
        ];
        let targets = select(&panes, "w1:t1", &places, "");
        assert_eq!(ids(&targets), ["w1:pL", "w1:pR", "w1:pB", "w1:pX"]);
    }

    #[test]
    fn labels_by_name_then_title_then_agent_then_cwd() {
        let mut p = pane("w1:p1", "w1:t1");
        assert_eq!(label(&p), "w1:p1");
        p.cwd = Some("/Users/me/dev/proj/".into());
        assert_eq!(label(&p), "proj");
        p.agent = Some("claude".into());
        assert_eq!(label(&p), "claude");
        p.terminal_title_stripped = Some("  ".into());
        assert_eq!(label(&p), "claude");
        p.terminal_title_stripped = Some("vim main.rs".into());
        assert_eq!(label(&p), "vim main.rs");
        p.label = Some("api server".into());
        assert_eq!(label(&p), "api server");
    }

    #[test]
    fn shows_the_name_after_the_id_only_when_set() {
        let mut p = pane("w1:p1", "w1:t1");
        p.terminal_title_stripped = Some("vim main.rs".into());
        p.agent = Some("claude".into());
        let shown =
            |p: &PaneInfo| select(std::slice::from_ref(p), "w1:t1", &[], "")[0].id_and_name(80);
        assert_eq!(shown(&p), "w1:p1");
        p.label = Some("  ".into());
        assert_eq!(shown(&p), "w1:p1");
        p.label = Some("api server".into());
        assert_eq!(shown(&p), "w1:p1 (api server)");
    }

    #[test]
    fn shows_home_as_tilde() {
        assert_eq!(tilde("/Users/me/dev", "/Users/me"), "~/dev");
        assert_eq!(tilde("/Users/me", "/Users/me"), "~");
        assert_eq!(tilde("/Users/meg/dev", "/Users/me"), "/Users/meg/dev");
        assert_eq!(tilde("/tmp", ""), "/tmp");
    }

    #[test]
    fn truncates_long_labels() {
        assert_eq!(truncate("abcdef", 6), "abcdef");
        assert_eq!(truncate("abcdefg", 6), "abcde…");
        assert_eq!(truncate("日本語です", 6), "日本…");
        assert_eq!(truncate("abc", 0), "");
    }

    #[test]
    fn truncates_emoji_whole_and_within_the_width() {
        assert_eq!(truncate(&"❤️".repeat(9), 16), "❤️".repeat(7) + "…");
        assert_eq!(truncate(&"👩‍💻".repeat(9), 16), "👩‍💻".repeat(7) + "…");
        assert_eq!(truncate("1234567890123👩‍💻", 16), "1234567890123👩‍💻");
        assert_eq!(truncate(&"e\u{301}".repeat(16), 16), "e\u{301}".repeat(16));
    }

    #[test]
    fn long_names_and_agents_are_cut_to_16_columns() {
        let mut p = pane("w1:p1", "w1:t1");
        p.label = Some("1234567890123456".into());
        p.agent = Some("12345678901234567".into());
        let t = &select(std::slice::from_ref(&p), "w1:t1", &[], "")[0];
        assert_eq!(t.name, "1234567890123456");
        assert_eq!(t.agent, "123456789012345…");
        p.label = Some("12345678901234567".into());
        let t = &select(&[p], "w1:t1", &[], "")[0];
        assert_eq!(t.name, "123456789012345…");
    }

    #[test]
    fn control_characters_never_reach_the_screen() {
        let bad = Some("A\r\n\t\x1b[2J\u{9b}B".to_string());
        let mut p = pane("w1:p1", "w1:t1");
        p.label = bad.clone();
        p.agent = bad.clone();
        p.cwd = bad.clone();
        let t = &select(std::slice::from_ref(&p), "w1:t1", &[], "")[0];
        for s in [&t.name, &t.label, &t.agent, &t.cwd] {
            assert!(!s.contains(char::is_control), "{s:?}");
            assert!(s.starts_with('A') && s.ends_with('B'), "{s:?}");
        }
        p.label = None;
        p.terminal_title_stripped = bad;
        assert!(!label(&p).contains(char::is_control));
    }

    #[test]
    fn an_invisible_name_counts_as_unset() {
        let mut p = pane("w1:p1", "w1:t1");
        p.label = Some("\u{200b}".into());
        assert_eq!(select(&[p], "w1:t1", &[], "")[0].name, "");
    }

    #[test]
    fn context_pane_id_prefers_top_level_key() {
        let ctx = json!({"workspace": {"pane_id": "w1:p9"}, "focused_pane_id": "w1:p1"});
        assert_eq!(context_pane_id(&ctx).as_deref(), Some("w1:p1"));
    }

    #[test]
    fn context_pane_id_finds_nested_pane() {
        let ctx = json!({"tab": {"id": "w1:t1"}, "focused_pane": {"pane_id": "w1:p2"}});
        assert_eq!(context_pane_id(&ctx).as_deref(), Some("w1:p2"));
    }

    #[test]
    fn context_pane_id_none_without_pane() {
        assert_eq!(context_pane_id(&json!({"tab_id": "w1:t1"})), None);
    }
}
