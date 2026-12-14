//! Review immutable static graph revisions under the same task lock as admission.
use super::*;

pub(crate) const REQUIRED: &str =
    "Plan review required: use an_plan_propose for a complete static graph";

pub(super) fn revision_key(task: &str, revision: &Value) -> String {
    canonical(&json!([task, revision]))
}

pub(super) fn withheld_revision(plan: &Value) -> Value {
    json!({"plan_id":plan["plan_id"],"plan_revision":plan["plan_revision"],"status":"authority_changed"})
}

// Phase 1 receipts have no stamp. Their immutable revision retains it.
pub(super) fn visible_revision(
    db: &Connection,
    task: &str,
    receipt: &Value,
    authority: &str,
) -> Result<bool> {
    if let Some(stamp) = receipt.get("authority") {
        return Ok(stamp == authority);
    }
    let plan = find(
        db,
        "plan_revision",
        &revision_key(task, &receipt["plan_revision"]),
    )?;
    Ok(plan.is_some_and(|p| p["context"]["authority"] == authority))
}

pub(super) fn restore_proposal_links(
    db: &Connection,
    task: &str,
    proposal: &mut Value,
) -> Result<()> {
    if proposal.get("instruction_cursor").is_none() {
        // Phase 1 stored these links only on the immutable revision.
        let revision = get(
            db,
            "plan_revision",
            &revision_key(task, &proposal["plan_revision"]),
        )?;
        for field in ["instruction_cursor", "previous_plan_revision"] {
            proposal[field] = revision[field].clone();
        }
    }
    Ok(())
}

fn context(db: &Connection, task: &str, record: &Value, graph: &Value) -> Result<Value> {
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let instruction = latest_instruction(graph, &authority)?;
    Ok(
        json!({"authority":authority,"instruction":instruction,"base_revision":graph["revision"],
        "catalog_digest":hash(canonical(&json!([record["inputs"],record["work"],record["editable"]])).as_bytes())}),
    )
}
pub(super) fn latest_instruction<'a>(
    graph: &'a Value,
    authority: &str,
) -> Result<Option<&'a Value>> {
    Ok(graph["events"]
        .as_array()
        .context("Expected events")?
        .iter()
        .rev()
        .find(|e| instruction_visible(e, authority)))
}

pub(super) fn check_keys(args: &Value, keys: &[&str]) -> Result<()> {
    ensure!(
        args.as_object()
            .is_some_and(|m| m.keys().all(|k| keys.contains(&k.as_str()))),
        "Unexpected plan field"
    );
    Ok(())
}

fn check_dependencies(graph: &Value, additions: &[Value]) -> Result<()> {
    let unavailable: BTreeSet<_> = additions
        .iter()
        .flat_map(|node| {
            let after = node["after"].as_array().into_iter().flatten();
            let inputs = node["inputs"]
                .as_object()
                .into_iter()
                .flat_map(|m| m.values())
                .map(|reference| &reference["node"]);
            after.chain(inputs).filter_map(Value::as_str)
        })
        .filter(|id| {
            let status = AttemptStatus::of(&graph["activity"][id]);
            status.unavailable()
                || (status != AttemptStatus::Done
                    && scheduler::save_dependencies(&graph["nodes"][id]).any(|dependency| {
                        AttemptStatus::of(&graph["activity"][dependency]).unavailable()
                    }))
        })
        .collect();
    ensure!(
        unavailable.is_empty(),
        "Replace dependencies on unavailable nodes {unavailable:?} with available steps or inputs"
    );
    Ok(())
}

fn validate_static(
    db: &Connection,
    task: &str,
    record: &Value,
    graph: &Value,
    args: &Value,
) -> Result<()> {
    let additions = args["nodes"]
        .as_array()
        .filter(|a| !a.is_empty())
        .context("Expected a nonempty static graph")?;
    for node in additions {
        ensure!(
            matches!(node["kind"].as_str(), Some("run" | "surface" | "delivery"))
                && node.get("continuation").is_none(),
            "{REQUIRED}"
        );
        check_keys(
            node,
            &[
                "id",
                "kind",
                "title",
                "after",
                "inputs",
                "outputs",
                "spool",
                "argv",
                "operation",
                "parameters",
                "panel",
                "save",
            ],
        )?;
        ensure!(
            !record["editable"]
                .as_array()
                .is_some_and(|a| a.contains(&node["spool"])),
            "Plan requires immutable spools"
        );
    }
    check_dependencies(graph, additions)?;
    let mut nodes = graph["nodes"].as_object().context("Missing nodes")?.clone();
    admission::validate_nodes(db, task, record, &mut nodes, additions, None)?;
    let steps = args["steps"].as_array().context("Expected steps")?;
    let runs: BTreeSet<_> = additions
        .iter()
        .filter(|n| n["kind"] == "run")
        .map(|n| field(n, "id"))
        .collect::<Result<_>>()?;
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for step in steps {
        let id = field(step, "node")?;
        if !seen.insert(id) {
            duplicates.insert(id);
        }
    }
    if seen != runs || !duplicates.is_empty() {
        let issues = [
            (
                "Missing run nodes",
                runs.difference(&seen).copied().collect::<Vec<_>>(),
            ),
            (
                "Non-run or unknown nodes",
                seen.difference(&runs).copied().collect(),
            ),
            ("Duplicate nodes", duplicates.into_iter().collect()),
        ];
        let detail = issues
            .into_iter()
            .filter(|(_, nodes)| !nodes.is_empty())
            .map(|(label, nodes)| format!("{label}: {nodes:?}"))
            .collect::<Vec<_>>()
            .join(". ");
        anyhow::bail!("Steps must list every run node exactly once, in dependency order. {detail}");
    }
    let mut previous = None;
    for step in steps {
        check_keys(step, &["node", "description"])?;
        let desc = field(step, "description")?;
        ensure!(
            !desc.trim().is_empty() && !desc.contains(['\r', '\n']),
            "Expected nonempty single-line step description"
        );
        let id = field(step, "node")?;
        // A valid step order can be imposed on a scratch graph without creating a cycle.
        if let Some(prior) = previous {
            let after = nodes
                .get_mut(id)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .entry("after")
                .or_insert_with(|| json!([]));
            after
                .as_array_mut()
                .context("Expected predecessor list")?
                .push(json!(prior));
        }
        previous = Some(id);
    }
    if steps.len() > 1 {
        validate(&nodes).context("Steps out of dependency order")?;
    }
    for node in additions {
        if let Some(save) = node.get("save") {
            ensure!(
                nodes.contains_key(field(save, "node")?),
                "Static plan requires its save run"
            );
        }
    }
    Ok(())
}

pub fn execute(task: &str, op: &str, args: &Value) -> Result<Value> {
    let mut db = connect()?;
    let _lock = instances::lock(&db, task)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if matches!(op, "review" | "enable" | "show" | "history") {
        permission::controller(&tx, task)?;
    } else {
        permission::current(&tx, task)?;
    }
    let mut graph = find(&tx, "graph", task)?.unwrap_or_else(empty);
    let mut record = get(&tx, "task", task)?;
    if op == "history" {
        return super::projection::page(&tx, task, &graph, op, args);
    }
    if matches!(op, "show" | "plan_get") {
        let authority = hash(canonical(&permission::stamp(&tx, task)?).as_bytes());
        let mut result = show(&tx, task, &graph, args)?;
        if result.is_object() && result["context"]["authority"] != authority {
            result = withheld_revision(&result);
        }
        if op == "plan_get" {
            result["latest_instruction_cursor"] =
                json!(latest_instruction(&graph, &authority)?.map(|e| &e["cursor"]));
        }
        return Ok(result);
    }
    ensure!(record["closed"] != true, "Task closed");
    if op == "enable" {
        if record["plan_review_required"] != true {
            ensure!(
                graph["activity"]
                    .as_object()
                    .unwrap()
                    .values()
                    .all(|a| AttemptStatus::of(a).allows_task_close()),
                "Settle existing graph activity before enabling plan review"
            );
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM objects WHERE kind IN ('run','call') AND json_extract(body,'$.task')=? AND
                 ((kind='run' AND json_extract(body,'$.status') IN ('running','unknown','cancel_pending'))
                 OR (kind='call' AND json_extract(body,'$.status')='unknown' AND json_extract(body,'$.end') IS NULL)))",
                [task],|r| r.get(0))?;
            ensure!(
                !busy,
                "Settle existing execution before enabling plan review"
            );
            record["plan_review_required"] = json!(true);
            put(&tx, "task", task, &record)?;
        }
        tx.commit()?;
        return Ok(json!({"plan_review_required":true}));
    }
    ensure!(
        record["plan_review_required"] == true,
        "Controller must enable plan review for this task"
    );
    let key = canonical(&json!([task, op, field(args, "idempotency_key")?]));
    if let Some(prior) = find(&tx, "plan_idempotency", &key)? {
        ensure!(
            prior["args"] == *args,
            "Idempotency key reused with different content"
        );
        let authority = hash(canonical(&permission::stamp(&tx, task)?).as_bytes());
        ensure!(
            visible_revision(&tx, task, &prior["receipt"], &authority)?,
            "Plan receipt belongs to a previous authority"
        );
        return super::projection::plan_receipt(op, &prior["receipt"]);
    }
    let ctx = context(&tx, task, &record, &graph)?;
    let receipt = match op {
        "plan_propose" => propose(&tx, task, &record, &mut graph, args, &ctx)?,
        "review" => review(&tx, task, &mut graph, args, &ctx)?,
        _ => anyhow::bail!("Unknown plan operation"),
    };
    put(&tx, "graph", task, &graph)?;
    put(
        &tx,
        "plan_idempotency",
        &key,
        &json!({"args":args,"receipt":receipt}),
    )?;
    tx.commit()?;
    Ok(receipt)
}

fn show(db: &Connection, task: &str, graph: &Value, args: &Value) -> Result<Value> {
    let revision = args
        .get("plan_revision")
        .unwrap_or(&graph["plan"]["plan_revision"]);
    if revision.is_null() && args.as_object().is_some_and(|m| m.is_empty()) {
        return Ok(Value::Null);
    }
    let key = revision_key(task, revision);
    let mut plan = get(db, "plan_revision", &key)?;
    ensure!(
        args.get("plan_id").is_none_or(|id| id == &plan["plan_id"]),
        "Unknown plan"
    );
    let state = get(db, "plan_state", &key)?;
    plan.as_object_mut()
        .unwrap()
        .extend(state.as_object().unwrap().clone());
    Ok(plan)
}

fn propose(
    db: &Connection,
    task: &str,
    record: &Value,
    graph: &mut Value,
    args: &Value,
    ctx: &Value,
) -> Result<Value> {
    check_keys(
        args,
        &[
            "base_revision",
            "previous_plan_revision",
            "instruction_cursor",
            "idempotency_key",
            "steps",
            "nodes",
            "routes",
        ],
    )?;
    let previous = graph["plan"]["plan_revision"].as_u64().unwrap_or(0);
    ensure!(
        args["previous_plan_revision"] == previous && args["base_revision"] == graph["revision"],
        "Stale plan revision or graph base"
    );
    ensure!(
        args.get("instruction_cursor")
            .is_none_or(|c| c.is_u64() && *c == ctx["instruction"]["cursor"]),
        "Stale instruction cursor. Latest instruction cursor: {}. Read the current instruction before acknowledging it, or omit instruction_cursor", ctx["instruction"]["cursor"]
    );
    validate_static(db, task, record, graph, args)?;
    let routes = crate::intent::normalize_routes(
        db,
        task,
        record,
        &json!({"turn_scope":args["routes"]}),
        true,
    )?;
    validate_routes(db, task, record, graph, args, &routes)?;
    let id = graph["plan"]["plan_id"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(uid);
    if matches!(
        graph["plan"]["status"].as_str(),
        Some("approved" | "pending")
    ) {
        let key = revision_key(task, &graph["plan"]["plan_revision"]);
        let mut state = get(db, "plan_state", &key)?;
        state["status"] = json!("superseded");
        put(db, "plan_state", &key, &state)?;
    }
    let revision = previous + 1;
    let ack = InstructionAck::supplied(task, field(ctx, "authority")?, graph, args)?;
    let mut plan = json!({"task":task,"plan_id":id,"plan_revision":revision,"previous_plan_revision":previous,
                "instruction_ack":ack,"instruction_cursor_explicit":ack.is_some(),"base_revision":args["base_revision"],"instruction_cursor":ctx["instruction"]["cursor"],"steps":args["steps"],
                "nodes":args["nodes"],"routes":args["routes"],"normalized_routes":routes,"context":ctx});
    let digest = hash(canonical(&plan).as_bytes());
    plan["digest"] = json!(digest);
    let cursor = graph["events"].as_array().unwrap().len() + 1;
    let receipt = json!({"plan_id":id,"plan_revision":revision,"digest":digest,"status":"pending","cursor":cursor,"instruction_ack":ack,"instruction_cursor_explicit":ack.is_some(),"instruction_cursor":ctx["instruction"]["cursor"],"previous_plan_revision":previous});
    let mut head = receipt.clone();
    head["authority"] = ctx["authority"].clone();
    event(graph, "agent", "plan_proposed", task, head.clone());
    let k = revision_key(task, &plan["plan_revision"]);
    plan["cursor"] = json!(cursor);
    put(db, "plan_revision", &k, &plan)?;
    put(db, "plan_state", &k, &json!({"status":"pending"}))?;
    graph["plan"] = head;
    Ok(receipt)
}

fn review(
    db: &Connection,
    task: &str,
    graph: &mut Value,
    args: &Value,
    ctx: &Value,
) -> Result<Value> {
    check_keys(
        args,
        &[
            "plan_id",
            "plan_revision",
            "digest",
            "action",
            "feedback",
            "idempotency_key",
        ],
    )?;
    let plan = target(db, task, graph, args, "pending", ctx)?;
    let action = field(args, "action")?;
    let feedback = args
        .get("feedback")
        .map(|v| v.as_str().context("Expected feedback text"))
        .transpose()?
        .unwrap_or("");
    let status = match action {
        "changes_requested" => {
            ensure!(
                !feedback.trim().is_empty(),
                "Changes requested requires nonempty feedback"
            );
            action
        }
        "rejected" => action,
        "run" => {
            crate::intent::approve_plan(db, task, plan["normalized_routes"].as_array().unwrap())?;
            "approved"
        }
        _ => anyhow::bail!("Unknown plan review action"),
    };
    let id = uid();
    let cursor = graph["events"].as_array().unwrap().len() + 1;
    let review = json!({"task":task,"stage":"plan","plan_id":plan["plan_id"],"plan_revision":plan["plan_revision"],"digest":plan["digest"],
                "action":action,"feedback":feedback,"review_id":id,"cursor":cursor,"authority":ctx["authority"],"controller":permission::controller_identity(db,task)?,
                "time_ms":now_ms(),"idempotency_key":args["idempotency_key"]});
    put(db, "plan_review", &id, &review)?;
    event(
        graph,
        "user",
        if action == "run" {
            "plan_approved"
        } else {
            "review_feedback"
        },
        task,
        review.clone(),
    );
    graph["plan"]["status"] = json!(status);
    put(
        db,
        "plan_state",
        &revision_key(task, &plan["plan_revision"]),
        &json!({"status":status,"review":review}),
    )?;
    Ok(
        json!({"review_id":id,"status":status,"plan_revision":plan["plan_revision"],"cursor":cursor}),
    )
}

/// A person returned the published result at the confirmation step. The
/// consumed head takes the review action so the agent drafts a new revision.
pub(super) fn return_from_confirmation(
    db: &rusqlite::Transaction,
    task: &str,
    graph: &mut Value,
    review: &Value,
) -> Result<()> {
    let head = graph["plan"].clone();
    ensure!(head.is_object(), "Returning work requires a reviewed plan");
    let action = field(review, "action")?;
    let key = revision_key(task, &head["plan_revision"]);
    let mut stored = json!({"plan_id":head["plan_id"],"plan_revision":head["plan_revision"],"digest":head["digest"]});
    stored
        .as_object_mut()
        .unwrap()
        .extend(review.as_object().unwrap().clone());
    put(db, "plan_review", field(review, "review_id")?, &stored)?;
    put(
        db,
        "plan_state",
        &key,
        &json!({"status":action,"review":stored}),
    )?;
    graph["plan"]["status"] = json!(action);
    event(graph, "user", "review_feedback", task, stored);
    Ok(())
}

pub(super) fn invalidate_head(
    db: &rusqlite::Transaction,
    task: &str,
    graph: &mut Value,
    status: &str,
) -> Result<()> {
    if matches!(
        graph["plan"]["status"].as_str(),
        Some("approved" | "pending")
    ) {
        let key = revision_key(task, &graph["plan"]["plan_revision"]);
        let mut state = get(db, "plan_state", &key)?;
        state["status"] = json!(status);
        graph["plan"]["status"] = state["status"].clone();
        put(db, "plan_state", &key, &state)?;
    }
    Ok(())
}

pub(super) fn invalidate(db: &rusqlite::Transaction, task: &str, graph: &mut Value) -> Result<()> {
    invalidate_head(db, task, graph, "instruction_changed")?;
    for state in graph["activity"]
        .as_object_mut()
        .context("Missing graph activity")?
        .values_mut()
    {
        let status = AttemptStatus::of(state);
        if !matches!(
            status,
            AttemptStatus::Queued
                | AttemptStatus::PermissionRequired
                | AttemptStatus::Waiting
                | AttemptStatus::Running
                | AttemptStatus::Unknown
        ) {
            continue;
        }
        let attempt = field(state, "id")?;
        // Submission can commit before the scheduler checkpoints the activity.
        if let Some(run) = find(db, "run", attempt)? {
            if run["status"] != "authorization_expired"
                && !instances::retire_unadmitted(db, task, attempt, run)?
            {
                // Observe the committed run without dispatching another command.
                if status != AttemptStatus::Unknown {
                    AttemptStatus::Running.write(state);
                }
                continue;
            }
        }
        permission::retire_attempt_requests(db, task, attempt, &state["requests"])?;
        AttemptStatus::Superseded.write(state);
        state.as_object_mut().unwrap().remove("waiting_reason");
    }
    Ok(())
}

fn target(
    db: &Connection,
    task: &str,
    graph: &Value,
    args: &Value,
    status: &str,
    ctx: &Value,
) -> Result<Value> {
    let head = &graph["plan"];
    ensure!(
        head["status"] == status
            && ["plan_id", "plan_revision", "digest"]
                .iter()
                .all(|k| head[k] == args[k]),
        "Expected latest {status} plan for the current instruction; use an_plan_propose"
    );
    let plan = get(
        db,
        "plan_revision",
        &revision_key(task, &head["plan_revision"]),
    )?;
    ensure!(
        plan["context"] == *ctx,
        "Plan authority, instruction, inputs or graph base changed; use an_plan_propose"
    );
    Ok(plan)
}

pub(super) fn consume(
    db: &Connection,
    task: &str,
    record: &Value,
    graph: &mut Value,
    args: &Value,
) -> Result<()> {
    ensure!(
        args["nodes"]
            .as_array()
            .is_none_or(|a| a.iter().all(|n| n["kind"] != "expand")),
        "{REQUIRED}"
    );
    let plan = target(
        db,
        task,
        graph,
        args,
        "approved",
        &context(db, task, record, graph)?,
    )?;
    check_keys(
        args,
        &[
            "idempotency_key",
            "instruction_cursor",
            "base_revision",
            "nodes",
            "plan_id",
            "plan_revision",
            "digest",
            "decision_receipt",
        ],
    )?;
    ensure!(
        args["nodes"] == plan["nodes"]
            && args["base_revision"] == plan["base_revision"]
            && args
                .get("instruction_cursor")
                .is_none_or(|v| *v == plan["instruction_cursor"]),
        "Submission differs from approved plan"
    );
    check_dependencies(
        graph,
        plan["nodes"].as_array().context("Missing plan nodes")?,
    )?;
    let key = revision_key(task, &plan["plan_revision"]);
    let mut state = get(db, "plan_state", &key)?;
    state["status"] = json!("consumed");
    state["submission_key"] = args["idempotency_key"].clone();
    state["graph_revision"] = json!(graph["revision"].as_u64().unwrap() + 1);
    put(db, "plan_state", &key, &state)?;
    graph["plan"]["status"] = json!("consumed");
    Ok(())
}

// Compare each declared data flow with the route the scheduler will authorize.
fn validate_routes(
    db: &Connection,
    task: &str,
    record: &Value,
    graph: &Value,
    args: &Value,
    routes: &[Value],
) -> Result<()> {
    let additions = args["nodes"].as_array().unwrap();
    let nodes: BTreeMap<_, _> = graph["nodes"]
        .as_object()
        .unwrap()
        .values()
        .chain(additions)
        .map(|n| Ok((field(n, "id")?, n)))
        .collect::<Result<_>>()?;
    let card = json!({"routes":routes,"turn_scope":true});
    let mut used = BTreeSet::new();
    for node in additions {
        for reference in node["inputs"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
        {
            let (origin, revision, argv) = match ArtifactRef::declared(reference)? {
                ArtifactRef::Input { input } => (
                    format!("task-input:{input}"),
                    record["inputs"][input].clone(),
                    Value::Null,
                ),
                ArtifactRef::Output { node: id, port } => {
                    let mut producer = nodes[id];
                    if port == "document" && producer["kind"] == "surface" {
                        producer = nodes
                            .get(field(&producer["save"], "node")?)
                            .context("Missing save run")?;
                    }
                    if producer["kind"] == "surface" {
                        ("response".to_owned(), Value::Null, Value::Null)
                    } else {
                        let spool = field(producer, "spool")?;
                        let digest = spool.rsplit_once('@').context("Invalid spool")?.1;
                        let adm = get(db, "admission", digest)?;
                        let (_, argv) = crate::manifest::operations::resolve(
                            &adm["manifest"],
                            producer,
                            false,
                        )?;
                        (spool.to_owned(), Value::Null, json!(argv))
                    }
                }
            };
            let (op, dest) = match node["kind"].as_str() {
                Some("surface") => ("preview", "studio"),
                Some("delivery") => ("publish", record["workspace"].as_str().unwrap_or(task)),
                _ => (
                    if reference["input"].is_string() || origin == "response" {
                        "input"
                    } else {
                        "handoff"
                    },
                    field(node, "spool")?,
                ),
            };
            let actual = json!({"operation":op,"destination":dest,"origin":origin,"source":reference,"revision":revision,"producer_argv":argv});
            let index = crate::intent::route_index(&card, &actual)
                .with_context(|| format!("Missing {op} route for {reference} to {dest}"))?;
            ensure!(
                routes[index]
                    .get("producer_argv")
                    .is_none_or(|a| *a == argv),
                "Incorrect producer_argv for {reference}"
            );
            used.insert(index);
        }
    }
    ensure!(
        used.len() == routes.len(),
        "Plan contains routes outside its graph"
    );
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;

    #[test]
    fn followup_proposal_rejects_superseded_order_and_input_dependencies() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let record = json!({"work":{"writer@demo":"w"},"inputs":{"note":"v"}});
        put(
            &db,
            "admission",
            "demo",
            &json!({"manifest":{"schema":"an.spool/v2"}}),
        )?;
        // The instruction retires the queued writer. The document can still be
        // saving until the scheduler observes its superseded writer.
        let mut graph = json!({"revision":1,"events":[],"nodes":{
            "x":{"id":"x","kind":"run","spool":"writer@demo","argv":["write"],"outputs":["file"],
                 "inputs":{"value":{"node":"document","port":"response"}}},
            "document":{"id":"document","kind":"surface","outputs":["response","document"],"save":{"node":"x","port":"file"}}},
            "activity":{"x":{"id":"writer","status":"queued"},"document":{"id":"doc","status":"saving"}}});
        let tx = db.unchecked_transaction()?;
        invalidate(&tx, "task", &mut graph)?;
        tx.commit()?;
        for (dependency, source, origin) in [
            ("x", json!({"input":"note"}), "task-input:note"),
            ("x", json!({"node":"x","port":"file"}), "writer@demo"),
            (
                "document",
                json!({"node":"document","port":"document"}),
                "writer@demo",
            ),
        ] {
            let mut node =
                json!({"id":"followup","kind":"delivery","inputs":{"file":source},"outputs":[]});
            if source["input"].is_string() {
                node["after"] = json!([dependency]);
            }
            let args = json!({"base_revision":1,"previous_plan_revision":0,"idempotency_key":"followup",
                "steps":[],"nodes":[node],"routes":[{"operation":"publish","destination":"task","origin":origin,"source":source}]});
            // The identical proposal is admissible with a completed producer.
            let mut completed = graph.clone();
            completed["activity"]["x"]["status"] = json!("done");
            let tx = db.unchecked_transaction()?;
            assert_eq!(
                propose(
                    &tx,
                    "task",
                    &record,
                    &mut completed,
                    &args,
                    &json!({"authority":"current"})
                )?["status"],
                "pending"
            );
            tx.rollback()?;
            let err = propose(&db, "task", &record, &mut graph, &args, &json!({})).unwrap_err();
            assert!(err.to_string().contains("unavailable nodes"));
            assert!(err.to_string().contains(&format!("{dependency:?}")));
            assert!(graph["events"].as_array().unwrap().is_empty());
        }
        Ok(())
    }

    #[test]
    fn followup_rejects_failed_and_cancelled_producers_by_name() -> Result<()> {
        let db = Connection::open_in_memory()?;
        for status in ["failed", "cancelled"] {
            for edge in ["after", "inputs"] {
                let graph = json!({"nodes":{"writer":{"id":"writer","kind":"run","outputs":["file"]}},
                                   "activity":{"writer":{"status":status}}});
                let mut followup = json!({"kind":"delivery","id":"publish","inputs":{"file":{"input":"note"}},"outputs":[]});
                if edge == "after" {
                    followup["after"] = json!(["writer"]);
                } else {
                    followup["inputs"]["file"] = json!({"node":"writer","port":"file"});
                }
                let error = validate_static(
                    &db,
                    "task",
                    &json!({}),
                    &graph,
                    &json!({"nodes":[followup]}),
                )
                .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("Replace dependencies on unavailable nodes {\"writer\"}"),
                    "{status} {edge}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn saving_document_with_failed_or_cancelled_writer_is_unavailable() -> Result<()> {
        let db = Connection::open_in_memory()?;
        let mut graph = json!({"nodes":{"doc":{"id":"doc","kind":"surface","save":{"node":"writer","port":"file"}}},
            "activity":{"doc":{"status":"saving"}}});
        for status in ["failed", "cancelled"] {
            graph["activity"]["writer"]["status"] = json!(status);
            for edge in [
                json!({"after":["doc"]}),
                json!({"inputs":{"file":{"node":"doc","port":"document"}}}),
            ] {
                let mut publish = json!({"id":"publish","kind":"delivery","outputs":[]});
                publish
                    .as_object_mut()
                    .unwrap()
                    .extend(edge.as_object().unwrap().clone());
                let error =
                    validate_static(&db, "task", &json!({}), &graph, &json!({"nodes":[publish]}))
                        .unwrap_err();
                assert!(error.to_string().contains("unavailable nodes {\"doc\"}"));
            }
        }
        Ok(())
    }

    #[test]
    fn new_instruction_retires_blocked_publication_and_preserves_started_work() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let mut graph = json!({"activity":{
            "started":{"id":"started","status":"running"},
            "recover":{"id":"recover","status":"queued"},
            "publish":{"id":"publish","status":"permission_required","requests":{"file":"approval"}},
            "new":{"id":"new","status":"queued"}
        }});
        put(
            &db,
            "request",
            "approval",
            &json!({"task":"task","state":"pending"}),
        )?;
        put(
            &db,
            "run",
            "recover",
            &json!({"task":"task","status":"running"}),
        )?;
        put(
            &db,
            "run",
            "started",
            &json!({"task":"task","status":"running","started_at":1}),
        )?;
        let tx = db.unchecked_transaction()?;
        invalidate(&tx, "task", &mut graph)?;
        tx.commit()?;
        assert_eq!(graph["activity"]["started"]["status"], "running");
        assert_eq!(graph["activity"]["recover"]["status"], "running");
        for node in ["publish", "new"] {
            assert_eq!(graph["activity"][node]["status"], "superseded");
        }
        assert_eq!(get(&db, "request", "approval")?["state"], "superseded");
        Ok(())
    }
}
