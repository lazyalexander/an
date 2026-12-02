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
    if let Some(event) = events.iter().find(|e| {
        e["cursor"].as_u64().is_some_and(|c| c > after)
            && (matches!(
                e["kind"].as_str(),
                Some("review_feedback" | "plan_approved")
            ) || (graph["plan"].is_object()
                && e["kind"] == "done"
                && e["data"]["delivery"].is_string()))
    }) {
        response["cursor"] = event["cursor"].clone();
        if event["kind"] == "done" {
            let id = event["data"]["delivery"].as_str().unwrap();
            response["reason"] = json!("completed");
            response["deliveries"] = json!([delivery(db, task, id)?]);
            return Ok(response);
        }
        for key in [
            "stage",
            "plan_id",
            "plan_revision",
            "digest",
            "review_id",
            "action",
            "feedback",
        ] {
            response[key] = event["data"][key].clone();
        }
        response["reason"] = event["kind"].clone();
        return Ok(response);
    }
    if graph["plan"]["status"] == "pending" {
        response["reason"] = json!("awaiting_plan_review");
        response["plan_id"] = graph["plan"]["plan_id"].clone();
        response["plan_revision"] = graph["plan"]["plan_revision"].clone();
        return Ok(response);
    }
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
            deliveries.push(delivery(db, task, id)?);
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

fn delivery(db: &Connection, task: &str, id: &str) -> Result<Value> {
    let record = get(db, "graph_delivery", id)?;
    anyhow::ensure!(record["task"] == task, "Delivery outside task");
    Ok(json!({"id":id,"files":record["outputs"]}))
}
