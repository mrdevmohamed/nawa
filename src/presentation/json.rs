//! Machine-readable output (`--json`): the stable interface a GUI store or
//! script drives instead of parsing the human tables.
//!
//! Contract (documented in `docs/machine-api.md`):
//! - exactly one JSON document on stdout per invocation;
//! - status/progress lines move to stderr (see `output::set_json_mode`), so
//!   stdout is never polluted by human text;
//! - a failure prints one JSON error document on stderr and exits non-zero;
//! - every document carries `"schema": 1`; fields are only ever added
//!   within a schema version, never renamed or removed.

use serde_json::{json, Value};

/// Version of the `--json` document shapes. Bump only on a breaking change;
/// additive fields keep the same version.
pub(crate) const SCHEMA_VERSION: u64 = 1;

/// Print the one JSON document for this invocation on stdout.
pub(crate) fn print_document(doc: &Value) {
    println!("{doc}");
}

/// The error document for a failed `--json` invocation (stderr, exit 1):
/// `{"schema":1,"error":{"message":"…","causes":["…", …]}}` where
/// `message` is the outermost context and `causes` the chain under it,
/// outermost first.
pub(crate) fn error_document(error: &anyhow::Error) -> Value {
    let mut chain = error.chain();
    let message = chain
        .next()
        .map(|e| e.to_string())
        .unwrap_or_else(|| "unknown error".to_string());
    let causes: Vec<String> = chain.map(|e| e.to_string()).collect();
    json!({
        "schema": SCHEMA_VERSION,
        "error": { "message": message, "causes": causes },
    })
}

/// Start a document: `{"schema":1,"command":"<command>", …}`. Callers add
/// their payload fields to the returned object.
pub(crate) fn document(command: &str) -> serde_json::Map<String, Value> {
    let mut doc = serde_json::Map::new();
    doc.insert("schema".to_string(), json!(SCHEMA_VERSION));
    doc.insert("command".to_string(), json!(command));
    doc
}

/// A byte size, or `null` when unknown (the plan/index convention is
/// `0 = unknown`; JSON consumers should not have to know that).
pub(crate) fn size_or_null(bytes: u64) -> Value {
    if bytes == 0 {
        Value::Null
    } else {
        json!(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn error_document_carries_message_and_causes() {
        let err = Err::<(), _>(anyhow::anyhow!("disk full"))
            .context("install curl")
            .unwrap_err();
        let doc = error_document(&err);
        assert_eq!(doc["schema"], 1);
        assert_eq!(doc["error"]["message"], "install curl");
        assert_eq!(doc["error"]["causes"], json!(["disk full"]));
    }

    #[test]
    fn document_starts_with_schema_and_command() {
        let doc = Value::Object(document("search"));
        assert_eq!(doc["schema"], SCHEMA_VERSION);
        assert_eq!(doc["command"], "search");
    }

    #[test]
    fn unknown_size_is_null_known_size_is_a_number() {
        assert_eq!(size_or_null(0), Value::Null);
        assert_eq!(size_or_null(4096), json!(4096));
    }
}
