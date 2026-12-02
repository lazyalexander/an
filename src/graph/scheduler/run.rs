use super::*;

pub(super) fn observe(
    db: &mut Connection,
    task: &str,
    node: &Value,
    graph: &mut Value,
    state: &mut Value,
    committed: &Value,
    lock: &File,
) -> Result<()> {
    let attempt = field(state, "id")?.to_owned();
    evidence::begin(state, &evidence::digest(&committed["input_stamp"]));
    if let Some(instance) = committed.get("instance") {
        state["instance"] = instance.clone();
    }
    if node["kind"] == "expand"
        && state["authority"] != evidence::digest(&permission::stamp(db, task)?)
    {
        anyhow::bail!("Driver authority changed before acceptance");
    }
    if let Some(guard) = node.get("await_decision") {
        state["decision_receipt"] = json!(crate::provenance::continuation::accepted(db, guard)?
            .context("Missing driver decision")?);
    }
    if let Some(inputs) = committed["inputs"].as_object() {
        let mut bindings = json!({});
        for (port, source) in inputs {
            if let Some(binding) = recover_binding(db, task, node, state, committed, port, source)?
            {
                bindings[port] = binding;
            }
        }
        state["bindings"] = bindings;
    }
    instances::dispatch_locked(db, task, "status", &json!({"run":attempt}), lock)?;
    let run = get(db, "run", &attempt)?;
    state["evidence"] = json!({"authority":state["authority"],"run":attempt,"spool":run["spool"],"argv":run["argv"],"work":run["work"],"code":run["image_code"],"code_omissions":run["code_omissions"],"input":run["input"],"outputs":run["outputs"],"exit_code":run["exit_code"],"started_at":run["started_at"],"exited_at":run["exited_at"],"log":attempt});
    if let Some(audit) = run.get("audit_revision") {
        state["evidence"]["audit"] = audit.clone();
    }
    match field(&run, "status")? {
        "running" | "cancel_pending" => AttemptStatus::Running.write(state),
        "completed" | "awaiting_publication" | "delivered" => {
            let driver = node["kind"] == "expand" || node.get("review_blocks").is_some();
            transition(
                db,
                task,
                graph,
                node,
                state,
                |tx: &rusqlite::Transaction, next| {
                    if let Some(rev) = run["candidate"].as_str().or(run["output"].as_str()) {
                        next["outputs"] = project_run_outputs(tx, &run, &attempt, rev)?;
                    }
                    if driver {
                        // A restart must still unload and accept a driver before
                        // downstream nodes can observe its outputs as complete.
                        attempt::defer_cleanup(next, AttemptStatus::Done)?;
                    } else {
                        AttemptStatus::Done.write(next);
                    }
                    Ok(())
                },
            )?;
            if driver {
                attempt::resume_cleanup(state)?;
            }
        }
        other => {
            state["status"] = json!(other);
            state["error"] = run["error"].clone();
        }
    }
    Ok(())
}

fn recover_binding(
    db: &Connection,
    task: &str,
    node: &Value,
    state: &Value,
    run: &Value,
    port: &str,
    source: &Value,
) -> Result<Option<Value>> {
    let Some(source) = source.as_str() else {
        return Ok(None);
    };
    if let Some(bound) = run["graph_bindings"].get(source) {
        return Ok(Some(bound.clone()));
    }
    let Some(revision) = run["bound_inputs"][port]["revision"].as_str() else {
        return Ok(None);
    };
    // Older bridge runs recorded only the revision in bound_inputs. Use the
    // same attempt's checkpoint or the immutable artifact receipt for its call.
    if node["inputs"][port]["node"].is_string() {
        let saved = &state["bindings"][port];
        if saved["source"] == source
            && saved["revision"] == revision
            && saved["tool"].is_string()
            && saved["call"].is_string()
        {
            return Ok(Some(saved.clone()));
        }
        if let Some(item) = find(db, "artifact", source)?
            .filter(|item| item["task"] == task && item["revision"] == revision)
        {
            return Ok(Some(instances::artifact_binding(source, &item)));
        }
    }
    Ok(Some(json!({"source":source,"revision":revision})))
}

pub(super) fn schedule(
    db: &mut Connection,
    task: &str,
    graph: &mut Value,
    node: &Value,
    bound: &Value,
    state: &mut Value,
    lock: &File,
) -> Result<()> {
    ensure!(!paused(graph), "Task paused");
    let attempt = field(state, "id")?.to_owned();
    let mut instance = if (node["kind"] == "expand" || node.get("review_blocks").is_some())
        && (state["instance"].is_null() || state["instance"] == format!("driver-{attempt}"))
    {
        if state["instance"].is_null() {
            let event = if node["kind"] == "expand" {
                "driver_reserved"
            } else {
                "review_instance_reserved"
            };
            transition::transition_event(
                db,
                task,
                graph,
                node,
                state,
                Some((event, json!({}))),
                |_, next| {
                    next["instance"] = json!(format!("driver-{attempt}"));
                    Ok(())
                },
            )?;
        }
        instances::graph_load_locked(db, task, field(node, "spool")?, Some(&attempt), lock)?
    } else if let Some(id) = state["instance"].as_str() {
        get(db, "instance", id)?
    } else {
        instances::graph_load_locked(db, task, field(node, "spool")?, None, lock)?
    };
    state["instance"] = instance["id"].clone();
    if !instance["active"].is_null() {
        AttemptStatus::Queued.write(state);
        return Ok(());
    }
    let admission = instances::prepare_run(db, task, &mut instance, Some(&attempt), lock)?;
    let intent = transition(
        db,
        task,
        graph,
        node,
        state,
        |tx: &rusqlite::Transaction, next| {
            reserve(
                tx,
                task,
                node,
                bound,
                next,
                &instance,
                &admission["manifest"],
            )
        },
    )?;
    if let Some(intent) = intent {
        let outcome = intent.launch();
        transition(
            db,
            task,
            graph,
            node,
            state,
            |tx: &rusqlite::Transaction, next| {
                let run = intent.settle(tx, outcome)?;
                if run["status"] == "failed" {
                    AttemptStatus::Failed.write(next);
                    next["error"] = run["error"].clone();
                    if node["kind"] == "expand" || node.get("review_blocks").is_some() {
                        attempt::defer_cleanup(next, AttemptStatus::Failed)?;
                    }
                }
                Ok(())
            },
        )?;
        if state["status"] == "cleanup_pending" {
            attempt::resume_cleanup(state)?;
        }
    }
    Ok(())
}

pub(super) fn reserve(
    tx: &rusqlite::Transaction,
    task: &str,
    node: &Value,
    bound: &Value,
    next: &mut Value,
    instance: &Value,
    manifest: &Value,
) -> Result<Option<instances::LaunchIntent>> {
    let attempt = field(next, "id")?.to_owned();
    let task_row = get(tx, "task", task)?;
    ensure!(task_row["closed"] != true, "Task is closed");
    crate::workspace::follow_up::check(tx, task, node, Some(bound))?;
    let projected;
    let bound = if let Some(selection) = node.get("review_blocks") {
        projected = crate::provenance::projection::project(tx, task, &attempt, bound, selection)?;
        &projected
    } else {
        bound
    };
    let mut inputs = json!({});
    let mut private = json!({});
    for (port, item) in bound.as_object().unwrap() {
        if item["source"].is_string() {
            inputs[port] = item["source"].clone()
        } else {
            let token = format!("graph-{attempt}-{port}");
            inputs[port] = json!(token);
            private[token] = item.clone();
        }
    }
    let mut args = json!({"instance":instance["id"],"outputs":node["outputs"],"inputs":inputs,"input_requests":next["requests"]});
    for key in ["argv", "operation", "parameters"] {
        if let Some(value) = node.get(key) {
            args[key] = value.clone();
        }
    }
    let context = instances::GraphRunContext {
        authority: field(next, "authority")?,
        attempt: &attempt,
        bindings: &private,
        sources: &node["inputs"],
        review_grant: node["review_grant"].as_str(),
    };
    let reservation = instances::reserve(
        tx,
        task,
        &task_row,
        instance,
        instances::SubmitRequest {
            args: &args,
            graph: Some(&context),
        },
        manifest,
    )?;
    match reservation {
        instances::Reservation::Pending(result) => {
            next["requests"][field(&result, "port")?] = result["request_id"].clone();
            AttemptStatus::PermissionRequired.write(next);
            Ok(None)
        }
        instances::Reservation::Start(intent) => {
            next["bindings"] = bound.clone();
            AttemptStatus::Running.write(next);
            next["run"] = json!(attempt);
            Ok(Some(intent))
        }
    }
}

/// Publish port revisions and their owner together. Another task may finish
/// and collect revisions before the scheduler persists its graph activity.
fn project_run_outputs(
    tx: &rusqlite::Transaction,
    run: &Value,
    attempt: &str,
    revision_id: &str,
) -> Result<Value> {
    if let Some(outputs) = run.get("port_revisions") {
        return Ok(outputs.clone());
    }
    let files = get(tx, "revision", revision_id)?;
    let mut outputs = json!({});
    for name in run["outputs"].as_array().context("Missing outputs")? {
        let name = name.as_str().context("Invalid output")?;
        let entry = files.get(name).context("Missing output")?;
        let id = revision(tx, &json!({name:entry}))?;
        crate::provenance::flow::produced(tx, field(run, "task")?, attempt, &id)?;
        outputs[name] = json!({"revision":id, "spool":run["spool"], "run":attempt});
    }
    // Keep the run rowid used by the delivery listing cursor.
    tx.execute("UPDATE objects SET body=json_set(body,'$.port_revisions',json(?)) WHERE kind='run' AND id=?",
        rusqlite::params![outputs.to_string(), attempt])?;
    Ok(outputs)
}
