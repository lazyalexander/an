mod artifacts;
mod cli;
mod config;
mod engine;
mod graph;
mod instances;
mod intent;
mod manifest;
mod mcp;
mod panels;
mod permission;
mod provenance;
mod runtime;
mod store;
mod transfer;
mod workspace;

fn main() {
    if let Err(e) = cli::run() {
        eprintln!("an: {e:#}");
        std::process::exit(1)
    }
}
