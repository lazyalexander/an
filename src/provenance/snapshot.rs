//! A frozen graph position with an explicitly selected, immutable material set.
mod materials;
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
    source: Option<BlockRef>,
    sources: Option<Vec<BlockRef>>,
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
        sources,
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
    let legacy = source.is_some();
    let selected = match (source, sources) {
        (Some(source), None) => vec![source],
        (None, Some(sources)) => sources,
        _ => anyhow::bail!("Expected exactly one of source or sources"),
    };
    let (materials, edges) = materials::freeze(db, &actor.task, cursor, selected)?;
    let mut view = json!({"workspace":workspace,"task":actor.task,"cursor":cursor,"revision":revision,
        "node":node,"attempt":attempt,"status":status});
    if legacy {
        view["source"] = json!(materials[0].source);
        view["text"] = json!(materials[0].text);
    } else {
        view["schema_version"] = json!(2);
        view["materials"] = json!(materials);
        view["edges"] = json!(edges);
    }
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
    let routes: Vec<_> = materials::references(&view)?
        .into_iter()
        .map(|source| json!(["inspect_block", source, target]))
        .collect();
    permission::gate_flows(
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
        &routes,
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
        json!(materials::references(&view)?),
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
    let hits: Vec<_> = materials::read(&view)?
        .into_iter()
        .filter(|material| material.text.contains(&query))
        .map(|material| material.source)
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
        json!(materials::references(&view)?),
    )?;
    Ok(json!({"blocks":materials::references(&view)?,
        "edges":view.get("edges").cloned().unwrap_or_else(|| json!([]))}))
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
    delegate_snapshot(db, actor, snapshot)
}

fn delegate_snapshot(db: &Connection, actor: &Actor, snapshot: String) -> Result<Value> {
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

/// A container grant may name a snapshot only when it provides every selected block.
/// The port mapping remains part of the existing review authorization.
pub(super) fn check_review(
    db: &Connection,
    task: &str,
    snapshot: &str,
    ports: &std::collections::BTreeMap<String, Vec<BlockRef>>,
) -> Result<()> {
    let view = get(db, "execution_snapshot", snapshot)?;
    ensure!(view["task"] == task, "Snapshot outside review task");
    let expected: std::collections::BTreeSet<_> =
        materials::references(&view)?.into_iter().collect();
    let actual: std::collections::BTreeSet<_> = ports.values().flatten().cloned().collect();
    ensure!(actual == expected, "Review materials differ from snapshot");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;

    #[test]
    fn review_binding_requires_the_whole_snapshot_and_owning_task() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        let first: BlockRef =
            serde_json::from_value(json!({"artifact":"a","version":1,"block":"one"}))?;
        let second = BlockRef {
            block: "two".into(),
            ..first.clone()
        };
        put(
            &db,
            "execution_snapshot",
            "s",
            &json!({"task":"t","materials":[
            {"source":first,"text":"one"},{"source":second,"text":"two"}]}),
        )?;
        let mut ports = std::collections::BTreeMap::from([("doc".into(), vec![first])]);
        assert!(check_review(&db, "t", "s", &ports).is_err());
        ports.get_mut("doc").unwrap().push(second);
        check_review(&db, "t", "s", &ports)?;
        assert!(check_review(&db, "other", "s", &ports).is_err());
        ports.get_mut("doc").unwrap()[0].version.0 = 2;
        assert!(check_review(&db, "t", "s", &ports).is_err());
        Ok(())
    }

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
