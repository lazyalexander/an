mod decision;
use crate::{engine, graph, instances, manifest, mcp, permission, runtime, store, workspace};
use anyhow::{ensure, Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::{json, Value};
use std::{fs::File, io::Read, path::PathBuf};
#[derive(Parser)]
#[command(
    name = "an",
    about = "Task-scoped MCP gateway and OCI spool scheduler",
    after_help = "Additional commands: workspace, task, deliveries, permission, mcp, server. Run an <command> --help for options."
)]
struct Cli {
    #[command(subcommand)]
    command: Core,
}
#[derive(Args)]
struct Task {
    #[arg(long)]
    task: String,
}
#[derive(Args)]
struct RunId {
    #[command(flatten)]
    target: Task,
    run: String,
    #[arg(long)]
    request_id: Option<String>,
}
fn parse_json(input: &str) -> serde_json::Result<Value> {
    serde_json::from_str(input)
}

#[derive(Subcommand)]
enum Plan {
    Enable(Task),
    Review(Task),
    History {
        #[command(flatten)]
        target: Task,
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long, default_value_t = 50)]
        limit: u64,
    },
    Show {
        #[command(flatten)]
        target: Task,
        #[arg(long)]
        revision: Option<u64>,
        #[arg(long)]
        plan_id: Option<String>,
    },
}

#[derive(Subcommand)]
enum Core {
    Check {
        path: PathBuf,
    },
    Register {
        image: String,
        #[arg(long)]
        archive: Option<PathBuf>,
    },
    Export {
        delivery: String,
        destination: PathBuf,
        /// Active task in the published graph delivery's workspace.
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        request_id: Option<String>,
        /// Start a new attempt after an unknown outcome.
        #[arg(long)]
        retry: bool,
    },
    /// Task-host graph interface. Read arguments as JSON on stdin.
    Graph {
        #[command(flatten)]
        target: Task,
        action: String,
    },
    Plan {
        #[command(subcommand)]
        action: Plan,
    },
    Provenance {
        #[command(flatten)]
        target: Task,
        action: String,
    },
    Decision {
        #[command(subcommand)]
        action: decision::Action,
    },
    State(Task),
    Load {
        #[command(flatten)]
        target: Task,
        #[arg(long)]
        spool: String,
    },
    Unload {
        #[command(flatten)]
        target: Task,
        #[arg(long)]
        instance: String,
    },
    Run {
        #[command(flatten)]
        target: Task,
        #[arg(
            long,
            required_unless_present = "instance",
            conflicts_with = "instance"
        )]
        spool: Option<String>,
        #[arg(long)]
        instance: Option<String>,
        #[arg(long)]
        input: Option<String>,
        /// JSON object mapping manifest port names to immutable source references.
        #[arg(long, conflicts_with = "input", value_parser = parse_json)]
        inputs: Option<Value>,
        #[arg(long, requires = "inputs", value_parser = parse_json)]
        input_requests: Option<Value>,
        #[arg(long = "output")]
        outputs: Vec<String>,
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, conflicts_with = "argv")]
        operation: Option<String>,
        #[arg(long, requires = "operation", value_parser = parse_json)]
        parameters: Option<Value>,
        #[arg(trailing_var_arg = true)]
        argv: Vec<String>,
    },
    Publish(RunId),
    Status(RunId),
    Log(RunId),
    Cancel(RunId),
    Handoff {
        #[command(flatten)]
        run: RunId,
        #[arg(long)]
        recipient_spool: String,
    },
    #[command(name = "_model-worker", hide = true)]
    ModelWorker {
        id: String,
        fd: i32,
    },
    #[command(name = "_wake-guard", hide = true)]
    WakeGuard {
        #[command(flatten)]
        target: Task,
        timeout_s: u64,
        lease_fd: i32,
        admission_ms: u64,
    },
    #[command(name = "_worker", hide = true)]
    Worker {
        id: String,
        fd: i32,
    },
}
fn display(value: Value) {
    println!("{value}")
}
fn call(t: Task, op: &str, a: Value) -> Result<()> {
    display(instances::dispatch(&t.task, op, &a)?);
    Ok(())
}
pub(crate) fn run() -> Result<()> {
    let op = std::env::args().nth(1).unwrap_or_default();
    ensure!(
        !crate::provenance::scoped() || matches!(op.as_str(), "provenance" | "mcp"),
        "Delegation limited to provenance"
    );
    match op.as_str() {
        "runner-capabilities" => {
            display(json!([
                "instruction_ack",
                "wake_batch",
                "wake_monitor",
                "wake_claim_v2",
                "summary"
            ]));
            return Ok(());
        }
        "task-cursors" => {
            display(permission::cursors(serde_json::from_reader(
                std::io::stdin(),
            )?)?);
            return Ok(());
        }
        "mcp" | "server" => return tokio::runtime::Runtime::new()?.block_on(mcp::execute()),
        "workspace" | "task" | "deliveries" => {
            display(workspace::execute()?);
            return Ok(());
        }
        "permission" => {
            display(permission::execute()?);
            return Ok(());
        }
        _ => {}
    }
    match Cli::parse().command {
        Core::WakeGuard {
            target,
            timeout_s,
            lease_fd,
            admission_ms,
        } => graph::guard_wake(&target.task, timeout_s, lease_fd, admission_ms),
        Core::ModelWorker { id, fd } => graph::model::worker(&id, fd),
        Core::Worker { id, fd } => instances::worker(&id, fd),
        Core::Check { path } => {
            ensure!(path.is_file(), "Expected regular manifest file");
            let mut bytes = vec![];
            File::open(path)?
                .take(manifest::LIMIT + 1)
                .read_to_end(&mut bytes)?;
            println!("{}", manifest::parse(&bytes)?["name"].as_str().unwrap());
            Ok(())
        }
        Core::Register { image, archive } => {
            if let Some(p) = archive {
                engine::apple::invoke(
                    &[
                        "image",
                        "load",
                        "--input",
                        p.to_str().context("Invalid archive path")?,
                    ],
                    None,
                )?;
            }
            println!("{}", runtime::register(&mut store::connect()?, &image)?);
            Ok(())
        }
        Core::Export {
            delivery,
            destination,
            task,
            request_id,
            retry,
        } => {
            display(crate::provenance::export::run(
                &delivery,
                &destination,
                task.as_deref(),
                request_id.as_deref(),
                retry,
            )?);
            Ok(())
        }
        Core::Plan { action } => {
            let (target, op, args) = match action {
                Plan::Enable(t) => (t, "enable", json!({})),
                Plan::Review(t) => (
                    t,
                    "review",
                    serde_json::from_reader(std::io::stdin().lock())?,
                ),
                Plan::History {
                    target,
                    after,
                    limit,
                } => (target, "history", json!({"after":after,"limit":limit})),
                Plan::Show {
                    target,
                    revision,
                    plan_id,
                } => {
                    let mut args = json!({});
                    if let Some(r) = revision {
                        args["plan_revision"] = json!(r);
                    }
                    if let Some(id) = plan_id {
                        args["plan_id"] = json!(id);
                    }
                    (target, "show", args)
                }
            };
            display(graph::plan::execute(&target.task, op, &args)?);
            Ok(())
        }
        Core::Graph { target, action } => {
            let args = serde_json::from_reader(std::io::stdin().lock())?;
            display(graph::host(&target.task, &action, &args)?);
            Ok(())
        }
        Core::Provenance { target, action } => {
            let args = serde_json::from_reader(std::io::stdin().lock())?;
            display(crate::provenance::execute(&target.task, &action, &args)?);
            Ok(())
        }
        Core::Decision { action } => decision::execute(action),
        Core::State(t) => call(t, &op, json!({})),
        Core::Load { target, spool } => call(target, &op, json!({"spool":spool})),
        Core::Unload { target, instance } => call(target, &op, json!({"instance":instance})),
        Core::Run {
            target,
            spool,
            instance,
            input,
            inputs,
            input_requests,
            outputs,
            request_id,
            operation,
            parameters,
            argv,
        } => {
            let mut args = json!({"spool":spool,"instance":instance,"input":input,"inputs":inputs,"input_requests":input_requests,"outputs":outputs,"request_id":request_id});
            if let Some(op) = operation {
                args["operation"] = json!(op);
                if let Some(params) = parameters {
                    args["parameters"] = params;
                }
            } else {
                args["argv"] = json!(argv);
            }
            call(target, &op, args)
        }
        Core::Cancel(r) | Core::Publish(r) | Core::Status(r) | Core::Log(r) => call(
            r.target,
            &op,
            json!({"run":r.run,"request_id":r.request_id}),
        ),
        Core::Handoff {
            run: r,
            recipient_spool,
        } => call(
            r.target,
            &op,
            json!({"run":r.run,"request_id":r.request_id,"recipient_spool":recipient_spool}),
        ),
    }
}
