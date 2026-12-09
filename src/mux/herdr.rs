//! The board beside the user's own herdr pane (ARCHITECTURE §9): `chief up` in a herdr pane
//! splits the board off to its right and shows the conversation in the pane itself, as it does in
//! a Rex block. Only that much: chief opens no herdr tabs or workspaces of its own. Talks to the
//! session the caller's pane belongs to through the `herdr` CLI, whose socket the pane's
//! environment names. `CHIEF_HERDR_BIN` overrides the binary.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::layout::{BOARD_RATIO, Opened, board_label, chief_command};
use crate::mux::BlockRef;
use crate::text::shell_quote;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Marks a board block id as a herdr pane, so the pane process (`chief pane --board <id>`)
/// closes it through herdr rather than Rex.
const PREFIX: &str = "herdr:";

pub struct Herdr {
    pub bin: PathBuf,
    /// The pane `chief up` runs in.
    pub pane: String,
    /// Its tab: a board is reused only from the same tab.
    pub tab: Option<String>,
    pub workspace: Option<String>,
}

#[derive(Deserialize)]
struct Reply<T> {
    result: T,
}

#[derive(Deserialize)]
struct PaneReply {
    pane: PaneInfo,
}

#[derive(Deserialize)]
struct ListReply {
    panes: Vec<PaneInfo>,
}

#[derive(Deserialize)]
struct PaneInfo {
    pane_id: String,
    #[serde(default)]
    tab_id: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

fn bin_from_env() -> PathBuf {
    std::env::var_os("CHIEF_HERDR_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("herdr"))
}

/// The herdr pane a board id names, when it is one (`herdr:<pane id>`).
pub fn board_pane(board: &BlockRef) -> Option<&str> {
    board.0.strip_prefix(PREFIX).filter(|p| !p.is_empty())
}

impl Herdr {
    /// The herdr pane this process runs in (`HERDR_ENV=1`, `HERDR_PANE_ID`). None outside herdr.
    pub fn here() -> Option<Herdr> {
        let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
        if var("HERDR_ENV").as_deref() != Some("1") {
            return None;
        }
        Some(Herdr {
            bin: bin_from_env(),
            pane: var("HERDR_PANE_ID")?,
            tab: var("HERDR_TAB_ID"),
            workspace: var("HERDR_WORKSPACE_ID"),
        })
    }

    /// For closing a board from the pane process, which runs in the same herdr session.
    pub fn for_close() -> Herdr {
        Herdr {
            bin: bin_from_env(),
            pane: String::new(),
            tab: None,
            workspace: None,
        }
    }

    fn run(&self, args: &[&str]) -> Result<Output> {
        let word = args.first().copied().unwrap_or_default();
        let mut cmd = Command::new(&self.bin);
        cmd.args(args);
        let out = match crate::proc::output_with_timeout(&mut cmd, TIMEOUT) {
            Ok(Some(out)) => out,
            Ok(None) => bail!("`herdr {word}` took longer than {}s", TIMEOUT.as_secs()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                bail!("herdr isn't installed ({} not found)", self.bin.display())
            }
            Err(e) => return Err(e).with_context(|| format!("running `herdr {word}`")),
        };
        if !out.status.success() {
            bail!(
                "`herdr {}` failed ({}): {}",
                args.iter().take(2).copied().collect::<Vec<_>>().join(" "),
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(out)
    }

    fn json<T: for<'de> Deserialize<'de>>(&self, args: &[&str]) -> Result<T> {
        let out = self.run(args)?;
        let text = String::from_utf8_lossy(&out.stdout);
        let reply: Reply<T> = serde_json::from_str(&text)
            .with_context(|| format!("reading herdr output {:?}", text.trim()))?;
        Ok(reply.result)
    }

    /// The pane labelled `label` in this tab, if one is open.
    fn find(&self, label: &str) -> Result<Option<String>> {
        let mut args = vec!["pane", "list"];
        if let Some(ws) = &self.workspace {
            args.extend(["--workspace", ws]);
        }
        let list: ListReply = self.json(&args)?;
        Ok(list
            .panes
            .into_iter()
            .find(|p| {
                p.label.as_deref() == Some(label)
                    && (self.tab.is_none() || p.tab_id == self.tab)
                    && p.pane_id != self.pane
            })
            .map(|p| p.pane_id))
    }

    /// The board split off right of this pane at 32 %, focus staying here; one this tab already
    /// has is reused. Its shell `exec`s the board, so `q` on it closes the pane.
    pub fn open_beside(
        &self,
        slug: &str,
        (dir, exe, env): (&Path, &Path, &[(String, String)]),
    ) -> Result<(BlockRef, Opened)> {
        let label = board_label(slug);
        if let Some(pane) = self.find(&label)? {
            return Ok((BlockRef(format!("{PREFIX}{pane}")), Opened::Reused));
        }
        let ratio = format!("{:.2}", f32::from(100 - BOARD_RATIO) / 100.0);
        let cwd = dir.to_string_lossy();
        let split: PaneReply = self.json(&[
            "pane",
            "split",
            &self.pane,
            "--direction",
            "right",
            "--ratio",
            &ratio,
            "--cwd",
            &cwd,
            "--no-focus",
        ])?;
        let pane = split.pane.pane_id;
        let board = BlockRef(format!("{PREFIX}{pane}"));
        let rest = (|| {
            self.run(&["pane", "rename", &pane, &label])?;
            let line = chief_command(exe, env, &["board", "--project", slug])
                .iter()
                .map(|w| shell_quote(w))
                .collect::<Vec<_>>()
                .join(" ");
            self.run(&["pane", "run", &pane, &format!("exec {line}")])?;
            Ok(())
        })();
        if let Err(e) = rest {
            let _ = self.close(&board);
            return Err(e);
        }
        Ok((board, Opened::Created))
    }

    /// Closes a board pane; one already gone is fine.
    pub fn close(&self, board: &BlockRef) -> Result<()> {
        let Some(pane) = board_pane(board) else {
            bail!("not a herdr board id: {:?}", board.0);
        };
        match self.run(&["pane", "close", pane]) {
            Ok(_) => Ok(()),
            Err(e) if format!("{e:#}").contains("pane_not_found") => Ok(()),
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn board_ids_carry_the_herdr_prefix() {
        assert_eq!(board_pane(&BlockRef("herdr:w1:p3".into())), Some("w1:p3"));
        assert_eq!(board_pane(&BlockRef("b7".into())), None);
        assert_eq!(board_pane(&BlockRef("herdr:".into())), None);
    }

    /// A stand-in `herdr` that logs its arguments and answers as the real one does.
    fn fake(dir: &Path, list: &str) -> PathBuf {
        let bin = dir.join("herdr");
        let log = dir.join("log");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\ncase \"$1 $2\" in\n\
                 'pane list') echo '{list}' ;;\n\
                 'pane split') echo '{{\"id\":\"x\",\"result\":{{\"type\":\"pane_info\",\"pane\":{{\"pane_id\":\"w1:p9\",\"tab_id\":\"w1:t1\"}}}}}}' ;;\n\
                 *) echo '{{\"id\":\"x\",\"result\":{{}}}}' ;;\nesac\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    fn herdr(bin: PathBuf) -> Herdr {
        Herdr {
            bin,
            pane: "w1:p1".into(),
            tab: Some("w1:t1".into()),
            workspace: Some("w1".into()),
        }
    }

    #[test]
    fn splits_labels_and_runs_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let empty = r#"{"id":"x","result":{"type":"pane_list","panes":[{"pane_id":"w1:p1","tab_id":"w1:t1"}]}}"#;
        let h = herdr(fake(dir.path(), empty));
        let env = [("CHIEF_HOME".to_string(), "/h ome".to_string())];
        let (board, opened) = h
            .open_beside("home", (Path::new("/proj"), Path::new("/bin/chief"), &env))
            .unwrap();
        assert_eq!(board, BlockRef("herdr:w1:p9".into()));
        assert_eq!(opened, Opened::Created);
        let log = std::fs::read_to_string(dir.path().join("log")).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines,
            [
                "pane list --workspace w1",
                "pane split w1:p1 --direction right --ratio 0.68 --cwd /proj --no-focus",
                "pane rename w1:p9 chief-home board",
                "pane run w1:p9 exec env 'CHIEF_HOME=/h ome' /bin/chief board --project home",
            ]
        );
    }

    #[test]
    fn reuses_a_board_in_the_same_tab_only() {
        let dir = tempfile::tempdir().unwrap();
        let list = r#"{"id":"x","result":{"panes":[{"pane_id":"w1:p4","tab_id":"w1:t2","label":"chief-home board"},{"pane_id":"w1:p5","tab_id":"w1:t1","label":"chief-home board"}]}}"#;
        let h = herdr(fake(dir.path(), list));
        let (board, opened) = h
            .open_beside("home", (Path::new("/p"), Path::new("/c"), &[]))
            .unwrap();
        assert_eq!((board.0.as_str(), opened), ("herdr:w1:p5", Opened::Reused));
    }
}
