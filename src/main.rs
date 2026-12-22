#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use xu_code::agent::Status;
use xu_code::message::Fault;

mod cli;
mod terminal;
mod tui;

/// Xu runs tools as your user. Use a trusted workspace.
#[derive(Parser)]
#[command(name = "xu", version)]
struct Command {
    #[command(flatten)]
    args: cli::Args,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match cli::start(Command::parse().args).await {
        Ok(Status::Completed) => ExitCode::SUCCESS,
        Ok(Status::Cancelled) | Err(Fault::Aborted) => ExitCode::from(130),
        Ok(_) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("xu: {}", terminal::safe(&error.to_string()));
            ExitCode::FAILURE
        },
    }
}
