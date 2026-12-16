//! Rebuilding a transcript from a stored session.
//!
//! A session's messages are what the model saw, as the runtime stores them. This
//! module translates them back into the blocks the UI draws.

use crate::ui::block::{self, Block};
use protocol::{Role, SessionMessage};
use std::collections::HashMap;

/// Turn stored messages into transcript blocks.
///
/// Tool results arrive as their own `Role::Tool` messages *after* the assistant
/// turn that requested them. Each one names its call by id, so it fills that
/// call's block wherever the two sit on the wire.
pub fn blocks(messages: &[SessionMessage]) -> Vec<Block> {
    let mut out: Vec<Block> = Vec::new();
    // Index into `out` of each tool block, by the id of the call it shows.
    let mut calls: HashMap<&str, usize> = HashMap::new();

    for msg in messages {
        match msg.role {
            // The system prompt is machinery, not conversation.
            Role::System => {}
            Role::User => {
                if !msg.content.is_empty() {
                    out.push(Block::User(msg.content.clone()));
                }
            }
            Role::Assistant => {
                if !msg.content.trim().is_empty() {
                    out.push(Block::Assistant(msg.content.clone()));
                }
                for call in &msg.tool_calls {
                    if call.name.is_empty() {
                        continue;
                    }
                    let args: serde_json::Value =
                        serde_json::from_str(&call.arguments).unwrap_or_default();
                    // `todo_write` has no transcript block live and none here either: its
                    // package folds the log when the session opens and republishes
                    // the panel, so a stored call would be a second copy of a list
                    // already on screen.
                    if call.name == "todo_write" {
                        continue;
                    }
                    out.push(Block::Tool {
                        title: block::tool_title(&call.name, &args),
                        body: None,
                        kind: block::body_kind(&call.name),
                        failed: false,
                        started: None,
                        took: None,
                    });
                    calls.insert(call.id.as_str(), out.len() - 1);
                }
            }
            Role::Tool => {
                // A result whose call didn't survive compaction has no block to fill.
                let Some(&at) = calls.get(msg.id.as_str()) else { continue };
                if let Block::Tool { body, .. } = &mut out[at] {
                    *body = (!msg.content.is_empty()).then(|| msg.content.clone());
                }
            }
        }
    }
    out
}

/// The line to show when a resumed session is on screen.
pub fn summary(session_id: &str, blocks: &[Block]) -> String {
    let turns = blocks.iter().filter(|b| matches!(b, Block::User(_))).count();
    format!("resumed {session_id} — {turns} turn(s)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::ToolCall;

    fn message(role: Role, id: &str, content: &str, tool_calls: Vec<ToolCall>) -> SessionMessage {
        SessionMessage { id: id.into(), role, content: content.into(), created_at: 0, tool_calls }
    }

    fn call(id: &str, name: &str, arguments: &str) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() }
    }

    #[test]
    fn a_plain_exchange_becomes_user_and_assistant_blocks() {
        let b = blocks(&[
            message(Role::System, "m0", "you are lele", vec![]),
            message(Role::User, "m1", "ciao", vec![]),
            message(Role::Assistant, "m2", "ciao a te", vec![]),
        ]);
        assert_eq!(b.len(), 2, "the system prompt is not conversation");
        assert!(matches!(&b[0], Block::User(t) if t == "ciao"));
        assert!(matches!(&b[1], Block::Assistant(t) if t == "ciao a te"));
    }

    #[test]
    fn a_tool_result_lands_in_the_call_that_asked_for_it() {
        let b = blocks(&[
            message(Role::User, "m1", "lista", vec![]),
            message(Role::Assistant, "m2", "", vec![call("c1", "bash", r#"{"command":"ls"}"#)]),
            message(Role::Tool, "c1", "README.md", vec![]),
            message(Role::Assistant, "m4", "c'è un README", vec![]),
        ]);
        assert_eq!(b.len(), 3);
        match &b[1] {
            Block::Tool { title, body, .. } => {
                assert!(title.contains("bash"), "got {title:?}");
                assert_eq!(body.as_deref(), Some("README.md"));
            }
            Block::User(_) | Block::Assistant(_) | Block::Thinking(_) | Block::Notice { .. }
            | Block::Banner { .. } => panic!("expected a tool block, got {:?}", b[1]),
        }
    }

    #[test]
    fn results_fill_their_own_calls_by_id_even_out_of_order() {
        let b = blocks(&[
            message(Role::Assistant, "m1", "", vec![
                call("a", "read_file", r#"{"path":"a"}"#),
                call("b", "read_file", r#"{"path":"b"}"#),
            ]),
            message(Role::Tool, "b", "contenuto b", vec![]),
            message(Role::Tool, "a", "contenuto a", vec![]),
        ]);
        let bodies: Vec<Option<&str>> = b
            .iter()
            .filter_map(|x| match x {
                Block::Tool { body, .. } => Some(body.as_deref()),
                Block::User(_) | Block::Assistant(_) | Block::Thinking(_) | Block::Notice { .. }
                | Block::Banner { .. } => None,
            })
            .collect();
        assert_eq!(bodies, vec![Some("contenuto a"), Some("contenuto b")]);
    }

    #[test]
    fn an_orphan_tool_result_is_dropped_not_misfiled() {
        // Compaction can drop the assistant turn but keep the result; attaching it
        // to an unrelated call would show the wrong output under the wrong command.
        let b = blocks(&[
            message(Role::Tool, "gone", "orfano", vec![]),
            message(Role::User, "m2", "ciao", vec![]),
        ]);
        assert_eq!(b.len(), 1);
        assert!(matches!(&b[0], Block::User(_)));
    }

    #[test]
    fn an_assistant_turn_that_only_called_tools_adds_no_empty_bubble() {
        let b = blocks(&[message(Role::Assistant, "m1", "   ", vec![call("c1", "bash", "{}")])]);
        assert_eq!(b.len(), 1);
        assert!(matches!(&b[0], Block::Tool { .. }));
    }

    #[test]
    fn malformed_tool_arguments_do_not_lose_the_call() {
        // A truncated session file must still show that the tool ran.
        let b = blocks(&[message(Role::Assistant, "m1", "", vec![call("c1", "bash", "{not json")])]);
        assert_eq!(b.len(), 1);
        assert!(matches!(&b[0], Block::Tool { .. }));
    }

    #[test]
    fn the_summary_counts_user_turns() {
        let b = blocks(&[
            message(Role::User, "m1", "uno", vec![]),
            message(Role::Assistant, "m2", "a", vec![]),
            message(Role::User, "m3", "due", vec![]),
        ]);
        let line = summary("20250101_120000_abc", &b);
        assert!(line.contains("20250101_120000_abc"), "got {line:?}");
        assert!(line.contains('2'), "got {line:?}");
    }
}
