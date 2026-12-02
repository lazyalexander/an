//! The producer owns the authority of an observation. A scheduler poll can
//! copy a committed observation, but cannot grant it a new audience.
use super::*;

pub(super) fn digest(revisions: &Value) -> Value {
    if revisions.is_array() {
        json!(hash(canonical(revisions).as_bytes()))
    } else {
        Value::Null
    }
}

/// Keep only attempt identity and status when changing the producer stamp.
/// A fresh evaluation and a recovered observation both start here.
pub(super) fn begin(state: &mut Value, authority: &Value) {
    if state["authority"] != *authority {
        state
            .as_object_mut()
            .unwrap()
            .retain(|key, _| matches!(key.as_str(), "id" | "attempt" | "status"));
        state["authority"] = authority.clone();
    }
}

/// Small activity events and full checkpoint events share the same audience.
pub(super) fn activity_event(
    graph: &mut Value,
    actor: &str,
    kind: &str,
    node: &str,
    mut data: Value,
) {
    data["authority"] = graph["activity"][node]["authority"].clone();
    event(graph, actor, kind, node, data);
}

/// An older ready row may lack a stamp. A publication and its consumed
/// gates committed in one transaction. Pending approvals and the current
/// task stamp say nothing about who actually published this attempt.
pub(super) fn publication_authority(db: &Connection, task: &str, id: &str) -> Result<Value> {
    let Some(record) = find(db, "graph_delivery", id)? else {
        return Ok(Value::Null);
    };
    if record["task"] != task {
        return Ok(Value::Null);
    }
    if record["authority"].is_string() {
        return Ok(record["authority"].clone());
    }
    if let Some(ready) = find(db, "graph_ready", id)? {
        if ready["delivery"] == id && ready["authority"].is_string() {
            return Ok(ready["authority"].clone());
        }
    }
    if let Some(receipt) = record["release_receipt"].as_str() {
        if let Some(release) = find(db, "publication_release", id)? {
            if release["id"] == receipt
                && release["task"] == task
                && release["confirmed"] == true
                && release["authority"].is_string()
            {
                return Ok(release["authority"].clone());
            }
        }
    }
    let mut query = db.prepare(
        "SELECT DISTINCT CASE WHEN json_type(body,'$.revisions')='array' THEN json_extract(body,'$.revisions') END FROM objects
        WHERE kind IN ('effect','request') AND json_extract(body,'$.operation')='publish'
        AND json_extract(body,'$.task')=?1 AND json_extract(body,'$.details[0]')=?2
        AND (kind='effect' OR json_extract(body,'$.state')='used') LIMIT 2",
    )?;
    let revisions = query
        .query_map([task, id], |row| row.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    match revisions.as_slice() {
        [Some(value)] => Ok(digest(&serde_json::from_str(value)?)),
        _ => Ok(Value::Null),
    }
}

pub(super) fn ready(db: &Connection, task: &str, id: &str) -> Result<Option<Value>> {
    let Some(mut ready) = find(db, "graph_ready", id)? else {
        return Ok(None);
    };
    if ready["delivery"] == id && !ready["authority"].is_string() {
        ready["authority"] = publication_authority(db, task, id)?;
    }
    Ok(Some(ready))
}
