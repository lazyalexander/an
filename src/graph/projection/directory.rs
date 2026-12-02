//! Published lineage exposes the names of requestable evidence types. Opening
//! the referenced revision or log goes through the gate in graph::sources.
use super::*;
use serde::Serialize;

#[derive(Serialize)]
struct Available {
    available: Vec<&'static str>,
}
#[derive(Serialize)]
struct PublicExecution {
    status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<Option<Available>>,
}
#[derive(Serialize)]
struct PublicSource {
    node: Identity,
    execution: PublicExecution,
}

fn available(node: &Value, state: &Value) -> Option<Available> {
    let types: &[&str] = if node["kind"] == "model" {
        &["input", "output"]
    } else {
        &["code", "work", "input", "log", "audit"]
    };
    let available: Vec<_> = types
        .iter()
        .copied()
        .filter(|kind| state["evidence"][kind].is_string())
        .collect();
    (!available.is_empty()).then_some(Available { available })
}

fn public_source(node: &Value, state: &Value, published: bool) -> Result<PublicSource> {
    let evidence = published.then(|| available(node, state));
    Ok(PublicSource {
        node: read(node)?,
        execution: PublicExecution {
            status: read(&state["status"])?,
            evidence,
        },
    })
}

pub(in crate::graph) fn sources(
    db: &Connection,
    task: &str,
    origin: &str,
    row: &Value,
    id: &str,
    delivery: Option<&str>,
) -> Result<Value> {
    let mut trace = Map::new();
    if permission::current(db, task).is_err() {
        trace.insert(
            id.to_owned(),
            serde_json::to_value(public_source(
                &row["nodes"][id],
                &row["activity"][id],
                false,
            )?)?,
        );
        return Ok(serde_json::to_value(trace)?);
    }
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let published_id = delivery.or(row["activity"][id]["delivery"].as_str());
    let published = match published_id {
        Some(key) => {
            find(db, "graph_delivery", key)?.is_some_and(|d| d["task"] == origin && d["node"] == id)
        }
        None => false,
    };
    let checkpoint = if origin == task {
        Some(graph(db, task, row, Some(&authority), 0)?)
    } else {
        None
    };
    #[derive(Serialize)]
    struct Source<'a> {
        node: &'a Definition,
        execution: &'a Activity,
        events: Vec<&'a Event>,
    }
    for key in crate::graph::lineage(row, vec![id.to_owned()]) {
        let state = &row["activity"][&key];
        let item = match &checkpoint {
            Some(g) if !published || payload_visible(db, task, state, &authority)? => {
                let events = g
                    .events
                    .iter()
                    .filter(|e| {
                        e.header.node.as_ref().and_then(Option::as_ref) == Some(&key)
                            || e.submission
                                .as_ref()
                                .and_then(|s| s.nodes.as_ref()?.as_ref())
                                .is_some_and(|ids| ids.contains(&key))
                    })
                    .collect();
                let mut source = serde_json::to_value(Source {
                    node: g.nodes.get(&key).context("Missing lineage node")?,
                    execution: g.activity.get(&key).context("Missing lineage activity")?,
                    events,
                })?;
                if published {
                    if let Some(types) = available(&row["nodes"][&key], state) {
                        source["execution"]["evidence"]["available"] =
                            serde_json::to_value(types.available)?;
                    }
                }
                source
            }
            _ => serde_json::to_value(public_source(&row["nodes"][&key], state, published)?)?,
        };
        trace.insert(key, item);
    }
    Ok(serde_json::to_value(trace)?)
}
