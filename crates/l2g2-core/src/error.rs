//! Error types for `l2g2-core`.

use std::fmt;

use crate::types::ZFrame;

/// Result alias for `l2g2-core` operations.
pub type Result<T> = std::result::Result<T, L2g2Error>;

/// Structured error returned by `L2G2` container/section decoding and file loading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum L2g2Error {
    Io(String),
    Format(String),
    FileTooLarge { len: u64, max: u64 },
    FrameMismatch { expected: ZFrame, actual: ZFrame },
    CrcMismatch { scope: &'static str, expected: u32, actual: u32 },
    UnsupportedSection(u16),
    InvalidSurfaceTag(u8),
}

impl L2g2Error {
    #[inline]
    pub fn format(msg: impl Into<String>) -> Self {
        Self::Format(msg.into())
    }
}

impl fmt::Display for L2g2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(msg) => write!(f, "L2G2 I/O error: {msg}"),
            Self::Format(msg) => write!(f, "{msg}"),
            Self::FileTooLarge { len, max } => {
                write!(f, "L2G2 file length {len} exceeds MAX_REGION_BYTES {max}")
            }
            Self::FrameMismatch { expected, actual } => {
                write!(f, "L2G2 z_frame mismatch: got {actual:?}, expected {expected:?}")
            }
            Self::CrcMismatch {
                scope,
                expected,
                actual,
            } => write!(
                f,
                "L2G2 {scope} CRC32 mismatch: expected {expected:#010x}, got {actual:#010x}"
            ),
            Self::UnsupportedSection(kind) => {
                write!(f, "L2G2 unknown REQUIRED section kind {kind:#06x}")
            }
            Self::InvalidSurfaceTag(tag) => {
                write!(f, "L2G2 invalid surface_tag {tag} (expected 0..=5)")
            }
        }
    }
}

impl std::error::Error for L2g2Error {}

impl From<std::io::Error> for L2g2Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}
