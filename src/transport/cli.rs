use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "miumiu", version = "0.1.0")]
#[command(about = "MiuMiu — fully local personal AI agent")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    Chat {
        #[arg(long)]
        plain: bool,
    },
    /// Run the first-run setup wizard (configure provider, API key, model).
    Setup,
    Config,
    Service {
        #[command(subcommand)]
        subcommand: ServiceCommands,
    },
    Evolution {
        #[command(subcommand)]
        subcommand: EvolutionCommands,
    },
    Workflow {
        #[command(subcommand)]
        subcommand: WorkflowCommands,
    },
    Mcp {
        #[command(subcommand)]
        subcommand: McpCommands,
    },
    Skills {
        #[command(subcommand)]
        subcommand: SkillsCommands,
    },
    /// Manage the model catalog (capabilities, context length, modalities, cost).
    Catalog {
        #[command(subcommand)]
        subcommand: CatalogCommands,
    },
    /// View audit logs (chat turns, tool calls).
    Log {
        #[command(subcommand)]
        subcommand: LogCommands,
    },
}

#[derive(Subcommand)]
pub enum LogCommands {
    /// Show recent chat turns.
    Turns {
        /// Maximum number of turns to show.
        #[arg(long, default_value = "20")]
        limit: usize,
    },
    /// Show recent tool calls.
    Tools {
        /// Maximum number of tool calls to show.
        #[arg(long, default_value = "20")]
        limit: usize,
    },
}

#[derive(Subcommand)]
pub enum ServiceCommands {
    Status,
    Start {
        #[arg(long)]
        foreground: Option<String>,
    },
    Stop,
}

#[derive(Subcommand)]
pub enum EvolutionCommands {
    History,
    /// Run the memory dream cycle (merge duplicates, evolve tiers).
    Dream {
        /// Maximum number of memories to process.
        #[arg(long, default_value = "50")]
        batch_size: Option<usize>,
    },
}

#[derive(Subcommand)]
pub enum WorkflowCommands {
    List,
    Run { id: String },
}

#[derive(Subcommand)]
pub enum McpCommands {
    Status,
}

#[derive(Subcommand)]
pub enum SkillsCommands {
    List,
}

#[derive(Subcommand)]
pub enum CatalogCommands {
    /// Print the effective catalog (counts per provider and full entries).
    Show {
        /// Limit output to a single provider.
        #[arg(long)]
        provider: Option<String>,
    },
    /// Fetch models.dev, transform, and atomically write the user catalog
    /// file at `~/.miumiu/catalog/catalog.json`.
    Refresh,
    /// Restore the bundled default catalog, overwriting the user file.
    Reset,
    /// Show models that would be added/updated/removed if you ran `refresh`,
    /// without writing anything.
    Diff,
}

pub fn parse_args() -> Cli {
    Cli::parse()
}

pub fn parse_args_help() -> Option<Cli> {
    use clap::CommandFactory;
    let result = Cli::try_parse();
    match result {
        Ok(cli) => Some(cli),
        Err(e) => {
            if e.use_stderr() {
                let mut buf = Vec::new();
                let _ = Cli::command().write_long_help(&mut buf);
                let help = String::from_utf8(buf).unwrap_or_default();
                println!("{help}");
            }
            None
        }
    }
}

pub fn format_help() -> String {
    use clap::CommandFactory;
    let mut buf = Vec::new();
    Cli::command().write_long_help(&mut buf).unwrap_or(());
    String::from_utf8(buf).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn command_definition_builds_without_duplicate_subcommands() {
        Cli::command().debug_assert();
    }
}
