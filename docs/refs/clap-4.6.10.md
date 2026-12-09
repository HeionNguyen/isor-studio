# Verified Crate Reference: `clap` v`4.6.10` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `clap = "4.6.10"` (`features = ["derive", "env"]`), verified on macOS Rust 2024 (`rustc 1.100.1`, `clippy -D warnings`) for `isor-cli` with `ISOR_SESSION_SOCKET` and `ISOR_CREW_ROLE` environment-backed global flags.

---

## 1. Workspace Dependency & Feature Flags

```toml
# Workspace root Cargo.toml
clap = { version = "4.6.10", features = ["derive", "env"] }
```

- `derive` enables `#[derive(Parser, Subcommand, Args, ValueEnum)]` via `clap_derive 4.6.9`.
- `env` enables `#[arg(env = "VAR_NAME")]` fallback reading from process environment variables (explicit CLI flags always override environment values).
- Default features (`std`, `color`, `help`, `usage`, `error-context`, `suggestions`) remain enabled for clean CLI diagnostics.

---

## 2. Core Verified Derive Pattern (`ISOR_SESSION_SOCKET` & `ISOR_CREW_ROLE`)

```rust
use std::path::PathBuf;
use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CrewRole {
    Arranger,
    MixEngineer,
    Observer,
}

#[derive(Debug, Parser)]
#[command(name = "isor-cli", version, about = "ISOR Studio CLI")]
pub struct Cli {
    /// Path to the active session Unix domain socket.
    #[arg(long, env = "ISOR_SESSION_SOCKET", global = true)]
    pub socket: Option<PathBuf>,

    /// Crew role scoping available MCP tools and mutations.
    #[arg(
        long,
        value_enum,
        env = "ISOR_CREW_ROLE",
        global = true,
        default_value_t = CrewRole::Observer
    )]
    pub role: CrewRole,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Inspect or invoke MCP tools on the connected session.
    Tools(ToolsArgs),
}

#[derive(Debug, Args)]
pub struct ToolsArgs {
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}
```

---

## 3. Verified Behavior & Precedence

1. **Global flag placement (`global = true`):** `--socket` and `--role` are accepted both **before** and **after** subcommands:
   - `isor-cli --socket /tmp/s.sock --role arranger tools --json`
   - `isor-cli tools --socket /tmp/s.sock --role mix-engineer`
2. **Environment fallback (`env = "..."`):**
   - Precedence order: explicit CLI flag > environment variable (`ISOR_SESSION_SOCKET` / `ISOR_CREW_ROLE`) > `default_value_t` (for `--role`) or `None` (for `--socket`).
   - Empty env var strings are treated as unset unless the arg explicitly accepts empty values.
3. **`ValueEnum` kebab-case naming:** `CrewRole::MixEngineer` automatically maps to `"mix-engineer"` on the CLI and in `ISOR_CREW_ROLE` (matching `#[serde(rename_all = "kebab-case")]`).
4. **Unit testing without mutating global env:** Use `Cli::try_parse_from(["isor-cli", ...])` for deterministic in-process parser tests; avoid mutating `std::env::set_var` in parallel tests (`std::env::set_var` is `unsafe` in Rust 2024).

---

## 4. Pitfalls & Gotchas

- **Rust 2024 `std::env::set_var` is `unsafe`:** Prefer testing flag parsing with `Cli::try_parse_from(...)` and test env-var resolution via child process invocation (`std::process::Command::new(...).env("ISOR_SESSION_SOCKET", ...)`) rather than `unsafe { std::env::set_var(...) }`.
- **`default_value_t` vs `default_value`:** With `#[arg(value_enum, ...)]`, use `default_value_t = CrewRole::Observer` (type-checked) rather than stringly-typed `default_value = "observer"`.
- **Keep `clap` out of library/UI crates:** Depend on `clap` only in `crates/isor-cli` (and optionally `crates/isor-app` if it parses CLI flags); never add `clap` to `isor-core`, `isor-engine`, or UI crates.
