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
            && anchored_event_visible(db, task, events, event, authority)?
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
