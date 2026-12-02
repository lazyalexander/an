//! Producer evidence for one task, reader and SQLite snapshot.
use super::*;
use std::collections::HashMap;

#[derive(Clone, Copy)]
struct Acceptance<'a> {
    cursor: u64,
    node: Option<&'a str>,
    revision: Option<&'a str>,
}

pub(crate) struct ProducerSnapshot<'a> {
    pub(super) db: &'a Connection,
    pub(super) task: &'a str,
    pub(super) graph: &'a Value,
    pub(super) events: &'a [Value],
    pub(super) authority: &'a str,
    // The None key is the legacy artifact-only receipt.
    bridges: HashMap<(&'a str, &'a str, Option<&'a str>), Acceptance<'a>>,
    pub(super) waiting: HashMap<(&'a str, &'a str), u64>,
    confirmation_cursors: HashMap<(&'a str, &'a str), u64>,
    responses: HashMap<(&'a str, &'a str), u64>,
    attempts: HashMap<(&'a str, &'a str), (u64, &'a Value)>,
    inputs: Value,
}

#[derive(Clone, Copy)]
pub(super) struct Endpoint<'a> {
    pub node: Option<&'a str>,
    pub port: Option<&'a str>,
    pub input: Option<&'a str>,
}

impl<'a> Endpoint<'a> {
    pub fn declared(row: &'a Value) -> Self {
        Self {
            node: row["node"].as_str(),
            port: row["port"].as_str(),
            input: row["input"].as_str(),
        }
    }

    pub fn output(node: &'a str, port: &'a str) -> Self {
        Self {
            node: Some(node),
            port: Some(port),
            input: None,
        }
    }
}

impl<'a> ProducerSnapshot<'a> {
    pub(crate) fn new(
        db: &'a Connection,
        task: &'a str,
        graph: &'a Value,
        events: &'a [Value],
        authority: &'a str,
    ) -> Result<Self> {
        let mut snapshot = Self {
            db,
            task,
            graph,
            events,
            authority,
            inputs: find(db, "task", task)?.unwrap_or_default()["inputs"].take(),
            bridges: HashMap::new(),
            responses: HashMap::new(),
            confirmation_cursors: HashMap::new(),
            waiting: HashMap::new(),
            attempts: HashMap::new(),
        };
        for event in events {
            let data = &event["data"];
            let Some(cursor) = event["cursor"].as_u64() else {
                continue;
            };
            if event["kind"] == "mcp_result" && event["actor"] == "host" {
                if let (Some(owner), Some(artifact), Some(call)) = (
                    data["authority"].as_str(),
                    data["artifact"].as_str(),
                    data["call"].as_str(),
                ) {
                    for key in [Some(call), None] {
                        snapshot
                            .bridges
                            .entry((owner, artifact, key))
                            .or_insert(Acceptance {
                                cursor,
                                node: event["node"].as_str(),
                                revision: data["revision"].as_str(),
                            });
                    }
                }
            }
            let Some(node) = event["node"].as_str() else {
                continue;
            };
            if event["kind"] == "waiting" {
                if let Some(id) = data["id"].as_str() {
                    snapshot.waiting.entry((node, id)).or_insert(cursor);
                }
            }
            if event["kind"] == "responded"
                && event["actor"] == "user"
                && snapshot.event_visible(event)?
            {
                if data["confirmations"].is_array() {
                    if let Some(request) = data["request"].as_str() {
                        snapshot
                            .confirmation_cursors
                            .entry((node, request))
                            .or_insert(cursor);
                    }
                }
                if let Some(revision) = data["revision"].as_str() {
                    snapshot.responses.entry((node, revision)).or_insert(cursor);
                }
            }
            if event["actor"] == "host"
                && graph["nodes"][node]["kind"] == "model"
                && matches!(
                    event["kind"].as_str(),
                    Some(
                        "running"
                            | "done"
                            | "failed"
                            | "unknown"
                            | "cancelled"
                            | "authorization_expired"
                    )
                )
                && data["authority"] == authority
                && data["bindings"]["request"].is_object()
            {
                if let Some(id) = data["id"].as_str() {
                    snapshot
                        .attempts
                        .entry((node, id))
                        .or_insert((cursor, &data["bindings"]["request"]));
                }
            }
        }
        Ok(snapshot)
    }

    pub(super) fn input(&self, node: &str, port: &str) -> Endpoint<'_> {
        Endpoint::declared(&self.graph["nodes"][node]["inputs"][port])
    }

    pub(super) fn frozen_request(&self, call: &Value, cursor: u64) -> Option<&Value> {
        let node = call["node"].as_str()?;
        let attempt = call["attempt"].as_str()?;
        self.attempts
            .get(&(node, attempt))
            .filter(|(seen, _)| *seen <= cursor)
            .map(|(_, b)| *b)
    }

    pub(super) fn review_binding(
        &self,
        attempt: &Value,
        port: &str,
        binding: &Value,
    ) -> Result<bool> {
        let Some(id) = attempt.as_str() else {
            return Ok(false);
        };
        Ok(binding["revision"].is_string()
            && binding["blocks"]
                .as_array()
                .is_some_and(|blocks| !blocks.is_empty())
            && find(self.db, "review_input", id)?.is_some_and(|record| {
                record["task"] == self.task && record["bindings"][port] == *binding
            }))
    }

    pub(super) fn confirmation_cursor(&self, node: &str, request: &Value, cursor: u64) -> u64 {
        request
            .as_str()
            .and_then(|id| self.confirmation_cursors.get(&(node, id)))
            .copied()
            .filter(|seen| *seen <= cursor)
            .unwrap_or(cursor)
    }

    pub(super) fn owns_attempt_at(&self, node: &str, id: &str, cursor: u64) -> Result<bool> {
        if cursor == u64::MAX {
            let state = &self.graph["activity"][node];
            return Ok(state["id"] == id
                && state["identity_authority"]
                    .as_str()
                    .or(state["authority"].as_str())
                    == Some(self.authority));
        }
        // Submission can create a queued identity without a per-node event.
        // The history trigger captures that identity, including later retries.
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM (
                SELECT body FROM pv_node_history WHERE task=?1 AND node=?2 AND cursor<=?3
                ORDER BY cursor DESC LIMIT 1)
             WHERE json_extract(body,'$.activity.id')=?4
             AND coalesce(json_extract(body,'$.activity.identity_authority'),
                          json_extract(body,'$.activity.authority'))=?5)",
            rusqlite::params![self.task, node, cursor, id, self.authority],
            |row| row.get(0),
        )?)
    }

    fn checkpoint_at(&self, cursor: u64) -> bool {
        self.events
            .last()
            .and_then(|e| e["cursor"].as_u64())
            .unwrap_or(0)
            <= cursor
    }

    /// Explicit identities on a frozen binding attest to its producer. For a bare
    /// revision, follow the declared endpoint to the matching frozen output.
    /// An unresolved reference has no audience.
    pub(super) fn visible(
        &self,
        endpoint: Endpoint<'_>,
        binding: &Value,
        cursor: u64,
    ) -> Result<bool> {
        let revision = binding["revision"].as_str();
        let has_bridge =
            |b: &Value| b["source"].is_string() || b["call"].is_string() || b["tool"].is_string();
        if let Some(input) = endpoint.input.filter(|_| endpoint.node.is_none()) {
            return Ok(revision.is_some_and(|rev| self.inputs[input] == rev)
                && binding["source"]
                    .as_str()
                    .is_none_or(|source| source == input)
                && ["run", "attempt", "call", "tool"]
                    .iter()
                    .all(|key| binding[key].is_null()));
        }

        let mut proof = binding;
        if binding["run"].is_null() && !has_bridge(binding) {
            if let Some(id) = binding["attempt"].as_str() {
                if let Some(call) = find(self.db, "model_call", id)? {
                    return Ok(call["task"] == self.task
                        && call["authority"] == self.authority
                        && endpoint.node.is_none_or(|node| call["node"] == node)
                        && revision.is_none_or(|rev| call["output"] == rev));
                }
            }
            let Some(node) = endpoint.node else {
                return Ok(false);
            };
            let state = &self.graph["activity"][node];
            if let Some(id) = binding["attempt"].as_str() {
                if !self.owns_attempt_at(node, id, cursor)? {
                    return Ok(false);
                }
                if revision.is_none() {
                    return Ok(true);
                }
            }
            let (Some(port), Some(rev)) = (endpoint.port, revision) else {
                return Ok(false);
            };
            let output = &state["outputs"][port];
            if port == "response" && self.graph["nodes"][node]["kind"] == "surface" {
                return Ok(self
                    .responses
                    .get(&(node, rev))
                    .is_some_and(|seen| *seen <= cursor)
                    || (self.checkpoint_at(cursor)
                        && state.get("response").is_some()
                        && state["authority"] == self.authority
                        && output["revision"] == rev));
            }
            if !self.checkpoint_at(cursor) || output["revision"] != rev {
                return Ok(false);
            }
            proof = output;
        }
        if let Some(id) = proof["run"].as_str() {
            if has_bridge(proof) || !proof["attempt"].is_null() {
                return Ok(false);
            }
            return Ok(find(self.db, "run", id)?.is_some_and(|run| {
                run_owned(&run, self.task, self.authority)
                    && revision.is_none_or(|rev| {
                        run["port_revisions"].as_object().is_none_or(|ports| {
                            ports.values().any(|output| output["revision"] == rev)
                        })
                    })
            }));
        }
        if let Some(id) = proof["attempt"].as_str() {
            return Ok(!has_bridge(proof)
                && find(self.db, "model_call", id)?.is_some_and(|call| {
                    call["task"] == self.task
                        && call["authority"] == self.authority
                        && endpoint.node.is_none_or(|node| call["node"] == node)
                        && revision.is_none_or(|rev| call["output"] == rev)
                }));
        }
        let Some(source) = proof["source"].as_str() else {
            return Ok(false);
        };
        let call = proof["call"].as_str();
        if proof["tool"].is_string() && call.is_none() {
            return Ok(false);
        }
        if let Some(accepted) = self.bridges.get(&(self.authority, source, call)) {
            return Ok(accepted.cursor <= cursor
                && endpoint.node.is_none_or(|n| accepted.node == Some(n))
                && endpoint.port.is_none_or(|port| port == "result")
                && accepted
                    .revision
                    .is_none_or(|rev| revision.is_none_or(|r| r == rev)));
        }
        // Legacy bindings may carry just a named task input, including names
        // starting with "artifact-". Match its exact revision.
        Ok(call.is_none()
            && endpoint.node.is_none()
            && revision.is_some_and(|rev| self.inputs[source] == rev))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Instant;

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "isolated projection scaling fixture"
    )]
    fn legacy_surface_events_index_first_wait_per_node_and_request() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        for count in [512, 1024, 2048, 4096] {
            let mut events = Vec::new();
            for i in 0..count {
                let id = format!("request-{i}");
                crate::store::put(&db, "graph_ready", &id, &json!({"authority":"owner"}))?;
                for (kind, node) in [
                    ("viewed", "panel"),
                    ("waiting", "panel"),
                    ("responded", "other"),
                    ("responded", "panel"),
                    ("waiting", "panel"),
                    ("viewed", "panel"),
                ] {
                    let data = if kind == "waiting" {
                        json!({"id":id})
                    } else {
                        json!({"request":id,"revision":id})
                    };
                    events.push(json!({"cursor":events.len()+1,"node":node,"kind":kind,"actor":"user","data":data}));
                }
            }
            let graph = json!({});
            let start = Instant::now();
            let snapshot = ProducerSnapshot::new(&db, "task", &graph, &events, "owner")?;
            assert_eq!(snapshot.waiting.len(), count);
            for group in events.as_chunks::<6>().0 {
                assert!(!snapshot.event_visible(&group[0])?);
                assert!(!snapshot.event_visible(&group[2])?);
                assert!(snapshot.event_visible(&group[3])?);
                assert!(snapshot.event_visible(&group[5])?);
            }
            println!(
                "{count} legacy surface requests: {} us",
                start.elapsed().as_micros()
            );
        }
        Ok(())
    }

    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "isolated projection scaling fixture"
    )]
    fn bridge_projections_index_once_and_respect_acceptance_cursor() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        for count in [512, 1024, 2048, 4096] {
            let mut events = Vec::new();
            let mut consumers = Vec::new();
            for i in 1..=count {
                let artifact = format!("artifact-{i}");
                let call = format!("call-{i}");
                events.push(
                    json!({"cursor":i,"kind":"mcp_result","actor":"host","node":"bridge",
                    "data":{"authority":"owner","artifact":artifact,"call":call}}),
                );
                consumers.push(
                    json!({"source":artifact,"call":call,"revision":format!("revision-{i}")}),
                );
            }
            let graph = json!({});
            let start = Instant::now();
            let snapshot = ProducerSnapshot::new(&db, "task", &graph, &events, "owner")?;
            assert_eq!(snapshot.bridges.len(), count * 2);
            for (i, binding) in consumers.iter().enumerate() {
                let endpoint = Endpoint::output("bridge", "result");
                assert!(!snapshot.visible(endpoint, binding, i as u64)?);
                assert!(snapshot.visible(endpoint, binding, i as u64 + 1)?);
                assert!(snapshot.visible(endpoint, binding, u64::MAX)?);
            }
            println!(
                "{count} acceptances and consumers: {} us",
                start.elapsed().as_micros()
            );
        }
        Ok(())
    }
}
