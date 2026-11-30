//! Private instruction selections stay outside graph events and wake payloads.
use super::{
    access::{Actor, Right},
    BlockRef,
};
use crate::store::{canonical, get, put};
use anyhow::{ensure, Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    blocks: Vec<BlockRef>,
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
) -> Result<()> {
    let actor = Actor::authenticate(db, task)?;
    actor.controller()?;
    let selection: Selection = serde_json::from_value(value.clone())?;
    ensure!(!selection.blocks.is_empty(), "Expected selected blocks");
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

pub(super) fn exists(db: &Connection, task: &str, cursor: u64) -> Result<bool> {
    Ok(crate::store::find(db, "instruction_selection", &key(task, cursor))?.is_some())
}

pub(super) fn read(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Lookup {
        cursor: u64,
    }
    let Lookup { cursor } = serde_json::from_value(args.clone())?;
    actor.require(db, Right::ReadInstruction { cursor })?;
    let selection: Selection =
        serde_json::from_value(get(db, "instruction_selection", &key(&actor.task, cursor))?)?;
    for block in &selection.blocks {
        actor.require(
            db,
            Right::Read {
                artifact: block.artifact.clone(),
                version: block.version,
            },
        )?;
    }
    // The explicit instruction right permits the words as well as the selected references.
    let graph = get(db, "graph", &actor.task)?;
    let event = graph["events"]
        .as_array()
        .context("Missing events")?
        .iter()
        .find(|e| e["cursor"] == cursor && e["kind"] == "instruction")
        .context("Instruction unavailable")?;
    Ok(json!({"cursor":cursor,"instruction":event["data"],"selection":selection}))
}

#[cfg(test)]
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
        put(
            &db,
            "graph",
            "t",
            &json!({"events":[{
                "cursor":4,"kind":"instruction","data":{"text":"revise","context":{"seen_cursor":3}}
            }]}),
        )?;
        let actor = super::super::access::test_controller("t");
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
