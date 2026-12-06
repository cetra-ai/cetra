//! Bounded-memory staging buffer that spills transparently from RAM to an anonymous temp file.

use std::fmt;
use std::io::Write;

use crate::FormatError;

/// Default RAM threshold (32 MiB) before spilling staged embedded `.ctpk` bytes to a temp file.
pub const DEFAULT_EMBEDDED_PACK_SPILL_BYTES: usize = 32 * 1024 * 1024;

enum SpillState {
    Memory(Vec<u8>),
    #[cfg(not(target_arch = "wasm32"))]
    File {
        file: std::fs::File,
        len: u64,
    },
}

/// Bounded-memory staging buffer implementing [`std::io::Write`].
///
/// Buffers in RAM up to `spill_threshold_bytes`, then spills transparently to an anonymous
/// `tempfile::tempfile()` (`#[cfg(not(target_arch = "wasm32"))]`; RAM-only on `wasm32`)
/// without requiring `Seek` on the final output sink.
pub(crate) struct SpillBuffer {
    threshold: usize,
    state: SpillState,
}

impl fmt::Debug for SpillBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpillBuffer")
            .field("threshold", &self.threshold)
            .field("len", &self.len())
            .field("is_spilled", &self.is_spilled())
            .finish()
    }
}

impl SpillBuffer {
    pub(crate) fn new(spill_threshold_bytes: usize) -> Self {
        Self {
            threshold: spill_threshold_bytes,
            state: SpillState::Memory(Vec::new()),
        }
    }

    pub(crate) fn len(&self) -> u64 {
        match &self.state {
            SpillState::Memory(buf) => buf.len() as u64,
            #[cfg(not(target_arch = "wasm32"))]
            SpillState::File { len, .. } => *len,
        }
    }

    pub(crate) fn is_spilled(&self) -> bool {
        match &self.state {
            SpillState::Memory(_) => false,
            #[cfg(not(target_arch = "wasm32"))]
            SpillState::File { .. } => true,
        }
    }

    /// Streams all staged bytes into `out` via a 64 KiB copy buffer (rewinding temp file to 0
    /// before streaming; never reloads a spilled file into RAM).
    pub(crate) fn copy_into<W: Write>(&mut self, out: &mut W) -> Result<u64, FormatError> {
        match &mut self.state {
            SpillState::Memory(buf) => {
                out.write_all(buf)?;
                Ok(buf.len() as u64)
            }
            #[cfg(not(target_arch = "wasm32"))]
            SpillState::File { file, len } => {
                use std::io::{Read, Seek, SeekFrom};

                file.flush()?;
                file.seek(SeekFrom::Start(0))?;
                let mut copy_buf = vec![0u8; 64 * 1024];
                let mut copied = 0u64;
                loop {
                    let n = match file.read(&mut copy_buf) {
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) => return Err(e.into()),
                    };
                    if n == 0 {
                        break;
                    }
                    out.write_all(&copy_buf[..n])?;
                    copied = copied
                        .checked_add(n as u64)
                        .ok_or(FormatError::BoundsExceeded {
                            reason: "spill buffer copy length overflows u64",
                        })?;
                }
                if copied != *len {
                    return Err(FormatError::Corrupt {
                        reason: "spill file byte count mismatch during copy",
                    });
                }
                Ok(copied)
            }
        }
    }
}

impl Write for SpillBuffer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.state {
            SpillState::Memory(mem) => {
                let fits_ram = mem
                    .len()
                    .checked_add(buf.len())
                    .is_some_and(|total| total <= self.threshold);
                if fits_ram {
                    mem.extend_from_slice(buf);
                    return Ok(buf.len());
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let mut file = tempfile::tempfile()?;
                    file.write_all(mem)?;
                    file.write_all(buf)?;
                    let total_len = (mem.len() as u64)
                        .checked_add(buf.len() as u64)
                        .ok_or_else(|| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "spill buffer length overflow",
                            )
                        })?;
                    self.state = SpillState::File {
                        file,
                        len: total_len,
                    };
                    Ok(buf.len())
                }
                #[cfg(target_arch = "wasm32")]
                {
                    mem.extend_from_slice(buf);
                    Ok(buf.len())
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            SpillState::File { file, len } => {
                let n = file.write(buf)?;
                *len = len.checked_add(n as u64).ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "spill buffer length overflow",
                    )
                })?;
                Ok(n)
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.state {
            SpillState::Memory(_) => Ok(()),
            #[cfg(not(target_arch = "wasm32"))]
            SpillState::File { file, .. } => file.flush(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[cfg(not(miri))]
    #[test]
    fn spill_buffer_transitions_from_memory_to_tempfile_and_copies_exact_bytes() {
        let mut spill = SpillBuffer::new(64);
        assert!(!spill.is_spilled());
        assert_eq!(spill.len(), 0);

        let head = vec![0xA5u8; 48];
        spill.write_all(&head).unwrap();
        assert!(!spill.is_spilled());
        assert_eq!(spill.len(), 48);

        let mut expected = head;
        let rest: Vec<u8> = (0..(4096 - 48))
            .map(|i| ((i * 13 + 7) & 0xFF) as u8)
            .collect();
        // Write across the 64-byte threshold, then append additional spilled writes.
        spill.write_all(&rest[..512]).unwrap();
        assert!(spill.is_spilled());
        spill.write_all(&rest[512..]).unwrap();
        spill.flush().unwrap();
        expected.extend_from_slice(&rest);

        assert!(spill.is_spilled());
        assert_eq!(spill.len(), 4096);
        let dbg = format!("{spill:?}");
        assert!(dbg.contains("is_spilled: true"));
        assert!(dbg.contains("len: 4096"));

        let mut out = Vec::new();
        let copied = spill.copy_into(&mut out).unwrap();
        assert_eq!(copied, 4096);
        assert_eq!(out, expected);

        // Rewinding allows clean subsequent copy_into calls too.
        let mut out2 = Vec::new();
        let copied2 = spill.copy_into(&mut out2).unwrap();
        assert_eq!(copied2, 4096);
        assert_eq!(out2, expected);
    }
}
