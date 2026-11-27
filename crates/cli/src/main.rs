//! The `comos` binary. Only `kinds` and `parse` work in phase 0; the rest arrive per DESIGN.md section 14.

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use comos_proto::{Address, AgentKind};

#[derive(Parser)]
#[command(
    name = "comos",
    version,
    about = "Messaging, orchestration and control mesh for coding agents"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the agent kinds ComOS knows.
    Kinds,
    /// Parse an address and print how it resolves.
    Parse { address: String },
}

fn main() -> ExitCode {
    match Cli::parse().cmd {
        Cmd::Kinds => {
            for k in AgentKind::ALL {
                println!("{k}");
            }
            ExitCode::SUCCESS
        }
        Cmd::Parse { address } => match address.parse::<Address>() {
            Ok(a) => {
                println!("{a:?}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        },
    }
}
