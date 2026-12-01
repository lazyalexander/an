use super::inputs::bridge_artifact;
use super::records::{instance, run, ExecutionState, RunStatus};
use super::{lock, path, save, string};
use crate::engine::{apple, capacity, observe, storage, GuestState, InstanceIntent};
use crate::store::{connect, get, put, revision, root};
use crate::{artifacts, permission};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::{json, Value};
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

pub(super) fn spawn_worker(id: &str, lease: &File) -> std::io::Result<std::process::Child> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["_worker", id, &lease.as_raw_fd().to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    apple::inherited(&mut cmd, lease);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    cmd.spawn()
}
pub(super) fn reap(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

pub fn worker(id: &str, fd: i32) -> Result<()> {
    // The descriptor is the inherited run lease. Do not leak it into container exec.
    ensure!(
        fd >= 3 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "Missing worker lease"
    );
    let mut db = connect()?;
    let task = string(&get(&db, "run", id)?, "task")?.to_owned();
    let worker_lock = lock(&db, &task)?;
    let r = get(&db, "run", id)?;
    ensure!(
        r["worker_pid"].as_u64() == Some(u64::from(std::process::id())),
        "Run belongs to another worker"
    );
    let instance = string(&r, "instance")?.to_owned();
    let mut attempt = WorkerRun {
        task: &task,
        instance: &instance,
        id,
        run: r,
        execution: ExecutionState::NotStarted,
    };
    if let Err(error) = attempt.execute(&mut db, worker_lock) {
        attempt.record_failure(&mut db, error)?;
    }
    if attempt.run["graph_bindings"].is_object() {
        crate::graph::wake(&task)?;
    }
    Ok(())
}

struct WorkerRun<'a> {
    task: &'a str,
    instance: &'a str,
    id: &'a str,
    run: Value,
    // Separates uncertain execution from failed local restoration.
    execution: ExecutionState,
}

impl WorkerRun<'_> {
    fn execute(&mut self, db: &mut Connection, worker_lock: File) -> Result<()> {
        let config = crate::config::load()?;
        let Some((mut child, log)) = self.start(db, worker_lock, config.limit("run_log_bytes"))?
        else {
            return Ok(());
        };
        // The task lock is released while the guest runs. Recheck ownership on settlement.
        let code = child.wait()?;
        self.run["exited_at"] = json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64());
        self.run["exit_code"] = json!(code.code());
        self.settle(db, code, log, &config)
    }

    fn start(
        &mut self,
        db: &mut Connection,
        worker_lock: File,
        log_limit: u64,
    ) -> Result<Option<(std::process::Child, File)>> {
        let task_lock = if self.run["capacity_managed"] == true {
            let Some(lock) =
                capacity::wait(db, self.task, self.instance, self.id, worker_lock, |tx| {
                    if let Some(parent) = self.run.get("review_grant") {
                        crate::workspace::follow_up::active_grant(tx, self.task, parent)?;
                    }
                    Ok(())
                })?
            else {
                return Ok(None);
            };
            lock
        } else {
            worker_lock
        };
        let mut instance = get(db, "instance", self.instance)?;
        if !instance::owns_execution(&instance, self.id) {
            return Ok(None);
        }
        ensure!(
            observe(&mut instance, &task_lock) == GuestState::Running,
            "Cannot verify running instance"
        );
        let directory = storage::data(&path(&instance)?)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if !self.run["input_stamp"].is_null() || !self.run["source"].is_null() {
            let authority = permission::stamp(&tx, self.task);
            if self.run["graph_bindings"].is_object()
                && authority.as_ref().ok() != Some(&self.run["input_stamp"])
            {
                if self.run["capacity_managed"] == true {
                    capacity::release(&tx, self.id)?;
                }
                run::set_status(&mut self.run, RunStatus::AuthorizationExpired);
                instance::clear_active(&mut instance);
                save(&tx, "run", &self.run)?;
                save(&tx, "instance", &instance)?;
                tx.commit()?;
                return Ok(None);
            }
            ensure!(
                self.run["input_stamp"] == authority?,
                "Input authority changed"
            );
        }
        let t = get(&tx, "task", self.task)?;
        let sources = self.run["inputs"]
            .as_object()
            .into_iter()
            .flat_map(|m| m.values())
            .chain(std::iter::once(&self.run["source"]))
            .filter_map(Value::as_str);
        for source in sources.filter(|s| s.starts_with("artifact-") && t["inputs"].get(s).is_none())
        {
            bridge_artifact(&tx, self.task, &t, source)?;
        }
        let tx = if let Some(parent) = self.run.get("review_grant") {
            let grant = crate::workspace::follow_up::active_grant(&tx, self.task, parent)?;
            self.run = super::provision::prepare(&tx, &self.run, &grant)?;
            tx.commit()?;
            db.transaction_with_behavior(TransactionBehavior::Immediate)?
        } else {
            tx
        };
        if let Some(parent) = self.run.get("review_grant") {
            if let Err(error) = crate::workspace::follow_up::active_grant(&tx, self.task, parent) {
                self.run
                    .as_object_mut()
                    .context("Invalid run")?
                    .remove("review_provision");
                return Err(error);
            }
        }
        artifacts::stage(&directory.join("output"), &json!({}), true)?;
        artifacts::stage(
            &directory.join("input"),
            &get(&tx, "revision", string(&self.run, "input")?)?,
            true,
        )?;
        if let Some(inputs) = self.run.get("bound_inputs") {
            crate::provenance::flow::record(
                &tx,
                self.task,
                crate::provenance::flow::Phase::HandedOff,
                self.id,
                string(&self.run, "spool")?,
                inputs,
            )?;
        }
        if self.run.get("review_grant").is_some() {
            let provided = super::provision::confirm(&tx, &self.run)?;
            tx.commit()?;
            self.run = provided;
        } else {
            tx.commit()?;
        }
        artifacts::stage(
            &directory.join("work"),
            &get(db, "revision", string(&self.run, "work")?)?,
            true,
        )?;
        let log = File::create(root()?.join("runs").join(self.id).join("log"))?;
        let argv: Vec<String> = serde_json::from_value(self.run["argv"].clone())?;
        let child = apple::exec(
            string(&instance, "name")?,
            &argv,
            log.try_clone()?,
            log_limit.checked_add(1).context("Invalid run_log_bytes")?,
        )?;
        self.execution = ExecutionState::InFlight;
        self.run["started_at"] = json!(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64());
        save(db, "run", &self.run)?;
        Ok(Some((child, log)))
    }

    fn settle(
        &mut self,
        db: &mut Connection,
        code: std::process::ExitStatus,
        log: File,
        config: &crate::config::Config,
    ) -> Result<()> {
        let task_lock = lock(db, self.task)?;
        let mut instance = get(db, "instance", self.instance)?;
        if !instance::owns_execution(&instance, self.id) {
            return Ok(());
        }
        ensure!(
            observe(&mut instance, &task_lock) == GuestState::Running,
            "Cannot verify instance at settlement"
        );
        apple::stop(string(&instance, "name")?, &task_lock)?;
        ensure!(
            observe(&mut instance, &task_lock) == GuestState::Stopped,
            "Cannot confirm guest termination"
        );
        self.execution = ExecutionState::TerminationConfirmed;
        apple::restart(string(&instance, "name")?, &task_lock)?;
        ensure!(
            observe(&mut instance, &task_lock) == GuestState::Running,
            "Instance restart not confirmed"
        );
        let log_limit = config.limit("run_log_bytes");
        if log.metadata()?.len() > log_limit {
            self.run["log_truncated"] = json!(true);
            log.set_len(log_limit)?;
            bail!("Run log budget exceeded ({log_limit} bytes)");
        }
        self.run["log_truncated"] = json!(false);
        ensure!(code.success(), "Guest command exited {code}");
        let directory = storage::data(&path(&instance)?)?;
        let mut budget = artifacts::OutputBudget::new(config.limit("run_output_bytes"));
        let names: Vec<String> = serde_json::from_value(self.run["outputs"].clone())?;
        let files = budget.declared(&directory.join("output"), &names)?;
        let audit = if let Some(names) = self.run.get("audit_files") {
            let names: Vec<String> = serde_json::from_value(names.clone())?;
            if names.is_empty() {
                None
            } else {
                Some(budget.declared(&directory.join("output"), &names)?)
            }
        } else {
            None
        };
        let work = if self.run["editable"] == true {
            Some(budget.snapshot(&directory.join("work"))?)
        } else {
            None
        };
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(files) = audit {
            self.run["audit_revision"] = json!(revision(&tx, &files)?);
        }
        if files == json!({}) {
            run::set_status(&mut self.run, RunStatus::Completed);
        } else {
            run::set_status(&mut self.run, RunStatus::AwaitingPublication);
            self.run["candidate"] = json!(revision(&tx, &files)?);
        }
        if let Some(work) = work {
            let mut t = get(&tx, "task", self.task)?;
            self.run["result_work"] = json!(revision(&tx, &work)?);
            t["work"][string(&instance, "spool")?] = self.run["result_work"].clone();
            put(&tx, "task", self.task, &t)?;
        }
        if self.run["capacity_managed"] == true {
            capacity::release(&tx, self.id)?;
        }
        instance::clear_active(&mut instance);
        save(&tx, "run", &self.run)?;
        save(&tx, "instance", &instance)?;
        tx.commit()?;
        Ok(())
    }

    fn record_failure(&mut self, db: &mut Connection, error: anyhow::Error) -> Result<()> {
        let _guard = lock(db, self.task)?;
        let mut instance = get(db, "instance", self.instance)?;
        if instance::owns_execution(&instance, self.id) {
            self.run["error"] = json!(error.to_string());
            if self.execution.can_release_capacity()
                && self.run["editable"] == true
                && instance["disk_mib"].is_number()
            {
                let restore = || -> Result<()> {
                    let directory = storage::data(&path(&instance)?)?;
                    artifacts::stage(&directory.join("output"), &json!({}), true)?;
                    artifacts::stage(
                        &directory.join("work"),
                        &get(db, "revision", string(&self.run, "work")?)?,
                        true,
                    )
                };
                if let Err(e) = restore() {
                    self.execution = ExecutionState::RestorationFailed;
                    instance["error"] = json!(e.to_string());
                }
            }
            run::set_status(&mut self.run, self.execution.failure_status());
            if !self.execution.can_release_capacity() {
                instance::needs_cleanup(&mut instance, InstanceIntent::Stop);
            }
            instance::clear_active(&mut instance);
            let tx = db.transaction()?;
            if self.run["capacity_managed"] == true {
                if self.execution.can_release_capacity() {
                    capacity::release(&tx, self.id)?;
                } else {
                    instance::retain_capacity(&mut instance, self.id);
                }
            }
            save(&tx, "run", &self.run)?;
            save(&tx, "instance", &instance)?;
            tx.commit()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_ticket(db: &Connection, id: &str) -> Result<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM execution_queue WHERE run=?)",
            [id],
            |row| row.get(0),
        )?)
    }

    #[test]
    fn failure_settlement_keeps_capacity_until_cleanup_is_confirmed() -> Result<()> {
        // Separate process: AN_HOME and task locks must not affect other tests.
        if std::env::var_os("AN_FAILURE_SETTLEMENT_CHILD").is_none() {
            let home = std::env::temp_dir().join(crate::store::uid());
            let result = Command::new(std::env::current_exe()?)
                .args(["--exact", "instances::worker::tests::failure_settlement_keeps_capacity_until_cleanup_is_confirmed"])
                .env("AN_FAILURE_SETTLEMENT_CHILD", "1")
                .env("AN_HOME", &home)
                .status();
            if home.exists() {
                std::fs::remove_dir_all(home)?;
            }
            ensure!(result?.success(), "Failure settlement child failed");
            return Ok(());
        }
        let mut db = connect()?;
        put(&db, "task", "t", &json!({}))?;
        for (id, execution, editable, expected, retained) in [
            ("before", ExecutionState::NotStarted, false, "failed", false),
            (
                "uncertain",
                ExecutionState::InFlight,
                false,
                "unknown",
                true,
            ),
            (
                "stopped",
                ExecutionState::TerminationConfirmed,
                false,
                "failed",
                false,
            ),
            // No mounted disk: the actual restoration path must fail.
            (
                "restore",
                ExecutionState::TerminationConfirmed,
                true,
                "failed",
                true,
            ),
        ] {
            let record = json!({"id":id,"task":"t","instance":id,"status":"running",
                "capacity_managed":true,"editable":editable,"extension":{"keep":true}});
            let instance = json!({"id":id,"task":"t","active":id,"intent":"load","status":"running",
                "disk_mib":64,"extension":["keep"]});
            put(&db, "run", id, &record)?;
            put(&db, "instance", id, &instance)?;
            let tx = db.transaction()?;
            capacity::enqueue(&tx, id)?;
            // Started work holds an admitted slot, not a waiting position.
            if execution != ExecutionState::NotStarted {
                tx.execute("UPDATE execution_queue SET admitted=1 WHERE run=?", [id])?;
            }
            tx.commit()?;
            let mut attempt = WorkerRun {
                task: "t",
                instance: id,
                id,
                run: record,
                execution,
            };
            attempt.record_failure(&mut db, anyhow::anyhow!("injected failure"))?;
            let stored = get(&db, "run", id)?;
            let mut instance = get(&db, "instance", id)?;
            assert_eq!(stored["status"], expected);
            assert_eq!(stored["extension"], json!({"keep":true}));
            assert_eq!(instance["extension"], json!(["keep"]));
            assert!(instance["active"].is_null());
            assert_eq!(has_ticket(&db, id)?, retained);
            if retained {
                assert_eq!(instance["status"], "cleanup_pending");
                assert_eq!(instance["unsettled_capacity"], id);
                super::super::lifecycle::save_observation(
                    &mut db,
                    &mut instance,
                    crate::engine::Termination::Unconfirmed,
                )?;
                assert!(has_ticket(&db, id)?);
                super::super::lifecycle::save_observation(
                    &mut db,
                    &mut instance,
                    crate::engine::Termination::Confirmed,
                )?;
                assert!(!has_ticket(&db, id)?);
                assert!(get(&db, "instance", id)?["unsettled_capacity"].is_null());
            }
        }

        // A stale worker must not overwrite cancellation or a new owner's state.
        let record = json!({"id":"old","status":"cancelled"});
        put(&db, "run", "old", &record)?;
        let instance =
            json!({"id":"replacement","active":"new","intent":"load","status":"running"});
        put(&db, "instance", "replacement", &instance)?;
        let mut stale = WorkerRun {
            task: "t",
            instance: "replacement",
            id: "old",
            run: record.clone(),
            execution: ExecutionState::InFlight,
        };
        stale.record_failure(&mut db, anyhow::anyhow!("late failure"))?;
        assert_eq!(get(&db, "run", "old")?, record);
        assert_eq!(get(&db, "instance", "replacement")?, instance);
        Ok(())
    }
}
