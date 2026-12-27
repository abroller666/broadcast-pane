//! What the console and the picker hand each other. Herdr shows one popup at
//! a time, so switching between them closes one popup and opens the other;
//! the selection and the typed lines survive in a file in between.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::echo::Echo;

#[derive(Default, Serialize, Deserialize)]
pub struct State {
    /// The tab being broadcast to.
    pub tab: String,
    /// Panes the user turned off. Panes not listed are selected, so panes
    /// opened since are included.
    pub deselected: Vec<String>,
    /// The panes the picker listed, set when it hands over to the console:
    /// the console must not send to a pane the user has not seen there.
    #[serde(default)]
    pub listed: Option<Vec<String>>,
    pub echo: Echo,
}

/// `HERDR_PLUGIN_STATE_DIR/session.json`, or the temp dir outside Herdr.
fn path() -> PathBuf {
    std::env::var_os("HERDR_PLUGIN_STATE_DIR")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("broadcast-pane-session.json")
}

/// The state saved by the last popup. None only when there is no file, that
/// is, when the popup was opened afresh: taking a file that cannot be read for
/// that would send to every pane, even ones the user turned off.
pub fn load() -> Result<Option<State>, String> {
    load_from(&path())
}

fn load_from(path: &Path) -> Result<Option<State>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read the saved selection: {e}")),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|e| format!("could not read the saved selection: {e}"))
}

pub fn save(state: &State) -> Result<(), String> {
    save_to(&path(), state)
}

/// Writes a file next to `path` and renames it, so `path` is never half written.
fn save_to(path: &Path, state: &State) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let text = serde_json::to_string(state).map_err(|e| e.to_string())?;
    let new = path.with_extension("json.new");
    std::fs::write(&new, text).map_err(|e| format!("{}: {e}", new.display()))?;
    std::fs::rename(&new, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Forgets the saved state, so the next console starts fresh.
pub fn clear() {
    let _ = std::fs::remove_file(path());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_file_counts_as_a_fresh_start() {
        let dir = std::env::temp_dir().join(format!("broadcast-pane-test-{}", std::process::id()));
        let path = dir.join("session.json");
        assert!(matches!(load_from(&path), Ok(None)));

        let state = State {
            tab: "w1:t1".into(),
            deselected: vec!["w1:p1".into()],
            listed: Some(vec!["w1:p1".into(), "w1:p2".into()]),
            ..Default::default()
        };
        save_to(&path, &state).unwrap();
        let loaded = load_from(&path).unwrap().unwrap();
        assert_eq!(loaded.tab, state.tab);
        assert_eq!(loaded.deselected, state.deselected);
        assert_eq!(loaded.listed, state.listed);

        for broken in ["", "{\"tab\":", "{}"] {
            std::fs::write(&path, broken).unwrap();
            assert!(load_from(&path).is_err(), "{broken:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
