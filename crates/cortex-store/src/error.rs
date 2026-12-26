pub type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(
        "the index was written by a newer version of Hippocampus (schema {found}, this build \
         supports {supported}). Upgrade, or delete the index and let it rebuild."
    )]
    SchemaFromFuture { found: i64, supported: i64 },

    #[error("a stored value could not be interpreted: {0}")]
    Corrupt(String),

    #[error(transparent)]
    Core(#[from] cortex_core::Error),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("could not serialise value: {0}")]
    Json(#[from] serde_json::Error),

    /// A backup that would not fit, refused before it wrote a byte (D133).
    #[error(
        "not enough disk space for a {kind} backup: it needs about {needed_mib} MiB and must leave \
         {reserve_mib} MiB free, but {free_mib} MiB are available. Free space or lower `keep`."
    )]
    NoSpace {
        kind: &'static str,
        needed_mib: u64,
        reserve_mib: u64,
        free_mib: u64,
    },
}

impl StoreError {
    /// Whether another writer held the database for longer than `busy_timeout`. Worth trying again.
    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            StoreError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy
        )
    }

    pub fn corrupt(msg: impl Into<String>) -> Self {
        StoreError::Corrupt(msg.into())
    }
}
