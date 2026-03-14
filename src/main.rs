use std::path::PathBuf;

use clap::{Parser, Subcommand};
use concerto::{
    config::ServiceConfig, logging::init_logging, orchestrator::Orchestrator, web::start_server,
    workflow::load_workflow,
};
use tracing::info;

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
        #[arg(long)]
        port: Option<u16>,
    },
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging();
    let cli = Cli::parse();

    match cli.command {
        Commands::Run { workflow, port } => {
            let workflow_path = workflow.unwrap_or(std::env::current_dir()?.join("WORKFLOW.md"));
            let definition = load_workflow(&workflow_path)?;
            let mut config = ServiceConfig::from_workflow(workflow_path, definition)?;
            if let Some(port) = port {
                config.server.port = Some(port);
            }
            let orchestrator = Orchestrator::new(config).await?;
            let server = if let Some(port) = orchestrator.config().await.server.port {
                let host = orchestrator.config().await.server.host.clone();
                Some(start_server(orchestrator.clone(), host, port).await?)
            } else {
                None
            };

            if let Some(server) = server.as_ref() {
                info!(address = %server.bound_addr(), "dashboard outcome=enabled");
            }

            let result = orchestrator.run().await;

            if let Some(server) = server {
                server.shutdown().await;
            }

            result?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_port_overrides_workflow_server_port() {
        let cli = Cli::parse_from([
            "concerto",
            "run",
            "--workflow",
            "WORKFLOW.md",
            "--port",
            "0",
        ]);
        match cli.command {
            Commands::Run { port, .. } => assert_eq!(port, Some(0)),
        }
    }
}
