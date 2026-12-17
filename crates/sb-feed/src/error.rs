//! Errors returned by the feed.

/// Anything the feed can fail with.
#[derive(Debug, thiserror::Error)]
pub enum FeedError {
    /// An HTTP request failed or returned a non-success status.
    #[error("http: {0}")]
    Http(String),
    /// A websocket operation failed.
    #[error("websocket: {0}")]
    Ws(String),
    /// Upstream sent something that does not parse as the expected type.
    #[error("decode: {0}")]
    Decode(String),
    /// Reading a recording failed.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Upstream dropped the connection when this coin was subscribed; it is quarantined.
    #[error("upstream rejected the subscription for {0}")]
    Rejected(String),
    /// The coin was unsubscribed while a subscribe was still waiting.
    #[error("subscription for {0} was cancelled")]
    Cancelled(String),
    /// A recording directory cannot be written or read as asked (see [`crate::archive`]).
    #[error("{0}")]
    Recording(String),
    /// The feed task has stopped.
    #[error("feed is shut down")]
    Closed,
}
