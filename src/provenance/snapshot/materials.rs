//! Frozen material sets. References never expand into live provenance queries on read.
use crate::provenance::domain::{ArtifactId, BlockRef, VersionId};
use anyhow::{ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[derive(Deserialize, Serialize)]
pub(super) struct Material {
    pub source: BlockRef,
    pub text: String,
}

pub(super) fn freeze(
    db: &Connection,
    task: &str,
    cursor: u64,
    sources: Vec<BlockRef>,
) -> Result<(Vec<Material>, Vec<Value>)> {
    ensure!(!sources.is_empty(), "Expected nonempty snapshot materials");
    let selected: BTreeSet<_> = sources.iter().cloned().collect();
    ensure!(
        selected.len() == sources.len(),
        "Duplicate snapshot material"
    );
    let mut materials = Vec::new();
    let mut edges = Vec::new();
    let mut citations = db.prepare(
        "SELECT source,source_version,source_block,relation FROM pv_edge
         WHERE artifact=? AND version=? AND block=? ORDER BY source,source_version,source_block,relation",
    )?;
    for source in &selected {
        let text: String = db
            .query_row(
                "SELECT b.text FROM pv_frozen_text b JOIN pv_version v USING(artifact,version)
             WHERE v.task=? AND v.registered_cursor<=? AND artifact=? AND version=? AND block=?",
                params![
                    task,
                    cursor,
                    source.artifact.0,
                    source.version.0,
                    source.block
                ],
                |row| row.get(0),
            )
            .optional()?
            .context("Block unavailable at graph position")?;
        materials.push(Material {
            source: source.clone(),
            text,
        });
        let mut rows =
            citations.query(params![source.artifact.0, source.version.0, source.block])?;
        while let Some(row) = rows.next()? {
            let target = BlockRef {
                artifact: ArtifactId(row.get(0)?),
                version: VersionId(row.get(1)?),
                block: row.get(2)?,
            };
            if selected.contains(&target) {
                edges.push(
                    json!({"consumer":source,"source":target,"relation":row.get::<_,String>(3)?}),
                );
            }
        }
    }
    Ok((materials, edges))
}

/// Legacy single-block snapshots retain their original wire representation and ID.
pub(super) fn read(view: &Value) -> Result<Vec<Material>> {
    if let Some(materials) = view.get("materials") {
        Ok(serde_json::from_value(materials.clone())?)
    } else {
        Ok(vec![Material {
            source: serde_json::from_value(view["source"].clone())?,
            text: view["text"]
                .as_str()
                .context("Invalid snapshot text")?
                .to_owned(),
        }])
    }
}

pub(super) fn references(view: &Value) -> Result<Vec<BlockRef>> {
    Ok(read(view)?
        .into_iter()
        .map(|material| material.source)
        .collect())
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;

    fn block(id: &str) -> BlockRef {
        serde_json::from_value(json!({"artifact":"a","version":1,"block":id})).unwrap()
    }

    #[test]
    fn freezes_only_selected_materials_and_internal_edges() -> Result<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE pv_version(artifact,version,task,registered_cursor);
             CREATE TABLE pv_frozen_text(artifact,version,block,text);
             CREATE TABLE pv_edge(artifact,version,block,source,source_version,source_block,relation);
             INSERT INTO pv_version VALUES('a',1,'t',2);
             INSERT INTO pv_frozen_text VALUES('a',1,'one','first'),('a',1,'two','second'),('a',1,'hidden','secret');
             INSERT INTO pv_edge VALUES('a',1,'two','a',1,'one','quotes'),('a',1,'one','a',1,'hidden','based_on');",
        )?;
        let (materials, edges) = freeze(&db, "t", 2, vec![block("two"), block("one")])?;
        assert_eq!(
            materials
                .iter()
                .map(|m| m.text.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert_eq!(
            edges,
            vec![json!({"consumer":block("two"),"source":block("one"),"relation":"quotes"})]
        );
        assert!(freeze(&db, "t", 1, vec![block("one")]).is_err());
        assert!(freeze(&db, "other", 2, vec![block("one")]).is_err());
        assert!(freeze(&db, "t", 2, vec![]).is_err());
        assert!(freeze(&db, "t", 2, vec![block("one"), block("one")]).is_err());
        Ok(())
    }
}
