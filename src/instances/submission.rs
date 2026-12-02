use super::inputs::{bridge_artifact, input_bindings};
use super::records::{instance, run, RunStatus};
use super::worker::reap;
use super::{save, string};
use crate::engine::capacity;
use crate::store::uid;
use crate::store::{canonical, get, hash, put, revision, root};
use crate::{artifacts, permission};
use anyhow::{ensure, Context, Result};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use serde_json::{json, Value};
use std::fs::{self, File};

pub(crate) struct SubmitRequest<'a> {
    pub args: &'a Value,
    pub graph: Option<&'a super::GraphRunContext<'a>>,
}

pub(super) fn submit_direct(
    db: &mut Connection,
    task: &str,
    t: &Value,
    i: &mut Value,
    args: &Value,
    manifest: &Value,
    launch: impl FnOnce(&str, &File) -> std::io::Result<std::process::Child>,
) -> Result<Value> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let reservation = reserve(
        &tx,
        task,
        t,
        i,
        SubmitRequest { args, graph: None },
        manifest,
    )?;
    tx.commit()?;
    match reservation {
        Reservation::Pending(pending) => Ok(pending),
        Reservation::Start(intent) => {
            let outcome = launch(&intent.id, &intent.lease);
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let run = intent.settle(&tx, outcome)?;
            tx.commit()?;
            *i = get(db, "instance", string(i, "id")?)?;
            Ok(run["id"].clone())
        }
    }
}

pub(crate) enum Reservation {
    Pending(Value),
    Start(LaunchIntent),
}

pub(crate) struct LaunchIntent {
    id: String,
    lease: File,
    tickets: Vec<(String, Value)>,
    decisions: Vec<(String, Value)>,
}

pub(crate) fn reserve(
    tx: &Transaction,
    task: &str,
    t: &Value,
    i: &Value,
    request: SubmitRequest<'_>,
    manifest: &Value,
) -> Result<Reservation> {
    let SubmitRequest { args, graph } = request;
    let graph_attempt = graph.map(|g| g.attempt);
    let graph_bindings = graph.map(|g| g.bindings).unwrap_or(&Value::Null);
    let graph_sources = graph.map(|g| g.sources).unwrap_or(&Value::Null);
    let review_grant = graph.and_then(|g| g.review_grant);
    let spool = string(i, "spool")?;
    if graph.is_some() {
        permission::current(tx, task)?;
    }
    ensure!(instance::ready(i), "Instance is not ready");
    let editable = t["editable"]
        .as_array()
        .is_some_and(|v| v.contains(&i["spool"]));
    if editable {
        let busy:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM objects WHERE kind='run' AND json_extract(body,'$.task')=? AND json_extract(body,'$.spool')=? AND json_extract(body,'$.instance') IS NULL AND json_extract(body,'$.status') IN ('running','unknown','cancel_pending'))",[task,spool],|r|r.get(0))?;
        ensure!(!busy, "Unresolved legacy run owns editable spool");
    }
    let (interface, argv) = crate::manifest::operations::resolve(manifest, args, editable)?;
    if crate::manifest::operations::fixed(manifest) {
        ensure!(
            args["inputs"].is_object()
                || interface["inputs"]
                    .as_array()
                    .is_some_and(|ports| ports.iter().all(|p| p["required"] == false)),
            "Missing required named inputs"
        );
    }
    let outputs: Vec<String> =
        serde_json::from_value(args.get("outputs").cloned().unwrap_or(json!([])))?;
    for p in &outputs {
        artifacts::safe(p)?;
    }
    let named = args.get("inputs").filter(|v| !v.is_null());
    let bindings = input_bindings(args, interface)?;
    let mut tickets = Vec::new();
    let mut retry_approvals = Vec::new();
    let mut decisions = Vec::new();
    let mut files = json!({});
    let mut committed_bindings = graph_bindings.clone();
    let mut provenance_inputs = json!({});
    let mut input_stamp = Value::Null;
    if !bindings.is_empty() || graph.is_some() {
        input_stamp = permission::stamp(tx, task)?;
    }
    if let Some(context) = graph {
        ensure!(
            hash(canonical(&input_stamp).as_bytes()) == context.authority,
            "Run input authority changed"
        );
    }
    // Roll back approval consumption if a later port still needs a decision.
    tx.execute_batch("SAVEPOINT input_decisions")?;
    for (port, source) in bindings {
        let mut producer = Value::Null;
        let (rev, flow) = if let Some(binding) = graph_bindings.get(source) {
            producer = binding
                .get("run")
                .or(binding.get("attempt"))
                .cloned()
                .unwrap_or_default();
            let origin = &binding["spool"];
            let flow = if origin.is_null() {
                json!(["input", "response", spool])
            } else {
                json!(["handoff", origin, spool])
            };
            (binding["revision"].clone(), Some(flow))
        } else if let Some(rev) = t["inputs"].get(source) {
            (rev.clone(), Some(json!(["input", source, spool])))
        } else if source.starts_with("handoff-") {
            let ticket = get(tx, "handoff", source)?;
            ensure!(
                ticket["task"] == task
                    && ticket["recipient"] == spool
                    && ticket["used"].is_null()
                    && ticket["stamp"] == input_stamp
                    && !tickets.iter().any(|(key, _)| key == source),
                "Invalid or revoked handoff"
            );
            let rev = ticket["revision"].clone();
            producer = ticket["source"].clone();
            tickets.push((source.to_owned(), ticket));
            (rev, None)
        } else if source.starts_with("artifact-") {
            let item = bridge_artifact(tx, task, t, source)?;
            if graph.is_some() {
                committed_bindings[source] = super::artifact_binding(source, &item);
            }
            let origin = string(&item, "tool")?;
            (
                item["revision"].clone(),
                Some(json!(["bridge_input", origin, spool])),
            )
        } else {
            let up = get(tx, "run", source)?;
            producer = json!(source);
            if up["task"] != task {
                ensure!(
                    t["workspace"].is_string()
                        && up["outputs"].as_array().is_some_and(|a| !a.is_empty())
                        && get(tx, "task", string(&up, "task")?)?["workspace"] == t["workspace"],
                    "Delivery outside workspace"
                );
            }
            ensure!(
                run::status(&up) == Some(RunStatus::Delivered),
                "Input has not been delivered"
            );
            (
                up["output"].clone(),
                Some(json!(["handoff", up["spool"], spool])),
            )
        };
        if let Some(flow) = flow {
            let operation = if graph_bindings
                .get(source)
                .is_some_and(|b| !b["spool"].is_null())
            {
                "handoff"
            } else {
                "input"
            };
            let scope = match port {
                Some(name) => json!([source, rev, spool, name]),
                None => json!([source, rev, spool]),
            };
            let details = match port {
                Some(name) => json!([i["id"], argv, outputs, name, named]),
                None => json!([i["id"], argv, outputs]),
            };
            let request = match port {
                Some(name) => args["input_requests"][name].as_str(),
                None => args["request_id"].as_str(),
            };
            if let Some(id) = request {
                decisions.push((id.to_owned(), get(tx, "request", id)?));
            }
            let selected = graph_bindings
                .get(source)
                .and_then(|binding| binding["blocks"].as_array());
            let pending = if let Some(blocks) = selected {
                ensure!(
                    i["dedicated"] == true
                        && i["owner"].is_string()
                        && i["owner"] == json!(graph_attempt),
                    "Selected blocks require an isolated review instance"
                );
                let flows: Vec<_> = blocks
                    .iter()
                    .map(|block| json!(["block_input", block, spool]))
                    .collect();
                let parent = review_grant
                    .map(|id| crate::workspace::follow_up::active_grant(tx, task, &json!(id)))
                    .transpose()?;
                let approval = parent.as_ref().and_then(|p| p["review_approval"].as_str());
                let scope = json!([blocks, spool, rev]);
                let attempt = graph_attempt.context("Missing graph attempt")?;
                match approval {
                    Some(prior)
                        if !crate::workspace::follow_up::approval_available(
                            tx, prior, attempt,
                        )? =>
                    {
                        let pending = permission::disclosure_gate(
                            tx,
                            task,
                            "block_input",
                            scope,
                            details,
                            request,
                            &flows,
                            Some(&json!({"retry_attempt":attempt,"previous_approval":prior})),
                        )?;
                        if pending.is_none() {
                            retry_approvals.push(
                                request
                                    .context("Replacement review needs fresh confirmation")?
                                    .to_owned(),
                            );
                        }
                        pending
                    }
                    _ => permission::review_gate(
                        tx,
                        task,
                        "block_input",
                        scope,
                        details,
                        request,
                        &flows,
                        approval,
                    )?,
                }
            } else if let Some(reference) = port
                .and_then(|name| graph_sources.get(name))
                .filter(|_| !source.starts_with("artifact-") || t["inputs"].get(source).is_some())
            {
                let input = json!({"source":source,"revision":rev});
                let binding = graph_bindings.get(source).unwrap_or(&input);
                let route = crate::intent::graph_route(tx, operation, reference, spool, binding)?;
                permission::graph_gate(tx, task, operation, scope, details, request, flow, route)?
            } else {
                permission::gate(tx, task, operation, scope, details, request, Some(flow))?
            };
            if let Some(mut pending) = pending {
                let id = string(&pending, "request_id")?.to_owned();
                let mut row = get(tx, "request", &id)?;
                if let Some(attempt) = graph_attempt {
                    row["graph_attempt"] = json!(attempt);
                    row["graph_port"] = json!(port);
                }
                tx.execute_batch("ROLLBACK TO input_decisions")?;
                put(tx, "request", &id, &row)?;
                if let Some(port) = port {
                    pending["port"] = json!(port);
                }
                tx.execute_batch("RELEASE input_decisions")?;
                return Ok(Reservation::Pending(pending));
            }
        }
        provenance_inputs[port.unwrap_or("input")] =
            json!({"revision":rev,"run":producer,"source":t["inputs"].get(source).map(|_|source)});
        if let Some(blocks) = graph_bindings.get(source).and_then(|b| b.get("blocks")) {
            provenance_inputs[port.unwrap_or("input")]["blocks"] = blocks.clone();
        }
        let input = get(tx, "revision", rev.as_str().context("Invalid revision")?)?;
        for (name, entry) in input.as_object().context("Invalid files")? {
            artifacts::safe(name)?;
            let key = if let Some(port) = port {
                format!("{port}/{name}")
            } else {
                name.clone()
            };
            files[key] = entry.clone();
        }
    }
    tx.execute_batch("RELEASE input_decisions")?;
    let inp = revision(tx, &files)?;
    let id = graph_attempt.map(str::to_owned).unwrap_or_else(uid);
    let dir = root()?.join("runs").join(&id);
    fs::create_dir_all(&dir)?;
    // An interrupted reservation can leave a directory before its transaction commits.
    let lease = File::options()
        .create(true)
        .append(true)
        .open(dir.join("lease"))?;
    lease.lock()?;
    let mut r = json!({"inputs":named,"id":id,"instance":i["id"],"task":task,"spool":spool,"work":t["work"][spool],"argv":argv,"input":inp,"source":args["input"],"outputs":outputs,"editable":editable,"status":RunStatus::Running,"input_stamp":input_stamp});
    if input_stamp.is_null() && permission::current(tx, task).is_ok() {
        let stamp = permission::stamp(tx, task)?;
        r["creation_authority"] = json!(hash(canonical(&stamp).as_bytes()));
    }
    if crate::manifest::operations::fixed(manifest) {
        r["operation"] = args["operation"].clone();
        r["parameters"] = args["parameters"].clone();
        r["audit_files"] = interface["audit"].clone();
    }
    for (key, record) in &tickets {
        let mut used = record.clone();
        used["used"] = json!(id);
        put(tx, "handoff", key, &used)?;
    }
    if graph.is_some() {
        if let Some(parent) = review_grant {
            r["review_grant"] = json!(parent);
            if !retry_approvals.is_empty() {
                r["retry_approvals"] = json!(retry_approvals);
            }
        }
        r["graph_bindings"] = committed_bindings;
        let digest = spool.rsplit_once('@').context("Invalid admitted image")?.1;
        let image = get(tx, "admission", digest)?;
        r["image_code"] = image["code_revision"].clone();
        r["code_omissions"] = image["code_omissions"].clone();
    }
    crate::provenance::flow::record(
        tx,
        task,
        crate::provenance::flow::Phase::Authorized,
        &id,
        spool,
        &provenance_inputs,
    )?;
    r["bound_inputs"] = provenance_inputs;
    capacity::enqueue(tx, &id)?;
    r["capacity_managed"] = json!(true);
    let mut i = i.clone();
    instance::assign(&mut i, &id);
    save(tx, "run", &r)?;
    save(tx, "instance", &i)?;
    Ok(Reservation::Start(LaunchIntent {
        id,
        lease,
        tickets,
        decisions,
    }))
}

impl LaunchIntent {
    pub(crate) fn launch(&self) -> std::io::Result<std::process::Child> {
        super::spawn_worker(&self.id, &self.lease)
    }

    // The worker must acquire the caller's task lock and verify its PID before
    // executing. A failed spawn is known unsent and can return its consents.
    pub(crate) fn settle(
        self,
        tx: &Transaction,
        outcome: std::io::Result<std::process::Child>,
    ) -> Result<Value> {
        let mut r = get(tx, "run", &self.id)?;
        match outcome {
            Ok(child) => {
                r["worker_pid"] = json!(child.id());
                reap(child);
            }
            Err(e) => {
                capacity::release(tx, &self.id)?;
                for (key, record) in self.tickets {
                    put(tx, "handoff", &key, &record)?;
                }
                for (key, record) in self.decisions {
                    put(tx, "request", &key, &record)?;
                }
                run::set_status(&mut r, RunStatus::Failed);
                r["error"] = json!(format!("Worker launch failed: {e}"));
                let mut i = get(tx, "instance", string(&r, "instance")?)?;
                instance::clear_active(&mut i);
                save(tx, "instance", &i)?;
            }
        }
        save(tx, "run", &r)?;
        Ok(r)
    }
}
