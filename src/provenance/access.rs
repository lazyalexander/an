//! Capability lookup is repeated in the operation transaction, including on replay.
mod grant;
pub(super) mod record;
use super::domain::{ArtifactId, BlockRef, VersionId};
use crate::{
    permission,
    store::{find, get, hash},
};
use anyhow::{ensure, Context, Result};
pub(super) use grant::{grant, revoke};
use record::GrantRecord;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ReviewReturn {
    pub spool: String,
    pub argv: Vec<String>,
    pub port: String,
    pub source: BlockRef,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(tag = "right", rename_all = "snake_case", deny_unknown_fields)]
pub enum Right {
    ReadInstruction {
        cursor: u64,
    },
    Read {
        artifact: ArtifactId,
        version: VersionId,
    },
    // Explicit access to the complete registered file, including unindexed bytes.
    ReadMaterial {
        artifact: ArtifactId,
        version: VersionId,
    },
    Release {
        node: String,
        attempt: String,
    },
    ReceiveNotice {
        artifact: ArtifactId,
        version: VersionId,
    },
    Notify {
        artifact: ArtifactId,
        version: VersionId,
        recipient: String,
    },
    InspectSnapshot {
        snapshot: String,
    },
    ProvideReview {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preapprove: Option<ReviewReturn>,
        node: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        return_blocks: Option<std::collections::BTreeMap<String, Vec<BlockRef>>>,
        follow_up: String,
        review_blocks: std::collections::BTreeMap<String, Vec<BlockRef>>,
    },
    ReadInbox,
    ReviewInbox,
    SubmitReview {
        source: BlockRef,
    },
    Register {
        artifact: ArtifactId,
    },
    Revise {
        artifact: ArtifactId,
    },
    Decide {
        artifact: ArtifactId,
        version: VersionId,
    },
    RejectWithReport {
        artifact: ArtifactId,
        version: VersionId,
        report: BlockRef,
    },
    Evidence {
        snapshot: String,
    },
}

pub struct Actor {
    pub id: String,
    pub task: String,
    pub grant: Option<String>,
    rights: Vec<Right>,
}

pub fn scoped() -> bool {
    std::env::var_os("AN_PROVENANCE_TOKEN").is_some()
}

pub(crate) fn require_active_grant(db: &Connection, task: &str, record: &Value) -> Result<()> {
    validate_active(db, task, &GrantRecord::parse(record)?)
}

pub(super) fn validate_active(db: &Connection, task: &str, record: &GrantRecord) -> Result<()> {
    ensure!(
        record.active
            && record.target == task
            && permission::delegation_scope(db, task)? == record.target_scope
            && permission::delegation_scope(db, &record.task)? == record.source_scope,
        "Inactive delegation"
    );
    if let Some(parent_id) = &record.snapshot_parent {
        let parent = GrantRecord::load(db, parent_id)?;
        ensure!(
            parent.delegate_snapshot == Some(true)
                && parent.snapshot_parent.is_none()
                && parent.rights == record.rights,
            "Inactive delegation"
        );
        validate_active(db, task, &parent)?;
    }
    if let Some(parent) = &record.review_parent {
        crate::workspace::follow_up::active_grant(db, task, &serde_json::json!(parent))?;
    }
    if let Some(reference) = &record.mandate {
        crate::workspace::mandate::current(db, task, &serde_json::from_value(reference.clone())?)?;
    }
    Ok(())
}

pub(super) enum Credential {
    Controller,
    Delegated(Option<String>),
}

impl Credential {
    pub(super) fn current() -> Self {
        match std::env::var_os("AN_PROVENANCE_TOKEN") {
            Some(token) => Self::Delegated(token.to_str().map(|s| hash(s.as_bytes()))),
            None => Self::Controller,
        }
    }
}

impl Actor {
    pub(super) fn authenticate(db: &Connection, task: &str) -> Result<Self> {
        Self::from_credential(db, task, &Credential::current())
    }

    pub(super) fn from_credential(
        db: &Connection,
        task: &str,
        credential: &Credential,
    ) -> Result<Self> {
        if let Credential::Delegated(token) = credential {
            let digest = token.as_deref().context("Invalid delegation")?;
            let grant = find(db, "provenance_key", digest)?.context("Inactive delegation")?;
            let grant_id = grant.as_str().context("Invalid delegation")?;
            let record = GrantRecord::load(db, grant_id)?;
            validate_active(db, task, &record)?;
            let rights = record.rights()?;
            if let [Right::SubmitReview { source }] = rights.as_slice() {
                if let Some(attempt) =
                    super::block_registration(db, task, source)?.and_then(|entry| entry.attempt)
                {
                    if let Some(run) = find(db, "run", &attempt)? {
                        crate::workspace::follow_up::disclosure(db, &run, false)?;
                    }
                }
            }
            return Ok(Self {
                id: format!("agent:{grant_id}"),
                task: task.into(),
                grant: Some(grant_id.into()),
                rights,
            });
        }
        permission::controller(db, task)?;
        Ok(Self {
            id: permission::controller_identity(db, task)?,
            task: task.into(),
            grant: None,
            rights: vec![],
        })
    }

    /// The actor was authenticated in this transaction. Delegated readers use
    /// the task scope without needing the controller credential.
    pub(super) fn graph_authority(&self, db: &Connection) -> Result<String> {
        Ok(hash(
            crate::store::canonical(&permission::delegation_scope(db, &self.task)?).as_bytes(),
        ))
    }

    pub fn may_observe_position(&self) -> bool {
        self.grant.is_none()
            || self
                .rights
                .iter()
                .any(|right| matches!(right, Right::Decide { .. } | Right::RejectWithReport { .. }))
    }

    pub fn controller(&self) -> Result<()> {
        ensure!(self.grant.is_none(), "Controller required");
        Ok(())
    }

    fn owns(&self, db: &Connection, artifact: &ArtifactId) -> Result<bool> {
        let owner: Option<String> = db
            .query_row(
                "SELECT owner FROM pv_artifact WHERE id=?",
                [&artifact.0],
                |r| r.get(0),
            )
            .optional()?;
        Ok(owner.as_deref() == Some(&self.task) && self.grant.is_none())
    }

    pub fn allows(&self, db: &Connection, right: &Right) -> Result<bool> {
        if self.grant.is_some() {
            return Ok(self.rights.contains(right));
        }
        match right {
            Right::ReadInstruction { cursor } => {
                Ok(super::instruction::visible(db, self, *cursor)?.is_some())
            }
            Right::Release { node, attempt } => {
                let graph = get(db, "graph", &self.task)?;
                Ok(graph["nodes"][node].get("publication_review").is_some()
                    && graph["activity"][node]["id"] == attempt.as_str())
            }
            Right::InspectSnapshot { snapshot } => {
                Ok(find(db, "execution_snapshot", snapshot)?
                    .is_some_and(|v| v["task"] == self.task))
            }
            Right::ProvideReview { review_blocks, .. } => {
                for block in review_blocks.values().flatten() {
                    if !self.owns(db, &block.artifact)?
                        || super::block_registration(db, &self.task, block)?.is_none()
                    {
                        return Ok(false);
                    }
                }
                Ok(!review_blocks.is_empty()
                    && review_blocks.values().all(|blocks| !blocks.is_empty()))
            }
            Right::ReadInbox | Right::ReviewInbox => super::inbox::is_primary(db, &self.task),
            Right::SubmitReview { source } => self.owns(db, &source.artifact),
            Right::Evidence { snapshot } => Ok(find(db, "frozen_evidence", snapshot)?
                .is_some_and(|s| s["task"] == self.task)
                || super::evidence::reopened(db, &self.task, snapshot)?),
            Right::Read { artifact, version } => {
                if self.owns(db, artifact)? {
                    return Ok(true);
                }
                Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM pv_published WHERE artifact=? AND version=? AND workspace=(
                    SELECT json_extract(body,'$.workspace') FROM objects WHERE kind='task' AND id=?))",rusqlite::params![artifact.0,version.0,self.task],|r|r.get(0))?)
            }
            Right::RejectWithReport {
                artifact,
                version,
                report,
            } => {
                if !self.owns(db, artifact)?
                    || !self.allows(
                        db,
                        &Right::Read {
                            artifact: report.artifact.clone(),
                            version: report.version,
                        },
                    )?
                {
                    return Ok(false);
                }
                Ok(db.query_row(
                    include_str!("verified_decision.sql"),
                    rusqlite::params![
                        report.artifact.0,
                        report.version.0,
                        report.block,
                        artifact.0,
                        version.0
                    ],
                    |row| row.get(0),
                )?)
            }
            Right::ReadMaterial { artifact, version } => {
                Ok(self.owns(db, artifact)?
                    && db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM pv_version WHERE artifact=? AND version=? AND task=? AND material IS NOT NULL)",
                        rusqlite::params![artifact.0, version.0, self.task],
                        |r| r.get::<_, bool>(0),
                    )?)
            }
            Right::ReceiveNotice { artifact, .. }
            | Right::Notify { artifact, .. }
            | Right::Register { artifact }
            | Right::Revise { artifact }
            | Right::Decide { artifact, .. } => self.owns(db, artifact),
        }
    }

    pub fn require(&self, db: &Connection, right: Right) -> Result<()> {
        ensure!(self.allows(db, &right)?, "Material outside authority");
        Ok(())
    }
}

#[cfg(test)]
pub(super) fn test_controller(task: &str) -> Actor {
    Actor {
        id: format!("controller:{task}"),
        task: task.into(),
        grant: None,
        rights: vec![],
    }
}
