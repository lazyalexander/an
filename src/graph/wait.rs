use super::attempt::AttemptStatus;
use crate::{intent, permission, store::get};
use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

/// Called under the task lock after the usual graph-state scheduler advance.
pub(super) fn snapshot(db: &Connection, task: &str, graph: &Value, after: u64) -> Result<Value> {
    let activity = graph["activity"]
        .as_object()
        .context("Missing graph activity")?;
    let events = graph["events"].as_array().context("Missing graph events")?;
    let mut response = json!({"revision":graph["revision"], "cursor":events.len()});
    let new_delivery = events
        .iter()
        .rev()
        .take_while(|event| event["cursor"].as_u64().is_some_and(|n| n > after))
        .any(|event| event["kind"] == "done" && event["data"]["delivery"].is_string());
    let reason = if let Some((node, _)) = activity.iter().find(|(_, a)| {
        matches!(
            AttemptStatus::of(a),
            AttemptStatus::Failed | AttemptStatus::Unknown | AttemptStatus::Cancelled
        )
    }) {
        response["node"] = json!(node);
        "failed"
    } else if new_delivery
        || (!activity.is_empty()
            && activity
                .values()
                .all(|a| AttemptStatus::of(a).allows_task_close()))
    {
        let mut deliveries = Vec::new();
        for id in activity.values().filter_map(|a| a["delivery"].as_str()) {
            let delivery = get(db, "graph_delivery", id)?;
            anyhow::ensure!(delivery["task"] == task, "Delivery outside task");
            deliveries.push(json!({"id":id,"files":delivery["outputs"]}));
        }
        response["deliveries"] = json!(deliveries);
        "completed"
    } else if let Some((node, _)) = activity.iter().find(|(_, a)| {
        AttemptStatus::of(a) == AttemptStatus::Waiting
            || matches!(
                a["waiting_reason"]["reason"].as_str(),
                Some("decision" | "publication_review")
            )
    }) {
        response["node"] = json!(node);
        "awaiting_person"
    } else if !permission::pending(db, task)?.is_empty()
        || intent::show(db, task)?["status"] == "pending"
    {
        "awaiting_permission"
    } else {
        "timeout"
    };
    response["reason"] = json!(reason);
    Ok(response)
}
