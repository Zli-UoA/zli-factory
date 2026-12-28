use thiserror::Error;

#[derive(Debug, Error)]
pub enum ControlPlaneError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("{0}")]
    InvalidRequest(String),
    #[error("{0}")]
    Validation(String),
    #[error("task not found")]
    NotFound,
    #[error("lease expired")]
    LeaseExpired,
    #[error("lease conflict")]
    LeaseConflict,
    #[error("task is cancelled")]
    TaskCancelled,
    #[error("forge error: {0}")]
    Forge(String),
    #[error("config error: {0}")]
    Config(String),
    #[error("internal error: {0}")]
    Internal(String),
}
