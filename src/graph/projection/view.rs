use crate::{
    intent, permission,
    store::{canonical, find, hash},
};
use anyhow::Result;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;

use super::wire::{
    read, Activity, Definition, EventData, Graph, Intent, Map, Plan, Request, RequestDetails,
};
use super::{Endpoint, ProducerSnapshot};

#[derive(serde::Serialize)]
struct TaskView<'a> {
    intent: Option<Intent>,
    task: &'a str,
    revision: u64,
    nodes: Map<Definition>,
    activity: Map<Activity>,
    closed: bool,
    authorized: bool,
    timeline: Vec<TimelineRow>,
    control: String,
    plan_review_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<Plan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<Vec<PendingRequest>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    deliveries: Option<Value>,
}

pub(in crate::graph) fn task(
    db: &Connection,
    task: &str,
    t: &Value,
    row: Value,
    summary: bool,
) -> Result<Value> {
    let authorized = permission::current(db, task).is_ok();
    let stamp = authorized
        .then(|| permission::stamp(db, task))
        .transpose()?;
    let authority = stamp
        .as_ref()
        .map(|stamp| hash(canonical(stamp).as_bytes()));
    let events = row["events"].as_array().map_or(&[][..], Vec::as_slice);
    let snapshot = ProducerSnapshot::new(
        db,
        task,
        &row,
        events,
        authority.as_deref().unwrap_or_default(),
    )?;
    let graph = super::graph_from(&snapshot, authority.as_deref(), 0)?;
    let card = authorized.then(|| intent::show(db, task)).transpose()?;
    let intent = match &card {
        Some(card) => read(&super::project_routes(&snapshot, card)?)?,
        None => None,
    };
    let permissions = if summary {
        Some(match (&stamp, &card) {
            (Some(stamp), Some(card)) => pending_requests(&snapshot, stamp, card)?,
            _ => Vec::new(),
        })
    } else {
        None
    };
    let timeline = timeline(&graph);
    // The plan head is shown only to the authority that proposed it.
    let plan = match (row.get("plan").filter(|v| v.is_object()), &authority) {
        (Some(head), Some(authority))
            if crate::graph::plan::visible_revision(db, task, head, authority)? =>
        {
            Some(read(head)?)
        }
        (Some(head), _) => Some(read(&crate::graph::plan::withheld_revision(head))?),
        (None, _) => None,
    };
    let view = TaskView {
        plan_review_required: t["plan_review_required"] == true,
        plan,
        intent,
        permissions,
        deliveries: summary
            .then(|| crate::graph::deliveries::list(db, task, t))
            .transpose()?,
        task,
        revision: graph.revision,
        nodes: graph.nodes,
        activity: graph.activity,
        closed: t["closed"] == true,
        authorized,
        timeline,
        control: graph.control.unwrap_or_else(|| "running".to_owned()),
    };
    Ok(serde_json::to_value(view)?)
}

#[derive(Serialize)]
#[serde(untagged)]
enum PendingRequest {
    Activity(Box<Request>),
    Evidence {
        id: String,
        operation: String,
        evidence_type: EvidenceType,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        delivery: Option<String>,
    },
}

#[derive(serde::Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum EvidenceType {
    Input,
    Output,
    Code,
    Work,
    Log,
    Audit,
}

pub(in crate::graph) fn requests(db: &Connection, task: &str, graph: &Value) -> Result<Value> {
    let card = intent::show(db, task)?;
    let stamp = permission::stamp(db, task)?;
    let authority = hash(canonical(&stamp).as_bytes());
    let events = graph["events"].as_array().map_or(&[][..], Vec::as_slice);
    let snapshot = ProducerSnapshot::new(db, task, graph, events, &authority)?;
    let pending = pending_requests(&snapshot, &stamp, &card)?;
    Ok(serde_json::to_value(pending)?)
}

fn pending_requests(
    snapshot: &ProducerSnapshot<'_>,
    stamp: &Value,
    card: &Value,
) -> Result<Vec<PendingRequest>> {
    let (db, task, graph) = (snapshot.db, snapshot.task, snapshot.graph);
    let mut pending = vec![];
    for (node, state) in graph["activity"].as_object().into_iter().flatten() {
        for (port, key) in state["requests"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.iter().map(|(p, k)| (p.as_str(), k)))
            .chain(state.get("proposal_request").map(|k| ("subgraph.json", k)))
        {
            let Some(id) = key.as_str() else { continue };
            let Some(r) = find(db, "request", id)? else {
                continue;
            };
            if r["task"] == task && r["state"] == "pending" && r["revisions"] == *stamp {
                let mut entry = request(snapshot, node, port, &r, id)?;
                if card["status"] == "pending" && intent::route_index(card, &r["route"]).is_some() {
                    entry.intent = read(&card["id"])?;
                }
                pending.push(PendingRequest::Activity(Box::new(entry)));
            }
        }
    }
    let mut stmt=db.prepare("SELECT r.body FROM objects e JOIN objects r ON r.kind='request' AND r.id=json_extract(e.body,'$') WHERE e.kind='graph_evidence_request' AND json_extract(r.body,'$.task')=? AND json_extract(r.body,'$.state')='pending'")?;
    for row in stmt.query_map([task], |row| row.get::<_, String>(0))? {
        let r: Value = serde_json::from_str(&row?)?;
        if r["revisions"] == *stamp {
            pending.push(PendingRequest::Evidence {
                id: read(&r["id"])?,
                operation: read(&r["operation"])?,
                evidence_type: read(&r["scope"][2])?,
                source: evidence_source(db, task, graph, &r)?,
                delivery: r["evidence_delivery"].as_str().map(str::to_owned),
            });
        }
    }
    Ok(pending)
}

// Requests predating the public label still identify the frozen execution.
// Reveal its node only if that identity has a unique match in the origin graph.
fn evidence_source(
    db: &Connection,
    task: &str,
    graph: &Value,
    request: &Value,
) -> Result<Option<String>> {
    if let Some(source) = request["evidence_source"].as_str() {
        return Ok(Some(source.to_owned()));
    }
    let (Some(origin), Some(id)) = (request["scope"][0].as_str(), request["scope"][1].as_str())
    else {
        return Ok(None);
    };
    let other;
    let graph = if origin == task {
        graph
    } else {
        other = find(db, "graph", origin)?.unwrap_or_default();
        &other
    };
    let mut nodes = graph["activity"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(node, state)| {
            let e = &state["evidence"];
            (e["run"] == id || e["attempt"] == id).then_some(node)
        });
    let source = nodes.next();
    Ok(source.filter(|_| nodes.next().is_none()).cloned())
}

fn request(
    snapshot: &ProducerSnapshot<'_>,
    node: &str,
    port: &str,
    r: &Value,
    id: &str,
) -> Result<Request> {
    let graph = snapshot.graph;
    let operation: String = read(&r["operation"])?;
    let port = if operation == "model" {
        "request"
    } else {
        port
    };
    let endpoint = if graph["activity"][node]["proposal_request"] == id {
        Endpoint::output(node, "subgraph.json")
    } else {
        snapshot.input(node, port)
    };
    let mut entry = Request {
        id: id.to_owned(),
        operation,
        node: node.to_owned(),
        port: port.to_owned(),
        source: endpoint.node.map(str::to_owned),
        source_port: endpoint.port.map(str::to_owned),
        scope: None,
        details: None,
        revision: None,
        intent: None,
    };
    // Positional approval fields have operation-specific meanings. Only release the
    // lists when each revision slot agrees with the proven revision.
    let (scope_rev, detail_rev) = match entry.operation.as_str() {
        "preview" | "publish" => (r["scope"].get(3), r["details"].get(1)),
        "model" => (r["scope"].get(2), r["details"].get(1)),
        "handoff" | "input" => (r["scope"].get(1), None),
        "block_input" => (r["scope"].get(2), None),
        _ => return Ok(entry),
    };
    let route_rev = r["route"].get("revision");
    let revisions = [scope_rev, detail_rev, route_rev];
    let Some(revision) = revisions
        .into_iter()
        .flatten()
        .next()
        .and_then(Value::as_str)
    else {
        return Ok(entry);
    };
    if !revisions.into_iter().flatten().all(|v| v == revision) {
        return Ok(entry);
    }
    let binding = serde_json::json!({"revision":revision});
    let visible = if entry.operation == "block_input" {
        let state = &graph["activity"][node];
        let frozen = serde_json::json!({"revision":revision,"blocks":r["scope"][0]});
        state["authority"] == snapshot.authority
            && r.get("graph_attempt").is_none_or(|id| id == &state["id"])
            && r.get("graph_port").is_none_or(|name| name == port)
            && snapshot.review_binding(&state["id"], port, &frozen)?
    } else {
        snapshot.visible(endpoint, &binding, u64::MAX)?
    };
    if visible {
        entry.revision = route_rev.map(read).transpose()?;
        entry.scope = Some(read(&r["scope"])?);
        let mut details = read(&r["details"])?;
        if let RequestDetails::NamedInputs((_, _, _, _, inputs)) = &mut details {
            // A single-port approval also stores the entire invocation's input map.
            // A sibling port can name a bridge artifact from a different turn.
            let mut shown = Map::new();
            for (name, token) in std::mem::take(inputs) {
                let source = snapshot.input(node, &name);
                let declared_input = source.node.is_none() && source.input == Some(token.as_str());
                let attempt_token = graph["activity"][node]["id"]
                    .as_str()
                    .is_some_and(|id| token == format!("graph-{id}-{name}"));
                let artifact = match (source.node, source.port) {
                    (Some(n), Some(p)) => &graph["activity"][n]["outputs"][p],
                    _ => &Value::Null,
                };
                if declared_input
                    || attempt_token
                    || (artifact["source"] == token
                        && snapshot.visible(source, artifact, u64::MAX)?)
                {
                    shown.insert(name, token);
                }
            }
            *inputs = shown;
        }
        entry.details = Some(details);
    }
    Ok(entry)
}

#[derive(Serialize)]
struct TimelineRow {
    cursor: Option<u64>,
    time_ms: Option<u64>,
    #[serde(flatten)]
    item: TimelineItem,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum TimelineItem {
    Delivery {
        delivery: String,
    },
    Instruction {
        text: Option<String>,
    },
    Message {
        text: Option<String>,
        purpose: Option<String>,
        reply_to: Option<u64>,
    },
    Decision {
        request: String,
        node: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        response: Option<Value>,
    },
    Stage {
        origin: &'static str,
        total: usize,
        done: usize,
        state: &'static str,
        steps: Vec<StageStep>,
    },
    Failure {
        node: Option<String>,
        request: Option<String>,
        reason: &'static str,
    },
    Control {
        action: String,
    },
}

#[derive(Serialize)]
struct StageStep {
    node: String,
    title: String,
    status: String,
}

fn value<T>(field: &Option<Option<T>>) -> Option<&T> {
    field.as_ref()?.as_ref()
}

impl Definition {
    fn kind(&self) -> Option<&str> {
        match self {
            Self::Owned(n) => value(&n.kind),
            Self::Public(n) => value(&n.kind),
            Self::Identity(n) => value(&n.kind),
        }
        .map(String::as_str)
    }
}

/// The timeline consumes the already-authorized event stream, including the
/// original response associated with each waiting surface.
fn timeline(graph: &Graph) -> Vec<TimelineRow> {
    let mut rows: Vec<TimelineRow> = Vec::new();
    let mut decisions = std::collections::HashMap::<&str, usize>::new();
    for event in &graph.events {
        let kind = value(&event.header.kind)
            .map(String::as_str)
            .unwrap_or_default();
        let actor = value(&event.header.actor).map(String::as_str);
        let id = value(&event.header.node);
        let node = id.and_then(|id| graph.nodes.get(id));
        let data = value(&event.data);
        let item = match (kind, data) {
            ("done", Some(EventData::Activity(a)))
                if node.and_then(Definition::kind) == Some("delivery") =>
            {
                let Some(delivery) = value(&a.fields.delivery) else {
                    continue;
                };
                TimelineItem::Delivery {
                    delivery: delivery.clone(),
                }
            }
            ("instruction", Some(EventData::Instruction(i))) if actor == Some("user") => {
                TimelineItem::Instruction {
                    text: value(&i.text).cloned(),
                }
            }
            ("message", Some(EventData::Message(m))) if actor == Some("agent") => {
                TimelineItem::Message {
                    text: value(&m.text).cloned(),
                    purpose: value(&m.purpose).cloned(),
                    reply_to: m.reply_to.flatten(),
                }
            }
            ("waiting", Some(EventData::Activity(a)))
                if node.and_then(Definition::kind) == Some("surface") =>
            {
                let Some(request) = value(&a.fields.id) else {
                    continue;
                };
                if decisions.contains_key(request.as_str()) {
                    continue;
                }
                decisions.insert(request, rows.len());
                TimelineItem::Decision {
                    request: request.clone(),
                    node: id.cloned(),
                    response: None,
                }
            }
            ("responded", Some(EventData::Surface(s))) => {
                if let Some(index) = value(&s.request).and_then(|r| decisions.get(r.as_str())) {
                    if let TimelineItem::Decision { response, .. } = &mut rows[*index].item {
                        *response = Some(value(&s.response).cloned().unwrap_or(Value::Null));
                    }
                }
                continue;
            }
            ("submitted", _) | ("expanded", Some(EventData::Expansion(_))) => {
                let (origin, added) = match data {
                    Some(EventData::Expansion(e)) => ("driver", value(&e.nodes)),
                    _ => (
                        "agent",
                        event.submission.as_ref().and_then(|s| value(&s.nodes)),
                    ),
                };
                let Some(stage) = added.and_then(|ids| stage(graph, origin, ids)) else {
                    continue;
                };
                stage
            }
            ("failed" | "unknown", Some(EventData::Activity(a))) => TimelineItem::Failure {
                node: id.cloned(),
                request: value(&a.fields.id).cloned(),
                reason: if kind == "unknown" {
                    "unknown"
                } else {
                    failure_reason(value(&a.fields.error).map_or("", String::as_str))
                },
            },
            ("paused" | "resumed" | "stopped" | "closed", _) => TimelineItem::Control {
                action: kind.to_owned(),
            },
            _ => continue,
        };
        rows.push(TimelineRow {
            cursor: event.header.cursor.flatten(),
            time_ms: event.header.time_ms.flatten(),
            item,
        });
    }
    rows
}

fn stage(graph: &Graph, origin: &'static str, added: &[String]) -> Option<TimelineItem> {
    let mut steps = Vec::new();
    for id in added {
        let Some(node) = graph.nodes.get(id) else {
            continue;
        };
        if !matches!(node.kind(), Some("run" | "expand" | "model")) {
            continue;
        }
        let title = match node {
            Definition::Owned(n) => value(&n.title).unwrap_or(id),
            _ => id,
        };
        let status = graph
            .activity
            .get(id)
            .and_then(|a| value(&a.fields.status))
            .map_or("queued", String::as_str);
        steps.push(StageStep {
            node: id.clone(),
            title: title.clone(),
            status: status.to_owned(),
        });
    }
    if steps.is_empty() {
        return None;
    }
    let done = steps.iter().filter(|s| s.status == "done").count();
    let any = |states: &[&str]| steps.iter().any(|s| states.contains(&s.status.as_str()));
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
    Some(TimelineItem::Stage {
        origin,
        total: steps.len(),
        done,
        state,
        steps,
    })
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
    use serde_json::json;

    #[allow(
        clippy::disallowed_methods,
        reason = "isolated historical surface fixture"
    )]
    fn timeline(graph: &Value, authority: Option<&str>) -> Vec<Value> {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")
            .unwrap();
        db.execute_batch(include_str!("../../provenance/schema.sql"))
            .unwrap();
        crate::store::put(&db, "graph_ready", "first", &json!({"authority":"current"})).unwrap();
        let projected = crate::graph::projection::graph(&db, "task", graph, authority, 0).unwrap();
        super::timeline(&projected)
            .into_iter()
            .map(|row| serde_json::to_value(row).unwrap())
            .collect()
    }

    #[test]
    fn agent_work_folds_into_stages_with_readable_failures() {
        let mut graph = json!({"revision":1,"nodes":{
            "render":{"kind":"run","title":"渲染草图","argv":["secret-cmd"]},
            "judge":{"kind":"model","title":"挑选方案"},
            "pick":{"kind":"surface"},
            "fix":{"kind":"run"}},
            "activity":{"render":{"status":"done"},"judge":{"status":"running"},
                        "pick":{"status":"waiting"},"fix":{"status":"failed"}},
            "events":[]});
        let events = graph["events"].as_array_mut().unwrap();
        events.push(json!({"cursor":1,"actor":"agent","kind":"submitted",
            "data":{"authority":"current"},"nodes":["render","judge","pick"]}));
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
        let mut graph = json!({"revision":1,"nodes":{"a":{"kind":"surface"},"b":{"kind":"surface"},
            "end":{"kind":"delivery"}},"activity":{},"events":[]});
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
            json!({"authority":"current","delivery":"published","bindings":{"input":{"revision":"hidden"}}}),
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
