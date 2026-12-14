//! The graph wire boundary. The caller supplies one read transaction for the
//! checkpoint, producer proofs and current permission stamp.
mod actionable;
mod directory;
mod pages;
mod producer;
use producer::Endpoint;
pub(crate) use producer::ProducerSnapshot;
mod view;
mod wait;
pub(super) use actionable::{stop_cursor, wake_batch, Monitor};
pub(super) use directory::sources;
pub(super) use pages::page;
pub(super) use view::{requests, task};
pub(super) use wait::wait;
mod visibility;
mod wire;
use super::{evidence, plan};
use crate::{
    intent, permission,
    store::{canonical, find, get, hash},
};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde_json::Value;
pub(crate) use wire::Event;
use wire::*;

use visibility::{anchored_event_visible, payload_visible};
pub(super) use visibility::{delivery_visible, event_at, requires_panel_proof};
pub(crate) use visibility::{instruction_visible, visible_definitions};

fn definition(
    snapshot: &ProducerSnapshot<'_>,
    row: &Value,
    authority: Option<&str>,
    declaration: Option<u64>,
) -> Result<Definition> {
    if authority.is_none() {
        return Ok(Definition::Identity(read(row)?));
    }
    let owned = declaration.is_some();
    let mut stored = wire::stored_edges(row, |reference, decoration, confirmation| {
        let cursor = if confirmation {
            declaration.unwrap_or(0)
        } else {
            u64::MAX
        };
        Ok(owned && snapshot.visible(Endpoint::declared(reference), decoration, cursor)?)
    })?;
    if owned {
        if let Some(actions) = stored.get_mut("actions") {
            project_actions(snapshot, actions, declaration.unwrap_or(0))?;
        }
        Ok(Definition::Owned(Box::new(Node::stored(&stored)?)))
    } else {
        Ok(Definition::Public(Box::new(read(&stored)?)))
    }
}

fn project_actions(
    snapshot: &ProducerSnapshot<'_>,
    actions: &mut Value,
    cursor: u64,
) -> Result<()> {
    for action in actions.as_array_mut().into_iter().flatten() {
        if let Some(id) = action["attempt"].as_str() {
            let owned = match action["node"].as_str() {
                Some(node) => snapshot.owns_attempt_at(node, id, cursor)?,
                None => false,
            };
            if !owned {
                action.as_object_mut().unwrap().remove("attempt");
            }
        }
    }
    Ok(())
}

pub(super) fn validate_node(row: &Value) -> Result<()> {
    ensure!(
        row.get("title").is_none_or(Value::is_string),
        "Expected string title"
    );
    read::<Node>(row).context("Invalid node definition")?;
    Ok(())
}

fn project_bindings(
    snapshot: &ProducerSnapshot<'_>,
    node: &str,
    row: &Value,
    key: &str,
    cursor: u64,
) -> Result<Option<Option<Map<Binding>>>> {
    let Some(raw) = row.get(key) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(Some(None));
    }
    let mut visible = Map::new();
    for (port, binding) in raw.as_object().context("Invalid graph bindings")? {
        let endpoint = if key == "outputs" {
            Endpoint::output(node, port)
        } else {
            snapshot.input(node, port)
        };
        let allowed = if key == "bindings" && binding.get("blocks").is_some() {
            snapshot.review_binding(&row["id"], port, binding)?
        } else {
            snapshot.visible(endpoint, binding, cursor)?
        };
        if allowed {
            visible.insert(port.clone(), read(binding)?);
        }
    }
    Ok(Some(Some(visible)))
}

/// Usage counts come from the model backend unvalidated. Keep the valid
/// counts and drop the rest so one malformed report cannot hide the task.
fn telemetry(row: &Value) -> std::borrow::Cow<'_, Value> {
    let usage = &row["usage"];
    let valid = usage.is_null()
        || usage
            .as_object()
            .is_some_and(|u| u.values().all(Value::is_u64));
    if valid {
        return std::borrow::Cow::Borrowed(row);
    }
    let mut row = row.clone();
    match row["usage"].as_object_mut() {
        Some(usage) => usage.retain(|_, v| v.is_u64()),
        None => {
            row.as_object_mut().map(|r| r.remove("usage"));
        }
    }
    std::borrow::Cow::Owned(row)
}

fn model_call(snapshot: &ProducerSnapshot<'_>, row: &Value, cursor: u64) -> Result<ModelCall> {
    let mut call: ModelCall = read(&telemetry(row))?;
    let node = row["node"].as_str().unwrap_or_default();
    let binding = row["bindings"]
        .get("request")
        .or_else(|| snapshot.frozen_request(row, cursor));
    let visible = match binding {
        Some(b) => {
            b["revision"].is_string()
                && b["revision"] == row["input"]
                && (row["input_origin"].is_null()
                    || row["input_origin"] == crate::graph::binding_origin(b))
                && snapshot.visible(snapshot.input(node, "request"), b, cursor)?
        }
        None => false,
    };
    call.bindings = project_bindings(snapshot, node, row, "bindings", cursor)?;
    if !visible {
        call.input = None;
        call.input_origin = None;
    }
    Ok(call)
}

fn owns_run(db: &Connection, task: &str, id: &str, authority: &str) -> Result<bool> {
    Ok(find(db, "run", id)?.is_some_and(|run| run_owned(&run, task, authority)))
}

fn run_owned(run: &Value, task: &str, authority: &str) -> bool {
    run["task"] == task
        && (evidence::digest(&run["input_stamp"]) == authority
            || (run["input_stamp"].is_null() && run["creation_authority"] == authority))
}

fn activity(
    snapshot: &ProducerSnapshot<'_>,
    node: &str,
    row: &Value,
    authority: Option<&str>,
    cursor: u64,
) -> Result<Activity> {
    let (db, task) = (snapshot.db, snapshot.task);
    let visible = match authority {
        Some(stamp) => payload_visible(db, task, row, stamp)?,
        None => false,
    };
    if !visible {
        // A queued identity may precede any execution evidence. Its own
        // creation stamp authorizes only the ID and ordinal.
        let owned = authority.is_some() && row["identity_authority"].as_str() == authority;
        return Ok(Activity {
            fields: ActivityFields {
                status: Some(read(&row["status"])?),
                id: owned.then(|| read(&row["id"])).transpose()?,
                attempt: owned.then(|| read(&row["attempt"])).transpose()?,
                ..Default::default()
            },
            evidence: None,
        });
    }
    let authority = authority.context("Missing activity authority")?;
    let evidence = row
        .get("evidence")
        .map(|e| -> Result<_> {
            Ok(if e.is_null() {
                None
            } else if e["run"].is_string() {
                Some(Evidence::Run(Box::new(read(e)?)))
            } else if e["task"] == task && e["authority"] == authority {
                Some(Evidence::Model(Box::new(model_call(snapshot, e, cursor)?)))
            } else {
                None
            })
        })
        .transpose()?;
    let mut fields: ActivityFields = read(row)?;
    fields.bindings = project_bindings(snapshot, node, row, "bindings", cursor)?;
    fields.outputs = project_bindings(snapshot, node, row, "outputs", cursor)?;
    if let Some(mut actions) = row.get("confirmations").cloned() {
        let cursor = snapshot.confirmation_cursor(node, &row["id"], cursor);
        project_actions(snapshot, &mut actions, cursor)?;
        fields.confirmations = Some(read(&actions)?);
    }
    Ok(Activity { fields, evidence })
}

pub(super) fn visible_runs(
    db: &Connection,
    task: &str,
    ids: &[String],
    authority: &str,
) -> Result<Vec<String>> {
    let mut visible = Vec::new();
    for id in ids {
        if owns_run(db, task, id, authority)? {
            visible.push(id.clone());
        }
    }
    Ok(visible)
}

pub(crate) fn event(snapshot: &ProducerSnapshot<'_>, row: &Value) -> Result<Option<Event>> {
    let (db, task, authority) = (snapshot.db, snapshot.task, snapshot.authority);
    let cursor = row["cursor"].as_u64().unwrap_or(0);
    let node = row["node"].as_str().unwrap_or_default();
    if !snapshot.event_visible(row)? {
        return Ok(None);
    }
    let data = &row["data"];
    let mut submission = None;
    let payload = match row["kind"].as_str() {
        Some("submitted") => {
            submission = Some(read(row)?);
            EventData::Stamp(if data.is_null() {
                Stamp::default()
            } else {
                read(data)?
            })
        }
        Some("instruction") => EventData::Instruction(read(data)?),
        Some("message") => EventData::Message(read(data)?),
        Some("paused" | "resumed" | "stopped" | "closed") => {
            let mut control: Control = read(data)?;
            if let Some(Some(ids)) = &mut control.cancelling {
                *ids = visible_runs(db, task, ids, authority)?;
            }
            EventData::Control(control)
        }
        Some("plan_proposed") => {
            let mut head = data.clone();
            plan::restore_proposal_links(db, task, &mut head)?;
            EventData::Plan(read(&head)?)
        }
        Some("plan_approved" | "review_feedback") => EventData::Review(read(data)?),
        Some("intent_decided") => EventData::Decision(read(data)?),
        Some("viewed" | "responded") => {
            let mut surface: SurfaceEvent = read(data)?;
            surface.bindings = project_bindings(snapshot, node, data, "bindings", cursor)?;
            if !snapshot.visible(Endpoint::output(node, "response"), data, cursor)? {
                surface.revision = None;
            }
            if let Some(mut actions) = data.get("confirmations").cloned() {
                project_actions(snapshot, &mut actions, cursor)?;
                surface.confirmations = Some(read(&actions)?);
            }
            EventData::Surface(surface)
        }
        Some("expanded") => EventData::Expansion(read(data)?),
        Some("saved") => {
            let mut saved: Save = read(data)?;
            let target = Endpoint::declared(&snapshot.graph["nodes"][node]["save"]);
            if !snapshot.visible(target, data, cursor)? {
                saved.run = None;
                saved.revision = None;
            }
            EventData::Save(saved)
        }
        Some("mcp_result") => {
            let binding = serde_json::json!({"source":data["artifact"],"call":data["call"]});
            if row["actor"] != "host"
                || !data["call"].is_string()
                || !snapshot.visible(Endpoint::output(node, "result"), &binding, cursor)?
            {
                return Ok(None);
            }
            EventData::Bridge(read(data)?)
        }
        Some("decision_recorded" | "versions_registered") => EventData::Provenance(read(data)?),
        Some(
            "confirmation_requested"
            | "driver_reserved"
            | "review_instance_reserved"
            | "proposal_permission_required",
        ) => EventData::Stamp(read(data)?),
        Some(
            "queued"
            | "running"
            | "done"
            | "failed"
            | "waiting"
            | "saving"
            | "superseded"
            | "cancelled"
            | "permission_required"
            | "unknown"
            | "cleanup_pending"
            | "authorization_expired"
            | "cancel_pending",
        ) => EventData::Activity(Box::new(activity(
            snapshot,
            node,
            data,
            Some(authority),
            cursor,
        )?)),
        _ => return Ok(None),
    };
    Ok(Some(Event {
        instruction_ack: super::InstructionAck::recorded(task, authority, snapshot.events, row),
        header: read(row)?,
        submission,
        data: row.get("data").map(|v| (!v.is_null()).then_some(payload)),
    }))
}

pub(crate) use event as historical_event;

#[derive(serde::Serialize)]
pub(crate) struct HistoryPosition<'a> {
    pub task: &'a str,
    pub cursor: u64,
    pub revision: u64,
}

#[derive(serde::Serialize)]
pub(crate) struct DecisionStatus {
    pub artifact: String,
    pub version: u64,
    pub state: String,
}

#[derive(serde::Serialize)]
pub(crate) struct History<'a> {
    #[serde(flatten)]
    pub position: HistoryPosition<'a>,
    pub nodes: Map<HistoricalNode>,
    pub control: Option<String>,
    pub event: Option<Event>,
    pub decisions: Vec<DecisionStatus>,
}

#[derive(serde::Serialize)]
pub(crate) struct HistoricalNode {
    node: Definition,
    activity: Activity,
    driver: Option<String>,
}

pub(crate) fn historical_node(
    snapshot: &ProducerSnapshot<'_>,
    id: &str,
    declaration: Option<u64>,
    cursor: u64,
) -> Result<HistoricalNode> {
    Ok(HistoricalNode {
        node: definition(
            snapshot,
            &snapshot.graph["nodes"][id],
            Some(snapshot.authority),
            declaration,
        )?,
        activity: activity(
            snapshot,
            id,
            &snapshot.graph["activity"][id],
            Some(snapshot.authority),
            cursor,
        )?,
        driver: read(&snapshot.graph["drivers"][id])?,
    })
}

impl Event {
    pub(crate) fn instruction_data(self) -> Result<Option<Value>> {
        match self.data.flatten() {
            Some(EventData::Instruction(instruction)) => {
                Ok(Some(serde_json::to_value(instruction)?))
            }
            _ => Ok(None),
        }
    }
}

fn graph(
    db: &Connection,
    task: &str,
    row: &Value,
    authority: Option<&str>,
    after: u64,
) -> Result<Graph> {
    let history = row["events"].as_array().context("Missing graph events")?;
    let snapshot = ProducerSnapshot::new(db, task, row, history, authority.unwrap_or_default())?;
    graph_from(&snapshot, authority, after)
}

fn graph_from(
    snapshot: &ProducerSnapshot<'_>,
    authority: Option<&str>,
    after: u64,
) -> Result<Graph> {
    let (db, task, row, history) = (snapshot.db, snapshot.task, snapshot.graph, snapshot.events);
    let owned = match authority {
        Some(stamp) => visible_definitions(db, task, history, stamp)?,
        None => Default::default(),
    };
    let mut nodes = Map::new();
    for (id, node) in row["nodes"].as_object().context("Invalid graph nodes")? {
        nodes.insert(
            id.clone(),
            definition(snapshot, node, authority, owned.get(id).copied())?,
        );
    }
    let mut states = Map::new();
    for (id, state) in row["activity"]
        .as_object()
        .context("Invalid graph activity")?
    {
        states.insert(
            id.clone(),
            activity(snapshot, id, state, authority, u64::MAX)?,
        );
    }
    let mut events = Vec::new();
    if authority.is_some() {
        for item in history {
            if item["cursor"].as_u64().context("Invalid event cursor")? > after {
                if let Some(projected) = event(snapshot, item)? {
                    events.push(projected);
                }
            }
        }
    }
    Ok(Graph {
        revision: read(&row["revision"])?,
        nodes,
        activity: states,
        events,
        control: read(&row["control"])?,
        drivers: read(&row["drivers"])?,
    })
}

pub(super) fn state(db: &Connection, task: &str, row: &Value, after: u64) -> Result<Value> {
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let history = row["events"].as_array().context("Missing graph events")?;
    let snapshot = ProducerSnapshot::new(db, task, row, history, &authority)?;
    let stop_cursor = permission::controller(db, task)
        .is_ok()
        .then(|| actionable::stop_cursor(history));
    let plan = if let Some(head) = row.get("plan").filter(|v| v.is_object()) {
        Some(if plan::visible_revision(db, task, head, &authority)? {
            read(head)?
        } else {
            read(&plan::withheld_revision(head))?
        })
    } else {
        None
    };
    let mut query=db.prepare("SELECT body FROM objects WHERE kind='model_call' AND json_extract(body,'$.task')=? ORDER BY rowid")?;
    let mut model_calls = Vec::new();
    for result in query.query_map([task], |r| r.get::<_, String>(0))? {
        let call: Value = serde_json::from_str(&result?)?;
        model_calls.push(if call["authority"] == authority {
            model_call(&snapshot, &call, u64::MAX)?
        } else {
            ModelCall {
                node: read(&call["node"])?,
                state: read(&call["state"])?,
                ..Default::default()
            }
        });
    }
    let projected = State {
        graph: graph_from(&snapshot, Some(&authority), after)?,
        authority: authority.clone(),
        stop_cursor,
        plan,
        plan_review_required: get(db, "task", task)?["plan_review_required"] == true,
        cursor: history.len(),
        model_calls,
        turn_scopes: scopes(&snapshot)?,
    };
    Ok(serde_json::to_value(projected)?)
}

fn project_routes(snapshot: &ProducerSnapshot<'_>, card: &Value) -> Result<Value> {
    let mut card = card.clone();
    for route in card
        .get_mut("routes")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if route["revision"].is_string()
            && !snapshot.visible(Endpoint::declared(&route["source"]), route, u64::MAX)?
        {
            for key in ["revision", "origin", "producer_argv"] {
                route.as_object_mut().unwrap().remove(key);
            }
        }
    }
    Ok(card)
}

fn scopes(snapshot: &ProducerSnapshot<'_>) -> Result<Vec<Scope>> {
    let (db, task) = (snapshot.db, snapshot.task);
    let active = intent::show(db, task)?;
    if active["turn_scope"] != true {
        return Ok(Vec::new());
    }
    active["previous"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|card| card["task"] == task && card["stamp"] == active["stamp"])
        .chain(std::iter::once(&active))
        .map(|card| read(&project_routes(snapshot, card)?))
        .collect()
}

fn submission_receipt(row: &Value) -> Result<Value> {
    Ok(serde_json::to_value(read::<Receipt>(row)?)?)
}

pub(super) fn replay_submission(
    db: &Connection,
    task: &str,
    graph: &Value,
    prior: &Value,
    args: &Value,
) -> Result<Value> {
    let stored = &prior["receipt"];
    if let Some(cursor) = stored.get("cursor") {
        let history = graph["events"].as_array().context("Missing events")?;
        let event = event_at(history, cursor).context("Submission outside current authority")?;
        let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
        ensure!(
            event["kind"] == "submitted"
                && anchored_event_visible(db, task, history, event, &authority)?,
            "Submission outside current authority"
        );
    } else {
        // Old revision-only receipts contain just a public graph position.
        ensure!(
            stored
                .as_object()
                .is_some_and(|r| r.len() == 1 && stored["revision"].is_u64()),
            "Submission outside current authority"
        );
    }
    ensure!(
        prior["args"] == *args,
        "Idempotency key reused with different content"
    );
    submission_receipt(stored)
}

pub(super) fn replay_message(
    db: &Connection,
    task: &str,
    history: &[Value],
    prior: &Value,
    args: &Value,
    authority: &str,
) -> Result<Value> {
    let original = event_at(history, &prior["receipt"]["cursor"])
        .context("Message outside current authority")?;
    ensure!(
        original["kind"] == "message"
            && original["actor"] == "agent"
            && anchored_event_visible(db, task, history, original, authority)?,
        "Message outside current authority"
    );
    ensure!(
        prior["args"] == *args,
        "Idempotency key reused with different content"
    );
    Ok(serde_json::to_value(read::<MessageReceipt>(
        &prior["receipt"],
    )?)?)
}

pub(super) fn plan_receipt(op: &str, row: &Value) -> Result<Value> {
    if op == "plan_propose" {
        Ok(serde_json::to_value(read::<ProposalReceipt>(row)?)?)
    } else {
        Ok(serde_json::to_value(read::<ReviewReceipt>(row)?)?)
    }
}

pub(super) fn position_receipt(
    revision: u64,
    cursor: Option<u64>,
    status: Option<&str>,
) -> Result<Value> {
    Ok(serde_json::to_value(Receipt {
        revision: Some(Some(revision)),
        cursor: cursor.map(Some),
        status: status.map(|s| Some(s.to_owned())),
    })?)
}
