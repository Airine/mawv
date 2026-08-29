use crate::{ErrorCode, MawvError, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub protocol: String,
    pub request_id: String,
    pub command: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

impl Request {
    pub fn new(command: impl Into<String>, params: impl Serialize) -> Self {
        Self {
            protocol: PROTOCOL_VERSION.into(),
            request_id: uuid::Uuid::new_v4().to_string(),
            command: command.into(),
            params: serde_json::to_value(params).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub protocol: String,
    pub request_id: String,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorResponse>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl Response {
    pub fn success(request_id: String, value: impl Serialize) -> Self {
        Self {
            protocol: PROTOCOL_VERSION.into(),
            request_id,
            ok: true,
            result: serde_json::to_value(value).ok(),
            error: None,
        }
    }

    pub fn failure(request_id: String, error: MawvError) -> Self {
        Self {
            protocol: PROTOCOL_VERSION.into(),
            request_id,
            ok: false,
            result: None,
            error: Some(ErrorResponse {
                code: error.code,
                message: error.message.into_owned(),
                details: error.details,
            }),
        }
    }
}
