//! Typed lifecycle access over legacy JSON records. Update only the owned fields:
//! unknown fields, missing optional fields and future state strings stay intact.
use crate::engine::{InstanceIntent, InstanceStatus};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunStatus {
    Running,
    Unknown,
    CancelPending,
    Cancelled,
    Failed,
    Completed,
    AwaitingPublication,
    Delivered,
    AuthorizationExpired,
}

pub(super) mod run {
    use super::*;

    pub(in crate::instances) fn status(record: &Value) -> Option<RunStatus> {
        RunStatus::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new(
                record.get("status")?.as_str()?,
            ),
        )
        .ok()
    }

    pub(in crate::instances) fn set_status(record: &mut Value, status: RunStatus) {
        record["status"] = json!(status);
    }

    pub(in crate::instances) fn can_request_cancel(record: &Value) -> bool {
        matches!(
            status(record),
            Some(RunStatus::Running | RunStatus::Unknown)
        )
    }

    pub(in crate::instances) fn watch_legacy_worker(record: &Value) -> bool {
        matches!(
            status(record),
            Some(RunStatus::Running | RunStatus::CancelPending)
        )
    }

    pub(in crate::instances) fn worker_lost(record: &mut Value) {
        if status(record) == Some(RunStatus::Running) {
            set_status(record, RunStatus::Unknown);
        }
    }
}

pub(crate) mod instance {
    use super::*;

    pub(in crate::instances) fn status(record: &Value) -> Option<InstanceStatus> {
        InstanceStatus::deserialize(
            serde::de::value::StrDeserializer::<serde::de::value::Error>::new(
                record.get("status")?.as_str()?,
            ),
        )
        .ok()
    }

    pub(crate) fn owns_execution(record: &Value, run: &str) -> bool {
        record["active"] == run && InstanceIntent::recorded(record) == Some(InstanceIntent::Load)
    }

    pub(in crate::instances) fn idle(record: &Value) -> bool {
        // Preserve legacy records where an omitted active field means idle.
        record["active"].is_null()
    }

    pub(in crate::instances) fn ready(record: &Value) -> bool {
        status(record) == Some(InstanceStatus::Running)
            && InstanceIntent::recorded(record) == Some(InstanceIntent::Load)
            && idle(record)
    }

    pub(in crate::instances) fn can_cancel(record: &Value, run: &str) -> bool {
        record["active"] == run
            || (idle(record)
                && InstanceIntent::recorded(record).is_some_and(InstanceIntent::is_shutdown))
    }

    pub(in crate::instances) fn set_status(record: &mut Value, status: InstanceStatus) {
        record["status"] = json!(status);
    }

    pub(in crate::instances) fn set_intent(record: &mut Value, intent: InstanceIntent) {
        record["intent"] = json!(intent);
    }

    pub(in crate::instances) fn assign(record: &mut Value, run: &str) {
        record["active"] = json!(run);
    }

    pub(in crate::instances) fn clear_active(record: &mut Value) {
        record["active"] = Value::Null;
    }

    pub(in crate::instances) fn retain_capacity(record: &mut Value, run: &str) {
        record["unsettled_capacity"] = json!(run);
    }

    pub(in crate::instances) fn clear_retained_capacity(record: &mut Value) {
        record["unsettled_capacity"] = Value::Null;
    }

    pub(in crate::instances) fn needs_cleanup(record: &mut Value, intent: InstanceIntent) {
        set_intent(record, intent);
        set_status(record, InstanceStatus::CleanupPending);
    }
}

/// Guest execution and local restoration have different failure semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExecutionState {
    NotStarted,
    InFlight,
    TerminationConfirmed,
    RestorationFailed,
}

impl ExecutionState {
    pub(in crate::instances) fn can_release_capacity(self) -> bool {
        matches!(self, Self::NotStarted | Self::TerminationConfirmed)
    }

    pub(in crate::instances) fn failure_status(self) -> RunStatus {
        match self {
            Self::InFlight => RunStatus::Unknown,
            Self::NotStarted | Self::TerminationConfirmed | Self::RestorationFailed => {
                RunStatus::Failed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn future_and_missing_states_are_not_success_or_readiness() {
        for raw in [
            Value::Null,
            json!("future"),
            json!(7),
            json!({}),
            json!({"unloaded":null}),
            json!({"delivered":null}),
            json!({"running":null}),
        ] {
            let record = json!({"status":raw,"intent":"load","extra":{"future":true}});
            assert_eq!(run::status(&record), None);
            assert_eq!(instance::status(&record), None);
            assert!(!run::can_request_cancel(&record));
            assert!(!run::watch_legacy_worker(&record));
            assert!(!instance::ready(&record));
            let mut observed = record.clone();
            run::worker_lost(&mut observed);
            assert_eq!(observed, record);
        }
        assert!(!instance::ready(&json!({"intent":"load"})));
        assert!(instance::ready(
            &json!({"status":"running","intent":"load"})
        ));
        assert!(!instance::ready(
            &json!({"status":"running","intent":"future"})
        ));
        assert!(!instance::idle(&json!({"active":7})));
    }

    #[test]
    fn object_shaped_intents_cannot_authorize_execution_or_shutdown() {
        for intent in [
            json!({"load":null}),
            json!({"stop":null}),
            json!({"unload":null}),
        ] {
            let mut record = json!({"status":"running","intent":intent,"active":null});
            assert!(InstanceIntent::recorded(&record).is_none());
            assert!(!instance::ready(&record));
            assert!(!instance::can_cancel(&record, "r"));
            record["active"] = json!("r");
            assert!(!instance::owns_execution(&record, "r"));
        }
        assert!(instance::owns_execution(
            &json!({"active":"r","intent":"load"}),
            "r"
        ));
    }

    #[test]
    fn lifecycle_edits_preserve_extension_fields_and_wire_states() {
        let mut record = json!({"id":"r","status":"running","extension":{"a":[1,null]}});
        run::worker_lost(&mut record);
        assert_eq!(
            record,
            json!({"id":"r","status":"unknown","extension":{"a":[1,null]}})
        );
        run::set_status(&mut record, RunStatus::CancelPending);
        run::worker_lost(&mut record);
        assert_eq!(record["status"], "cancel_pending");
        let mut instance = json!({"extension":["keep"],"active":"r"});
        instance::needs_cleanup(&mut instance, InstanceIntent::Unload);
        assert_eq!(
            instance,
            json!({"extension":["keep"],"active":"r","intent":"unload","status":"cleanup_pending"})
        );
        assert!(!instance::can_cancel(&instance, "other"));
        instance::clear_active(&mut instance);
        assert!(instance::can_cancel(&instance, "r"));
    }

    #[test]
    fn failure_status_and_capacity_settlement_are_independent() {
        for (state, status, release) in [
            (ExecutionState::NotStarted, RunStatus::Failed, true),
            (ExecutionState::InFlight, RunStatus::Unknown, false),
            (
                ExecutionState::TerminationConfirmed,
                RunStatus::Failed,
                true,
            ),
            (ExecutionState::RestorationFailed, RunStatus::Failed, false),
        ] {
            assert_eq!(state.failure_status(), status);
            assert_eq!(state.can_release_capacity(), release);
        }
    }
}
