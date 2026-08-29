use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, MawvError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    NotFound,
    AlreadyExists,
    MergeConflict,
    ScopeViolation,
    ScopeAmbiguous,
    RefMoved,
    StaleView,
    UnsupportedRepoFeature,
    DerivedLayerRequired,
    ActivationFailed,
    RollbackFailed,
    RunnerUnhealthy,
    Busy,
    PermissionDenied,
    AdapterUnavailable,
    SessionDisconnected,
    SessionStale,
    RuntimeNotActive,
    EndpointUnavailable,
    ObserverUnavailable,
    ArtifactTooLarge,
    Internal,
}

#[derive(Debug, Error)]
#[error("{message}")]
pub struct MawvError {
    pub code: ErrorCode,
    pub message: Cow<'static, str>,
    pub details: Option<serde_json::Value>,
}

impl MawvError {
    pub fn new(code: ErrorCode, message: impl Into<Cow<'static, str>>) -> Self {
        Self {
            code,
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: impl Serialize) -> Self {
        self.details = serde_json::to_value(details).ok();
        self
    }

    pub fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(ErrorCode::Internal, error.to_string())
    }
}

impl From<std::io::Error> for MawvError {
    fn from(value: std::io::Error) -> Self {
        Self::internal(value)
    }
}

impl From<rusqlite::Error> for MawvError {
    fn from(value: rusqlite::Error) -> Self {
        Self::internal(value)
    }
}

impl From<serde_json::Error> for MawvError {
    fn from(value: serde_json::Error) -> Self {
        Self::internal(value)
    }
}

impl From<toml::de::Error> for MawvError {
    fn from(value: toml::de::Error) -> Self {
        Self::new(
            ErrorCode::InvalidRequest,
            format!("invalid .mawv.toml: {value}"),
        )
    }
}
