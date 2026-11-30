//! Stored grant fields shared by authentication, issuance and revocation.
use super::Right;
use crate::store::{get, put};
use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
pub(in crate::provenance) struct GrantRecord {
    pub task: String,
    pub target: String,
    pub epoch: String,
    pub active: bool,
    pub source_scope: Value,
    pub target_scope: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_parent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegate_snapshot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mandate: Option<Value>,
    // Keep the stored representation for comparisons with historical records.
    // Authentication decodes this through rights() before granting any capability.
    pub rights: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl GrantRecord {
    pub fn parse(value: &Value) -> Result<Self> {
        serde_json::from_value(value.clone()).context("Invalid authorization record")
    }

    pub fn load(db: &Connection, id: &str) -> Result<Self> {
        Self::parse(&get(db, "provenance_grant", id)?)
    }

    pub fn save(&self, db: &Connection, id: &str) -> Result<()> {
        put(db, "provenance_grant", id, &serde_json::to_value(self)?)
    }

    pub fn rights(&self) -> Result<Vec<Right>> {
        Ok(serde_json::from_value(self.rights.clone())?)
    }
}

/// Fields the inbox needs to bind a hand-in to its provision and disclosure approval.
pub(crate) struct ReviewHandIn {
    pub parent: Value,
    pub disclosure: Option<Value>,
}

pub(crate) fn review_hand_in(db: &Connection, id: &str) -> Result<ReviewHandIn> {
    let record = get(db, "provenance_grant", id)?;
    Ok(ReviewHandIn {
        parent: record["review_parent"].clone(),
        disclosure: record.get("disclosure_request").cloned(),
    })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods, reason = "isolated test databases")]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn old_optional_fields_and_unknown_metadata_survive_revocation() -> Result<()> {
        let value = json!({"task":"t","target":"t","epoch":"e","active":true,
            "source_scope":{},"target_scope":{},"rights":[],
            "issuer":"controller:t","future_metadata":{"version":2}});
        let record = GrantRecord::parse(&value)?;
        assert!(record.rights()?.is_empty());
        let db = Connection::open_in_memory()?;
        db.execute_batch("CREATE TABLE objects(kind,id,body,PRIMARY KEY(kind,id))")?;
        record.save(&db, "old")?;
        let actor = super::super::test_controller("t");
        super::super::grant::revoke(&db, &actor, &json!({"grant":"old"}))?;
        let record = GrantRecord::load(&db, "old")?;
        assert_eq!(record.delegate_snapshot, None);
        assert!(!record.active);
        let saved = serde_json::to_value(record)?;
        assert_eq!(saved["future_metadata"], value["future_metadata"]);
        assert!(saved.get("snapshot_parent").is_none());
        assert_eq!(saved["active"], false);
        Ok(())
    }
}
