//! Preserve what the person saw separately from the host reception position.
use super::event;
use crate::{
    permission,
    store::{canonical, hash, put},
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Only created from an explicitly identified instruction in this authority's task history.
#[derive(Clone, Copy, Serialize)]
#[serde(transparent)]
pub(super) struct InstructionAck(u64);

impl InstructionAck {
    pub(super) fn cursor(self) -> u64 {
        self.0
    }

    fn checked(task: &str, authority: &str, events: &[Value], cursor: &Value) -> Option<Self> {
        let instruction = super::projection::event_at(events, cursor)?;
        (instruction["node"] == task && super::instruction_visible(instruction, authority))
            .then(|| Self(cursor.as_u64().unwrap()))
    }

    pub(super) fn supplied(
        task: &str,
        authority: &str,
        graph: &Value,
        args: &Value,
    ) -> Result<Option<Self>> {
        args.get("instruction_cursor")
            .map(|cursor| {
                Self::checked(
                    task,
                    authority,
                    graph["events"].as_array().context("Missing graph events")?,
                    cursor,
                )
                .context("Expected an instruction from the current task and authority")
            })
            .transpose()
    }

    pub(super) fn recorded(
        task: &str,
        authority: &str,
        events: &[Value],
        event: &Value,
    ) -> Option<Self> {
        if event["actor"] != "agent" {
            return None;
        }
        let data = &event["data"];
        if data
            .get("authority")
            .is_some_and(|stamp| stamp != authority)
        {
            return None;
        }
        let cursor = match event["kind"].as_str()? {
            "submitted" => &event["instruction_cursor"],
            "plan_proposed" if event["node"] == task => match data.get("instruction_ack") {
                Some(cursor) if cursor == &data["instruction_cursor"] => cursor,
                None if data["instruction_cursor_explicit"] == true => &data["instruction_cursor"],
                _ => return None,
            },
            _ => return None,
        };
        if cursor.as_u64()? >= event["cursor"].as_u64()? {
            return None;
        }
        Self::checked(task, authority, events, cursor)
    }
}

#[derive(Deserialize)]
struct InstructionRequest {
    text: String,
    revision: u64,
}

#[derive(Serialize)]
struct PositionContext {
    seen_cursor: Option<u64>,
    received_cursor: u64,
    events_advanced: Option<bool>,
}

/// Record the original words without answering a pending decision.
pub(super) fn instruct(
    tx: &rusqlite::Transaction,
    task: &str,
    t: &Value,
    graph: &mut Value,
    args: &Value,
) -> Result<Value> {
    permission::controller(tx, task)?;
    ensure!(t["closed"] != true, "Task closed");
    let request: InstructionRequest = serde_json::from_value(args.clone())?;
    let text = &request.text;
    ensure!(!text.trim().is_empty(), "Empty instruction");
    let max = crate::config::load()?.limit("instruction_max_bytes");
    ensure!(text.len() as u64 <= max, "Instruction exceeds {max} bytes");
    let seen = request.revision;
    let current = graph["revision"].as_u64().unwrap_or(0);
    ensure!(seen <= current, "Unknown graph revision");
    super::scheduler::recover_deliveries(tx, task, graph)?;
    let received_cursor = graph["events"].as_array().map_or(0, Vec::len) as u64;
    let seen_cursor = args
        .get("seen_cursor")
        .map(|value| {
            value
                .as_u64()
                .context("Expected the event cursor the person saw")
        })
        .transpose()?;
    if let Some(cursor) = seen_cursor {
        ensure!(cursor <= received_cursor, "Unknown event cursor");
        let revision = if cursor == 0 {
            0
        } else {
            crate::provenance::position_revision(tx, task, cursor)?
        };
        ensure!(revision == seen, "Graph revision and event cursor differ");
    }
    if args.get("selection").is_some() || args.get("recipient").is_some() {
        let cursor = seen_cursor.context("Instruction context requires seen_cursor")?;
        let recipient = args
            .get("recipient")
            .map(|value| value.as_str().context("Expected recipient grant ID"))
            .transpose()?;
        let empty = json!({"blocks":[]});
        crate::provenance::capture_instruction_selection(
            tx,
            task,
            cursor,
            received_cursor + 1,
            args.get("selection").unwrap_or(&empty),
            recipient,
        )?;
    }
    let stale = seen != current;
    let context = PositionContext {
        seen_cursor,
        received_cursor,
        events_advanced: seen_cursor.map(|cursor| cursor != received_cursor),
    };
    event(
        graph,
        "user",
        "instruction",
        task,
        json!({"text":text,"seen_revision":seen,"revision":current,"stale":stale,"context":context,"authority":hash(canonical(&permission::stamp(tx,task)?).as_bytes())}),
    );
    if t["plan_review_required"] == true {
        super::plan::invalidate(tx, task, graph)?;
    }
    put(tx, "graph", task, graph)?;
    let cursor = graph["events"].as_array().map_or(0, Vec::len);
    Ok(
        json!({"cursor":cursor,"revision":current,"stale":stale,"context":context,"authority":hash(canonical(&permission::stamp(tx,task)?).as_bytes())}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ack_requires_an_explicit_prior_instruction_in_the_same_task_and_authority() {
        let events = vec![
            json!({"cursor":1,"kind":"instruction","actor":"user","node":"task","data":{"authority":"owner"}}),
        ];
        let proposed = json!({"cursor":2,"kind":"plan_proposed","actor":"agent","node":"task",
            "data":{"instruction_cursor":1,"instruction_cursor_explicit":true}});
        let read = |e: &Value, task, authority| {
            InstructionAck::recorded(task, authority, &events, e).map(InstructionAck::cursor)
        };
        assert_eq!(read(&proposed, "task", "owner"), Some(1));
        assert_eq!(read(&proposed, "other", "owner"), None);
        assert_eq!(read(&proposed, "task", "rotated"), None);
        let mut legacy = proposed.clone();
        legacy["data"]
            .as_object_mut()
            .unwrap()
            .remove("instruction_cursor_explicit");
        assert_eq!(read(&legacy, "task", "owner"), None);
        for (key, value) in [
            ("instruction_cursor", json!(2)),
            ("instruction_cursor_explicit", json!(false)),
            ("instruction_ack", Value::Null),
            ("authority", json!("retired")),
        ] {
            let mut invalid = proposed.clone();
            invalid["data"][key] = value;
            assert_eq!(read(&invalid, "task", "owner"), None);
        }
    }
}
