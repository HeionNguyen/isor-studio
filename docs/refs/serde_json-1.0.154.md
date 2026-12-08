# Verified Crate Reference: `serde_json` v`1.0.154` (Rust 2024 Edition)

Authoritative, compiler-verified API surface for `serde_json = "1.0.154"`, verified on macOS Rust 2024 alongside `serde = "1.0.229"` (`derive`, `rc`), `schemars = "1.2.3"`, and `rmcp = "3.12.1"` with zero duplicate lockfile versions.

---

## 1. Workspace Dependency

```toml
# Workspace root Cargo.toml
serde_json = "1.0.154"
```

- Default feature `std` is sufficient for MCP tool argument/result serialization, JSON Schema object handling, and CLI `--json` output.
- Shares the exact locked `serde_json 1.0.154` instance with `rmcp 3.12.1` and `schemars 1.2.3`.

---

## 2. Core Verified Types & Functions

```rust
use serde_json::{Map, Value, json};

// rmcp's JsonObject is a direct type alias for serde_json::Map<String, Value>:
// pub type JsonObject<F = Value> = serde_json::Map<String, F>;

// Construct values and maps
let payload: Value = json!({
    "window": [0.0, 4.0],
    "events": 2,
});
let mut args: Map<String, Value> = Map::new();
args.insert("start_beat".into(), json!(0.0));
args.insert("end_beat".into(), json!(4.0));

// Typed conversions
pub fn to_value<T: Serialize>(value: T) -> serde_json::Result<Value>;
pub fn from_value<T: DeserializeOwned>(value: Value) -> serde_json::Result<T>;
pub fn to_string<T: ?Sized + Serialize>(value: &T) -> serde_json::Result<String>;
pub fn to_string_pretty<T: ?Sized + Serialize>(value: &T) -> serde_json::Result<String>;
pub fn from_str<'a, T: Deserialize<'a>>(s: &'a str) -> serde_json::Result<T>;
```

---

## 3. MCP Argument & Result Interop Pattern

```rust
use rmcp::model::{CallToolRequestParams, CallToolResult, ErrorData};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

/// Decode `CallToolRequestParams::arguments` (`Option<Map<String, Value>>`) into a typed struct.
pub fn decode_tool_args<T: DeserializeOwned>(
    request: &CallToolRequestParams,
) -> Result<T, ErrorData> {
    let map: Map<String, Value> = request.arguments.clone().unwrap_or_default();
    serde_json::from_value(Value::Object(map))
        .map_err(|e| ErrorData::invalid_params(format!("invalid arguments for '{}': {e}", request.name), None))
}

/// Encode a serializable result into `CallToolResult::structured`.
pub fn encode_structured_result<T: serde::Serialize>(
    value: &T,
) -> Result<CallToolResult, ErrorData> {
    let json_val = serde_json::to_value(value)
        .map_err(|e| ErrorData::internal_error(format!("failed to serialize result: {e}"), None))?;
    Ok(CallToolResult::structured(json_val))
}
```

---

## 4. Pitfalls & Gotchas

1. **Missing `arguments` on zero-arg or all-default calls:** MCP clients may omit `"arguments"` (`request.arguments == None`). Always default with `request.arguments.unwrap_or_default()` before wrapping in `Value::Object(...)`.
2. **Real-Time Audio Prohibition:** Never call `serde_json` on the RT audio thread (`crates/isor-engine/src/rt/**`); JSON serialization allocates on the heap and belongs strictly on control-plane / CLI / MCP tasks.
3. **Deterministic JSON output:** By default `serde_json::Map` is backed by `BTreeMap` (lexicographically sorted keys), which gives deterministic snapshots and CLI `--json` output without enabling `preserve_order`.
