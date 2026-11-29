//! A request for more evidence refers to a specific earlier hand-in.
use crate::{provenance, store::get};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

pub(crate) fn check(
    db: &Connection,
    task: &str,
    node: &Value,
    bound: Option<&Value>,
) -> Result<()> {
    let Some(reference) = node.get("follow_up") else {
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
    if let Some(bound) = bound {
        ensure!(
            bound.is_object() && material["bindings"] == *bound,
            "Follow-up inputs differ from original attempt"
        );
    }
    Ok(())
}
