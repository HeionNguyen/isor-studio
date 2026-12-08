# Verified Crate Reference: `schemars` v`1.2.3` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `schemars = "1.2.3"` (JSON Schema generation from Rust types), verified on macOS Rust 2024 alongside `rmcp = "3.12.1"` and `serde_json = "1.0.154"` with zero duplicate lockfile versions.

---

## 1. Workspace Dependency & Lockfile Alignment

```toml
# Workspace root Cargo.toml
schemars = "1.2.3"
```

- Default features (`derive`, `std`) provide `#[derive(schemars::JsonSchema)]` via `schemars_derive 1.2.3`.
- **Single-version lockfile invariant:** `rmcp = "3.12.1"` depends on `schemars = "1.0"`, which unifies with workspace `schemars = "1.2.3"`. Never depend on `schemars 0.8.x` in any workspace crate, as `rmcp 3.12.1` implements its schema helpers against `schemars 1.x` traits.

---

## 2. Core Verified Signatures (`schemars` 1.x)

```rust
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use schemars::Schema;

// Macro shortcut (uses default Draft 2020-12 settings)
let schema: Schema = schemars::schema_for!(MyArgs);

// Explicit Draft 2020-12 generator (matches MCP 2025/2026 specification)
let generator = SchemaSettings::draft2020_12().into_generator();
let schema: Schema = generator.into_root_schema_for::<MyArgs>();

// Extracting serde_json::Map<String, Value> (= rmcp::model::JsonObject)
impl Schema {
    pub fn as_object(&self) -> Option<&serde_json::Map<String, serde_json::Value>>;
    pub fn as_value(&self) -> &serde_json::Value;
    pub fn into_value(self) -> serde_json::Value;
}
```

> **v1.x vs v0.8 Difference:** `schemars 1.x` replaces `RootSchema` with `schemars::Schema` (a thin wrapper around `serde_json::Value` / `serde_json::Map`) and moves settings to `schemars::generate::SchemaSettings::draft2020_12()`.

---

## 3. Generating `rmcp::model::Tool::input_schema` (`Arc<JsonObject>`)

### 3.1 Preferred Path: `rmcp`'s Cached Helpers (Thread-Local Memoized)

When building MCP tools with `rmcp = "3.12.1"` (`server` + `schemars` features), use `rmcp`'s built-in helpers:

```rust
use std::sync::Arc;
use rmcp::handler::server::common::{schema_for_empty_input, schema_for_input, schema_for_type};
use rmcp::model::{JsonObject, Tool};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct SieveQueryArgs {
    /// Start beat (inclusive).
    #[schemars(range(min = 0.0))]
    pub start_beat: f64,
    /// End beat (exclusive).
    #[schemars(range(min = 0.0))]
    pub end_beat: f64,
    /// Optional track filter.
    #[serde(default)]
    pub track_name: Option<String>,
}

// 1. Fallible, cached, validates root `type == "object"`, strips noisy top-level title/description:
let input_schema: Arc<JsonObject> = schema_for_input::<SieveQueryArgs>()?;
let tool = Tool::new("sieve_query", "Query musical events in a beat window", input_schema);

// 2. Empty-input tool:
let status_tool = Tool::new("session_status", "Read session summary", schema_for_empty_input());

// 3. Builder shorthand (calls schema_for_input::<T>() and panics if root type != "object"):
let add_tool = Tool::new("add_note", "Insert a MIDI note", schema_for_empty_input())
    .with_input_schema::<AddNoteArgs>();
```

### 3.2 Manual Conversion (`schemars::Schema` -> `Arc<rmcp::model::JsonObject>`)

When generating schemas outside `rmcp` (e.g., in `isor-protocol` or unit tests without pulling `rmcp`'s `server` feature):

```rust
use std::sync::Arc;
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde_json::{Map, Value};

pub fn draft2020_12_object_schema<T: JsonSchema>() -> Result<Arc<Map<String, Value>>, String> {
    let schema = SchemaSettings::draft2020_12()
        .into_generator()
        .into_root_schema_for::<T>();
    let mut obj = schema
        .as_object()
        .ok_or_else(|| "generated schema root is not a JSON object".to_string())?
        .clone();
    if obj.get("type").and_then(Value::as_str) != Some("object") {
        return Err("MCP tool input_schema requires root type \"object\"".to_string());
    }
    obj.remove("title");
    obj.remove("description");
    Ok(Arc::new(obj))
}
```

---

## 4. Derive Attributes & Pitfalls

- **Serde attribute awareness:** `#[derive(JsonSchema)]` automatically respects `#[serde(rename_all = "...")]`, `#[serde(default)]`, `#[serde(skip)]`, and `#[serde(tag = "...")]`.
- **Numeric bounds:** Use `#[schemars(range(min = 0, max = 127))]` for MIDI pitch/velocity or `#[schemars(range(min = 0.0))]` for beat positions.
- **Doc comments become `description`:** Rust `///` doc comments on struct fields emit JSON Schema `"description"` strings automatically.
- **MCP root-object requirement:** Every MCP tool `input_schema` must serialize to a JSON object with `"type": "object"`. Wrap bare primitives, enums, or tuples in a named parameter struct before deriving `JsonSchema`.
- **No OpenAPI `nullable`:** `SchemaSettings::draft2020_12()` emits strict JSON Schema 2020-12 (`["string", "null"]` or `anyOf`) rather than OpenAPI 3.0's `nullable: true`, matching the MCP specification.
