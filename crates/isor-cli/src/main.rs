//! Stateless Unix-domain-socket MCP CLI entrypoint for ISOR Studio Crew agents.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "error: failed to initialize async runtime: {err}"
            );
            return ExitCode::from(isor_cli::EXIT_RUNTIME_ERROR);
        }
    };

    let mut stdout = std::io::stdout();
    let mut stderr = std::io::stderr();
    let code = rt.block_on(isor_cli::run_cli_with_io(
        std::env::args_os(),
        &mut stdout,
        &mut stderr,
    ));
    rt.shutdown_background();
    ExitCode::from(code)
}
