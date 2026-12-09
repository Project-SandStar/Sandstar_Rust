use thiserror::Error;

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("channel {0} not found")]
    ChannelNotFound(u32),

    #[error("channel capacity exceeded")]
    ChannelCapacityExceeded,

    #[error("table '{0}' not found")]
    TableNotFound(String),

    #[error("table capacity exceeded")]
    TableCapacityExceeded,

    #[error("conversion fault on channel {0}: {1}")]
    ConversionFault(u32, String),

    #[error("hal error: {0}")]
    Hal(#[from] sandstar_hal::HalError),

    #[error("write not supported for channel {0}")]
    WriteNotSupported(u32),

    #[error("invalid write level {0} (must be 1-17)")]
    InvalidWriteLevel(u8),

    #[error("invalid value for channel {0}: not finite")]
    NonFiniteValue(u32),

    /// A finite value that the output cannot take (R-73). The text starts like
    /// `NonFiniteValue` on purpose: REST maps that prefix to 400.
    #[error("invalid value for channel {0}: {1} is outside the output range {2} to {3}")]
    OutputOutOfRange(u32, f64, f64, f64),

    #[error("invalid write duration {1:e} for channel {0} (must be finite, not negative and at most {max} s)", max = crate::priority::MAX_WRITE_DURATION_SECS)]
    InvalidWriteDuration(u32, f64),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("poll capacity exceeded")]
    PollCapacityExceeded,

    #[error("duplicate channel {0}")]
    DuplicateChannel(u32),

    #[error("duplicate table '{0}'")]
    DuplicateTable(String),

    #[error("invalid table file: {0}")]
    InvalidTableFile(String),
}

pub type Result<T> = std::result::Result<T, EngineError>;
