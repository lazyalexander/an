//! Scheduling and retry policy for one graph node attempt.
use crate::store::uid;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, PartialEq, Eq, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AttemptStatus {
    Queued,
    PermissionRequired,
    Running,
    Waiting,
    Saving,
    CancelPending,
    CleanupPending,
    Done,
    Failed,
    Cancelled,
    Superseded,
    Unknown,
    AuthorizationExpired,
    #[serde(other)]
    Unrecognized,
}

#[derive(Clone, Copy)]
pub(super) enum CleanupTarget {
    Done,
    Failed,
    Cancelled,
    AuthorizationExpired,
}

impl CleanupTarget {
    pub(super) fn read(activity: &Value) -> Result<Self> {
        match activity["after_cleanup"].as_str() {
            Some("done") => Ok(Self::Done),
            Some("failed") => Ok(Self::Failed),
            Some("cancelled") => Ok(Self::Cancelled),
            Some("authorization_expired") => Ok(Self::AuthorizationExpired),
            _ => anyhow::bail!("Invalid cleanup target"),
        }
    }

    fn status(self) -> AttemptStatus {
        match self {
            Self::Done => AttemptStatus::Done,
            Self::Failed => AttemptStatus::Failed,
            Self::Cancelled => AttemptStatus::Cancelled,
            Self::AuthorizationExpired => AttemptStatus::AuthorizationExpired,
        }
    }
}

pub(super) fn resume_cleanup(activity: &mut Value) -> Result<()> {
    let target = CleanupTarget::read(activity)?;
    activity["status"] = json!(target.status());
    activity["after_cleanup"] = Value::Null;
    Ok(())
}

pub(super) fn defer_cleanup(activity: &mut Value, target: AttemptStatus) -> Result<()> {
    anyhow::ensure!(target.needs_driver_cleanup(), "Invalid cleanup transition");
    activity["after_cleanup"] = json!(target);
    activity["status"] = json!(AttemptStatus::CleanupPending);
    Ok(())
}

pub(super) fn queued(number: u64, owner: &Value) -> Value {
    json!({"id":uid(), "attempt":number, "status":AttemptStatus::Queued,"identity_authority":owner})
}

pub(super) fn next(activity: &Value, owner: &Value) -> Result<Value> {
    let number = activity["attempt"]
        .as_u64()
        .and_then(|n| n.checked_add(1))
        .context("Invalid graph attempt number")?;
    Ok(queued(number, owner))
}

impl AttemptStatus {
    pub(super) fn write(self, activity: &mut Value) {
        activity["status"] = json!(self);
    }

    pub(super) fn of(activity: &Value) -> Self {
        activity["status"]
            .as_str()
            .and_then(|status| {
                Self::deserialize(
                    serde::de::value::StrDeserializer::<serde::de::value::Error>::new(status),
                )
                .ok()
            })
            .unwrap_or(Self::Unrecognized)
    }

    pub(super) fn can_advance(self, paused: bool) -> bool {
        match self {
            Self::Queued | Self::PermissionRequired => !paused,
            Self::Running | Self::Unknown => true,
            _ => false,
        }
    }

    pub(super) fn unavailable(self) -> bool {
        matches!(self, Self::Failed | Self::Cancelled | Self::Superseded)
    }

    pub(super) fn can_retry(self, model: bool) -> bool {
        matches!(self, Self::Failed | Self::Cancelled) || (model && self == Self::Unknown)
    }

    pub(super) fn can_supersede(self) -> bool {
        matches!(self, Self::Waiting | Self::Queued)
    }

    pub(super) fn can_stop(self) -> bool {
        matches!(
            self,
            Self::Queued
                | Self::PermissionRequired
                | Self::Running
                | Self::Waiting
                | Self::Saving
                | Self::CancelPending
                | Self::CleanupPending
                | Self::Unknown
        )
    }

    pub(super) fn allows_task_close(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Superseded | Self::Cancelled
        )
    }

    pub(super) fn needs_driver_cleanup(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Cancelled | Self::AuthorizationExpired
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn malformed_states_and_cleanup_targets_cannot_complete() {
        for raw in [
            json!({"done":null}),
            json!({"failed":null}),
            json!(null),
            json!(7),
            json!([]),
            json!("future"),
        ] {
            let mut record = json!({"id":"a","status":raw,"extra":true});
            assert_eq!(AttemptStatus::of(&record), AttemptStatus::Unrecognized);
            assert!(!AttemptStatus::of(&record).allows_task_close());
            record["status"] = json!("cleanup_pending");
            record["after_cleanup"] = raw;
            let original = record.clone();
            assert!(resume_cleanup(&mut record).is_err());
            assert_eq!(record, original);
        }
        let mut missing = json!({"id":"a","status":"cleanup_pending"});
        assert!(resume_cleanup(&mut missing).is_err());
        for target in [
            AttemptStatus::Done,
            AttemptStatus::Failed,
            AttemptStatus::Cancelled,
            AttemptStatus::AuthorizationExpired,
        ] {
            let mut record = json!({"id":"a","extra":true});
            defer_cleanup(&mut record, target).unwrap();
            assert_eq!(AttemptStatus::of(&record), AttemptStatus::CleanupPending);
            resume_cleanup(&mut record).unwrap();
            assert_eq!(AttemptStatus::of(&record), target);
            assert!(record["after_cleanup"].is_null());
            assert_eq!(record["extra"], true);
        }
    }

    #[test]
    fn unknown_and_pending_attempts_have_distinct_recovery_policies() {
        for status in [
            AttemptStatus::CancelPending,
            AttemptStatus::CleanupPending,
            AttemptStatus::of(&json!({"status":"future_status"})),
        ] {
            assert!(!status.can_retry(true));
            assert!(!status.can_advance(false));
            assert!(!status.allows_task_close());
        }
        assert!(AttemptStatus::Unknown.can_retry(true));
        assert!(!AttemptStatus::Unknown.can_retry(false));
        assert!(AttemptStatus::Running.can_advance(true));
        assert!(!AttemptStatus::Queued.can_advance(true));
    }
}
