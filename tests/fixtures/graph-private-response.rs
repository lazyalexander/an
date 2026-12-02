use rusqlite::Connection;
use serde_json::{json, Value};

fn response(db: &Connection, task: &str) -> anyhow::Result<Value> {
    let checkpoint = crate::store::get(db, "graph", task)?;
    Ok(json!({"execution": checkpoint["activity"]}))
}
