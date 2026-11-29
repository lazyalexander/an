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
    authorized_view(db, actor, snapshot)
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
    Ok(json!({"blocks":hits}))
}

pub(super) fn sources(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let view = read(db, actor, args)?;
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
    if let Some(grant) = &actor.grant {
        put(
            db,
            "snapshot_read",
            &crate::store::uid(),
            &json!({
                "actor":actor.id,"grant":grant,"task":actor.task,"snapshot":snapshot,
                "provided_at":crate::store::unix_seconds()?
            }),
        )?;
    }
    Ok(view)
}

pub(super) fn delegate(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    let Lookup { snapshot } = serde_json::from_value(args.clone())?;
    let parent_id = actor
        .grant
        .as_ref()
        .context("Snapshot delegation required")?;
    let parent = get(db, "provenance_grant", parent_id)?;
    ensure!(
        parent["delegate_snapshot"] == true,
        "Snapshot delegation required"
    );
    actor.require(db, Right::InspectSnapshot { snapshot })?;
    let id = crate::store::uid();
    let token = crate::store::uid();
    let child = json!({"id":id,"issuer":actor.id,"snapshot_parent":parent_id,
        "task":actor.task,"target":actor.task,"epoch":parent["epoch"],
        "source_scope":parent["source_scope"],"target_scope":parent["target_scope"],
        "rights":parent["rights"],"active":true});
    put(db, "provenance_grant", &id, &child)?;
    put(db, "provenance_key", &hash(token.as_bytes()), &json!(id))?;
    Ok(json!({"grant":id,"token":token}))
}
