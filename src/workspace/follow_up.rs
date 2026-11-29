//! A request for more evidence refers to a specific earlier hand-in.
use crate::{provenance, store::get};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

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

pub(crate) fn check(
    db: &Connection,
    task: &str,
    node: &Value,
    bound: Option<&Value>,
) -> Result<()> {
    if let Some(id) = node.get("review_grant") {
        let grant = active_grant(db, task, id)?;
        let terms = &grant["rights"][0];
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
mod tests {
    use super::*;
    use serde_json::json;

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
