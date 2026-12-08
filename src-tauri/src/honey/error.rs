use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Typed IPC-safe error enum shared across all Honey backend modules.
#[derive(
    Debug,
    Clone,
    PartialEq,
    Eq,
    thiserror::Error,
    serde::Serialize,
    serde::Deserialize,
    specta::Type,
)]
#[serde(tag = "code", content = "details")]
pub enum HoneyError {
    #[error("user consent required: {0}")]
    ConsentRequired(String),
    #[error("action outside locked region: {0}")]
    OutOfRegion(String),
    #[error("target window lost: {0}")]
    WindowLost(String),
    #[error("target window moved: {0}")]
    WindowMoved(String),
    #[error("cua-driver sidecar unavailable: {0}")]
    SidecarUnavailable(String),
    #[error("cua-driver contract version mismatch: {0}")]
    ContractMismatch(String),
    #[error("adapter policy denied action: {0}")]
    AdapterDenied(String),
    #[error("adapter unavailable: {0}")]
    AdapterUnavailable(String),
    #[error("database error: {0}")]
    Database(String),
    #[error("I/O error: {0}")]
    Io(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("channel conflict: {0}")]
    ChannelConflict(String),
    #[error("circuit breaker open: {0}")]
    CircuitOpen(String),
    #[error("invalid workflow state: {0}")]
    WorkflowState(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub type HoneyResult<T> = Result<T, HoneyError>;

impl From<std::io::Error> for HoneyError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

impl From<rusqlite::Error> for HoneyError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error.to_string())
    }
}

impl From<anyhow::Error> for HoneyError {
    fn from(error: anyhow::Error) -> Self {
        Self::Internal(error.to_string())
    }
}

/// Time source I/O port injected into Honey services for deterministic testing.
pub trait Clock: Send + Sync {
    fn now_unix_ms(&self) -> i64;
}

/// Production wall-clock implementation backed by [`SystemTime`].
#[derive(Debug, Default)]
pub struct SystemClock;

impl SystemClock {
    pub fn arc() -> Arc<dyn Clock> {
        Arc::new(Self)
    }
}

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
            Err(_) => 0,
        }
    }
}

#[cfg(test)]
#[derive(Debug)]
pub struct FixedClock(pub std::sync::atomic::AtomicI64);

#[cfg(test)]
impl FixedClock {
    pub fn new(initial_ms: i64) -> Self {
        Self(std::sync::atomic::AtomicI64::new(initial_ms))
    }

    pub fn advance_ms(&self, delta_ms: i64) -> i64 {
        self.0
            .fetch_add(delta_ms, std::sync::atomic::Ordering::SeqCst)
            + delta_ms
    }
}

#[cfg(test)]
impl Clock for FixedClock {
    fn now_unix_ms(&self) -> i64 {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}
