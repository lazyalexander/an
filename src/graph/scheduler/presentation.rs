use super::*;

pub(super) fn schedule(
    tx: &rusqlite::Transaction,
    task: &str,
    node: &Value,
    bound: &Value,
    state: &mut Value,
) -> Result<()> {
    let attempt = field(state, "id")?.to_owned();
    ensure!(
        state["authority"] == evidence::digest(&permission::stamp(tx, task)?),
        "Presentation authority changed"
    );
    let t = get(tx, "task", task)?;
    let delivery = node["kind"] == "delivery";
    let mut release = None;
    if node.get("publication_review").is_some() {
        release = crate::provenance::release::authorized(tx, task, &attempt)?;
        if release.is_none() {
            state["waiting_reason"] = json!({"reason":"publication_review"});
            return Ok(());
        }
    }
    let op = if delivery { "publish" } else { "preview" };
    // Keep grants for the whole set atomic when one file still needs consent.
    tx.execute_batch("SAVEPOINT graph_access")?;
    for (name, item) in bound.as_object().unwrap() {
        let origin = super::binding_origin(item);
        let dest = if delivery {
            t["workspace"].as_str().unwrap_or(task)
        } else {
            "studio"
        };
        if delivery && confirmed_publication(tx, task, node, state, name, item, dest)? {
            continue;
        }
        if let Some(p) = permission::graph_gate(
            tx,
            task,
            op,
            json!([origin, name, dest]),
            json!([attempt, item["revision"]]),
            state["requests"][name].as_str(),
            json!([op, origin, dest]),
            crate::intent::graph_route(tx, op, &node["inputs"][name], dest, item)?,
        )? {
            let id = field(&p, "request_id")?;
            let mut row = get(tx, "request", id)?;
            row["graph_attempt"] = json!(attempt);
            row["graph_port"] = json!(name);
            tx.execute_batch("ROLLBACK TO graph_access")?;
            put(tx, "request", id, &row)?;
            state["requests"][name] = json!(id);
            AttemptStatus::PermissionRequired.write(state);
            tx.execute_batch("RELEASE graph_access")?;
            return Ok(());
        }
    }
    tx.execute_batch("RELEASE graph_access")?;
    state["bindings"] = bound.clone();
    if delivery {
        if node.get("package").is_some() {
            package(tx, bound, &node["package"], &Value::Null)?;
        }
        let mut files = json!({});
        for (name, item) in bound.as_object().unwrap() {
            let rev = get(tx, "revision", field(item, "revision")?)?;
            for (file, entry) in rev.as_object().context("Invalid file set")? {
                let path = format!("{}/{}", artifacts::safe(name)?, artifacts::safe(file)?);
                ensure!(
                    files.get(&path).is_none(),
                    "Duplicate delivery path: {path}"
                );
                files[path] = entry.clone();
            }
        }
        for path in files.as_object().unwrap().keys() {
            for (slash, _) in path.match_indices('/') {
                ensure!(
                    files.get(&path[..slash]).is_none(),
                    "Delivery file/directory conflict: {path}"
                );
            }
        }
        let rev = revision(tx, &files)?;
        let mut record = json!({"id":attempt,"task":task,"node":node["id"],"authority":state["authority"],"title":node["title"],"bindings":bound,"package":node["package"],"revision":rev,"outputs":files.as_object().unwrap().keys().collect::<Vec<_>>(),"workspace":t["workspace"]});
        if let Some(receipt) = release {
            record["release_receipt"] = receipt["id"].clone();
            state["release_receipt"] = receipt["id"].clone();
        }
        crate::provenance::flow::record(
            tx,
            task,
            crate::provenance::flow::Phase::Published,
            &attempt,
            t["workspace"].as_str().unwrap_or(task),
            bound,
        )?;
        crate::provenance::publication::publish(tx, task, node, &record)?;
        put(tx, "graph_delivery", &attempt, &record)?;
        state["delivery"] = json!(attempt);
        AttemptStatus::Done.write(state);
    } else {
        AttemptStatus::Waiting.write(state);
    }
    // Commit permission consumption with its result, even across a process exit.
    put(tx, "graph_ready", &attempt, state)?;
    Ok(())
}

/// A person published this exact revision from the confirmation panel that
/// this delivery waits on. Consume that approval once instead of asking again.
fn confirmed_publication(
    tx: &rusqlite::Transaction,
    task: &str,
    node: &Value,
    state: &Value,
    name: &str,
    item: &Value,
    dest: &str,
) -> Result<bool> {
    let Some(revision) = item["revision"].as_str() else {
        return Ok(false);
    };
    let key = canonical(&json!([task, revision]));
    let Some(mut approval) = find(tx, "publication_approval", &key)? else {
        return Ok(false);
    };
    if approval["state"] != "approved"
        || approval["authority"] != state["authority"]
        || !approval["deliveries"]
            .as_array()
            .is_some_and(|d| d.contains(&node["id"]))
    {
        return Ok(false);
    }
    approval["state"] = json!("used");
    approval["attempt"] = state["id"].clone();
    put(tx, "publication_approval", &key, &approval)?;
    put(
        tx,
        "effect",
        &crate::store::uid(),
        &json!({"task":task,"operation":"publish","scope":[super::binding_origin(item),name,dest],
                "details":[state["id"],revision],"revisions":permission::stamp(tx, task)?,
                "authority":"confirmation","review":approval["review_id"]}),
    )?;
    Ok(true)
}
