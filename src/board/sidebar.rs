//! What the Herdr app's agent sidebar shows of a project (ARCHITECTURE §9). The board, run as a
//! terminal of a Herdr tab, keeps a label on that terminal (`chief.state`): the sessions that
//! wait on the user or work, the session the pane shows, and the command that switches it
//! (`chief show`). The sidebar folds the board and the conversation (`chief.pane`) into one row
//! per project, with these sessions under it. A thread of its own writes the label, and only
//! when it changes: the board never waits on hc.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use serde_json::json;

use crate::db::SessionRow;
use crate::mux::hc::{Hc, STATE};
use crate::paths;
use crate::state::Group;

use super::app::{App, group_of};

/// Sessions listed at most; the sidebar has room for a few under a row.
const LISTED: usize = 12;
/// A title is cut to this many characters.
const TITLE_CHARS: usize = 80;
/// An unchanged label is written again this often, in case a write was lost (the core
/// restarting, say).
const AGAIN: Duration = Duration::from_secs(60);

/// The label's value: JSON, as small as the sidebar needs.
pub fn state(app: &App, bin: &Path, home: &Path) -> String {
    let listed = |row: &SessionRow, coordinator: bool| {
        let state = match group_of(row) {
            Group::Waiting => "waiting",
            Group::Working => "working",
            _ => return None,
        };
        let title = if coordinator {
            "Coordinator".to_string()
        } else {
            row.title
                .as_deref()
                .or(row.task.as_deref().and_then(|t| t.lines().next()))
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or(&row.name)
                .chars()
                .take(TITLE_CHARS)
                .collect()
        };
        Some(json!({
            "name": row.name,
            "title": title,
            "state": state,
            "coordinator": coordinator,
        }))
    };
    let sessions: Vec<_> = app
        .coordinator
        .iter()
        .filter_map(|row| listed(row, true))
        .chain(app.threads.iter().filter_map(|row| listed(row, false)))
        .take(LISTED)
        .collect();
    json!({
        "v": 1,
        "slug": app.slug,
        "name": app.config.name,
        "bin": bin,
        "home": home,
        "showing": app.pane_target,
        "sessions": sessions,
    })
    .to_string()
}

/// Writes the label from a thread of its own, the newest value first.
pub struct Publisher {
    tx: Sender<String>,
    bin: PathBuf,
    home: PathBuf,
    last: Option<(String, Instant)>,
}

impl Publisher {
    pub fn spawn(hc: Hc) -> Publisher {
        let (tx, rx) = mpsc::channel::<String>();
        std::thread::spawn(move || {
            while let Ok(mut value) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    value = newer;
                }
                // A lost write only leaves the sidebar behind until the next one.
                let _ = hc.label(&[(STATE, &value)]);
            }
        });
        Publisher {
            tx,
            bin: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("chief")),
            home: paths::root(),
            last: None,
        }
    }

    /// After a refresh: the label, when it changed or was last written a while ago.
    pub fn publish(&mut self, app: &App) {
        let value = state(app, &self.bin, &self.home);
        let fresh =
            matches!(&self.last, Some((last, at)) if *last == value && at.elapsed() < AGAIN);
        if !fresh && self.tx.send(value.clone()).is_ok() {
            self.last = Some((value, Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::board::app::tests::{app_with, thread};
    use crate::state::Role;

    #[test]
    fn lists_what_waits_and_works_with_what_the_pane_shows() {
        let mut waiting = thread("demo-ask-1", Group::Waiting, 2);
        waiting.title = Some("Drop the USB rows?".into());
        let mut working = thread("demo-fix-2", Group::Working, 3);
        working.task = Some("Fix the login\nand more".into());
        let mut app = app_with(vec![
            waiting,
            working,
            thread("demo-idle-3", Group::Idle, 4),
            thread("demo-done-4", Group::Resolved, 5),
        ]);
        let mut coordinator = SessionRow::new("chief-demo", "demo", Role::Coordinator, 1);
        coordinator.group_name = Group::Working.as_str().to_string();
        app.coordinator = Some(coordinator);
        app.pane_target = Some("demo-ask-1".into());
        let value: Value =
            serde_json::from_str(&state(&app, Path::new("/bin/chief"), Path::new("/h"))).unwrap();
        assert_eq!(
            value,
            json!({
                "v": 1, "slug": "demo", "name": "Demo", "bin": "/bin/chief", "home": "/h",
                "showing": "demo-ask-1",
                "sessions": [
                    {"name": "chief-demo", "title": "Coordinator", "state": "working", "coordinator": true},
                    {"name": "demo-ask-1", "title": "Drop the USB rows?", "state": "waiting", "coordinator": false},
                    {"name": "demo-fix-2", "title": "Fix the login", "state": "working", "coordinator": false},
                ],
            })
        );
    }

    #[test]
    fn a_quiet_project_lists_nothing() {
        let mut app = app_with(vec![thread("demo-idle-1", Group::Idle, 1)]);
        if let Some(coordinator) = &mut app.coordinator {
            coordinator.group_name = Group::Idle.as_str().to_string();
        }
        let value: Value =
            serde_json::from_str(&state(&app, Path::new("/c"), Path::new("/h"))).unwrap();
        assert_eq!(value["sessions"], json!([]));
        assert_eq!(value["showing"], Value::Null);
    }
}
