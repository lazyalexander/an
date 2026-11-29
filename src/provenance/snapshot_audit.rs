//! Controller inspection of prepared snapshot responses, without response bodies.
use super::{
    access::{Actor, Right},
    domain::BlockRef,
};
use anyhow::Result;
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    snapshot: String,
}

pub(super) fn inspect(db: &Connection, actor: &Actor, args: &Value) -> Result<Value> {
    actor.controller()?;
    let Lookup { snapshot } = serde_json::from_value(args.clone())?;
    actor.require(
        db,
        Right::InspectSnapshot {
            snapshot: snapshot.clone(),
        },
    )?;
    let mut query = db.prepare(
        "SELECT id,body FROM objects WHERE kind='snapshot_read'
         AND json_extract(body,'$.snapshot')=?
         ORDER BY coalesce(json_extract(body,'$.recorded_at'),json_extract(body,'$.provided_at')),id"
    )?;
    let records = query.query_map(params![snapshot], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut receipts = Vec::new();
    for row in records {
        let (id, body) = row?;
        receipts.push(project(&id, serde_json::from_str(&body)?)?);
    }
    Ok(json!({"snapshot":snapshot,"receipts":receipts}))
}

fn project(id: &str, record: Value) -> Result<Value> {
    let mut receipt = json!({
        "id":id,"actor":record["actor"],"grant":record["grant"],"task":record["task"],
        "snapshot":record["snapshot"],"status":"legacy_unknown",
        "operation":null,"representation":null,"returned_blocks":null,
        "recorded_at":record.get("recorded_at").unwrap_or(&record["provided_at"])
    });
    if record["schema_version"] == 2 {
        // Validate the stored references before exposing the versioned projection.
        let blocks: Vec<BlockRef> = serde_json::from_value(record["returned_blocks"].clone())?;
        receipt["schema_version"] = json!(2);
        receipt["status"] = record["status"].clone();
        receipt["operation"] = record["operation"].clone();
        receipt["representation"] = record["representation"].clone();
        receipt["returned_blocks"] = json!(blocks);
    }
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::put;

    #[test]
    fn legacy_projection_keeps_missing_facts_unknown() -> Result<()> {
        let projected = project(
            "r",
            json!({"provided_at":1,"text":"private","token":"private"}),
        )?;
        assert_eq!(projected["status"], "legacy_unknown");
        assert!(projected["returned_blocks"].is_null());
        assert_eq!(projected["recorded_at"], 1);
        assert!(projected.get("text").is_none());
        assert!(projected.get("token").is_none());
        Ok(())
    }

    #[test]
    fn inspection_is_bound_to_the_controller_task() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        put(&db, "execution_snapshot", "s", &json!({"task":"t"}))?;
        put(
            &db,
            "snapshot_read",
            "own",
            &json!({"task":"t","snapshot":"s","provided_at":1}),
        )?;
        put(
            &db,
            "snapshot_read",
            "other",
            &json!({"task":"other","snapshot":"s","provided_at":2}),
        )?;
        let mut actor = super::super::access::test_controller("t");
        let result = inspect(&db, &actor, &json!({"snapshot":"s"}))?;
        assert_eq!(result["receipts"].as_array().unwrap().len(), 2);
        assert_eq!(result["receipts"][1]["task"], "other");
        assert_eq!(result["receipts"][0]["id"], "own");
        actor.grant = Some("child".into());
        assert!(inspect(&db, &actor, &json!({"snapshot":"s"})).is_err());
        let other = super::super::access::test_controller("other");
        assert!(inspect(&db, &other, &json!({"snapshot":"s"})).is_err());
        Ok(())
    }
}
