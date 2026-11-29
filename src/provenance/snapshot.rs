//! A frozen projection of one graph position and one selected text block.
use super::{
    access::{Actor, Right},
    domain::BlockRef,
};
use crate::{
    permission,
    store::{canonical, find, get, hash, put},
};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    cursor: u64,
    node: String,
    source: BlockRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    snapshot: String,
}

pub(super) fn create(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    actor.controller()?;
    let Selection {
        cursor,
        node,
        source,
    } = serde_json::from_value(args.clone())?;
    let workspace = get(db, "task", &actor.task)?["workspace"].clone();
    ensure!(
        workspace.is_string(),
        "Execution snapshot requires a workspace"
    );
    let revision: u64 = db
        .query_row(
            "SELECT revision FROM pv_point WHERE task=? AND cursor=?",
            params![actor.task, cursor],
            |r| r.get(0),
        )
        .optional()?
        .context("Unknown graph position")?;
    let (attempt, status): (String, String) = db
        .query_row(
            "SELECT json_extract(body,'$.activity.id'),json_extract(body,'$.activity.status')
         FROM pv_node_history WHERE task=? AND node=? AND cursor<=? ORDER BY cursor DESC LIMIT 1",
            params![actor.task, node, cursor],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .context("Node unavailable at graph position")?;
    let text: String = db
        .query_row(
            "SELECT b.text FROM pv_frozen_text b JOIN pv_version v USING(artifact,version)
         WHERE v.task=? AND v.registered_cursor<=? AND artifact=? AND version=? AND block=?",
            params![
                actor.task,
                cursor,
                source.artifact.0,
                source.version.0,
                source.block
            ],
            |r| r.get(0),
        )
        .optional()?
        .context("Block unavailable at graph position")?;
    let view = json!({"workspace":workspace,"task":actor.task,"cursor":cursor,"revision":revision,
        "node":node,"attempt":attempt,"status":status,"source":source,"text":text});
    let id = hash(canonical(&view).as_bytes());
    if find(db, "execution_snapshot", &id)?.is_none() {
        put(db, "execution_snapshot", &id, &view)?;
    }
    Ok(json!({"snapshot":id}))
}

pub(super) fn authorize(
    db: &Connection,
    actor: &Actor,
    id: &str,
    target: &str,
    delegable: bool,
    request: Option<&str>,
) -> Result<Option<Value>> {
    let view = get(db, "execution_snapshot", id)?;
    let route = json!(["inspect_block", view["source"], target]);
    permission::gate(
        db,
        &actor.task,
        "inspect_block",
        if delegable {
            json!([id, target, "delegate_snapshot"])
        } else {
            json!([id, target])
        },
        json!([view["node"], view["cursor"]]),
        request,
        Some(route),
    )
}

pub(super) fn read(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let Lookup { snapshot } = serde_json::from_value(args.clone())?;
    let view = authorized_view(db, actor, snapshot)?;
    record_response(
        db,
        actor,
        &args["snapshot"],
        "read",
        "text",
        json!([view["source"]]),
    )?;
    Ok(view)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    snapshot: String,
    query: String,
}

pub(super) fn search(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let Search { snapshot, query } = serde_json::from_value(args.clone())?;
    ensure!(!query.is_empty(), "Expected nonempty search text");
    let view = authorized_view(db, actor, snapshot)?;
    let text = view["text"].as_str().context("Invalid snapshot text")?;
    let hits: Vec<_> = text
        .contains(&query)
        .then_some(&view["source"])
        .into_iter()
        .collect();
    let result = json!({"blocks":hits});
    record_response(
        db,
        actor,
        &args["snapshot"],
        "search",
        "references",
        result["blocks"].clone(),
    )?;
    Ok(result)
}

pub(super) fn sources(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let Lookup { snapshot } = serde_json::from_value(args.clone())?;
    let view = authorized_view(db, actor, snapshot)?;
    record_response(
        db,
        actor,
        &args["snapshot"],
        "sources",
        "references",
        json!([view["source"]]),
    )?;
    // A single-block projection contains the root and no frozen edges.
    Ok(json!({"blocks":[view["source"]],"edges":[]}))
}

fn authorized_view(db: &Connection, actor: &Actor, snapshot: String) -> Result<Value> {
    actor.require(
        db,
        Right::InspectSnapshot {
            snapshot: snapshot.clone(),
        },
    )?;
    let view = get(db, "execution_snapshot", &snapshot)?;
    Ok(view)
}

fn record_response(
    db: &Connection,
    actor: &Actor,
    snapshot: &Value,
    operation: &str,
    representation: &str,
    blocks: Value,
) -> Result<()> {
    if let Some(grant) = &actor.grant {
        put(
            db,
            "snapshot_read",
            &crate::store::uid(),
            &json!({
                "schema_version":2, "status":"response_prepared",
                "actor":actor.id,"grant":grant,"task":actor.task,"snapshot":snapshot,
                "operation":operation,"representation":representation,"returned_blocks":blocks,
                "recorded_at":crate::store::unix_seconds()?
            }),
        )?;
    }
    Ok(())
}

pub(super) fn delegate(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let Lookup { snapshot } = serde_json::from_value(args.clone())?;
    let parent_id = actor
        .grant
        .as_ref()
        .context("Snapshot delegation required")?;
    let parent = super::access::record::GrantRecord::load(db, parent_id)?;
    ensure!(
        parent.delegate_snapshot == Some(true),
        "Snapshot delegation required"
    );
    actor.require(db, Right::InspectSnapshot { snapshot })?;
    let id = crate::store::uid();
    let token = crate::store::uid();
    let child = json!({"id":id,"issuer":actor.id,"snapshot_parent":parent_id,
        "task":actor.task,"target":actor.task,"epoch":parent.epoch,
        "source_scope":parent.source_scope,"target_scope":parent.target_scope,
        "rights":parent.rights,"active":true});
    super::access::record::GrantRecord::parse(&child)?.save(db, &id)?;
    put(db, "provenance_key", &hash(token.as_bytes()), &json!(id))?;
    Ok(json!({"grant":id,"token":token}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_audit_is_transactional_and_keeps_legacy_records() -> Result<()> {
        let mut db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let legacy = json!({"snapshot":"old","provided_at":1});
        put(&db, "snapshot_read", "legacy", &legacy)?;
        let mut actor = super::super::access::test_controller("t");
        actor.grant = Some("reader".into());
        let tx = db.transaction()?;
        record_response(&tx, &actor, &json!("s"), "search", "references", json!([]))?;
        tx.rollback()?;
        let count: i64 = db.query_row(
            "SELECT count(*) FROM objects WHERE kind='snapshot_read'",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(count, 1);
        assert_eq!(get(&db, "snapshot_read", "legacy")?, legacy);
        Ok(())
    }
}
