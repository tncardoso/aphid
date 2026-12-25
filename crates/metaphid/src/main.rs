mod child;
mod compactor;
mod engine;
mod harness;
mod log;
mod mcp;
mod namespace;
mod once;
mod prompt;
mod registry;
mod runner;
mod signals;
mod store;
mod text;
mod tree;
mod turn;
mod ui;
mod view;

use std::io::IsTerminal;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::namespace::{Location, Namespace};
use crate::store::Store;

/// One chat that never ends, over the coding agent that you already use.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// The memory to use
    #[arg(long, global = true, default_value_t)]
    namespace: Namespace,

    /// Send one message, print the reply and exit
    #[arg(short, long, value_name = "MESSAGE")]
    print: Option<String>,

    #[command(subcommand)]
    command: Option<Internal>,
}

#[derive(Subcommand)]
enum Internal {
    /// Serve the memory tools to a harness over stdio
    #[command(hide = true)]
    Mcp,
}

fn main() -> Result<ExitCode> {
    let args = Args::parse();
    let location = Location::from_env(args.namespace)?;
    if let Some(Internal::Mcp) = args.command {
        mcp::serve(
            &mut Store::open(&location)?,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    let cwd = prompt::launch_dir()?;
    if let Some(message) = args.print {
        if message.trim().is_empty() {
            bail!("the message is empty");
        }
        signals::install();
        return once::run(location, &message, &cwd);
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("the chat needs a terminal; use -p to send one message without it");
    }
    signals::install();
    ui::run(location, cwd)
}
