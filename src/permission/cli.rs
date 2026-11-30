use super::*;
use clap::{Parser, ValueEnum};
#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}
#[derive(clap::Subcommand)]
enum Commands {
    Permission {
        #[arg(value_enum)]
        action: Action,
        #[arg(long)]
        task: String,
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long)]
        decision: Option<String>,
    },
}
#[derive(Clone, ValueEnum)]
pub(super) enum Action {
    Begin,
    Delegate,
    End,
    Pending,
    Preview,
    Decide,
    Policy,
    Effect,
    IntentPropose,
    IntentShow,
    IntentDecide,
}
pub fn execute() -> Result<Value> {
    let Commands::Permission {
        action,
        task,
        file,
        request_id,
        decision,
    } = Cli::parse().command;
    apply(action, task, file, request_id, decision)
}
