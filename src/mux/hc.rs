//! The board beside the user's own terminal in the Herdr app (ARCHITECTURE §9). The app's
//! terminals run in herdr-core (`hc`), and a terminal labelled with a space and a tab shows up in
//! that tab in every Herdr window: `chief up` in one starts the board as such a terminal, in the
//! same tab, and shows the conversation in the terminal itself, as it does in a Rex block. Only
//! that much: chief opens no spaces or tabs of its own. `CHIEF_HC_BIN` overrides the binary.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::layout::{Opened, chief_command};
use crate::mux::BlockRef;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Marks a board id as an hc terminal, so the pane process (`chief pane --board <id>`) ends it
/// through hc rather than Rex.
const PREFIX: &str = "hc:";
/// The label that marks a terminal as a project's board; its value is the project's slug.
const BOARD: &str = "chief.board";
/// The label that marks the terminal `chief up` shows the conversation in; its value is the
/// project's slug. With the board's, it lets the agent sidebar show a project as one row.
pub const PANE: &str = "chief.pane";
/// The label on a board's terminal with what the agent sidebar shows of the project
/// (`board::sidebar`).
pub const STATE: &str = "chief.state";
/// The labels that put a terminal in a Herdr space and tab.
const SPACE: &str = "herdr.space";
const TAB: &str = "herdr.tab";
/// How far up its parents a terminal's tab is looked for: a terminal a program in a tab started
/// carries no labels of its own.
const PARENTS: usize = 8;

pub struct Hc {
    pub bin: PathBuf,
    /// The terminal `chief up` runs in (`HC_TERMINAL_ID`).
    pub terminal: String,
}

#[derive(Deserialize)]
struct Terminal {
    #[serde(default)]
    labels: HashMap<String, String>,
    #[serde(default)]
    parent: Option<String>,
}

#[derive(Deserialize)]
struct List {
    #[serde(default)]
    terminals: Vec<Started>,
}

#[derive(Deserialize)]
struct Started {
    address: String,
}

fn bin_from_env() -> PathBuf {
    std::env::var_os("CHIEF_HC_BIN")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("hc"))
}

/// The hc terminal a board id names, when it is one (`hc:<address>`).
pub fn board_terminal(board: &BlockRef) -> Option<&str> {
    board.0.strip_prefix(PREFIX).filter(|t| !t.is_empty())
}

impl Hc {
    /// The Herdr terminal this process runs in (`HC_TERMINAL_ID`). None outside Herdr, and in
    /// tmux run inside one: tmux's own window comes first there.
    pub fn here() -> Option<Hc> {
        let var = |name| std::env::var(name).ok().filter(|v: &String| !v.is_empty());
        if var("TMUX").is_some() {
            return None;
        }
        Some(Hc {
            bin: bin_from_env(),
            terminal: var("HC_TERMINAL_ID")?,
        })
    }

    /// For ending a board from the pane process, which talks to the same core.
    pub fn for_close() -> Hc {
        Hc {
            bin: bin_from_env(),
            terminal: String::new(),
        }
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        let word = args.first().copied().unwrap_or_default();
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        let out = match crate::proc::output_with_timeout(&mut cmd, TIMEOUT) {
            Ok(Some(out)) => out,
            Ok(None) => bail!("`hc {word}` took longer than {}s", TIMEOUT.as_secs()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!(
                    "Herdr's hc isn't installed ({} not found)",
                    self.bin.display()
                )
            }
            Err(e) => return Err(e).with_context(|| format!("running `hc {word}`")),
        };
        if !out.status.success() {
            // hc says what went wrong as JSON on stdout when asked for JSON.
            let said = [&out.stderr, &out.stdout]
                .iter()
                .map(|s| String::from_utf8_lossy(s).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            bail!("`hc {word}` failed ({}): {said}", out.status);
        }
        Ok(out)
    }

    fn json<T: for<'de> Deserialize<'de>>(&self, args: &[&str]) -> Result<T> {
        let out = self.run(args)?;
        let text = String::from_utf8_lossy(&out.stdout);
        serde_json::from_str(&text).with_context(|| format!("reading hc output {:?}", text.trim()))
    }

    /// The space and tab of this terminal, or of the nearest parent that has them.
    fn tab(&self) -> Result<(String, String)> {
        let mut address = self.terminal.clone();
        for _ in 0..PARENTS {
            let t: Terminal = self.json(&["get", &address, "--json"])?;
            if let (Some(space), Some(tab)) = (t.labels.get(SPACE), t.labels.get(TAB)) {
                return Ok((space.clone(), tab.clone()));
            }
            match t.parent.filter(|p| !p.is_empty()) {
                Some(parent) => address = parent,
                None => break,
            }
        }
        bail!("terminal {} is in no Herdr tab", self.terminal)
    }

    /// The board as a terminal of this terminal's tab; one the tab already has is reused. It is
    /// removed when the board ends, so `q` on it closes its pane.
    pub fn open_beside(
        &self,
        slug: &str,
        (dir, exe, env): (&Path, &Path, &[(String, String)]),
    ) -> Result<(BlockRef, Opened)> {
        let (space, tab) = self.tab()?;
        let board = format!("{BOARD}={slug}");
        let space = format!("{SPACE}={space}");
        let tab = format!("{TAB}={tab}");
        let list: List = self.json(&[
            "ls", "--json", "--label", &board, "--label", &space, "--label", &tab,
        ])?;
        if let Some(t) = list
            .terminals
            .into_iter()
            .find(|t| t.address != self.terminal)
        {
            return Ok((BlockRef(format!("{PREFIX}{}", t.address)), Opened::Reused));
        }
        // The core starts a terminal with its own environment: the board gets this PATH, for
        // the claude, gh and agp it runs.
        let mut env = env.to_vec();
        if let Some(path) = std::env::var_os("PATH") {
            env.push(("PATH".to_string(), path.to_string_lossy().into_owned()));
        }
        let command = chief_command(exe, &env, &["board", "--project", slug]);
        let cwd = dir.to_string_lossy();
        let mut args = vec![
            "run",
            "--bg",
            "--json",
            "--no-parent",
            "--no-notify",
            "--rm",
            "--cwd",
            &cwd,
            "--label",
            &space,
            "--label",
            &tab,
            "--label",
            &board,
            "--",
        ];
        args.extend(command.iter().map(String::as_str));
        let started: Started = self.json(&args)?;
        Ok((
            BlockRef(format!("{PREFIX}{}", started.address)),
            Opened::Created,
        ))
    }

    /// Sets labels on this terminal; an empty value removes one.
    pub fn label(&self, pairs: &[(&str, &str)]) -> Result<()> {
        let pairs: Vec<String> = pairs.iter().map(|(k, v)| format!("{k}={v}")).collect();
        let mut args = vec!["label", "--json", self.terminal.as_str()];
        args.extend(pairs.iter().map(String::as_str));
        self.run(&args).map(|_| ())
    }

    /// Ends a board's terminal; one already gone is fine.
    pub fn close(&self, board: &BlockRef) -> Result<()> {
        let Some(terminal) = board_terminal(board) else {
            bail!("not an hc board id: {:?}", board.0);
        };
        match self.run(&["kill", terminal, "--json"]) {
            Ok(_) => Ok(()),
            Err(e) if format!("{e:#}").contains("not_found") => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn board_ids_carry_the_hc_prefix() {
        assert_eq!(board_terminal(&BlockRef("hc:t9".into())), Some("t9"));
        assert_eq!(board_terminal(&BlockRef("herdr:w1:p3".into())), None);
        assert_eq!(board_terminal(&BlockRef("hc:".into())), None);
    }

    /// A stand-in `hc` that logs its arguments and answers as the real one does: `get` from
    /// `get-<address>` files, `ls` from `ls`, and `run` starts t9.
    fn fake(dir: &Path) -> PathBuf {
        let bin = dir.join("hc");
        let d = dir.display();
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{d}/log'\ncase \"$1\" in\n\
                 get) cat '{d}/get-'\"$2\" ;;\n\
                 ls) cat '{d}/ls' ;;\n\
                 run) echo '{{\"address\":\"t9\",\"state\":\"live\"}}' ;;\n\
                 kill) [ \"$2\" = t9 ] || {{ echo '{{\"error\":{{\"kind\":\"not_found\"}}}}'; exit 3; }} ;;\n\
                 esac\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("ls"), r#"{"terminals":[]}"#).unwrap();
        bin
    }

    fn hc(bin: PathBuf, terminal: &str) -> Hc {
        Hc {
            bin,
            terminal: terminal.into(),
        }
    }

    fn log(dir: &Path) -> Vec<String> {
        std::fs::read_to_string(dir.join("log"))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn starts_the_board_in_this_terminals_tab() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(dir.path());
        // A shell's child: the tab is its parent's.
        std::fs::write(
            dir.path().join("get-t7"),
            r#"{"address":"t7","labels":{},"parent":"t5"}"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("get-t5"),
            r#"{"address":"t5","labels":{"herdr.space":"sp1","herdr.tab":"tb2"},"parent":null}"#,
        )
        .unwrap();
        let env = [("CHIEF_HOME".to_string(), "/h ome".to_string())];
        let (board, opened) = hc(bin, "t7")
            .open_beside("home", (Path::new("/proj"), Path::new("/bin/chief"), &env))
            .unwrap();
        assert_eq!((board.0.as_str(), opened), ("hc:t9", Opened::Created));
        let log = log(dir.path());
        assert_eq!(
            log[..3],
            [
                "get t7 --json",
                "get t5 --json",
                "ls --json --label chief.board=home --label herdr.space=sp1 --label herdr.tab=tb2",
            ]
        );
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(
            log[3],
            format!(
                "run --bg --json --no-parent --no-notify --rm --cwd /proj --label herdr.space=sp1 \
                 --label herdr.tab=tb2 --label chief.board=home -- env CHIEF_HOME=/h ome \
                 PATH={path} /bin/chief board --project home"
            )
        );
    }

    #[test]
    fn reuses_the_board_this_tab_has() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(dir.path());
        std::fs::write(
            dir.path().join("get-t5"),
            r#"{"address":"t5","labels":{"herdr.space":"sp1","herdr.tab":"tb2"}}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("ls"), r#"{"terminals":[{"address":"t8"}]}"#).unwrap();
        let (board, opened) = hc(bin, "t5")
            .open_beside("home", (Path::new("/p"), Path::new("/c"), &[]))
            .unwrap();
        assert_eq!((board.0.as_str(), opened), ("hc:t8", Opened::Reused));
        assert!(!log(dir.path()).iter().any(|l| l.starts_with("run")));
    }

    #[test]
    fn a_terminal_in_no_tab_gets_no_board() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake(dir.path());
        std::fs::write(dir.path().join("get-t5"), r#"{"address":"t5","labels":{}}"#).unwrap();
        let err = hc(bin, "t5")
            .open_beside("home", (Path::new("/p"), Path::new("/c"), &[]))
            .unwrap_err();
        assert!(format!("{err:#}").contains("in no Herdr tab"), "{err:#}");
    }

    #[test]
    fn labels_go_on_this_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let h = hc(fake(dir.path()), "t5");
        h.label(&[(PANE, "home")]).unwrap();
        h.label(&[(STATE, r#"{"v":1,"title":"a = b"}"#)]).unwrap();
        h.label(&[(PANE, "")]).unwrap();
        assert_eq!(
            log(dir.path()),
            [
                "label --json t5 chief.pane=home",
                r#"label --json t5 chief.state={"v":1,"title":"a = b"}"#,
                "label --json t5 chief.pane=",
            ]
        );
    }

    #[test]
    fn closing_a_board_that_is_gone_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let h = hc(fake(dir.path()), "t5");
        h.close(&BlockRef("hc:t9".into())).unwrap();
        h.close(&BlockRef("hc:t4".into())).unwrap();
        assert_eq!(log(dir.path()), ["kill t9 --json", "kill t4 --json"]);
        assert!(h.close(&BlockRef("b1".into())).is_err());
    }
}
