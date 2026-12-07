use thiserror::Error;
use velodesk_protocol::ProtocolError;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("protocol error: {0}")]
    Protocol(#[from] ProtocolError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("STUN error: {0}")]
    Stun(&'static str),

    #[error("NAT hole punching timed out with no reachable candidate")]
    PunchTimeout,
}

pub type Result<T> = std::result::Result<T, TransportError>;
