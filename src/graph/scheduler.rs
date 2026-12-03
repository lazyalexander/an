mod expansion;
mod presentation;
mod run;
mod transition;
use super::*;
use expansion::accept_expansion;
use transition::transition;

fn bindings(db: &Connection, task: &str, graph: &Value, node: &Value) -> Result<Option<Value>> {
    let mut result = json!({});
    for dep in node["after"].as_array().into_iter().flatten() {
        if graph["activity"][dep.as_str().unwrap()]["status"] != "done" {
            return Ok(None);
        }
    }
    for (name, r) in node["inputs"].as_object().into_iter().flatten() {
        result[name] = match ArtifactRef::try_from(r)? {
            ArtifactRef::Input { input } => {
                json!({"source":input,"revision":get(db,"task",task)?["inputs"][input]})
            }
            ArtifactRef::Output {
                node: upstream,
                port,
            } => {
                let producer = &graph["nodes"][upstream];
                let state = &graph["activity"][upstream];
                let provisional = port == "response"
                    && (producer["save"]["node"] == node["id"]
                        || producer["continuation"] == node["id"]);
                match AttemptStatus::of(state) {
                    AttemptStatus::Done => {}
                    AttemptStatus::Saving if provisional => {}
                    _ => return Ok(None),
                }
                state["outputs"]
                    .get(port)
                    .context("Missing upstream version")?
                    .clone()
            }
        };
    }
    Ok(Some(result))
}

/// Finish the checkpoint of a publication that committed before a scheduler
/// exit. Its event must precede a new instruction, even on a paused graph.
pub(super) fn recover_deliveries(
    db: &rusqlite::Transaction,
    task: &str,
    graph: &mut Value,
) -> Result<()> {
    let mut recovered = Vec::new();
    for (id, activity) in graph["activity"]
        .as_object()
        .context("Missing graph activity")?
    {
        if graph["nodes"][id]["kind"] != "delivery"
            || !matches!(
                AttemptStatus::of(activity),
                AttemptStatus::Queued | AttemptStatus::PermissionRequired
            )
        {
            continue;
        }
        if let Some(done) = evidence::ready(db, task, field(activity, "id")?)? {
            ensure!(
                done["status"] == "done" && done["delivery"] == activity["id"],
                "Invalid committed delivery"
            );
            recovered.push((id.clone(), done));
        }
    }
    for (id, done) in recovered {
        graph["activity"][&id] = done.clone();
        evidence::activity_event(graph, "host", "done", &id, done);
        put(db, "graph", task, graph)?;
    }
    Ok(())
}

pub(super) fn save_dependencies(node: &Value) -> impl Iterator<Item = &str> {
    [node["save"]["node"].as_str(), node["continuation"].as_str()]
        .into_iter()
        .flatten()
}

pub(crate) fn paused(graph: &Value) -> bool {
    graph["control"] == "paused"
}

/// Wake the scheduler after a durable change, including worker settlement.
/// A later state read can repeat this reconciliation after a host crash.
pub fn wake(task: &str) -> Result<()> {
    let mut db = connect()?;
    if find(&db, "graph", task)?.is_none() {
        return Ok(());
    }
    let lock = instances::lock(&db, task)?;
    if get(&db, "task", task)?["closed"] == true {
        // A cancelled model send can settle after finish has released its turn.
        super::model::reconcile_sends(&mut db, task)?;
        return crate::store::gc::after_finish(&mut db, task);
    }
    if permission::current(&db, task).is_err() {
        return super::model::reconcile_sends(&mut db, task);
    }
    let mut graph = get(&db, "graph", task)?;
    advance(&mut db, task, &mut graph, &lock)
}

pub(super) fn advance(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    lock: &File,
) -> Result<()> {
    super::model::reconcile_sends(db, task)?;
    loop {
        let nodes = graph["nodes"].as_object().context("Invalid graph")?.clone();
        let mut finished = false;
        // Recover charges for started model attempts before a sibling can reserve a slot.
        let mut order: Vec<_> = nodes.iter().collect();
        order.sort_by_key(|(id, node)| {
            !(node["kind"] == "model"
                && matches!(
                    AttemptStatus::of(&graph["activity"][*id]),
                    AttemptStatus::Running | AttemptStatus::Unknown
                ))
        });
        for (id, node) in order {
            let mut state = graph["activity"][id].clone();
            let previous_status = state["status"].clone();
            if state["status"] == "saving" {
                let saver = field(&node["save"], "node")?;
                let run = &graph["activity"][saver];
                let unavailable = save_dependencies(node)
                    .map(|dep| AttemptStatus::of(&graph["activity"][dep]))
                    .find(|status| status.unavailable());
                let event = match unavailable {
                    Some(status) => {
                        status.write(&mut state);
                        if status == AttemptStatus::Failed {
                            state["error"] = json!("Document writer failed");
                        }
                        Some((
                            field(&state, "status")?.to_owned(),
                            json!({"save_node":saver}),
                        ))
                    }
                    None if run["status"] == "done" => {
                        if state["authority"].is_string() && state["authority"] == run["authority"]
                        {
                            let saved = run["outputs"]
                                .get(field(&node["save"], "port")?)
                                .context("Missing saved version")?;
                            state["outputs"]["document"] = saved.clone();
                            AttemptStatus::Done.write(&mut state);
                            Some((
                                "saved".into(),
                                json!({"request":state["id"],"run":saved["run"],"revision":saved["revision"]}),
                            ))
                        } else {
                            AttemptStatus::Failed.write(&mut state);
                            state["error"] = json!("Document save authority changed");
                            Some(("failed".into(), state.clone()))
                        }
                    }
                    _ => None,
                };
                if let Some((kind, data)) = event {
                    transition::transition_event(
                        db,
                        task,
                        graph,
                        node,
                        &mut state,
                        Some((&kind, data)),
                        |_, _| Ok(()),
                    )?;
                    finished = true;
                }
                continue;
            }
            if state["status"] == "waiting"
                && state["authority"]
                    != json!(hash(canonical(&permission::stamp(db, task)?).as_bytes()))
            {
                if projection::requires_panel_proof(graph, id) {
                    continue;
                }
                state = attempt::next(&state, &evidence::digest(&permission::stamp(db, task)?))?;
            }
            if state["status"] == "cancel_pending" {
                let run = instances::dispatch_locked(
                    db,
                    task,
                    "status",
                    &json!({"run":state["id"]}),
                    lock,
                )?;
                if run["status"] != "cancelled" {
                    continue;
                }
                AttemptStatus::Cancelled.write(&mut state);
                finished = true;
            } else if state["status"] == "cleanup_pending" {
                attempt::resume_cleanup(&mut state)
                    .with_context(|| format!("Invalid cleanup state for node {id}"))?;
            } else {
                // Paused tasks still observe work that may already be running.
                if !AttemptStatus::of(&state).can_advance(paused(graph)) {
                    continue;
                }
                permission::current(db, task)?;
                state
                    .as_object_mut()
                    .context("Invalid activity")?
                    .remove("waiting_reason");
                if let Err(error) = step(db, task, graph, node, &mut state, lock) {
                    if error.downcast_ref::<rusqlite::Error>().is_some() {
                        return Err(error);
                    }
                    if permission::current(db, task).is_err() {
                        return Ok(());
                    }
                    if let Some(limit) =
                        error.downcast_ref::<crate::engine::capacity::InstanceLimit>()
                    {
                        AttemptStatus::Queued.write(&mut state);
                        state["waiting_reason"] =
                            json!({"reason":"instance_capacity","limit":limit.0});
                    } else {
                        AttemptStatus::Failed.write(&mut state);
                        state["error"] = json!(error.to_string());
                    }
                }
            }
            if (node["kind"] == "expand" || node.get("review_blocks").is_some())
                && AttemptStatus::of(&state).needs_driver_cleanup()
            {
                ensure!(
                    state["status"] != "done" || state["instance"].is_string(),
                    "Missing driver instance"
                );
                if let Some(instance) = state["instance"].as_str() {
                    if find(db, "instance", instance)?.is_some() {
                        let settled = instances::dispatch_locked(
                            db,
                            task,
                            "unload",
                            &json!({"instance":instance}),
                            lock,
                        )?;
                        if settled["status"] != "unloaded" {
                            let target = AttemptStatus::of(&state);
                            attempt::defer_cleanup(&mut state, target)?;
                        }
                    } else {
                        ensure!(state["status"] != "done", "Missing driver instance");
                    }
                }
                if state["status"] == "done" && node["kind"] == "expand" {
                    if let Err(error) = accept_expansion(db, task, graph, id, &mut state) {
                        if permission::current(db, task).is_err() {
                            return Ok(());
                        }
                        AttemptStatus::Failed.write(&mut state);
                        state["error"] = json!(error.to_string());
                    }
                }
            }
            finished |= state["status"] == "done"
                || (previous_status != state["status"] && AttemptStatus::of(&state).unavailable());
            if graph["activity"][id] != state {
                finished |= state["status"] == "authorization_expired";
                transition(db, task, graph, node, &mut state, |_, _| Ok(()))?;
            }
        }
        if !finished {
            break;
        }
    }
    Ok(())
}

fn step(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    node: &Value,
    state: &mut Value,
    lock: &File,
) -> Result<()> {
    let attempt = field(state, "id")?.to_owned();
    if let Some(saved) = evidence::ready(db, task, &attempt)? {
        *state = saved;
        return Ok(());
    }
    let revisions = permission::stamp(db, task)?;
    let stamp = evidence::digest(&revisions);
    if matches!(node["kind"].as_str(), Some("run" | "expand")) {
        if let Some(run) = find(db, "run", &attempt)? {
            return run::observe(db, task, node, graph, state, &run, lock);
        }
    }
    if node["kind"] == "model" {
        if let Some(call) = find(db, "model_call", &attempt)? {
            let paused = paused(graph);
            let send = transition(
                db,
                task,
                graph,
                node,
                state,
                |tx: &rusqlite::Transaction, next| {
                    let current = evidence::digest(&permission::stamp(tx, task)?);
                    model::observe(tx, next, call, &current, paused)
                },
            )?;
            return launch_model(db, task, graph, node, state, send);
        }
        if matches!(
            AttemptStatus::of(state),
            AttemptStatus::Running | AttemptStatus::Unknown
        ) {
            // A checkpoint that reached execution cannot prove an unsent
            // reservation if its historical ledger row is unavailable.
            return transition(
                db,
                task,
                graph,
                node,
                state,
                |tx: &rusqlite::Transaction, next| {
                    model::charge_missing_call(tx, task, &attempt)?;
                    AttemptStatus::Unknown.write(next);
                    next["error"] = json!("Missing model send record; explicit retry required");
                    Ok(())
                },
            );
        }
    }
    let Some(bound) = bindings(db, task, graph, node)? else {
        return Ok(());
    };
    evidence::begin(state, &stamp);
    let bound = &bound;
    if let Some(guard) = node.get("await_decision") {
        let Some(receipt) = crate::provenance::continuation::accepted(db, guard)? else {
            state["waiting_reason"] = json!({"reason":"decision"});
            return Ok(());
        };
        state["decision_receipt"] = json!(receipt);
    }
    if node["kind"] == "model" {
        let paused = paused(graph);
        let send = transition(
            db,
            task,
            graph,
            node,
            state,
            |tx: &rusqlite::Transaction, next| {
                model::schedule(tx, task, node, bound, next, &stamp, paused)
            },
        )?;
        return launch_model(db, task, graph, node, state, send);
    }
    if matches!(
        AttemptStatus::of(state),
        AttemptStatus::Queued | AttemptStatus::PermissionRequired
    ) && state["requests"].as_object().map_or(0, |ports| ports.len())
        < bound.as_object().context("Invalid bindings")?.len()
    {
        permission::recover_attempt_requests(db, task, state, &revisions)?;
    }
    crate::workspace::follow_up::check(db, task, node, Some(bound))?;
    if node["kind"] == "mcp_result" {
        let producer = field(&node["inputs"]["candidate"], "node")?;
        ensure!(
            graph["activity"][producer]["authority"] == stamp,
            "MCP candidate authority expired"
        );
        state["bindings"] = bound.clone();
        state["waiting_reason"] = json!({"reason":"mcp_result","tool":node["tool"]});
        AttemptStatus::Waiting.write(state);
        return Ok(());
    }
    if matches!(node["kind"].as_str(), Some("run" | "expand")) {
        return run::schedule(db, task, graph, node, bound, state, lock);
    }
    transition(
        db,
        task,
        graph,
        node,
        state,
        |tx: &rusqlite::Transaction, next| presentation::schedule(tx, task, node, bound, next),
    )
}

#[cfg(test)]
mod crash_tests;

fn launch_model(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    node: &Value,
    state: &mut Value,
    send: bool,
) -> Result<()> {
    if send {
        let id = field(state, "id")?.to_owned();
        if let Err(error) = model::launch(&id) {
            transition(
                db,
                task,
                graph,
                node,
                state,
                |tx: &rusqlite::Transaction, next| {
                    model::release_unsent(tx, &id, &error.to_string())?;
                    AttemptStatus::Failed.write(next);
                    next["error"] = json!(error.to_string());
                    Ok(())
                },
            )?;
        }
    }
    Ok(())
}
