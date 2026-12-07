use thiserror::Error;

#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("packet buffer too short: expected at least {expected} bytes, got {actual}")]
    BufferTooShort { expected: usize, actual: usize },

    #[error("unknown message type: 0x{0:02x}")]
    UnknownMsgType(u8),

    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),

    #[error("payload too large: {actual} bytes exceeds max {max}")]
    PayloadTooLarge { actual: usize, max: usize },

    #[error("invalid field value: {0}")]
    InvalidField(&'static str),

    #[error("invalid 9-digit device id: {0}")]
    InvalidDeviceId(u32),

    #[error("cryptographic operation failed: {0}")]
    Crypto(&'static str),

    #[error("replay packet rejected for msg_type={msg_type:?} seq={seq}")]
    ReplayDetected { msg_type: u8, seq: u64 },

    #[error("peer identity signature verification failed")]
    InvalidSignature,

    #[error("authentication failed")]
    AuthFailed,

    #[error("FEC operation failed: {0}")]
    Fec(String),

    #[error("compression/decompression failed: {0}")]
    Compression(String),
}

pub type Result<T> = std::result::Result<T, ProtocolError>;
