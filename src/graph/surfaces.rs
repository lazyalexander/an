use super::{evidence, field, response_valid, validation, visible_definitions, wake};
use crate::store::{canonical, find, get, hash, put, revision};
use crate::{artifacts, permission};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs::File};

pub(super) fn package(
    db: &Connection,
    bindings: &Value,
    entry: &Value,
    schema: &Value,
) -> Result<Value> {
    let mut data = json!({});
    for (name, binding) in bindings.as_object().context("Expected package bindings")? {
        data[name] = get(db, "revision", field(binding, "revision")?)?;
    }
    if let Some(panel) = entry.get("declaration") {
        let mut result = json!({"files":data,"declaration":panel,"response":schema,"assets":{}});
        if let Some(path) = panel["html"].as_str() {
            let files = get(db, "revision", field(entry, "code_revision")?)?;
            result["html"] = json!(String::from_utf8(artifacts::bytes(&files[path])?)?);
        }
        return Ok(result);
    }
    if entry.is_null() {
        return Ok(json!({"files":data}));
    }
    if !schema.is_null() {
        validation::validate_schema(schema)?;
    }
    let name = entry.as_str().context("Expected package binding")?;
    let files = data
        .as_object_mut()
        .unwrap()
        .remove(name)
        .context("Missing package")?;
    let files = files.as_object().context("Invalid package files")?;
    ensure!(files.len() == 1, "Package must contain one JSON manifest");
    let manifest: Value =
        serde_json::from_slice(&artifacts::bytes(files.values().next().unwrap())?)?;
    ensure!(manifest["version"] == 1, "Unsupported package");
    let html = manifest["files"][field(&manifest, "entry")?]
        .as_str()
        .context("Missing HTML entry")?;
    let declared: BTreeSet<String> = serde_json::from_value(manifest["bindings"].clone())?;
    ensure!(
        declared == data.as_object().unwrap().keys().cloned().collect(),
        "Package data bindings changed"
    );
    ensure!(&manifest["response"] == schema, "Response schema changed");
    Ok(json!({"html":html,"assets":manifest["files"],"files":data}))
}

pub(super) fn pending_reconfirmation(graph: &Value) -> Vec<String> {
    graph["activity"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, state)| {
            state["status"] == "waiting" && super::projection::requires_panel_proof(graph, id)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

fn retire_dependents(graph: &mut Value, panel: &str) -> Result<BTreeSet<String>> {
    let mut retired = BTreeSet::from([panel.to_owned()]);
    loop {
        let mut changed = false;
        for (id, node) in graph["nodes"].as_object().context("Missing nodes")? {
            if retired.contains(id) {
                continue;
            }
            let after = node["after"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str);
            let inputs = node["inputs"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, source)| source["node"].as_str());
            let mut save = super::scheduler::save_dependencies(node);
            let is_retired = |dependency: &str| retired.contains(dependency);
            let affected = match graph["activity"][id]["status"].as_str() {
                Some("queued") => after.chain(inputs).chain(save).any(is_retired),
                Some("saving") => save.any(is_retired),
                _ => false,
            };
            if affected {
                retired.insert(id.clone());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    retired.remove(panel);
    for id in &retired {
        graph["activity"][id]["status"] = json!("superseded");
    }
    Ok(retired)
}

/// Caller holds the task lock and commits this migration before returning any
/// stale-request error. Keep private links outside the new panel's projection.
pub(super) fn reconfirm(
    tx: &rusqlite::Transaction,
    task: &str,
    graph: &mut Value,
    pending: Vec<String>,
) -> Result<bool> {
    if pending.is_empty() || permission::controller(tx, task).is_err() {
        return Ok(false);
    }
    let owner = evidence::digest(&permission::stamp(tx, task)?);
    let visible = visible_definitions(
        tx,
        task,
        graph["events"].as_array().context("Missing events")?,
        owner.as_str().context("Missing authority")?,
    )?;
    let mut changed = false;
    for id in pending {
        let old = graph["activity"][&id].clone();
        if visible.contains_key(&id) && old["authority"] == owner {
            continue;
        }
        let request = field(&old, "id")?;
        let new_id = format!("reconfirm-{}", crate::store::uid());
        let panel = json!({"kind":"surface","title":format!("Request a fresh review of {id} under the current authority?"),
                           "bindings":[],"decision":{"type":"confirm"}});
        let schema = crate::panels::schema(&panel)?;
        let mut state = super::attempt::queued(1, &owner);
        state["authority"] = owner.clone();
        state["status"] = json!("waiting");
        state["bindings"] = json!({});
        let audit = json!({"task":task,"old_node":id,"old_activity":old,"new_node":new_id,
                           "new_request":state["id"],"controller":permission::controller_identity(tx,task)?});
        put(
            tx,
            "panel_reconfirmation",
            &canonical(&json!([task, request])),
            &audit,
        )?;
        graph["activity"][&id]["status"] = json!("superseded");
        graph["nodes"][&new_id] = json!({"id":new_id,"kind":"surface","inputs":{},"outputs":["response"],
            "title":panel["title"],"package":{"declaration":panel},"response":schema});
        graph["activity"][&new_id] = state.clone();
        let retired = retire_dependents(graph, &id)?;
        super::plan::invalidate_head(tx, task, graph, "graph_changed")?;
        graph["revision"] = json!(super::revision_number(graph)? + 1);
        evidence::activity_event(
            graph,
            "host",
            "confirmation_requested",
            &new_id,
            json!({"reason":"dependency_on_superseded_panel","retired":retired}),
        );
        put(tx, "graph", task, graph)?;
        evidence::activity_event(graph, "host", "waiting", &new_id, state);
        put(tx, "graph", task, graph)?;
        changed = true;
    }
    Ok(changed)
}

pub(super) fn handle(
    tx: rusqlite::Transaction<'_>,
    lock: File,
    task: &str,
    mut graph: Value,
    action: &str,
    args: &Value,
) -> Result<Value> {
    let id = field(args, "node")?;
    let node = graph["nodes"].get(id).context("Unknown node")?.clone();
    let mut state = graph["activity"][id].clone();
    let authority = hash(canonical(&permission::stamp(&tx, task)?).as_bytes());
    ensure!(
        state["id"] == args["request"] && node["kind"] == "surface",
        "Stale surface"
    );
    if node.get("confirm_delivery").is_some() {
        permission::controller(&tx, task)?;
    }
    let requires_proof = super::projection::requires_panel_proof(&graph, id);
    if requires_proof
        && state["status"] == "superseded"
        && find(
            &tx,
            "panel_reconfirmation",
            &canonical(&json!([task, state["id"]])),
        )?
        .is_some()
    {
        anyhow::bail!(
            "Confirmation replaced. Read the new request with an decision list --task {task}"
        );
    }
    ensure!(state["authority"] == authority, "Stale surface");
    if node.get("confirm_delivery").is_some() || requires_proof {
        let events = graph["events"].as_array().context("Missing graph events")?;
        ensure!(
            visible_definitions(&tx, task, events, field(&state, "authority")?)?.contains_key(id),
            "Submit a new confirmation under the current authority"
        );
    }
    let request = field(&state, "id")?.to_owned();
    if let Some(panel) = node["package"].get("declaration") {
        crate::panels::schema(panel).context("This build cannot handle the stored decision")?;
    }
    if matches!(action, "panel" | "decision") {
        ensure!(state["status"] == "waiting", "Surface closed");
        let draft = find(&tx, "graph_draft", &request)?.unwrap_or(Value::Null);
        if action == "decision" {
            ensure!(
                node["package"].get("declaration").is_some(),
                "Expected a declared decision"
            );
            return Ok(json!({"draft":draft}));
        }
        let mut result = package(&tx, &state["bindings"], &node["package"], &node["response"])?;
        if let Some(actions) = node.get("actions") {
            result["actions"] = actions.clone();
        }
        result["draft"] = draft;
        return Ok(result);
    }
    if action == "viewed" {
        ensure!(state["status"] == "waiting", "Surface closed");
        if state["seen"] != true {
            state["seen"] = json!(true);
            graph["activity"][id] = state.clone();
            evidence::activity_event(
                &mut graph,
                "user",
                "viewed",
                id,
                json!({"request":request,"bindings":state["bindings"]}),
            );
            put(&tx, "graph", task, &graph)?;
        }
        tx.commit()?;
        return Ok(json!({"status":"waiting"}));
    }
    if action == "draft" {
        ensure!(state["status"] == "waiting", "Surface closed");
        put(&tx, "graph_draft", &request, &args["value"])?;
    } else if action == "publication-review" {
        // One review of a confirmation panel: publish approves exactly the displayed
        // material for the deliveries that wait on this panel; the two returns retire
        // that work and send the person's words back to the agent with the plan.
        permission::controller(&tx, task)?;
        super::plan::check_keys(
            args,
            &["node", "request", "action", "feedback", "idempotency_key"],
        )?;
        ensure!(
            node["package"]["declaration"]["decision"]["type"] == "confirm"
                || node.get("confirm_delivery").is_some(),
            "Expected a confirmation panel"
        );
        let key = canonical(&json!([task, args["idempotency_key"]]));
        if let Some(receipt) = find(&tx, "publication_review", &key)? {
            ensure!(
                receipt["args"] == *args,
                "Idempotency key reused with different review"
            );
            return super::projection::plan_receipt("publication_review", &receipt["result"]);
        }
        ensure!(
            state["status"] == "waiting" && state["seen"] == true,
            "Open the confirmation before reviewing it"
        );
        let action = field(args, "action")?;
        let feedback = args
            .get("feedback")
            .map(|v| v.as_str().context("Expected feedback text"))
            .transpose()?
            .unwrap_or("");
        let request = field(&state, "id")?.to_owned();
        let review_id = crate::store::uid();
        let result = match action {
            "publish" => {
                let response = json!({"confirmed": true});
                response_valid(&node["response"], &response)?;
                if node.get("confirm_delivery").is_some() {
                    state["confirmations"] =
                        super::confirmation::record(&tx, task, &graph, &node, &state, &response)?;
                }
                // Deliveries that wait on this panel may publish the displayed revisions once.
                let deliveries: Vec<String> = graph["nodes"]
                    .as_object()
                    .context("Missing nodes")?
                    .iter()
                    .filter(|(_, n)| {
                        n["kind"] == "delivery"
                            && (n["after"]
                                .as_array()
                                .is_some_and(|a| a.contains(&json!(id)))
                                || n["inputs"]
                                    .as_object()
                                    .is_some_and(|i| i.values().any(|r| r["node"] == id)))
                    })
                    .map(|(d, _)| d.clone())
                    .collect();
                ensure!(
                    !deliveries.is_empty(),
                    "No delivery waits on this confirmation"
                );
                for binding in state["bindings"]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(_, b)| b)
                {
                    let revision = field(binding, "revision")?;
                    put(
                        &tx,
                        "publication_approval",
                        &canonical(&json!([task, revision])),
                        &json!({"task":task,"revision":revision,"authority":state["authority"],"deliveries":deliveries,
                                "request":request,"review_id":review_id,"state":"approved"}),
                    )?;
                }
                state["response"] = response.clone();
                let rev = revision(
                    &tx,
                    &json!({"response.json":STANDARD.encode(serde_json::to_vec(&response)?)}),
                )?;
                state["outputs"]["response"] = json!({"revision":rev});
                state["status"] = json!("done");
                graph["activity"][id] = state.clone();
                evidence::activity_event(
                    &mut graph,
                    "user",
                    "responded",
                    id,
                    json!({"request":request,"revision":rev,"bindings":state["bindings"],"response":response,
                           "review_id":review_id,"deliveries":deliveries}),
                );
                let cursor = graph["events"].as_array().map_or(0, Vec::len);
                json!({"review_id":review_id,"status":"published","cursor":cursor})
            }
            "changes_requested" | "rejected" => {
                ensure!(
                    action == "rejected" || !feedback.trim().is_empty(),
                    "Changes requested requires nonempty feedback"
                );
                ensure!(
                    get(&tx, "task", task)?["plan_review_required"] == true,
                    "Returning work requires plan review"
                );
                graph["activity"][id]["status"] = json!("superseded");
                let retired = retire_dependents(&mut graph, id)?;
                evidence::activity_event(
                    &mut graph,
                    "user",
                    "returned",
                    id,
                    json!({"request":request,"review_id":review_id,"action":action,"retired":retired}),
                );
                let cursor = graph["events"].as_array().unwrap().len() + 1;
                let review = json!({"task":task,"stage":"confirm","node":id,"request":request,"action":action,
                    "feedback":feedback,"review_id":review_id,"cursor":cursor,"authority":state["authority"],
                    "controller":permission::controller_identity(&tx,task)?,"time_ms":super::now_ms(),
                    "idempotency_key":args["idempotency_key"],"retired":retired});
                super::plan::return_from_confirmation(&tx, task, &mut graph, &review)?;
                json!({"review_id":review_id,"status":action,"cursor":cursor})
            }
            _ => anyhow::bail!("Unknown publication review action"),
        };
        put(&tx, "graph", task, &graph)?;
        put(
            &tx,
            "publication_review",
            &key,
            &json!({"args":args,"result":result}),
        )?;
        tx.commit()?;
        drop(lock);
        if let Err(error) = wake(task) {
            eprintln!("Review recorded. Scheduler will reconcile on next state read: {error}");
        }
        return super::projection::plan_receipt("publication_review", &result);
    } else if action == "respond" {
        let response = args.get("value").context("Expected response")?;
        if state.get("response") == Some(response) {
            return Ok(json!({"status":state["status"]}));
        }
        ensure!(
            state["status"] == "waiting" && state["seen"] == true,
            "Surface closed or unseen"
        );
        response_valid(&node["response"], response)?;
        if node["package"]
            .get("declaration")
            .is_some_and(|p| p["decision"]["type"] == "region")
        {
            for (position, size) in [("x", "width"), ("y", "height")] {
                let start = response[position]
                    .as_f64()
                    .context("Invalid region origin")?;
                let length = response[size].as_f64().context("Invalid region size")?;
                ensure!(
                    length > 0.0 && start + length <= 1.0,
                    "Region extends outside artifact or has zero area"
                );
            }
        }
        if node.get("confirm_delivery").is_some() {
            state["confirmations"] =
                super::confirmation::record(&tx, task, &graph, &node, &state, response)?;
        }
        state["response"] = response.clone();
        let rev = revision(
            &tx,
            &json!({"response.json":STANDARD.encode(serde_json::to_vec(response)?)}),
        )?;
        state["outputs"]["response"] = json!({"revision":rev});
        state["status"] = json!(if node.get("save").is_some() {
            "saving"
        } else {
            "done"
        });
        graph["activity"][id] = state.clone();
        let mut detail = json!({"request":request,"revision":rev,"bindings":state["bindings"],"response":response});
        if let Some(receipts) = state.get("confirmations") {
            detail["confirmations"] = receipts.clone();
        }
        evidence::activity_event(&mut graph, "user", "responded", id, detail);
        put(&tx, "graph", task, &graph)?;
    } else {
        anyhow::bail!("Unknown graph host action")
    }
    tx.commit()?;
    if action == "respond" {
        drop(lock);
        if let Err(error) = wake(task) {
            eprintln!("Response recorded. Scheduler will reconcile on next state read: {error}");
        }
    }
    Ok(json!({"status":state["status"]}))
}
