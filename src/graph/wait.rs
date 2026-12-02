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
    let authority =
        crate::store::hash(crate::store::canonical(&permission::stamp(db, task)?).as_bytes());
    response["latest_instruction_cursor"] =
        json!(super::plan::latest_instruction(graph, &authority)?.map(|e| &e["cursor"]));
    for event in events {
        if event["cursor"].as_u64().context("Invalid event cursor")? <= after {
            continue;
        }
        let unread = match event["kind"].as_str() {
            Some("instruction" | "review_feedback" | "plan_approved") => {
                super::view::event_visible(db, task, events, event, &authority)?
            }
            Some("done") => super::view::delivery_visible(db, task, event, &authority)?,
            _ => false,
        };
        if !unread {
            continue;
        }
        response["cursor"] = event["cursor"].clone();
        if event["kind"] == "instruction" {
            response["reason"] = json!("instruction_received");
            response["instruction_cursor"] = event["cursor"].clone();
            response["text"] = event["data"]["text"].clone();
            return Ok(response);
        }
        if event["kind"] == "done" {
            let id = event["data"]["delivery"].as_str().unwrap();
            response["reason"] = json!("completed");
            response["deliveries"] = json!([delivery(db, task, id, &event["cursor"])?]);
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
    if graph["plan"]["status"] == "pending"
        && super::plan::visible_revision(db, task, &graph["plan"], &authority)?
    {
        response["reason"] = json!("awaiting_plan_review");
        response["plan_id"] = graph["plan"]["plan_id"].clone();
        response["plan_revision"] = graph["plan"]["plan_revision"].clone();
        return Ok(response);
    }
    let reason = if let Some((node, _)) = activity.iter().find(|(_, a)| {
        matches!(
            AttemptStatus::of(a),
            AttemptStatus::Failed | AttemptStatus::Unknown | AttemptStatus::Cancelled
        )
    }) {
        response["node"] = json!(node);
        "failed"
    } else if !activity.is_empty()
        && activity
            .values()
            .all(|a| AttemptStatus::of(a).allows_task_close())
    {
        let mut deliveries = Vec::new();
        for event in events {
            if super::view::delivery_visible(db, task, event, &authority)? {
                deliveries.push(delivery(
                    db,
                    task,
                    event["data"]["delivery"].as_str().unwrap(),
                    &event["cursor"],
                )?);
            }
        }
        response["deliveries"] = json!(deliveries);
        "completed"
    } else if let Some((node, _)) = activity.iter().find(|(_, a)| {
        a["authority"] == authority
            && (AttemptStatus::of(a) == AttemptStatus::Waiting
                || matches!(
                    a["waiting_reason"]["reason"].as_str(),
                    Some("decision" | "publication_review")
                ))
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

fn delivery(db: &Connection, task: &str, id: &str, cursor: &Value) -> Result<Value> {
    let record = get(db, "graph_delivery", id)?;
    anyhow::ensure!(record["task"] == task, "Delivery outside task");
    Ok(json!({"id":id,"files":record["outputs"],"cursor":cursor}))
}
