//! Stateless Unix-domain-socket MCP CLI entrypoint for ISOR Studio Crew agents.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = isor_cli::run_cli_with_io(std::env::args_os(), &mut stdout, &mut stderr).await;
    ExitCode::from(code)
}
