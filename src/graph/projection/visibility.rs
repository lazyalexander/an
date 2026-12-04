use super::*;

/// Apply the same visibility boundary to the checkpoint as to its event.
pub(super) fn payload_visible(
    db: &Connection,
    task: &str,
    data: &Value,
    authority: &str,
) -> Result<bool> {
    let owned = match data["authority"].as_str() {
        Some(stamp) => stamp == authority,
        None => match data["delivery"].as_str() {
            Some(id) => evidence::publication_authority(db, task, id)? == authority,
            None => false,
        },
    };
    if !owned {
        return Ok(false);
    }
    let evidence = &data["evidence"];
    if evidence.get("task").is_some_and(|owner| owner != task) {
        return Ok(false);
    }
    if let Some(owner) = evidence.get("authority") {
        return Ok(owner == authority);
    }
    // Check snapshots produced before run evidence carried its own stamp.
    if let Some(id) = evidence["run"].as_str() {
        return owns_run(db, task, id, authority);
    }
    Ok(true)
}

fn declared_nodes(event: &Value) -> impl Iterator<Item = &str> {
    let members = match event["kind"].as_str() {
        Some("submitted") => &event["nodes"],
        Some("expanded") => &event["data"]["nodes"],
        _ => &Value::Null,
    };
    let recovery = (event["kind"] == "confirmation_requested" && event["actor"] == "host")
        .then(|| event["node"].as_str())
        .flatten();
    members
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(recovery)
}

/// These panels need commit proof, even when a later preview attempt has a
/// current stamp. A replacement stays bound to the controller that issued it.
pub(in crate::graph) fn requires_panel_proof(graph: &Value, id: &str) -> bool {
    graph["nodes"][id]["package"]["declaration"].is_object()
        && !graph["events"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|event| {
                event["kind"] != "confirmation_requested"
                    && event["data"]["authority"].is_string()
                    && declared_nodes(event).any(|member| member == id)
            })
}

/// Definitions are immutable. Their submission or expansion owns their execution
/// references even when the scheduler subsequently evaluates a different attempt.
pub(crate) fn visible_definitions(
    db: &Connection,
    task: &str,
    events: &[Value],
    authority: &str,
) -> Result<std::collections::BTreeMap<String, u64>> {
    let mut visible = std::collections::BTreeMap::new();
    for event in events {
        let Some(cursor) = event["cursor"].as_u64() else {
            continue;
        };
        let mut members = declared_nodes(event).peekable();
        if members.peek().is_none() {
            continue;
        }
        let stamped =
            event["data"]["authority"].is_string() || event["instruction_cursor"].is_u64();
        let owned = if stamped {
            if event["kind"] == "submitted" && event["data"].is_null() {
                super::super::InstructionAck::recorded(task, authority, events, event).is_some()
            } else {
                anchored_event_visible(db, task, events, event, authority)?
            }
        } else if event["kind"] == "expanded" && event["actor"] == "host" {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM pv_node_history h JOIN pv_point p USING(task,cursor)
                 WHERE h.task=?1 AND h.cursor=?2 AND h.node=?3
                 AND json_extract(h.body,'$.node.kind')='expand'
                 AND json_extract(h.body,'$.activity.id')=?4
                 AND json_extract(h.body,'$.activity.authority')=?5
                 AND json_extract(p.event,'$.kind')='expanded'
                 AND json_extract(p.event,'$.node')=h.node
                 AND json_extract(p.event,'$.data.attempt')=?4
                 AND json_extract(p.event,'$.data.nodes')=?6)",
                rusqlite::params![
                    task,
                    cursor,
                    event["node"].as_str(),
                    event["data"]["attempt"].as_str(),
                    authority,
                    event["data"]["nodes"].to_string()
                ],
                |row| row.get(0),
            )?
        } else {
            event["kind"] == "submitted"
                && event["data"].is_null()
                && reviewed_commit_owned(db, task, event, authority)?
        };
        for id in members {
            if owned
                || (!stamped
                    && event["kind"] == "submitted"
                    && event["data"].is_null()
                    && legacy_commit_owned(db, task, id, cursor, authority)?)
            {
                visible.insert(id.to_owned(), cursor);
            }
        }
    }
    Ok(visible)
}

/// Phase-one admissions consumed the approved immutable revision and recorded
/// its submission key in the same transaction as the graph and receipt.
pub(super) fn reviewed_commit_owned(
    db: &Connection,
    task: &str,
    event: &Value,
    authority: &str,
) -> Result<bool> {
    let mut q = db.prepare(
        "SELECT id,body FROM objects WHERE kind='graph_submission'
        AND json_valid(id) AND json_valid(body) AND json_extract(id,'$[0]')=?1 AND json_extract(body,'$.receipt.cursor')=?2 LIMIT 2",
    )?;
    let rows = q
        .query_map(rusqlite::params![task, event["cursor"].as_u64()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let [(id, row)] = rows.as_slice() else {
        return Ok(false);
    };
    let row: Value = serde_json::from_str(row)?;
    let args = &row["args"];
    if *id != canonical(&serde_json::json!([task, args["idempotency_key"]]))
        || row["plan_reviewed"] != true
        || row["receipt"]["status"] != "accepted"
        || row["receipt"]["revision"] != event["revision"]
        || args["instruction_cursor"] != event["instruction_cursor"]
    {
        return Ok(false);
    }
    let key = canonical(&serde_json::json!([task, args["plan_revision"]]));
    let Some(plan) = find(db, "plan_revision", &key)? else {
        return Ok(false);
    };
    let Some(state) = find(db, "plan_state", &key)? else {
        return Ok(false);
    };
    let members: Vec<_> = plan["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| &n["id"])
        .collect();
    Ok(state["status"] == "consumed"
        && state["graph_revision"] == event["revision"]
        && state["submission_key"] == args["idempotency_key"]
        && plan["task"] == task
        && plan["plan_revision"] == args["plan_revision"]
        && plan["plan_id"] == args["plan_id"]
        && plan["digest"] == args["digest"]
        && plan["nodes"] == args["nodes"]
        && event["nodes"] == serde_json::json!(members)
        && plan["context"]["authority"] == authority)
}

/// Only the creation checkpoint belongs to the commit. Later preview approvals
/// and retries can carry a different authority for the very same node.
fn legacy_commit_owned(
    db: &Connection,
    task: &str,
    node: &str,
    cursor: u64,
    authority: &str,
) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pv_node n JOIN pv_node_history h
         ON (h.task,h.node,h.cursor)=(n.task,n.node,n.first_cursor)
         JOIN pv_point p ON (p.task,p.cursor)=(h.task,h.cursor)
         WHERE n.task=?1 AND n.node=?2 AND n.first_cursor=?3
         AND json_extract(p.event,'$.kind')='submitted'
         AND EXISTS(SELECT 1 FROM json_each(p.event,'$.nodes') WHERE value=n.node)
         AND (json_extract(p.event,'$.data.authority')=?4 OR
             (json_type(p.event,'$.data.authority') IS NULL AND
              json_extract(h.body,'$.activity.status')='queued' AND
              json_extract(h.body,'$.activity.attempt')=1 AND
              json_extract(h.body,'$.activity.identity_authority')=?4)))",
        rusqlite::params![task, node, cursor, authority],
        |r| r.get(0),
    )?)
}

pub(crate) fn instruction_visible(event: &Value, authority: &str) -> bool {
    event["kind"] == "instruction"
        && event["actor"] == "user"
        && event["data"]["authority"] == authority
}

pub(in crate::graph) fn event_at<'a>(events: &'a [Value], cursor: &Value) -> Option<&'a Value> {
    let index = usize::try_from(cursor.as_u64()?.checked_sub(1)?).ok()?;
    events.get(index).filter(|event| &event["cursor"] == cursor)
}

pub(in crate::graph) fn delivery_visible(
    db: &Connection,
    task: &str,
    event: &Value,
    authority: &str,
) -> Result<bool> {
    let Some(id) = event["data"]["delivery"].as_str() else {
        return Ok(false);
    };
    Ok(event["kind"] == "done"
        && payload_visible(db, task, &event["data"], authority)?
        && evidence::publication_authority(db, task, id)? == authority)
}

pub(in crate::graph) fn anchored_event_visible(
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
    let before = event["cursor"].as_u64().unwrap_or(0).saturating_sub(1);
    let prior = &events[..events
        .len()
        .min(usize::try_from(before).unwrap_or(usize::MAX))];
    let instruction =
        |cursor| event_at(prior, cursor).is_some_and(|e| instruction_visible(e, authority));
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
            match event_at(prior, &data["delivery_cursor"]) {
                Some(e) => delivery_visible(db, task, e, authority),
                None => Ok(false),
            }
        }
        Some("intent_decided") => Ok(instruction(&data["instruction_cursor"])),
        Some("plan_proposed" | "plan_approved" | "review_feedback") => {
            crate::graph::plan::visible_revision(db, task, &event["data"], authority)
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

impl ProducerSnapshot<'_> {
    pub(super) fn event_visible(&self, event: &Value) -> Result<bool> {
        let data = &event["data"];
        if matches!(event["kind"].as_str(), Some("responded" | "viewed"))
            && data.get("authority").is_none()
        {
            let (Some(node), Some(id), Some(cursor)) = (
                event["node"].as_str(),
                data["request"].as_str(),
                event["cursor"].as_u64(),
            ) else {
                return Ok(false);
            };
            return Ok(self
                .waiting
                .get(&(node, id))
                .is_some_and(|seen| *seen < cursor)
                && find(self.db, "graph_ready", id)?
                    .is_some_and(|ready| ready["authority"] == self.authority));
        }
        anchored_event_visible(self.db, self.task, self.events, event, self.authority)
    }
}
