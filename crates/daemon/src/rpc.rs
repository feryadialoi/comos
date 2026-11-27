use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct Response {
    pub jsonrpc: &'static str,
    pub id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// A JSON-RPC error. `data.reason` carries a stable machine-readable reason for app errors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl RpcError {
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        RpcError {
            code: -32602,
            message: msg.into(),
            data: None,
        }
    }

    pub fn method_not_found(method: &str) -> Self {
        RpcError {
            code: -32601,
            message: format!("unknown method {method}"),
            data: None,
        }
    }

    pub fn internal(msg: impl Into<String>) -> Self {
        RpcError {
            code: -32603,
            message: msg.into(),
            data: None,
        }
    }

    /// An application error with a stable `reason`, such as `no_live_endpoint` or `hop_limit`.
    pub fn app(reason: &str, msg: impl Into<String>) -> Self {
        RpcError {
            code: -32000,
            message: msg.into(),
            data: Some(serde_json::json!({ "reason": reason })),
        }
    }

    pub fn reason(&self) -> Option<&str> {
        self.data.as_ref()?.get("reason")?.as_str()
    }
}
