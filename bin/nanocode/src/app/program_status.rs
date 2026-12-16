use std::{borrow::Cow, collections::BTreeMap, io};

use nanocode_tui::{
    terminal::{Blocker, ProgramStatus, ProgramStatusRecord, TerminalSession},
    tree::{NodeStatus, TreeNode},
};

use super::{App, PROGRAM_STATUS_APP, TurnState, Unseen};
use crate::side::SIDE_AGENT;

impl App {
    pub(super) fn report_program_status(
        &self,
        terminal: &mut TerminalSession,
        status: ProgramStatus,
    ) -> io::Result<()> {
        if !terminal.supports_program_status() {
            return Ok(());
        }
        terminal.report_status_with_message(
            PROGRAM_STATUS_APP,
            status,
            self.title(),
            &self.program_status_message(status),
        )?;
        let nodes: BTreeMap<_, _> = self
            .tree
            .nodes()
            .iter()
            .map(|node| (node.id.as_str(), node))
            .collect();
        let children = nodes
            .values()
            .filter_map(|node| {
                let status = match node.status {
                    NodeStatus::Pending | NodeStatus::Running => ProgramStatus::Working,
                    NodeStatus::Idle => ProgramStatus::Idle,
                    NodeStatus::Completed => ProgramStatus::Done,
                    NodeStatus::Failed | NodeStatus::Unrecoverable => ProgramStatus::Error,
                    NodeStatus::Closed => return None,
                };
                let id = agent_status_path(&nodes, node)?;
                Some((
                    id,
                    ProgramStatusRecord::new(status, &node.label, &node.detail),
                ))
            })
            .collect();
        terminal.report_status_children(children)
    }

    fn program_status_message(&self, status: ProgramStatus) -> Cow<'_, str> {
        let message = match &self.turn {
            _ if status == ProgramStatus::Blocked(Blocker::Auth) => "Needs sign-in",
            _ if status == ProgramStatus::Blocked(Blocker::Hand) => "Waiting for a hand to connect",
            TurnState::Idle if self.starting => "connecting…",
            TurnState::Idle => match &self.unseen {
                Unseen::Done(answer) | Unseen::Failed(answer) => answer,
                Unseen::Nothing if status == ProgramStatus::Working => "Working",
                Unseen::Nothing => "",
            },
            _ if self.interrupting => "interrupting…",
            _ if let Some(retry) = self.mapper.retry() => {
                let reason = if retry.reason.is_empty() {
                    "Request failed"
                } else {
                    &retry.reason
                };
                let attempt = retry.attempt;
                return Cow::Owned(match retry.attempts {
                    Some(total) => format!("{reason} (retrying · attempt {attempt} of {total})"),
                    None => format!("{reason} (retrying · attempt {attempt})"),
                });
            }
            _ if let Some(activity) = self.mapper.tool_activity() => activity,
            TurnState::External(_) => "Working (woken by a finished subagent)",
            _ => "Thinking",
        };
        Cow::Borrowed(message)
    }
}

fn agent_status_path<'a>(
    nodes: &BTreeMap<&str, &'a TreeNode>,
    mut node: &'a TreeNode,
) -> Option<String> {
    let mut path = Vec::new();
    for _ in 0..nodes.len() {
        let segment = match node.id.strip_prefix(SIDE_AGENT) {
            Some(id) => format!("btw-agents/{id}"),
            None => format!("agents/{}", node.id),
        };
        path.push(segment);
        let Some(parent) = node.parent.as_deref().and_then(|parent| nodes.get(parent)) else {
            path.reverse();
            return Some(path.join("/"));
        };
        node = parent;
    }
    nanocode_trace::warn!(target: "nanocode", agent.id = %node.id, "cycle in subagent tree");
    None
}

pub(super) fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().to_owned()
}
