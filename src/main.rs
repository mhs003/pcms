//! Thin binary: `pcms` is a clap CLI; all behaviour lives in the library
//! (`cli` module for the subcommands, `server` for the MCP server itself).

use pcms::cli::run_cli;
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    run_cli().await
}
