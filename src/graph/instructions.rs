//! Preserve what the person saw separately from the host reception position.
use super::event;
use crate::{
    permission,
    store::{canonical, hash, put},
};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
    tx: &Connection,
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
