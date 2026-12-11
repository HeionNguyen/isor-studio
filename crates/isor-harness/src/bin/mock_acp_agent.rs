//! Standalone `mock-acp-agent` test binary speaking ACP v1 (`Agent.v1()`) over stdio
//! and invoking real role-scoped MCP tools over `ISOR_SESSION_SOCKET`.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            let _ = writeln!(
                std::io::stderr(),
                "mock-acp-agent failed to initialize Tokio runtime: {err}"
            );
            return ExitCode::from(2);
        }
    };

    match rt.block_on(isor_harness::mock_agent::run_mock_acp_agent_stdio()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "mock-acp-agent exited with error: {err}");
            ExitCode::from(1)
        }
    }
}
