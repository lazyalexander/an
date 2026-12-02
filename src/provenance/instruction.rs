//! Private instruction selections stay outside graph events and wake payloads.
use super::{
    access::{Actor, Right},
    BlockRef,
};
use crate::store::{canonical, find, put};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    blocks: Vec<BlockRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recipient: Option<Recipient>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Recipient {
    grant: String,
    artifact: super::domain::ArtifactId,
    version: super::domain::VersionId,
}

fn key(task: &str, cursor: u64) -> String {
    canonical(&json!([task, cursor]))
}

pub(crate) fn capture(
    db: &Connection,
    task: &str,
    seen: u64,
    cursor: u64,
    value: &Value,
    recipient: Option<&str>,
) -> Result<()> {
    let actor = Actor::authenticate(db, task)?;
    actor.controller()?;
    let mut selection: Selection = serde_json::from_value(value.clone())?;
    ensure!(
        selection.recipient.is_none(),
        "Recipient must be supplied separately"
    );
    ensure!(
        !selection.blocks.is_empty() || recipient.is_some(),
        "Expected selected blocks"
    );
    if let Some(id) = recipient {
        let grant = super::access::record::GrantRecord::load(db, id)?;
        super::access::validate_active(db, task, &grant)?;
        ensure!(grant.task == task, "Recipient outside instruction task");
        let versions: Vec<_> = grant
            .rights()?
            .into_iter()
            .filter_map(|right| match right {
                Right::ReceiveNotice { artifact, version } => Some((artifact, version)),
                _ => None,
            })
            .collect();
        ensure!(versions.len() == 1, "Expected one recipient version");
        let (artifact, version) = versions.into_iter().next().unwrap();
        actor.require(
            db,
            Right::Read {
                artifact: artifact.clone(),
                version,
            },
        )?;
        let registered: u64 = db.query_row(
            "SELECT registered_cursor FROM pv_version WHERE artifact=? AND version=? AND task=?",
            rusqlite::params![artifact.0, version.0, task],
            |r| r.get(0),
        )?;
        ensure!(
            registered <= seen,
            "Recipient version unavailable at seen position"
        );
        selection.recipient = Some(Recipient {
            grant: id.into(),
            artifact,
            version,
        });
    }
    let mut unique = std::collections::BTreeSet::new();
    for block in &selection.blocks {
        ensure!(unique.insert(block), "Duplicate selected block");
        actor.require(
            db,
            Right::Read {
                artifact: block.artifact.clone(),
                version: block.version,
            },
        )?;
        let registration =
            super::block_registration(db, task, block)?.context("Selected block unavailable")?;
        ensure!(
            registration.cursor <= seen,
            "Selected block unavailable at seen position"
        );
    }
    put(
        db,
        "instruction_selection",
        &key(task, cursor),
        &json!(selection),
    )
}

pub(super) fn visible(db: &Connection, actor: &Actor, cursor: u64) -> Result<Option<Value>> {
    let Some(graph) = find(db, "graph", &actor.task)? else {
        return Ok(None);
    };
    let authority = actor.graph_authority(db)?;
    let events = graph["events"].as_array().map_or(&[][..], Vec::as_slice);
    let Some(row) = events
        .iter()
        .find(|row| row["cursor"] == cursor && row["kind"] == "instruction")
    else {
        return Ok(None);
    };
    let snapshot =
        crate::graph::ProducerSnapshot::new(db, &actor.task, &graph, events, &authority)?;
    match crate::graph::historical_event(&snapshot, row)? {
        Some(event) => event.instruction_data(),
        None => Ok(None),
    }
}

pub(super) fn read(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Lookup {
        cursor: u64,
    }
    let Lookup { cursor } = serde_json::from_value(args.clone())?;
    actor.require(db, Right::ReadInstruction { cursor })?;
    let selection: Option<Selection> =
        find(db, "instruction_selection", &key(&actor.task, cursor))?
            .map(serde_json::from_value)
            .transpose()?;
    for block in selection.iter().flat_map(|selection| &selection.blocks) {
        actor.require(
            db,
            Right::Read {
                artifact: block.artifact.clone(),
                version: block.version,
            },
        )?;
    }
    if let Some(recipient) = selection.as_ref().and_then(|s| s.recipient.as_ref()) {
        actor.require(
            db,
            Right::Read {
                artifact: recipient.artifact.clone(),
                version: recipient.version,
            },
        )?;
    }
    // The explicit instruction right permits the words as well as the selected references.
    let instruction = visible(db, actor, cursor)?.context("Instruction unavailable")?;
    Ok(json!({"cursor":cursor,"instruction":instruction,"selection":selection}))
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;

    #[test]
    fn instruction_selection_is_task_local_and_rechecks_material_access() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id));
            CREATE TABLE pv_artifact(id,owner);
            CREATE TABLE pv_published(artifact,version,workspace);
            INSERT INTO pv_artifact VALUES('doc','t');",
        )?;
        let block = json!({"artifact":"doc","version":3,"block":"p7"});
        put(
            &db,
            "instruction_selection",
            &key("t", 4),
            &json!({"blocks":[block]}),
        )?;
        let actor = super::super::access::test_controller("t");
        put(&db, "task", "t", &json!({}))?;
        put(&db, "turn", "t", &json!("epoch"))?;
        let authority = actor.graph_authority(&db)?;
        put(
            &db,
            "graph",
            "t",
            &json!({"events":[{
                "cursor":4,"actor":"user","kind":"instruction","data":{"authority":authority,"text":"revise","context":{"seen_cursor":3}}
            }]}),
        )?;
        let value = read(&db, &actor, &json!({"cursor":4}))?;
        assert_eq!(value["selection"]["blocks"][0], block);
        assert!(read(
            &db,
            &super::super::access::test_controller("other"),
            &json!({"cursor":4})
        )
        .is_err());
        let mut ungranted = super::super::access::test_controller("t");
        ungranted.grant = Some("ungranted".into());
        assert!(read(&db, &ungranted, &json!({"cursor":4})).is_err());
        db.execute("UPDATE pv_artifact SET owner='other'", [])?;
        assert!(read(&db, &actor, &json!({"cursor":4})).is_err());
        Ok(())
    }
}
