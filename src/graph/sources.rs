use super::*;

/// Nodes whose evidence can be reopened from these deliveries.
pub(crate) fn lineage(graph: &Value, roots: Vec<String>) -> BTreeSet<String> {
    let mut pending = roots;
    let mut seen = BTreeSet::new();
    while let Some(key) = pending.pop() {
        if !seen.insert(key.clone()) {
            continue;
        }
        let node = &graph["nodes"][&key];
        if let Some(driver) = graph["drivers"][&key].as_str() {
            pending.push(driver.to_owned());
        }
        if let Some(save) = node["save"]["node"]
            .as_str()
            .filter(|id| graph["nodes"].get(id).is_some())
        {
            pending.push(save.to_owned());
        }
        pending.extend(
            node["inputs"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(_, r)| r["node"].as_str().map(str::to_owned)),
        );
        pending.extend(
            node["after"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_owned)),
        );
    }
    seen
}

pub(super) fn read(
    tx: rusqlite::Transaction,
    task: &str,
    t: &Value,
    mut graph: Value,
    action: &str,
    args: &Value,
) -> Result<Value> {
    let delivery_id = args
        .get("delivery")
        .map(|value| value.as_str().context("Expected string delivery"))
        .transpose()?;
    let delivery = delivery_id
        .map(|id| get(&tx, "graph_delivery", id))
        .transpose()?;
    let (origin, id) = if let Some(d) = &delivery {
        ensure!(
            d["task"] == task || (t["workspace"].is_string() && t["workspace"] == d["workspace"]),
            "Delivery outside workspace"
        );
        (field(d, "task")?, field(d, "node")?)
    } else {
        (task, field(args, "node")?)
    };
    if origin != task {
        graph = get(&tx, "graph", origin)?;
    }
    ensure!(graph["nodes"].get(id).is_some(), "Unknown node");
    if action == "sources" {
        return projection::sources(&tx, task, origin, &graph, id, delivery_id);
    }
    permission::current(&tx, task).context("Evidence requires an active host turn")?;
    let source = field(args, "source")?;
    ensure!(
        lineage(&graph, vec![id.to_owned()]).contains(source),
        "Outside selected lineage"
    );
    let evidence = &graph["activity"][source]["evidence"];
    let is_model = graph["nodes"][source]["kind"] == "model";
    let run = field(evidence, if is_model { "attempt" } else { "run" })?;
    let kind = field(args, "type")?;
    ensure!(
        if is_model {
            matches!(kind, "input" | "output")
        } else {
            matches!(kind, "input" | "work" | "code" | "log" | "audit")
        },
        "Unknown evidence type"
    );
    let auth = permission::stamp(&tx, task).context("Evidence requires an active host turn")?;
    let op = if kind == "log" { "log" } else { "preview" };
    let scope = json!([origin, run, kind, "studio"]);
    let details = json!([evidence[kind]]);
    let legacy_key = canonical(&json!([task, auth, scope, details]));
    let key = canonical(&json!([task, auth, scope, details, source, delivery_id]));
    // Move an existing approval under its selected public context in this transaction.
    let pending = match find(&tx, "graph_evidence_request", &key)? {
        Some(request) => Some(request),
        None => {
            let request = find(&tx, "graph_evidence_request", &legacy_key)?;
            if request.is_some() {
                tx.execute(
                    "DELETE FROM objects WHERE kind='graph_evidence_request' AND id=?",
                    [&legacy_key],
                )?;
            }
            request
        }
    };
    let flow = if kind == "log" {
        None
    } else {
        let sender = match (is_model, kind) {
            (true, "input") => evidence["input_origin"].clone(),
            (true, _) => json!(format!("model:{}", field(evidence, "alias")?)),
            _ => evidence["spool"].clone(),
        };
        Some(json!(["preview", sender, "studio"]))
    };
    if let Some(p) = permission::gate(
        &tx,
        task,
        op,
        scope,
        details,
        pending.as_ref().and_then(Value::as_str),
        flow,
    )? {
        let id = field(&p, "request_id")?;
        let mut request = get(&tx, "request", id)?;
        request["evidence_source"] = json!(source);
        request["evidence_delivery"] = json!(delivery_id);
        put(&tx, "request", id, &request)?;
        put(&tx, "graph_evidence_request", &key, &p["request_id"])?;
        tx.commit()?;
        return Ok(p);
    }
    tx.execute(
        "DELETE FROM objects WHERE kind='graph_evidence_request' AND id=?",
        [&key],
    )?;
    let result = if kind == "log" {
        use std::io::{Read, Seek, SeekFrom};
        let mut f =
            File::open(root()?.join("runs").join(run).join("log")).context("Log unavailable")?;
        f.seek(SeekFrom::Start(f.metadata()?.len().saturating_sub(65536)))?;
        let mut bytes = vec![];
        f.take(65536).read_to_end(&mut bytes)?;
        json!(String::from_utf8_lossy(&bytes))
    } else {
        get(&tx, "revision", field(evidence, kind)?)?
    };
    tx.commit()?;
    Ok(result)
}
