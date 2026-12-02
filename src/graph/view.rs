use crate::{
    intent, permission,
    store::{canonical, get, hash},
};
use anyhow::{Context, Result};
use rusqlite::Connection;
use serde_json::{json, Value};

pub(super) fn task(db: &Connection, task: &str, t: &Value, mut graph: Value) -> Result<Value> {
    let authorized = permission::current(db, task).is_ok();
    let authority = if authorized {
        Some(hash(canonical(&permission::stamp(db, task)?).as_bytes()))
    } else {
        None
    };
    project_nodes_and_activities(db, task, &mut graph, authority.as_deref())?;
    if !authorized {
        for node in graph["nodes"]
            .as_object_mut()
            .context("Invalid graph nodes")?
            .values_mut()
        {
            *node = json!({"id":node["id"],"kind":node["kind"]});
        }
    }
    let intent = if authorized {
        intent::public(intent::show(db, task)?)
    } else {
        Value::Null
    };
    Ok(
        json!({"intent":intent,"task":task,"revision":graph["revision"],"nodes":graph["nodes"],"activity":graph["activity"],"closed":t["closed"]==true,"authorized":authorized,"timeline":timeline(db, task, &graph, authority.as_deref())?,"control":graph.get("control").cloned().unwrap_or(json!("running"))}),
    )
}

/// Apply the same visibility boundary to the checkpoint as to its event.
fn payload_visible(db: &Connection, task: &str, data: &Value, authority: &str) -> Result<bool> {
    if let Some(id) = data["delivery"].as_str() {
        if !data["authority"].is_string() {
            return Ok(super::evidence::publication_authority(db, task, id)? == authority);
        }
    }
    if data["authority"] != authority {
        return Ok(false);
    }
    let evidence = &data["evidence"];
    if let Some(owner) = evidence.get("authority") {
        return Ok(owner == authority);
    }
    // Check snapshots produced before run evidence carried its own stamp.
    if let Some(id) = evidence["run"].as_str() {
        return Ok(crate::store::find(db, "run", id)?.is_some_and(|r| {
            r["task"] == task && super::evidence::digest(&r["input_stamp"]) == authority
        }));
    }
    Ok(true)
}

pub(crate) fn project_activity(
    db: &Connection,
    task: &str,
    state: &mut Value,
    authority: Option<&str>,
) -> Result<()> {
    let bare = state.as_object().is_some_and(|m| {
        m.keys()
            .all(|key| matches!(key.as_str(), "id" | "attempt" | "status"))
    });
    let visible = if let Some(stamp) = authority {
        bare || payload_visible(db, task, state, stamp)?
    } else {
        false
    };
    if !visible {
        *state = json!({"status":state["status"]});
    }
    Ok(())
}

/// Definitions are immutable. Their submission or expansion owns their execution
/// references even when the scheduler subsequently evaluates a different attempt.
pub(crate) fn visible_definitions(
    db: &Connection,
    task: &str,
    events: &[Value],
    authority: &str,
) -> Result<std::collections::BTreeSet<String>> {
    let mut visible = std::collections::BTreeSet::new();
    for event in events {
        let members = match event["kind"].as_str() {
            Some("submitted") => &event["nodes"],
            Some("expanded") => &event["data"]["nodes"],
            _ => continue,
        };
        // A legacy membership-only event can be public without proving the
        // authority of the node's execution references.
        if (event["data"]["authority"].is_string() || event["instruction_cursor"].is_u64())
            && event_visible(db, task, events, event, authority)?
        {
            visible.extend(
                members
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
    Ok(visible)
}

pub(crate) fn project_definition(node: &mut Value, visible: bool) {
    if visible {
        return;
    }
    if let Some(fields) = node.as_object_mut() {
        fields.retain(|key, _| {
            matches!(
                key.as_str(),
                "id" | "kind"
                    | "inputs"
                    | "outputs"
                    | "after"
                    | "save"
                    | "continuation"
                    | "confirm_delivery"
            )
        });
    }
    for reference in node
        .get_mut("inputs")
        .and_then(Value::as_object_mut)
        .into_iter()
        .flat_map(|m| m.values_mut())
    {
        if let Some(fields) = reference.as_object_mut() {
            fields.retain(|key, _| matches!(key.as_str(), "node" | "port" | "input"));
        }
    }
    for key in ["save", "confirm_delivery"] {
        if let Some(fields) = node.get_mut(key).and_then(Value::as_object_mut) {
            fields.retain(|key, _| matches!(key.as_str(), "node" | "port"));
        }
    }
}

fn project_nodes_and_activities(
    db: &Connection,
    task: &str,
    graph: &mut Value,
    authority: Option<&str>,
) -> Result<()> {
    if let Some(stamp) = authority {
        let events = graph["events"].as_array().context("Missing graph events")?;
        let visible = visible_definitions(db, task, events, stamp)?;
        for (id, node) in graph["nodes"]
            .as_object_mut()
            .context("Missing graph nodes")?
        {
            project_definition(node, visible.contains(id));
        }
    }
    for state in graph["activity"]
        .as_object_mut()
        .context("Invalid graph activity")?
        .values_mut()
    {
        project_activity(db, task, state, authority)?;
    }
    Ok(())
}

pub(super) fn project_graph(
    db: &Connection,
    task: &str,
    graph: &mut Value,
    authority: &str,
    after: u64,
) -> Result<()> {
    project_nodes_and_activities(db, task, graph, Some(authority))?;
    let history = graph["events"].as_array().context("Missing events")?;
    let mut events = Vec::new();
    for event in history {
        if event["cursor"].as_u64().context("Invalid event cursor")? > after
            && event_visible(db, task, history, event, authority)?
        {
            let mut event = event.clone();
            if event["kind"] == "plan_proposed" {
                super::plan::restore_proposal_links(db, task, &mut event["data"])?;
            }
            events.push(event);
        }
    }
    graph["events"] = Value::Array(events);
    Ok(())
}

pub(super) fn requests(db: &Connection, task: &str, graph: &Value) -> Result<Value> {
    let mut pending = vec![];
    let card = intent::show(db, task)?;
    let stamp = permission::stamp(db, task)?;
    for state in graph["activity"]
        .as_object()
        .into_iter()
        .flatten()
        .map(|(_, v)| v)
    {
        for key in state["requests"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .chain(state.get("proposal_request"))
        {
            let r = get(db, "request", key.as_str().context("Invalid request ID")?)?;
            if r["state"] == "pending" && r["revisions"] == stamp {
                let mut entry = json!({"id":key,"scope":r["scope"],"details":r["details"],"operation":r["operation"]});
                if let Some(version) = r["route"].get("revision") {
                    entry["revision"] = version.clone();
                }
                if card["status"] == "pending" && intent::route_index(&card, &r["route"]).is_some()
                {
                    entry["intent"] = card["id"].clone();
                }
                pending.push(entry);
            }
        }
    }
    let mut stmt=db.prepare("SELECT r.body FROM objects e JOIN objects r ON r.kind='request' AND r.id=json_extract(e.body,'$') WHERE e.kind='graph_evidence_request' AND json_extract(r.body,'$.task')=? AND json_extract(r.body,'$.state')='pending'")?;
    for row in stmt.query_map([task], |row| row.get::<_, String>(0))? {
        let r: Value = serde_json::from_str(&row?)?;
        if r["revisions"] == stamp {
            pending.push(json!({"id":r["id"],"scope":r["scope"],"details":r["details"],"operation":r["operation"]}));
        }
    }
    Ok(json!(pending))
}

pub(crate) fn instruction_visible(event: &Value, authority: &str) -> bool {
    event["kind"] == "instruction"
        && event["actor"] == "user"
        && event["data"]["authority"] == authority
}

pub(super) fn event_at<'a>(events: &'a [Value], cursor: &Value) -> Option<&'a Value> {
    let index = usize::try_from(cursor.as_u64()?.checked_sub(1)?).ok()?;
    events.get(index).filter(|event| &event["cursor"] == cursor)
}

pub(super) fn delivery_visible(
    db: &Connection,
    task: &str,
    event: &Value,
    authority: &str,
) -> Result<bool> {
    Ok(event["kind"] == "done"
        && event["data"]["delivery"].is_string()
        && payload_visible(db, task, &event["data"], authority)?)
}

pub(super) fn event_visible(
    db: &Connection,
    task: &str,
    events: &[Value],
    event: &Value,
    authority: &str,
) -> Result<bool> {
    let data = &event["data"];
    if data["authority"].is_string() && data["authority"] != authority {
        return Ok(false);
    }
    let instruction =
        |cursor| event_at(events, cursor).is_some_and(|e| instruction_visible(e, authority));
    match event["kind"].as_str() {
        Some("instruction") => Ok(instruction_visible(event, authority)),
        Some("message") => {
            if data["authority"] != authority
                || !(data["reply_to"].is_null() || instruction(&data["reply_to"]))
            {
                return Ok(false);
            }
            if data["delivery_cursor"].is_null() {
                return Ok(true);
            }
            match event_at(events, &data["delivery_cursor"]) {
                Some(e) => delivery_visible(db, task, e, authority),
                None => Ok(false),
            }
        }
        Some("intent_decided") => Ok(instruction(&data["instruction_cursor"])),
        Some("plan_proposed" | "plan_approved" | "review_feedback") => {
            super::plan::visible_revision(db, task, &event["data"], authority)
        }
        // Historical surface events have only the request ID. Its committed
        // waiting state carries the authority under which the panel was shown.
        Some("responded" | "viewed") if event["data"].get("authority").is_none() => {
            let id = event["data"]["request"]
                .as_str()
                .context("Missing surface request")?;
            Ok(crate::store::find(db, "graph_ready", id)?
                .is_some_and(|ready| ready["authority"] == authority))
        }
        // Older structural events may contain only public plan membership
        // or a control transition. Receipts and execution IDs require proof.
        Some("submitted") if data.is_null() => Ok(event["decision_receipt"].is_null()
            && (event["instruction_cursor"].is_null()
                || instruction(&event["instruction_cursor"]))),
        Some("paused" | "resumed" | "stopped" | "closed") if !data["authority"].is_string() => {
            Ok(data.as_object().is_some_and(|fields| {
                fields
                    .values()
                    .all(|v| v.as_array().is_some_and(Vec::is_empty))
            }))
        }

        _ => payload_visible(db, task, data, authority),
    }
}

/// Historical projections store individual events. Only linked events need
/// the graph history to check the authority of the referenced cursor.
pub(crate) fn stored_event_visible(
    db: &Connection,
    task: &str,
    event: &Value,
    authority: &str,
) -> Result<bool> {
    let graph;
    let linked_submission = event["kind"] == "submitted"
        && event["data"].is_null()
        && event["instruction_cursor"].is_u64();
    let events = if linked_submission
        || matches!(event["kind"].as_str(), Some("message" | "intent_decided"))
    {
        graph = get(db, "graph", task)?;
        graph["events"]
            .as_array()
            .context("Missing events")?
            .as_slice()
    } else {
        &[]
    };
    event_visible(db, task, events, event, authority)
}

/// Project only user-facing fields. Execution event data may contain prompts,
/// commands, intermediate results and private binding metadata.
fn timeline(
    db: &Connection,
    task: &str,
    graph: &Value,
    authority: Option<&str>,
) -> Result<Vec<Value>> {
    let Some(stamp) = authority else {
        return Ok(vec![]);
    };
    let mut rows = Vec::new();
    let mut decisions = std::collections::HashMap::new();
    let events = graph["events"].as_array().map_or(&[][..], Vec::as_slice);
    for event in events {
        if !event_visible(db, task, events, event, stamp)? {
            continue;
        }
        let id = &event["node"];
        let data = &event["data"];
        let kind = event["kind"].as_str().unwrap_or("");
        let node = &graph["nodes"][id.as_str().unwrap_or("")];
        let mut row = json!({"cursor":event["cursor"], "time_ms":event["time_ms"]});
        match kind {
            "done" if node["kind"] == "delivery" && data["delivery"].is_string() => {
                row["kind"] = json!("delivery");
                row["delivery"] = data["delivery"].clone();
            }
            "instruction" if event["actor"] == "user" => {
                row["kind"] = json!("instruction");
                row["text"] = data["text"].clone();
            }
            "message" if event["actor"] == "agent" => {
                row["kind"] = json!("message");
                row["text"] = data["text"].clone();
                row["purpose"] = data["purpose"].clone();
                row["reply_to"] = data["reply_to"].clone();
            }
            "waiting" if node["kind"] == "surface" && data["authority"].as_str() == authority => {
                let Some(request) = data["id"].as_str() else {
                    continue;
                };
                if decisions.contains_key(request) {
                    continue;
                }
                decisions.insert(request, rows.len());
                row["kind"] = json!("decision");
                row["request"] = json!(request);
                row["node"] = id.clone();
            }
            "responded" => {
                if let Some(&index) = data["request"].as_str().and_then(|key| decisions.get(key)) {
                    let item: &mut Value = &mut rows[index];
                    item["response"] = data["response"].clone();
                }
                continue;
            }
            "submitted" | "expanded" => {
                // Fold the agent's work into one readable stage with progress;
                // commands, inputs and tool calls stay behind the sources view.
                let added = if kind == "submitted" {
                    &event["nodes"]
                } else {
                    &data["nodes"]
                };
                let Some(stage) = stage(graph, added) else {
                    continue;
                };
                row["kind"] = json!("stage");
                row["origin"] = json!(if kind == "submitted" {
                    "agent"
                } else {
                    "driver"
                });
                for (key, value) in stage {
                    row[key] = value;
                }
            }
            "failed" | "unknown" => {
                row["kind"] = json!("failure");
                row["node"] = id.clone();
                row["request"] = data["id"].clone();
                row["reason"] = json!(if kind == "unknown" {
                    "unknown"
                } else {
                    failure_reason(data["error"].as_str().unwrap_or(""))
                });
            }
            "paused" | "resumed" | "stopped" | "closed" => {
                row["kind"] = json!("control");
                row["action"] = json!(kind);
            }
            _ => continue,
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Work nodes added together, as titled steps with their current status.
fn stage(graph: &Value, added: &Value) -> Option<serde_json::Map<String, Value>> {
    let mut steps = vec![];
    for id in added
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        let node = &graph["nodes"][id];
        if !matches!(node["kind"].as_str(), Some("run" | "expand" | "model")) {
            continue; // decisions and deliveries have their own rows
        }
        let status = graph["activity"][id]["status"].as_str().unwrap_or("queued");
        steps.push(json!({"node":id,"title":node.get("title").cloned().unwrap_or(json!(id)),"status":status}));
    }
    if steps.is_empty() {
        return None;
    }
    let done = steps.iter().filter(|s| s["status"] == "done").count();
    let any = |states: &[&str]| {
        steps
            .iter()
            .any(|s| states.contains(&s["status"].as_str().unwrap_or("")))
    };
    let state = if any(&["failed", "unknown"]) {
        "failed"
    } else if done == steps.len() {
        "done"
    } else if any(&[
        "queued",
        "running",
        "permission_required",
        "cleanup_pending",
    ]) {
        "running"
    } else {
        "stopped"
    };
    let mut row = serde_json::Map::new();
    row.insert("total".into(), json!(steps.len()));
    row.insert("done".into(), json!(done));
    row.insert("state".into(), json!(state));
    row.insert("steps".into(), json!(steps));
    Some(row)
}

/// A readable category for a failure. The person sees the locale text for the
/// category; the raw error stays available through the node's sources.
fn failure_reason(error: &str) -> &'static str {
    let lower = error.to_lowercase();
    if lower.contains("denied") || lower.contains("host policy") {
        "denied"
    } else if lower.contains("authority") || lower.contains("turn") {
        "authority"
    } else if lower.contains("exited") || lower.contains("exit status") {
        "exit"
    } else if lower.contains("output") {
        "output"
    } else if lower.contains("budget") || lower.contains("quota") || lower.contains("exceeds") {
        "budget"
    } else if lower.contains("declaration")
        || lower.contains("manifest")
        || lower.contains("admission")
    {
        "declaration"
    } else {
        "other"
    }
}

#[cfg(test)]
mod timeline_tests {
    use super::*;
    use crate::graph::event;

    #[allow(
        clippy::disallowed_methods,
        reason = "isolated historical surface fixture"
    )]
    fn timeline(graph: &Value, authority: Option<&str>) -> Vec<Value> {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")
            .unwrap();
        crate::store::put(&db, "graph_ready", "first", &json!({"authority":"current"})).unwrap();
        super::timeline(&db, "task", graph, authority).unwrap()
    }

    #[test]
    fn agent_work_folds_into_stages_with_readable_failures() {
        let mut graph = json!({"nodes":{
            "render":{"kind":"run","title":"渲染草图","argv":["secret-cmd"]},
            "judge":{"kind":"model","title":"挑选方案"},
            "pick":{"kind":"surface"},
            "fix":{"kind":"run"}},
            "activity":{"render":{"status":"done"},"judge":{"status":"running"},
                        "pick":{"status":"waiting"},"fix":{"status":"failed"}},
            "events":[]});
        let events = graph["events"].as_array_mut().unwrap();
        events.push(json!({"cursor":1,"actor":"agent","kind":"submitted",
            "nodes":["render","judge","pick"]}));
        events.push(json!({"cursor":2,"actor":"agent","kind":"submitted","nodes":["pick"]}));
        event(
            &mut graph,
            "host",
            "expanded",
            "driver",
            json!({"authority":"current","nodes":["fix"]}),
        );
        event(
            &mut graph,
            "host",
            "failed",
            "fix",
            json!({"authority":"current","id":"a","error":"Guest command exited exit status: 7"}),
        );
        event(
            &mut graph,
            "host",
            "failed",
            "fix",
            json!({"authority":"current","id":"b","error":"Denied by workspace flow policy"}),
        );
        let rows = timeline(&graph, Some("current"));
        let stages: Vec<_> = rows.iter().filter(|r| r["kind"] == "stage").collect();
        assert_eq!(
            stages.len(),
            2,
            "a submission of only decisions is not a stage"
        );
        assert_eq!(stages[0]["total"], 2);
        assert_eq!(stages[0]["done"], 1);
        assert_eq!(stages[0]["state"], "running");
        assert_eq!(stages[0]["steps"][0]["title"], "渲染草图");
        assert_eq!(stages[1]["origin"], "driver");
        assert_eq!(stages[1]["steps"][0]["title"], "fix");
        assert_eq!(stages[1]["state"], "failed");
        assert!(!serde_json::to_string(&rows).unwrap().contains("secret-cmd"));
        let reasons: Vec<_> = rows
            .iter()
            .filter(|r| r["kind"] == "failure")
            .map(|r| r["reason"].clone())
            .collect();
        assert_eq!(reasons, [json!("exit"), json!("denied")]);
        assert!(timeline(&graph, None).iter().all(|r| r["kind"] != "stage"));
    }

    #[test]
    fn projection_preserves_attempts_and_filters_private_history() {
        let mut graph = json!({"nodes":{"a":{"kind":"surface"},"b":{"kind":"surface"},
            "end":{"kind":"delivery"}},"events":[]});
        let waiting = json!({"id":"first","authority":"current","argv":"hidden"});
        event(
            &mut graph,
            "user",
            "instruction",
            "task",
            json!({"text":"revise","authority":"current"}),
        );
        event(&mut graph, "host", "waiting", "a", waiting.clone());
        event(&mut graph, "host", "waiting", "a", waiting);
        event(
            &mut graph,
            "host",
            "waiting",
            "b",
            json!({"id":"second","authority":"current"}),
        );
        event(
            &mut graph,
            "user",
            "responded",
            "a",
            json!({"request":"first","response":{"choice":"B"}}),
        );
        event(
            &mut graph,
            "host",
            "failed",
            "job",
            json!({"authority":"current","id":"job1","error":"hidden"}),
        );
        event(&mut graph, "user", "paused", "task", json!({}));
        event(
            &mut graph,
            "host",
            "running",
            "job",
            json!({"prompt":"hidden"}),
        );
        event(
            &mut graph,
            "host",
            "waiting",
            "a",
            json!({"id":"retry","authority":"current"}),
        );
        event(
            &mut graph,
            "host",
            "done",
            "end",
            json!({"authority":"current","delivery":"published","bindings":"hidden"}),
        );
        let rows = timeline(&graph, Some("current"));
        assert_eq!(
            rows.iter()
                .map(|r| r["cursor"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            [1, 2, 4, 6, 7, 9, 10]
        );
        assert_eq!(rows[1]["response"]["choice"], "B");
        assert_eq!(rows[2]["request"], "second");
        assert!(rows[5].get("response").is_none());
        assert!(!json!(rows).to_string().contains("hidden"));
        assert!(timeline(&graph, None).is_empty());
        assert_eq!(timeline(&graph, Some("next")).len(), 1);
    }
}
