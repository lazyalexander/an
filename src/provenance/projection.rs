//! Materialize only the selected blocks of each original input binding.
use super::BlockRef;
use crate::store::{put, revision};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(crate) fn project(
    db: &mut Connection,
    task: &str,
    attempt: &str,
    bindings: &Value,
    selection: &Value,
) -> Result<Value> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let ports: BTreeMap<String, Vec<BlockRef>> = serde_json::from_value(selection.clone())?;
    let mut projected = json!({});
    for (port, blocks) in ports {
        let original = &bindings[&port];
        let mut files = json!({});
        for (index, block) in blocks.iter().enumerate() {
            let text:String=tx.query_row(
                "SELECT json_extract(b.body,'$.text') FROM pv_block b JOIN pv_version v USING(artifact,version)
                 WHERE artifact=? AND version=? AND block=? AND task=?
                 AND json_extract(v.material,'$.revision')=?
                 AND json_extract(v.material,'$.input') IS ?
                 AND json_extract(v.material,'$.attempt') IS ?
                 AND json_type(b.body,'$.bytes')='array'",
                params![block.artifact.0,block.version.0,block.block,task,original["revision"].as_str(),
                        original["source"].as_str(),original["run"].as_str().or(original["attempt"].as_str())],
                |r|r.get(0)).optional()?.context("Selected block outside original input")?;
            files[format!("{}.txt", index + 1)] = json!(STANDARD.encode(text));
        }
        ensure!(!blocks.is_empty(), "Empty review selection");
        projected[port] = json!({"revision":revision(&tx,&files)?,"blocks":blocks});
    }
    put(
        &tx,
        "review_input",
        attempt,
        &json!({"task":task,"bindings":projected}),
    )?;
    tx.commit()?;
    Ok(projected)
}
