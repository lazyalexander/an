//! A request for more evidence refers to a specific earlier hand-in.
use crate::{provenance, store::get};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

/// Called under the input transaction or immediately before committing provision intent.
pub(crate) fn approval_available(db: &Connection, approval: &str, attempt: &str) -> Result<bool> {
    if let Some(owner) = crate::store::find(db, "review_invocation", approval)? {
        return Ok(owner == attempt);
    }
    // Older registries recorded provision intent on the run alone.
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM objects WHERE kind='run' AND id<>?
        AND json_extract(body,'$.review_provision.approval')=?)",
        params![attempt, approval],
        |r| r.get::<_, bool>(0),
    )?)
}

pub(crate) fn active_grant(db: &Connection, task: &str, reference: &Value) -> Result<Value> {
    let grant = get(
        db,
        "provenance_grant",
        reference.as_str().context("Expected review grant ID")?,
    )?;
    ensure!(
        grant.get("review_parent").is_none()
            && grant["task"] == task
            && grant["rights"][0]["right"] == "provide_review",
        "Invalid review grant"
    );
    provenance::require_active_grant(db, task, &grant)?;
    Ok(grant)
}

/// The immutable run records every port actually supplied to the guest.
pub(crate) fn check_provision(grant: &Value, inputs: &Value) -> Result<()> {
    let terms = grant["rights"][0]["review_blocks"]
        .as_object()
        .context("Missing review terms")?;
    let actual = inputs.as_object().context("Missing provision inputs")?;
    ensure!(
        terms.len() == actual.len()
            && terms.iter().all(|(port, blocks)| actual
                .get(port)
                .is_some_and(|input| input["revision"].is_string() && input["blocks"] == *blocks)),
        "Provided materials outside review grant"
    );
    Ok(())
}

/// Returns the evidence that must accompany a destination-specific confirmation.
pub(crate) fn disclosure(db: &Connection, run: &Value, exporting: bool) -> Result<Option<Value>> {
    let mut pending = vec![run.clone()];
    let mut visited = std::collections::BTreeSet::new();
    let mut evidence = std::collections::BTreeMap::new();
    while let Some(producer) = pending.pop() {
        if let Some(proof) = direct_disclosure(db, &producer, exporting)? {
            evidence.insert(
                producer["id"]
                    .as_str()
                    .context("Missing review attempt")?
                    .to_owned(),
                proof,
            );
        }
        for input in producer["bound_inputs"]
            .as_object()
            .into_iter()
            .flat_map(|ports| ports.values())
        {
            if let Some(id) = input["run"].as_str() {
                if visited.insert(id.to_owned()) {
                    if let Some(parent) = crate::store::find(db, "run", id)? {
                        pending.push(parent);
                    } else {
                        // A surface response has an attempt ID but no producer run.
                        ensure!(
                            producer["graph_bindings"]
                                .as_object()
                                .is_some_and(|bindings| bindings
                                    .values()
                                    .any(|b| b["attempt"] == id
                                        && b["run"].is_null()
                                        && b["revision"] == input["revision"])),
                            "Review source run unavailable"
                        );
                    }
                }
            }
        }
    }
    Ok(match evidence.len() {
        0 => None,
        1 => evidence.into_values().next(),
        _ => Some(serde_json::json!({"sources":evidence.into_values().collect::<Vec<_>>()})),
    })
}

fn direct_disclosure(db: &Connection, run: &Value, exporting: bool) -> Result<Option<Value>> {
    let Some(parent) = run.get("review_grant") else {
        return Ok(None);
    };
    let grant = active_grant(
        db,
        run["task"].as_str().context("Missing producer task")?,
        parent,
    )?;
    let receipt = &run["review_provision"];
    ensure!(
        receipt["status"] == "provided"
            && receipt["grant"] == *parent
            && receipt["attempt"] == run["id"],
        "Review provision unknown"
    );
    check_provision(&grant, &receipt["inputs"])?;
    let right = &grant["rights"][0];
    let allowed = right
        .get("return_blocks")
        .unwrap_or(&right["review_blocks"]);
    let covered = receipt["inputs"]
        .as_object()
        .unwrap()
        .iter()
        .all(|(port, input)| {
            input["blocks"].as_array().is_some_and(|blocks| {
                blocks.iter().all(|block| {
                    allowed[port]
                        .as_array()
                        .is_some_and(|scope| scope.contains(block))
                })
            })
        });
    Ok((exporting || !covered).then(|| serde_json::json!({"reason":if exporting {"review export requires destination approval"} else {"provided sources exceed return scope"},"grant":parent,"attempt":run["id"],"inputs":receipt["inputs"]})))
}

pub(crate) fn return_approval(
    db: &Connection,
    task: &str,
    material: &Value,
    source: Option<&provenance::BlockRef>,
) -> Result<Option<String>> {
    let Some(attempt) = material["attempt"].as_str() else {
        return Ok(None);
    };
    let Some(run) = crate::store::find(db, "run", attempt)? else {
        return Ok(None);
    };
    let Some(parent) = run.get("review_grant") else {
        return Ok(None);
    };
    let grant = get(
        db,
        "provenance_grant",
        parent.as_str().context("Missing review grant ID")?,
    )?;
    if run["review_provision"]["approval"] != grant["review_approval"]
        || grant["review_approval"].is_null()
        || provenance::require_active_grant(db, task, &grant).is_err()
    {
        return Ok(None);
    }
    let terms = &grant["rights"][0]["preapprove"];
    if terms.is_null()
        || terms["port"] != material["port"]
        || terms["argv"] != run["argv"]
        || terms["spool"] != run["spool"]
        || source.is_some_and(|s| serde_json::json!(s) != terms["source"])
        || disclosure(db, &run, false)?.is_some()
    {
        return Ok(None);
    }
    if let Some(block) = source {
        let report: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pv_artifact WHERE id=? AND kind='report')",
            [&block.artifact.0],
            |row| row.get(0),
        )?;
        if !report {
            return Ok(None);
        }
    }
    Ok(grant["review_approval"].as_str().map(str::to_owned))
}

pub(crate) fn check(
    db: &Connection,
    task: &str,
    node: &Value,
    bound: Option<&Value>,
) -> Result<()> {
    if let Some(id) = node.get("review_grant") {
        let grant = active_grant(db, task, id)?;
        let terms = &grant["rights"][0];
        if let Some(contract) = terms.get("preapprove") {
            ensure!(
                contract["spool"] == node["spool"]
                    && contract["argv"] == node["argv"]
                    && node["outputs"] == serde_json::json!([contract["port"]]),
                "Outside approved review invocation"
            );
        }
        ensure!(
            terms["node"] == node["id"]
                && terms["follow_up"] == node["follow_up"]
                && terms["review_blocks"] == node["review_blocks"],
            "Outside review grant"
        );
    }
    let Some(reference) = node.get("follow_up") else {
        ensure!(
            node.get("review_blocks").is_none(),
            "Block selection requires a follow-up"
        );
        return Ok(());
    };
    let receipt = reference
        .as_str()
        .context("Expected previous review receipt")?;
    ensure!(node["kind"] == "run", "Follow-up requires a run");
    let record = get(db, "task", task)?;
    let source: String = db
        .query_row(
            "SELECT json_extract(metadata,'$.source') FROM pv_inbox
         WHERE workspace=? AND receipt=? AND json_extract(metadata,'$.task')=?",
            params![record["workspace"].as_str(), receipt, task],
            |row| row.get(0),
        )
        .optional()?
        .context("Follow-up receipt outside task")?;
    let source = serde_json::from_str(&source)?;
    let material = provenance::registered_material(db, task, &source)?;
    let original = get(
        db,
        "run",
        material["attempt"]
            .as_str()
            .context("Expected run-backed report")?,
    )?;
    let spool = node["spool"].as_str().context("Expected follow-up spool")?;
    ensure!(
        original["task"] == task
            && original["spool"] == spool
            && original["work"].is_string()
            && record["work"][spool] == original["work"]
            && original["editable"] == false,
        "Follow-up requires original read-only spool and work revision"
    );
    if let Some(selection) = node.get("review_blocks") {
        let ports: std::collections::BTreeMap<String, Vec<provenance::BlockRef>> =
            serde_json::from_value(selection.clone())?;
        let inputs = node["inputs"]
            .as_object()
            .context("Expected original input ports")?;
        ensure!(
            !ports.is_empty()
                && ports.len() == inputs.len()
                && ports
                    .iter()
                    .all(|(port, blocks)| inputs.contains_key(port) && !blocks.is_empty()),
            "Select blocks for every input port"
        );
        ensure!(
            get(
                db,
                "revision",
                original["work"].as_str().context("Missing work revision")?
            )? == serde_json::json!({}),
            "Narrow review requires an empty work revision"
        );
    }
    if let Some(bound) = bound {
        ensure!(
            bound.is_object() && material["bindings"] == *bound,
            "Follow-up inputs differ from original attempt"
        );
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provision_approval_belongs_to_one_attempt_in_new_and_legacy_registries() -> Result<()> {
        use crate::store::put;
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        assert!(approval_available(&db, "once", "first")?);
        put(
            &db,
            "run",
            "first",
            &json!({"review_provision":{"status":"unknown","approval":"once"}}),
        )?;
        assert!(approval_available(&db, "once", "first")?);
        assert!(!approval_available(&db, "once", "replacement")?);
        put(&db, "review_invocation", "once", &json!("first"))?;
        db.execute("DELETE FROM objects WHERE kind='run'", [])?;
        assert!(approval_available(&db, "once", "first")?);
        assert!(!approval_available(&db, "once", "replacement")?);
        Ok(())
    }

    #[test]
    fn child_authentication_observes_committed_parent_revocation() -> Result<()> {
        use crate::store::put;
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        put(&db, "task", "task", &json!({}))?;
        put(&db, "turn", "task", &json!("turn"))?;
        let scope = crate::permission::delegation_scope(&db, "task")?;
        let mut parent = json!({"task":"task","target":"task","epoch":"turn","active":true,
            "target_scope":scope,"source_scope":scope,"rights":[{"right":"provide_review"}]});
        put(&db, "provenance_grant", "parent", &parent)?;
        let mut child = parent.clone();
        child["rights"] = json!([]);
        child["review_parent"] = json!("parent");
        provenance::require_active_grant(&db, "task", &child)?;
        parent["active"] = json!(false);
        let tx = db.transaction()?;
        put(&tx, "provenance_grant", "parent", &parent)?;
        tx.rollback()?;
        provenance::require_active_grant(&db, "task", &child)?;
        put(&db, "provenance_grant", "parent", &parent)?;
        assert!(provenance::require_active_grant(&db, "task", &child).is_err());
        assert!(active_grant(&db, "task", &json!("parent")).is_err());
        Ok(())
    }

    #[test]
    fn provision_requires_all_and_only_authorized_ports_and_blocks() {
        let block = json!({"artifact":"minutes","version":1,"block":"one"});
        let grant = json!({"rights":[{"review_blocks":{"minutes":[block]}}]});
        let binding = json!({"revision":"frozen","blocks":[block]});
        assert!(check_provision(&grant, &json!({"minutes":binding})).is_ok());
        for inputs in [
            json!({}),
            json!({"minutes":binding,"extra":binding}),
            json!({"minutes":{"revision":"frozen","blocks":[]}}),
            json!({"minutes":{"blocks":[block]}}),
        ] {
            assert!(check_provision(&grant, &inputs).is_err());
        }
    }
}
