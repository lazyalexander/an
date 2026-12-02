//! Review immutable static graph revisions under the same task lock as admission.
use super::*;

pub(crate) const REQUIRED: &str =
    "Plan review required: use an_plan_propose for a complete static graph";

fn revision_key(task: &str, revision: &Value) -> String {
    canonical(&json!([task, revision]))
}

fn context(db: &Connection, task: &str, record: &Value, graph: &Value) -> Result<Value> {
    let authority = hash(canonical(&permission::stamp(db, task)?).as_bytes());
    let instruction = graph["events"]
        .as_array()
        .context("Expected events")?
        .iter()
        .rev()
        .find(|e| {
            e["kind"] == "instruction"
                && e["actor"] == "user"
                && e["data"]["authority"] == authority
        });
    Ok(
        json!({"authority":authority,"instruction":instruction,"base_revision":graph["revision"],
        "catalog_digest":hash(canonical(&json!([record["inputs"],record["work"],record["editable"]])).as_bytes())}),
    )
}

fn check_keys(args: &Value, keys: &[&str]) -> Result<()> {
    ensure!(
        args.as_object()
            .is_some_and(|m| m.keys().all(|k| keys.contains(&k.as_str()))),
        "Unexpected plan field"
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
    let mut nodes = graph["nodes"].as_object().context("Missing nodes")?.clone();
    admission::validate_nodes(db, task, record, &mut nodes, additions, None)?;
    let steps = args["steps"].as_array().context("Expected steps")?;
    let runs: BTreeSet<_> = additions
        .iter()
        .filter(|n| n["kind"] == "run")
        .map(|n| field(n, "id"))
        .collect::<Result<_>>()?;
    let mut seen = BTreeSet::new();
    let mut previous = None;
    for step in steps {
        check_keys(step, &["node", "description"])?;
        let desc = field(step, "description")?;
        ensure!(
            !desc.trim().is_empty() && !desc.contains(['\r', '\n']),
            "Expected nonempty single-line step description"
        );
        let id = field(step, "node")?;
        ensure!(
            runs.contains(id) && seen.insert(id),
            "Expected one step per run"
        );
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
    validate(&nodes).context("Steps out of dependency order")?;
    ensure!(seen == runs, "Expected one step per run");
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
    if matches!(op, "review" | "enable" | "show") {
        permission::controller(&tx, task)?;
    } else {
        permission::current(&tx, task)?;
    }
    let mut graph = find(&tx, "graph", task)?.unwrap_or_else(empty);
    let mut record = get(&tx, "task", task)?;
    if matches!(op, "show" | "plan_get") {
        return show(&tx, task, &graph, args);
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
        return Ok(prior["receipt"].clone());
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
        "Stale instruction cursor"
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
    let mut plan = json!({"task":task,"plan_id":id,"plan_revision":revision,"previous_plan_revision":previous,
                "base_revision":args["base_revision"],"instruction_cursor":ctx["instruction"]["cursor"],"steps":args["steps"],
                "nodes":args["nodes"],"routes":args["routes"],"normalized_routes":routes,"context":ctx});
    let digest = hash(canonical(&plan).as_bytes());
    plan["digest"] = json!(digest);
    let cursor = graph["events"].as_array().unwrap().len() + 1;
    let receipt = json!({"plan_id":id,"plan_revision":revision,"digest":digest,"status":"pending","cursor":cursor});
    event(graph, "agent", "plan_proposed", task, receipt.clone());
    let k = revision_key(task, &plan["plan_revision"]);
    plan["cursor"] = json!(cursor);
    put(db, "plan_revision", &k, &plan)?;
    put(db, "plan_state", &k, &json!({"status":"pending"}))?;
    graph["plan"] = receipt.clone();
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
                "action":action,"feedback":feedback,"review_id":id,"cursor":cursor,"controller":permission::controller_identity(db,task)?,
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
        "Expected latest {status} plan; use an_plan_propose"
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
