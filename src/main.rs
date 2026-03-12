use std::path::PathBuf;

use clap::{Parser, Subcommand};
use concerto::{
    config::ServiceConfig, logging::init_logging, orchestrator::Orchestrator,
    workflow::load_workflow,
};

#[derive(Debug, Parser)]
#[command(name = "concerto")]
#[command(about = "Rust implementation of the Symphony orchestration service")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Run {
        #[arg(long)]
        workflow: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging();
    let cli = Cli::parse();

    match cli.command {
        Commands::Run { workflow } => {
            let workflow_path = workflow.unwrap_or(std::env::current_dir()?.join("WORKFLOW.md"));
            let definition = load_workflow(&workflow_path)?;
            let config = ServiceConfig::from_workflow(workflow_path, definition)?;
            let orchestrator = Orchestrator::new(config).await?;
            orchestrator.run().await?;
        }
    }

    Ok(())
}
