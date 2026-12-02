//! Pure-sync Sans-I/O state machines for opening `.cetra` files and `.ctpk` packs.
//!
//! A machine never performs I/O. [`OpenMachine::poll`] / [`PackOpenMachine::poll`] report the byte
//! range the caller must read next (`NeedRange`), and the caller feeds the bytes back with `feed`.
//! The parsing and validation live in the prefix/finish steps of `reader::meta` and
//! `payload::pack`; the machines only sequence them, so blocking, `Send` async and `wasm32`
//! callers share one implementation.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;

use crate::FormatError;
use crate::payload::pack::{
    PackOpenPrefix, PackToc, pack_open_finish, pack_open_prefix, pack_open_tail_range,
};
use crate::reader::{
    CetraFileMeta, CetraOpenPrefix, cetra_open_finish, cetra_open_prefix, cetra_open_tail_range,
};

/// Output of a completed [`OpenMachine`].
///
/// Manual `Debug` logs the metadata summary, `tail_start` and `tail.len()` only, never the tail bytes.
#[derive(Clone)]
pub struct OpenedCetraMeta {
    pub meta: CetraFileMeta,
    /// Start offset of the initial tail prefetch (`tail_start..file_len`).
    pub tail_start: u64,
    /// Raw bytes of the initial tail prefetch.
    pub tail: Bytes,
}

impl fmt::Debug for OpenedCetraMeta {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedCetraMeta")
            .field("meta", &self.meta)
            .field("tail_start", &self.tail_start)
            .field("tail_len", &self.tail.len())
            .finish()
    }
}

/// One step of an [`OpenMachine`].
#[derive(Debug)]
pub enum OpenStep {
    NeedRange(Range<u64>),
    Done(Box<OpenedCetraMeta>),
}

enum OpenState {
    NeedTail {
        range: Range<u64>,
    },
    NeedBody {
        prefix: CetraOpenPrefix,
        tail: Bytes,
        range: Range<u64>,
    },
    Ready(Box<OpenedCetraMeta>),
    Finished,
    Failed,
}

impl OpenState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedTail { .. } => "NeedTail",
            Self::NeedBody { .. } => "NeedBody",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync `.cetra` open: the hot tail read (1 GET, or 2 when the tail hint is too small).
pub struct OpenMachine {
    file_len: u64,
    tail_hint: Option<u32>,
    state: OpenState,
}

impl fmt::Debug for OpenMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenMachine")
            .field("file_len", &self.file_len)
            .field("tail_hint", &self.tail_hint)
            .field("state", &self.state.name())
            .finish()
    }
}

impl OpenMachine {
    /// Validates `file_len` and computes the initial tail range.
    pub fn new(file_len: u64, tail_hint: Option<u32>) -> Result<Self, FormatError> {
        let range = cetra_open_tail_range(file_len, tail_hint)?;
        Ok(Self {
            file_len,
            tail_hint,
            state: OpenState::NeedTail { range },
        })
    }

    /// Returns the range the caller must read next, or the finished result.
    pub fn poll(&mut self) -> Result<OpenStep, FormatError> {
        match &self.state {
            OpenState::NeedTail { range } | OpenState::NeedBody { range, .. } => {
                Ok(OpenStep::NeedRange(range.clone()))
            }
            OpenState::Ready(_) => {
                match std::mem::replace(&mut self.state, OpenState::Finished) {
                    OpenState::Ready(opened) => Ok(OpenStep::Done(opened)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "open machine polled after completion",
                    }),
                }
            }
            OpenState::Finished | OpenState::Failed => Err(FormatError::Corrupt {
                reason: "open machine polled after completion",
            }),
        }
    }

    /// Feeds the bytes of the range last returned by [`poll`](Self::poll).
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, OpenState::Failed) {
            OpenState::NeedTail { range } => {
                let prefix = cetra_open_prefix(self.file_len, range.start, &bytes)?;
                match prefix.body_range.clone() {
                    None => {
                        let meta = cetra_open_finish(&prefix, self.file_len, &bytes, None)?;
                        self.state = OpenState::Ready(Box::new(OpenedCetraMeta {
                            meta,
                            tail_start: prefix.tail_start,
                            tail: bytes,
                        }));
                    }
                    Some(body_range) => {
                        self.state = OpenState::NeedBody {
                            prefix,
                            tail: bytes,
                            range: body_range,
                        };
                    }
                }
                Ok(())
            }
            OpenState::NeedBody {
                prefix,
                tail,
                range: _,
            } => {
                let meta = cetra_open_finish(&prefix, self.file_len, &tail, Some(&bytes))?;
                self.state = OpenState::Ready(Box::new(OpenedCetraMeta {
                    meta,
                    tail_start: prefix.tail_start,
                    tail,
                }));
                Ok(())
            }
            other => {
                let reason = "open machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }
}

/// Output of a completed [`PackOpenMachine`] (built by `pack_open_finish`).
///
/// Manual `Debug` logs sizes and counts only, never the inline or retained bytes.
#[derive(Clone)]
pub struct OpenedPackToc {
    pub toc: Arc<PackToc>,
    pub file_len: u64,
    pub data_end: u64,
    /// Present iff `is_remote && tail_start < data_end && tail.len() <= MAX_RETAINED_TAIL_BYTES`.
    pub retained_tail: Option<(u64, Bytes)>,
    pub(crate) inline_dict_framed: Option<Bytes>,
    pub(crate) inline_posting: Option<Bytes>,
    pub(crate) inline_trigram: Option<Bytes>,
    pub(crate) inline_edge_table: Option<Bytes>,
}

impl fmt::Debug for OpenedPackToc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenedPackToc")
            .field("file_len", &self.file_len)
            .field("data_end", &self.data_end)
            .field(
                "retained_tail_len",
                &self.retained_tail.as_ref().map(|(_, t)| t.len()),
            )
            .field(
                "inline_dict_framed_len",
                &self.inline_dict_framed.as_ref().map(Bytes::len),
            )
            .field(
                "inline_posting_len",
                &self.inline_posting.as_ref().map(Bytes::len),
            )
            .field(
                "inline_trigram_len",
                &self.inline_trigram.as_ref().map(Bytes::len),
            )
            .field(
                "inline_edge_table_len",
                &self.inline_edge_table.as_ref().map(Bytes::len),
            )
            .field("frame_count", &self.toc.frames.len())
            .field("chunk_count", &self.toc.chunks.len())
            .finish()
    }
}

/// One step of a [`PackOpenMachine`].
#[derive(Debug)]
pub enum PackOpenStep {
    NeedRange(Range<u64>),
    Done(OpenedPackToc),
}

enum PackOpenState {
    NeedTail {
        range: Range<u64>,
    },
    NeedBody {
        prefix: PackOpenPrefix,
        tail_start: u64,
        tail: Bytes,
        range: Range<u64>,
    },
    Ready(OpenedPackToc),
    Finished,
    Failed,
}

impl PackOpenState {
    fn name(&self) -> &'static str {
        match self {
            Self::NeedTail { .. } => "NeedTail",
            Self::NeedBody { .. } => "NeedBody",
            Self::Ready(_) => "Ready",
            Self::Finished => "Finished",
            Self::Failed => "Failed",
        }
    }
}

/// Pure-sync `.ctpk` open: the tail read (1 GET, or 2 when the tail hint is too small).
pub struct PackOpenMachine {
    file_len: u64,
    is_remote: bool,
    tail_hint: Option<u32>,
    state: PackOpenState,
}

impl fmt::Debug for PackOpenMachine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackOpenMachine")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .field("tail_hint", &self.tail_hint)
            .field("state", &self.state.name())
            .finish()
    }
}

impl PackOpenMachine {
    /// Validates `file_len` and computes the initial tail range.
    pub fn new(
        file_len: u64,
        is_remote: bool,
        tail_hint: Option<u32>,
    ) -> Result<Self, FormatError> {
        let range = pack_open_tail_range(file_len, is_remote, tail_hint)?;
        Ok(Self {
            file_len,
            is_remote,
            tail_hint,
            state: PackOpenState::NeedTail { range },
        })
    }

    /// Returns the range the caller must read next, or the finished result.
    pub fn poll(&mut self) -> Result<PackOpenStep, FormatError> {
        match &self.state {
            PackOpenState::NeedTail { range } | PackOpenState::NeedBody { range, .. } => {
                Ok(PackOpenStep::NeedRange(range.clone()))
            }
            PackOpenState::Ready(_) => {
                match std::mem::replace(&mut self.state, PackOpenState::Finished) {
                    PackOpenState::Ready(opened) => Ok(PackOpenStep::Done(opened)),
                    // Unreachable: the match above only enters this arm in `Ready`.
                    _ => Err(FormatError::Corrupt {
                        reason: "open machine polled after completion",
                    }),
                }
            }
            PackOpenState::Finished | PackOpenState::Failed => Err(FormatError::Corrupt {
                reason: "open machine polled after completion",
            }),
        }
    }

    /// Feeds the bytes of the range last returned by [`poll`](Self::poll).
    pub fn feed(&mut self, bytes: Bytes) -> Result<(), FormatError> {
        match std::mem::replace(&mut self.state, PackOpenState::Failed) {
            PackOpenState::NeedTail { range } => {
                let prefix = pack_open_prefix(self.file_len, range.start, &bytes)?;
                match prefix.body_range.clone() {
                    None => {
                        let opened = pack_open_finish(
                            &prefix,
                            self.file_len,
                            self.is_remote,
                            range.start,
                            bytes,
                            None,
                        )?;
                        self.state = PackOpenState::Ready(opened);
                    }
                    Some(body_range) => {
                        self.state = PackOpenState::NeedBody {
                            prefix,
                            tail_start: range.start,
                            tail: bytes,
                            range: body_range,
                        };
                    }
                }
                Ok(())
            }
            PackOpenState::NeedBody {
                prefix,
                tail_start,
                tail,
                range: _,
            } => {
                let opened = pack_open_finish(
                    &prefix,
                    self.file_len,
                    self.is_remote,
                    tail_start,
                    tail,
                    Some(&bytes),
                )?;
                self.state = PackOpenState::Ready(opened);
                Ok(())
            }
            other => {
                let reason = "open machine fed when not awaiting input";
                self.state = other;
                Err(FormatError::Corrupt { reason })
            }
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
const _: fn() = || {
    fn assert_send<T: Send>() {}
    assert_send::<OpenedCetraMeta>();
    assert_send::<OpenStep>();
    assert_send::<OpenMachine>();
    assert_send::<OpenedPackToc>();
    assert_send::<PackOpenStep>();
    assert_send::<PackOpenMachine>();
};

#[cfg(test)]
pub(crate) mod tests {
    #[cfg(feature = "write")]
    use std::io::Cursor;
    #[cfg(feature = "write")]
    use std::ops::Range;
    #[cfg(feature = "write")]
    use std::sync::Arc;

    #[cfg(feature = "write")]
    use bytes::Bytes;

    #[cfg(feature = "write")]
    use super::{OpenMachine, OpenStep, OpenedCetraMeta};
    #[cfg(feature = "write")]
    use crate::FormatError;
    #[cfg(feature = "write")]
    use crate::column::{DecodedBatch, DecodedColumn, DecodedFlat, DecodedFlatColumn, Utf8Buffer};
    #[cfg(feature = "write")]
    use crate::format::{DEFAULT_TAIL_HINT, POSTSCRIPT_LEN};
    #[cfg(feature = "write")]
    use crate::io::{RangeReader, SliceReader};
    #[cfg(feature = "write")]
    use crate::reader::CetraFileMeta;
    #[cfg(feature = "write")]
    use crate::types::{FormatField, FormatSchema, PhysicalType};

    /// Writes a small `.cetra` file with no packs (rows of `id` and a padded `input`).
    #[cfg(feature = "write")]
    pub(crate) fn small_cetra_bytes() -> Vec<u8> {
        let schema = Arc::new(
            FormatSchema::try_new(vec![
                FormatField::new("id", PhysicalType::Int64, false),
                FormatField::new("input", PhysicalType::Utf8, true),
            ])
            .unwrap(),
        );
        let n = 4usize;
        let pad = "x".repeat(350);
        let inputs: Vec<String> = (0..n).map(|i| format!("{pad}_{i}")).collect();
        let refs: Vec<&str> = inputs.iter().map(String::as_str).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64((0..n as i64).collect()), None)
                        .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(Utf8Buffer::try_from_slices(refs).unwrap()),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();
        let opts = crate::writer::test_spans_write_options(crate::WriteProfile::L1Compact);
        let mut bytes = Vec::new();
        let mut w = crate::writer::CetraWriter::new(
            Cursor::new(&mut bytes),
            Arc::clone(&schema),
            opts,
            None,
        )
        .unwrap();
        w.write_batch(&batch).unwrap();
        w.finish().unwrap();
        bytes
    }

    /// Drives an [`OpenMachine`] over `reader`, returning every range it asked for and the result.
    #[cfg(feature = "write")]
    fn drive(reader: &SliceReader, tail_hint: Option<u32>) -> (Vec<Range<u64>>, OpenedCetraMeta) {
        let mut machine = OpenMachine::new(reader.file_len(), tail_hint).unwrap();
        let mut ranges = Vec::new();
        loop {
            match machine.poll().unwrap() {
                OpenStep::NeedRange(range) => {
                    ranges.push(range.clone());
                    machine.feed(reader.read_range(range).unwrap()).unwrap();
                }
                OpenStep::Done(opened) => return (ranges, *opened),
            }
        }
    }

    #[cfg(feature = "write")]
    fn assert_same_meta(a: &CetraFileMeta, b: &CetraFileMeta) {
        assert_eq!(a.file_len, b.file_len);
        assert_eq!(a.postscript, b.postscript);
        assert_eq!(a.schema_meta, b.schema_meta);
        assert_eq!(format!("{:?}", a.col_dir), format!("{:?}", b.col_dir));
        assert_eq!(format!("{:?}", a.rg_dir), format!("{:?}", b.rg_dir));
        assert_eq!(format!("{:?}", a.block_dir), format!("{:?}", b.block_dir));
        assert_eq!(a.hot_bloom_bytes, b.hot_bloom_bytes);
        assert_eq!(a.hot_dict_bytes, b.hot_dict_bytes);
        assert_eq!(format!("{:?}", a.lazy_dir), format!("{:?}", b.lazy_dir));
        assert_eq!(a.hot_tail_start, b.hot_tail_start);
        assert_eq!(a.phys_col_types, b.phys_col_types);
    }

    #[cfg(feature = "write")]
    #[test]
    fn open_machine_1_get_and_2_get_fallback_match_cetra_reader() {
        let bytes = small_cetra_bytes();
        let file_len = bytes.len() as u64;
        let reader = SliceReader::new(bytes);

        // Default hint: one range, the whole small file.
        let (ranges, default_open) = drive(&reader, None);
        assert_eq!(ranges.len(), 1);
        assert_eq!(
            ranges[0],
            file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT))..file_len
        );

        // Hint smaller than the hot tail: a second range fetches the body.
        let (small_ranges, small_open) = drive(&reader, Some(POSTSCRIPT_LEN as u32));
        assert_eq!(small_ranges.len(), 2);
        let hot_tail_start = default_open.meta.hot_tail_start;
        assert_eq!(
            small_ranges[1],
            hot_tail_start..file_len - POSTSCRIPT_LEN as u64
        );
        assert_same_meta(&default_open.meta, &small_open.meta);
        assert_eq!(
            default_open.tail_start,
            file_len.saturating_sub(u64::from(DEFAULT_TAIL_HINT))
        );

        // The public `read_from` (driver over the same machine) agrees with both.
        let direct = CetraFileMeta::read_from(&reader, None).unwrap();
        assert_same_meta(&default_open.meta, &direct);
    }

    #[cfg(feature = "write")]
    #[test]
    fn open_machine_errors_and_state_transitions() {
        let bytes = small_cetra_bytes();
        let file_len = bytes.len() as u64;
        let reader = SliceReader::new(bytes.clone());

        // poll is idempotent while a range is pending.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let first = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        match m.poll().unwrap() {
            OpenStep::NeedRange(r) => assert_eq!(r, first),
            OpenStep::Done(_) => panic!("expected the same range"),
        }

        // A short tail is rejected with today's reason.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let short_tail = reader.read_range(first).unwrap();
        let err = m
            .feed(short_tail.slice(..short_tail.len() - 1))
            .unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short read on cetra postscript"
            }
        ));
        // A failed feed leaves the machine failed: poll and feed both return Corrupt.
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));

        // A short body is rejected with today's reason.
        let mut m = OpenMachine::new(file_len, Some(POSTSCRIPT_LEN as u32)).unwrap();
        let tail = reader
            .read_range(match m.poll().unwrap() {
                OpenStep::NeedRange(r) => r,
                OpenStep::Done(_) => panic!("expected a range"),
            })
            .unwrap();
        m.feed(tail).unwrap();
        let body_range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a body range"),
        };
        let body = reader.read_range(body_range).unwrap();
        let err = m.feed(body.slice(..body.len() - 1)).unwrap_err();
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "short follow-up read on hot tail body"
            }
        ));

        // A flipped hot-tail byte is a checksum mismatch.
        let meta = CetraFileMeta::read_from(&reader, None).unwrap();
        let mut corrupt = bytes;
        let flip = (meta.hot_tail_start + 1) as usize;
        corrupt[flip] ^= 0xFF;
        let corrupt_reader = SliceReader::new(corrupt);
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        let err = m
            .feed(corrupt_reader.read_range(range).unwrap())
            .unwrap_err();
        assert!(matches!(err, FormatError::ChecksumMismatch { .. }));

        // poll and feed after completion return Corrupt.
        let mut m = OpenMachine::new(file_len, None).unwrap();
        let range = match m.poll().unwrap() {
            OpenStep::NeedRange(r) => r,
            OpenStep::Done(_) => panic!("expected a range"),
        };
        m.feed(reader.read_range(range).unwrap()).unwrap();
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
        let OpenStep::Done(_) = m.poll().unwrap() else {
            panic!("expected Done");
        };
        assert!(matches!(m.poll(), Err(FormatError::Corrupt { .. })));
        assert!(matches!(
            m.feed(Bytes::new()),
            Err(FormatError::Corrupt { .. })
        ));
    }
}
