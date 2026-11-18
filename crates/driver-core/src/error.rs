//! Core error type. Every handler returns [`CoreResult`]; the server maps errors to
//! JSON-RPC error objects with the codes from `driver_proto::ErrorCode`.

use driver_proto::{ErrorCode, RpcError};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("{0}")]
    Rpc(RpcError),
    #[error("{0}")]
    Other(#[from] anyhow::Error),
}

pub type CoreResult<T> = Result<T, CoreError>;

impl CoreError {
    pub fn new(code: ErrorCode, msg: impl Into<String>) -> Self {
        CoreError::Rpc(RpcError::new(code, msg))
    }
    pub fn with_data(code: ErrorCode, msg: impl Into<String>, data: Value) -> Self {
        CoreError::Rpc(RpcError::new(code, msg).with_data(data))
    }
    pub fn not_found(what: impl std::fmt::Display) -> Self {
        Self::new(ErrorCode::NotFound, format!("{what} not found"))
    }
    /// `NotFound` with a message of its own.
    pub fn not_found_msg(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, msg)
    }
    pub fn invalid_state(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidState, msg)
    }
    pub fn invalid_params(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidParams, msg)
    }
    pub fn git(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::GitError, msg)
    }
    pub fn backend(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::BackendError, msg)
    }

    pub fn to_rpc(&self) -> RpcError {
        match self {
            CoreError::Rpc(e) => e.clone(),
            CoreError::Other(e) => RpcError::new(ErrorCode::InternalError, format!("{e:#}")),
        }
    }

    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            CoreError::Rpc(e) => e.kind(),
            CoreError::Other(_) => Some(ErrorCode::InternalError),
        }
    }
}

impl From<rusqlite::Error> for CoreError {
    fn from(e: rusqlite::Error) -> Self {
        CoreError::Other(anyhow::Error::new(e).context("event store"))
    }
}

impl From<std::io::Error> for CoreError {
    fn from(e: std::io::Error) -> Self {
        CoreError::Other(e.into())
    }
}

impl From<serde_json::Error> for CoreError {
    fn from(e: serde_json::Error) -> Self {
        CoreError::Other(e.into())
    }
}

impl From<tokio::task::JoinError> for CoreError {
    fn from(e: tokio::task::JoinError) -> Self {
        CoreError::Other(anyhow::anyhow!("background task failed: {e}"))
    }
}
