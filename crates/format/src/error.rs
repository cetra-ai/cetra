//! Privacy-safe error types for `cetra-format`.

use std::fmt;

use thiserror::Error;

/// Errors produced by `cetra-format`.
///
/// `Display` and `Debug` intentionally never include payload text, user/session
/// IDs, or map values.
#[derive(Debug, Error)]
pub enum FormatError {
    /// Corrupt container bytes, invalid magic, or malformed structure.
    #[error("corrupt format data: {reason}")]
    Corrupt {
        /// Static diagnostic reason (never payload bytes).
        reason: &'static str,
    },

    /// File or pack format version is unsupported by this reader.
    #[error("unsupported format version {found} (expected {expected})")]
    UnsupportedVersion {
        /// Version found in the file.
        found: u16,
        /// Version supported by this reader.
        expected: u16,
    },

    /// File or pack requires unknown feature bits.
    #[error("unsupported format feature bits: 0x{mask:08x}")]
    UnsupportedFeature {
        /// Unsupported feature bitmask.
        mask: u32,
    },

    /// Untrusted-input limit exceeded before or during allocation.
    #[error("format bounds exceeded: {reason}")]
    BoundsExceeded {
        /// Static diagnostic reason (never payload bytes).
        reason: &'static str,
    },

    /// CRC-32C checksum verification failed.
    #[error("checksum mismatch in {context}")]
    ChecksumMismatch {
        /// Static diagnostic context.
        context: &'static str,
    },

    /// File or pack is encrypted and no decryption key was provided.
    #[error("encryption key required to read encrypted format data")]
    EncryptionRequired,

    /// Schema or column type mismatch between file metadata and request.
    #[error("schema mismatch: {reason}")]
    SchemaMismatch {
        /// Static diagnostic reason.
        reason: &'static str,
    },

    /// Referenced external `.ctpk` chunk pack could not be resolved.
    #[error("missing chunk pack {}", Hex16(*.pack_id))]
    MissingPack {
        /// 128-bit pack identifier.
        pack_id: [u8; 16],
    },

    /// Underlying I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// Transient object-store or transport error (privacy-safe static reason only).
    #[error("store error: {reason}")]
    Store {
        /// Static diagnostic reason (never URLs, endpoints, bucket names, or keys).
        reason: &'static str,
    },

    /// Operation was cancelled cooperatively via a `CancelFlag`.
    #[error("format operation cancelled")]
    Cancelled,

    /// Operation exceeded its `MemoryBudget`.
    #[error("format memory limit exceeded")]
    MemoryExceeded,

    /// Invalid UTF-8 bytes or non-char-boundary offset in string data.
    #[error("invalid utf-8 in format data")]
    InvalidUtf8,

    /// Schema, column length, type, or invariant mismatch.
    #[error("invalid column or batch: {reason}")]
    InvalidBatch {
        /// Static diagnostic reason (never payload bytes).
        reason: &'static str,
    },

    /// Value out of range for a target type or offset width.
    #[error("value overflow: {reason}")]
    Overflow {
        /// Static diagnostic reason.
        reason: &'static str,
    },

    /// Arrow or schema type is unsupported by wire format v1 (e.g., Union, ListView, LargeListView).
    #[error("unsupported type: {reason}")]
    UnsupportedType {
        /// Static diagnostic reason (never payload bytes).
        reason: &'static str,
    },
}

impl FormatError {
    /// Returns `true` for transient object-store/transport errors that must not trigger quarantine.
    #[inline]
    pub fn is_store_error(&self) -> bool {
        matches!(self, Self::Store { .. })
    }

    /// Returns `true` for data corruption, format/schema mismatch, missing pack, or missing/truncated file I/O.
    #[inline]
    pub fn is_corrupt(&self) -> bool {
        match self {
            Self::Corrupt { .. }
            | Self::UnsupportedVersion { .. }
            | Self::UnsupportedFeature { .. }
            | Self::BoundsExceeded { .. }
            | Self::ChecksumMismatch { .. }
            | Self::MissingPack { .. }
            | Self::SchemaMismatch { .. }
            | Self::InvalidUtf8 => true,
            Self::Io(err) => matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::UnexpectedEof
            ),
            Self::Store { .. }
            | Self::Cancelled
            | Self::MemoryExceeded
            | Self::EncryptionRequired
            | Self::InvalidBatch { .. }
            | Self::Overflow { .. }
            | Self::UnsupportedType { .. } => false,
        }
    }
}

struct Hex16([u8; 16]);

impl fmt::Display for Hex16 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn error_classification_is_store_and_is_corrupt() {
        let store_err = FormatError::Store {
            reason: "object store read failed",
        };
        assert!(store_err.is_store_error());
        assert!(!store_err.is_corrupt());
        assert!(store_err.to_string().contains("object store read failed"));

        let cancelled = FormatError::Cancelled;
        assert!(!cancelled.is_store_error());
        assert!(!cancelled.is_corrupt());

        let mem = FormatError::MemoryExceeded;
        assert!(!mem.is_store_error());
        assert!(!mem.is_corrupt());

        let enc = FormatError::EncryptionRequired;
        assert!(!enc.is_store_error());
        assert!(!enc.is_corrupt());

        let invalid_batch = FormatError::InvalidBatch {
            reason: "length mismatch",
        };
        assert!(!invalid_batch.is_store_error());
        assert!(!invalid_batch.is_corrupt());

        let overflow = FormatError::Overflow {
            reason: "offset overflow",
        };
        assert!(!overflow.is_store_error());
        assert!(!overflow.is_corrupt());

        let unsupported = FormatError::UnsupportedType {
            reason: "arrow Union type is unsupported in wire format v1",
        };
        assert!(!unsupported.is_store_error());
        assert!(!unsupported.is_corrupt());
        assert!(
            unsupported
                .to_string()
                .contains("arrow Union type is unsupported in wire format v1")
        );

        let corrupt_variants = [
            FormatError::Corrupt {
                reason: "bad magic",
            },
            FormatError::UnsupportedVersion {
                found: 99,
                expected: 1,
            },
            FormatError::UnsupportedFeature { mask: 0x1 },
            FormatError::BoundsExceeded { reason: "too big" },
            FormatError::ChecksumMismatch { context: "block" },
            FormatError::MissingPack { pack_id: [7u8; 16] },
            FormatError::SchemaMismatch { reason: "mismatch" },
            FormatError::InvalidUtf8,
            FormatError::Io(io::Error::new(io::ErrorKind::NotFound, "gone")),
            FormatError::Io(io::Error::new(io::ErrorKind::UnexpectedEof, "eof")),
        ];
        for err in &corrupt_variants {
            assert!(
                !err.is_store_error(),
                "unexpected is_store_error for {err:?}"
            );
            assert!(err.is_corrupt(), "expected is_corrupt for {err:?}");
        }

        let non_corrupt_io = [
            FormatError::Io(io::Error::new(io::ErrorKind::TimedOut, "timeout")),
            FormatError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied")),
            FormatError::Io(io::Error::new(io::ErrorKind::Interrupted, "interrupted")),
        ];
        for err in &non_corrupt_io {
            assert!(!err.is_store_error());
            assert!(!err.is_corrupt(), "unexpected is_corrupt for {err:?}");
        }
    }
}
