use rusqlite::Connection;
use serde_json::Value;

fn save_checkpoint(db: &mut Connection, task: &str, graph: &Value) -> anyhow::Result<()> {
    let tx = db.transaction()?;
    crate::store::put(&tx, "graph", task, graph)?;
    tx.commit()?;
    Ok(())
}
