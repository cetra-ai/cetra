//! [`AsyncRangeReader`] and [`AsyncPackResolver`] backed by an `object_store` [`ObjectStore`].
//!
//! Compiled only with the `object_store` feature. The store is supplied by the caller (S3, R2,
//! GCS, Azure, HTTP, local files or in-memory); this module adds no cloud, TLS or runtime
//! dependency of its own.
//!
//! It also parses case-preserving `hf://` URLs ([`HfUrl`]) and resolves Hugging Face bearer
//! tokens ([`resolve_hf_bearer_token`]).

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use object_store::path::{Path, PathPart};
use object_store::{GetOptions, GetRange, ObjectStore, ObjectStoreExt};

use crate::async_io::{AsyncPackResolver, AsyncRangeReader, BoxFuture};
use crate::error::FormatError;
use crate::format::{DEFAULT_TAIL_HINT, validate_relative_pack_path};
use crate::io::validate_range;
use crate::payload::pack::PACK_DEFAULT_TAIL_HINT;

/// Default maximum concurrent in-flight `get_range` requests per `read_ranges` / split call.
pub const DEFAULT_OBJECT_STORE_MAX_CONCURRENCY: usize =
    crate::async_io::DEFAULT_ASYNC_IO_CONCURRENCY;
/// Default maximum byte span (2 MiB) per HTTP range GET on remote object stores; larger spans
/// are split into parallel sub-GETs to saturate WAN connections.
pub const DEFAULT_REMOTE_MAX_RANGE_BYTES: u64 = 2 * 1024 * 1024;

/// [`AsyncRangeReader`] backed by one object in an [`ObjectStore`] (S3, R2, GCS, Azure, HTTP,
/// local files or in-memory).
/// Manual privacy-safe `fmt::Debug` (logs lengths, flags and tuning knobs only, never the location or bytes).
pub struct ObjectStoreRangeReader {
    store: Arc<dyn ObjectStore>,
    location: Path,
    file_len: u64,
    is_remote: bool,
    /// Present when this reader backs an external `.ctpk` pack, so `NotFound` maps to
    /// `FormatError::MissingPack { pack_id }`.
    pack_id: Option<[u8; 16]>,
    /// Optional validated trailing slice `[tail_start..file_len)` captured during 1-RTT suffix open.
    cached_tail: Option<(u64, Bytes)>,
    /// Max concurrent `get_range` requests (clamped `>= 1`).
    max_concurrency: usize,
    /// Max bytes per single `get_range` when `is_remote && !use_store_get_ranges` (`0` disables splitting).
    max_range_bytes: u64,
    /// When `true`, delegates `read_ranges` to `store.get_ranges` (for custom caching stores
    /// that rely on batch-level deduplication). Default: `false` (direct concurrent `get_range`).
    use_store_get_ranges: bool,
}

impl fmt::Debug for ObjectStoreRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStoreRangeReader")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .field("is_pack", &self.pack_id.is_some())
            .field("cached_tail_len", &self.cached_tail_len())
            .field("max_concurrency", &self.max_concurrency)
            .field("max_range_bytes", &self.max_range_bytes)
            .field("use_store_get_ranges", &self.use_store_get_ranges)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreRangeReader {
    /// Opens an object in 1 RTT via a suffix-range tail read of [`DEFAULT_TAIL_HINT`] bytes
    /// (falling back to `store.head(&location)` when suffix ranges are unsupported or invalid).
    /// Maps `object_store::Error::NotFound` to `FormatError::Corrupt { reason: "object not found" }`
    /// and all other errors to `FormatError::Store { reason: "object store head failed" }`.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        location: Path,
        is_remote: bool,
    ) -> Result<Self, FormatError> {
        Self::open_with_tail_hint(store, location, is_remote, DEFAULT_TAIL_HINT).await
    }

    /// Like [`Self::open`], requesting a trailing suffix of `tail_hint` bytes (falling back to
    /// `HEAD` when `tail_hint == 0` or suffix ranges are unsupported/invalid).
    pub async fn open_with_tail_hint(
        store: Arc<dyn ObjectStore>,
        location: Path,
        is_remote: bool,
        tail_hint: u32,
    ) -> Result<Self, FormatError> {
        open_with_suffix_or_head(store, location, is_remote, tail_hint, false, [0; 16]).await
    }

    /// Zero-I/O constructor when `file_len` and a validated trailing slice are already fetched.
    fn from_cached_tail(
        store: Arc<dyn ObjectStore>,
        location: Path,
        file_len: u64,
        is_remote: bool,
        tail_start: u64,
        tail_bytes: Bytes,
    ) -> Self {
        Self {
            store,
            location,
            file_len,
            is_remote,
            pack_id: None,
            cached_tail: Some((tail_start, tail_bytes)),
            max_concurrency: DEFAULT_OBJECT_STORE_MAX_CONCURRENCY,
            max_range_bytes: DEFAULT_REMOTE_MAX_RANGE_BYTES,
            use_store_get_ranges: false,
        }
    }

    /// Zero-I/O constructor when `file_len` is already known (e.g. from a catalog or `head` call).
    pub fn with_len(
        store: Arc<dyn ObjectStore>,
        location: Path,
        file_len: u64,
        is_remote: bool,
    ) -> Self {
        Self {
            store,
            location,
            file_len,
            is_remote,
            pack_id: None,
            cached_tail: None,
            max_concurrency: DEFAULT_OBJECT_STORE_MAX_CONCURRENCY,
            max_range_bytes: DEFAULT_REMOTE_MAX_RANGE_BYTES,
            use_store_get_ranges: false,
        }
    }

    /// Sets the maximum concurrent in-flight `get_range` requests (clamped `>= 1`).
    #[must_use]
    pub fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency.max(1);
        self
    }

    /// Sets the maximum byte span per single `get_range` when `is_remote && !use_store_get_ranges`
    /// (`0` disables splitting).
    #[must_use]
    pub fn with_max_range_bytes(mut self, max_range_bytes: u64) -> Self {
        self.max_range_bytes = max_range_bytes;
        self
    }

    /// When `true`, delegates `read_ranges` to `store.get_ranges` (for custom caching stores
    /// that rely on batch-level deduplication). Default is `false` (direct concurrent `get_range`).
    #[must_use]
    pub fn with_store_get_ranges(mut self, enabled: bool) -> Self {
        self.use_store_get_ranges = enabled;
        self
    }

    fn slice_cached_tail(&self, range: &Range<u64>) -> Option<Bytes> {
        let (tail_start, tail) = self.cached_tail.as_ref()?;
        if range.start >= *tail_start && range.end <= self.file_len {
            let start = usize::try_from(range.start - *tail_start).ok()?;
            let end = usize::try_from(range.end - *tail_start).ok()?;
            if end <= tail.len() {
                return Some(tail.slice(start..end));
            }
        }
        None
    }

    fn trim_straddling_tail(&self, range: Range<u64>) -> (Range<u64>, Option<Bytes>) {
        if let Some((tail_start, tail)) = &self.cached_tail
            && range.start < *tail_start
            && range.end > *tail_start
            && let Ok(suffix_len) = usize::try_from(range.end - *tail_start)
            && suffix_len <= tail.len()
        {
            return (range.start..*tail_start, Some(tail.slice(..suffix_len)));
        }
        (range, None)
    }

    fn should_split(&self, range: &Range<u64>) -> bool {
        !self.use_store_get_ranges
            && self.is_remote
            && self.max_range_bytes > 0
            && (range.end - range.start) > self.max_range_bytes
    }

    fn with_pack_id(mut self, pack_id: [u8; 16]) -> Self {
        self.pack_id = Some(pack_id);
        self
    }

    fn map_read_error(&self, err: &object_store::Error) -> FormatError {
        if let Some(pack_id) = self.pack_id
            && matches!(err, object_store::Error::NotFound { .. })
        {
            return FormatError::MissingPack { pack_id };
        }
        map_store_error(err, "object store read failed")
    }

    fn fetch_one_checked(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
        Box::pin(async move {
            let expected = range.end - range.start;
            let bytes = self
                .store
                .get_range(&self.location, range)
                .await
                .map_err(|e| self.map_read_error(&e))?;
            if bytes.len() as u64 != expected {
                return Err(FormatError::Corrupt {
                    reason: "short object store range read",
                });
            }
            Ok(bytes)
        })
    }
}

async fn open_with_suffix_or_head(
    store: Arc<dyn ObjectStore>,
    location: Path,
    is_remote: bool,
    tail_hint: u32,
    is_pack: bool,
    pack_id: [u8; 16],
) -> Result<ObjectStoreRangeReader, FormatError> {
    if tail_hint > 0 {
        let opts = GetOptions {
            range: Some(GetRange::Suffix(u64::from(tail_hint))),
            ..GetOptions::default()
        };
        match store.get_opts(&location, opts).await {
            Ok(result) => {
                let file_len = result.meta.size;
                let range = result.range.clone();
                // Bounds-check `range` BEFORE draining the stream so a non-compliant proxy
                // ignoring `Range: bytes=-N` with a 200 OK never buffers a full large object.
                let valid_range = range.end == file_len
                    && range.start < range.end
                    && (range.end - range.start) <= u64::from(tail_hint);
                if valid_range
                    && let Ok(bytes) = result.bytes().await
                    && bytes.len() as u64 == range.end - range.start
                {
                    return Ok(ObjectStoreRangeReader {
                        store,
                        location,
                        file_len,
                        is_remote,
                        pack_id: is_pack.then_some(pack_id),
                        cached_tail: Some((range.start, bytes)),
                        max_concurrency: DEFAULT_OBJECT_STORE_MAX_CONCURRENCY,
                        max_range_bytes: DEFAULT_REMOTE_MAX_RANGE_BYTES,
                        use_store_get_ranges: false,
                    });
                }
            }
            Err(object_store::Error::NotFound { .. }) => {
                return Err(if is_pack {
                    FormatError::MissingPack { pack_id }
                } else {
                    FormatError::Corrupt {
                        reason: "object not found",
                    }
                });
            }
            Err(_) => {}
        }
    }

    match store.head(&location).await {
        Ok(meta) => {
            let reader = ObjectStoreRangeReader::with_len(store, location, meta.size, is_remote);
            Ok(if is_pack {
                reader.with_pack_id(pack_id)
            } else {
                reader
            })
        }
        Err(object_store::Error::NotFound { .. }) => Err(if is_pack {
            FormatError::MissingPack { pack_id }
        } else {
            FormatError::Corrupt {
                reason: "object not found",
            }
        }),
        Err(e) => Err(map_store_error(&e, "object store head failed")),
    }
}

fn checked_capacity(total_len: u64) -> Result<usize, FormatError> {
    usize::try_from(total_len)
        .ok()
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or(FormatError::BoundsExceeded {
            reason: "object store range exceeds usize",
        })
}

fn join_bytes(prefix: &[u8], suffix: &[u8]) -> Result<Bytes, FormatError> {
    let total = prefix
        .len()
        .checked_add(suffix.len())
        .and_then(|n| checked_capacity(n as u64).ok())
        .ok_or(FormatError::BoundsExceeded {
            reason: "object store range exceeds usize",
        })?;
    let mut joined = BytesMut::with_capacity(total);
    joined.extend_from_slice(prefix);
    joined.extend_from_slice(suffix);
    Ok(joined.freeze())
}

fn concat_chunks(
    chunks: Vec<Bytes>,
    wire_len: u64,
    suffix: Option<&[u8]>,
) -> Result<Bytes, FormatError> {
    let suffix_len = suffix.map_or(0u64, |s| s.len() as u64);
    let total_u64 = wire_len
        .checked_add(suffix_len)
        .ok_or(FormatError::BoundsExceeded {
            reason: "object store range exceeds usize",
        })?;
    let total = checked_capacity(total_u64)?;
    let mut joined = BytesMut::with_capacity(total);
    for chunk in chunks {
        joined.extend_from_slice(&chunk);
    }
    if let Some(s) = suffix {
        joined.extend_from_slice(s);
    }
    Ok(joined.freeze())
}

fn push_split_ranges(range: Range<u64>, max_range_bytes: u64, out: &mut Vec<Range<u64>>) {
    debug_assert!(max_range_bytes > 0);
    let mut start = range.start;
    while start < range.end {
        let end = start.saturating_add(max_range_bytes).min(range.end);
        out.push(start..end);
        start = end;
    }
}

struct WireItem {
    slot: usize,
    range: Range<u64>,
    suffix: Option<Bytes>,
}

impl AsyncRangeReader for ObjectStoreRangeReader {
    fn file_len(&self) -> u64 {
        self.file_len
    }

    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
        Box::pin(async move {
            validate_range(&range, self.file_len)?;
            checked_capacity(range.end - range.start)?;
            if range.start == range.end {
                return Ok(Bytes::new());
            }
            if let Some(cached) = self.slice_cached_tail(&range) {
                return Ok(cached);
            }
            let (wire_range, suffix) = self.trim_straddling_tail(range);
            if self.should_split(&wire_range) {
                let total_len = wire_range.end - wire_range.start;
                let mut sub_ranges = Vec::new();
                push_split_ranges(wire_range, self.max_range_bytes, &mut sub_ranges);
                let tasks: Vec<_> = sub_ranges
                    .into_iter()
                    .map(|sub| move || self.fetch_one_checked(sub))
                    .collect();
                let chunks =
                    crate::async_io::run_bounded_concurrent(tasks, self.max_concurrency, None)
                        .await?;
                concat_chunks(chunks, total_len, suffix.as_deref())
            } else {
                let wire_buf = self.fetch_one_checked(wire_range).await?;
                match suffix {
                    None => Ok(wire_buf),
                    Some(suffix) => join_bytes(&wire_buf, &suffix),
                }
            }
        })
    }

    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
    ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
        Box::pin(async move {
            for range in ranges {
                validate_range(range, self.file_len)?;
                checked_capacity(range.end - range.start)?;
            }
            if ranges.is_empty() {
                return Ok(Vec::new());
            }

            // Empty ranges and full cached-tail hits never reach the store.
            let mut out = vec![Bytes::new(); ranges.len()];
            let mut wire_items: Vec<WireItem> = Vec::with_capacity(ranges.len());
            for (slot, range) in ranges.iter().enumerate() {
                if range.start == range.end {
                    continue;
                }
                if let Some(cached) = self.slice_cached_tail(range) {
                    out[slot] = cached;
                    continue;
                }
                let (wire_range, suffix) = self.trim_straddling_tail(range.clone());
                wire_items.push(WireItem {
                    slot,
                    range: wire_range,
                    suffix,
                });
            }
            if wire_items.is_empty() {
                return Ok(out);
            }

            if self.use_store_get_ranges {
                let wire_ranges: Vec<Range<u64>> =
                    wire_items.iter().map(|item| item.range.clone()).collect();
                let fetched = self
                    .store
                    .get_ranges(&self.location, &wire_ranges)
                    .await
                    .map_err(|e| self.map_read_error(&e))?;
                if fetched.len() != wire_ranges.len() {
                    return Err(FormatError::Corrupt {
                        reason: "short object store range read",
                    });
                }
                for (bytes, range) in fetched.iter().zip(wire_ranges.iter()) {
                    if bytes.len() as u64 != range.end - range.start {
                        return Err(FormatError::Corrupt {
                            reason: "short object store range read",
                        });
                    }
                }
                for (item, wire_buf) in wire_items.into_iter().zip(fetched) {
                    out[item.slot] = match item.suffix {
                        None => wire_buf,
                        Some(suffix) => join_bytes(&wire_buf, &suffix)?,
                    };
                }
            } else {
                let mut sub_ranges: Vec<Range<u64>> = Vec::with_capacity(wire_items.len());
                let mut counts: Vec<usize> = Vec::with_capacity(wire_items.len());
                for item in &wire_items {
                    if self.should_split(&item.range) {
                        let before = sub_ranges.len();
                        push_split_ranges(
                            item.range.clone(),
                            self.max_range_bytes,
                            &mut sub_ranges,
                        );
                        counts.push(sub_ranges.len() - before);
                    } else {
                        sub_ranges.push(item.range.clone());
                        counts.push(1);
                    }
                }
                let sub_bufs = if sub_ranges.len() == 1 {
                    let single = sub_ranges.into_iter().next().ok_or(FormatError::Corrupt {
                        reason: "missing object store range",
                    })?;
                    vec![self.fetch_one_checked(single).await?]
                } else {
                    let tasks: Vec<_> = sub_ranges
                        .into_iter()
                        .map(|sub| move || self.fetch_one_checked(sub))
                        .collect();
                    crate::async_io::run_bounded_concurrent(tasks, self.max_concurrency, None)
                        .await?
                };
                let mut sub_iter = sub_bufs.into_iter();
                for (item, count) in wire_items.into_iter().zip(counts) {
                    out[item.slot] = if count == 1 {
                        let wire_buf = sub_iter.next().ok_or(FormatError::Corrupt {
                            reason: "missing concurrent object store result",
                        })?;
                        match item.suffix {
                            None => wire_buf,
                            Some(suffix) => join_bytes(&wire_buf, &suffix)?,
                        }
                    } else {
                        let chunks: Vec<Bytes> = sub_iter.by_ref().take(count).collect();
                        if chunks.len() != count {
                            return Err(FormatError::Corrupt {
                                reason: "missing concurrent object store result",
                            });
                        }
                        concat_chunks(
                            chunks,
                            item.range.end - item.range.start,
                            item.suffix.as_deref(),
                        )?
                    };
                }
            }
            Ok(out)
        })
    }

    fn is_remote(&self) -> bool {
        self.is_remote
    }

    fn cached_tail_len(&self) -> Option<u32> {
        self.cached_tail
            .as_ref()
            .and_then(|(_, bytes)| u32::try_from(bytes.len()).ok())
    }
}

/// [`AsyncPackResolver`] that resolves `<parent_prefix>/<relative_path>` inside the same
/// [`ObjectStore`] as the `.cetra` file.
/// Manual privacy-safe `fmt::Debug` (logs flags and tuning knobs only, never the prefix or paths).
pub struct ObjectStorePackResolver {
    store: Arc<dyn ObjectStore>,
    parent: Path,
    is_remote: bool,
    max_concurrency: usize,
    max_range_bytes: u64,
    use_store_get_ranges: bool,
}

impl fmt::Debug for ObjectStorePackResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStorePackResolver")
            .field("is_remote", &self.is_remote)
            .field("max_concurrency", &self.max_concurrency)
            .field("max_range_bytes", &self.max_range_bytes)
            .field("use_store_get_ranges", &self.use_store_get_ranges)
            .finish_non_exhaustive()
    }
}

impl ObjectStorePackResolver {
    /// Resolves external packs next to `cetra_location`: the parent prefix is
    /// `cetra_location.parent()`, or the store root for a root-level object.
    pub fn for_cetra_location(
        store: Arc<dyn ObjectStore>,
        cetra_location: &Path,
        is_remote: bool,
    ) -> Self {
        let parent = cetra_location.parent().unwrap_or(Path::ROOT);
        Self {
            store,
            parent,
            is_remote,
            max_concurrency: DEFAULT_OBJECT_STORE_MAX_CONCURRENCY,
            max_range_bytes: DEFAULT_REMOTE_MAX_RANGE_BYTES,
            use_store_get_ranges: false,
        }
    }

    /// Sets the maximum concurrent in-flight `get_range` requests for opened pack readers (clamped `>= 1`).
    #[must_use]
    pub fn with_max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency.max(1);
        self
    }

    /// Sets the maximum byte span per single `get_range` on remote pack readers (`0` disables splitting).
    #[must_use]
    pub fn with_max_range_bytes(mut self, max_range_bytes: u64) -> Self {
        self.max_range_bytes = max_range_bytes;
        self
    }

    /// When `true`, opened pack readers delegate `read_ranges` to `store.get_ranges`.
    #[must_use]
    pub fn with_store_get_ranges(mut self, enabled: bool) -> Self {
        self.use_store_get_ranges = enabled;
        self
    }

    fn resolve_pack_path(&self, relative_path: &str) -> Result<Path, FormatError> {
        validate_relative_pack_path(relative_path)?;
        if relative_path.split('/').any(|seg| {
            is_encoded_dot_segment(seg) || has_encoded_separator(seg) || seg.contains("%00")
        }) {
            return Err(FormatError::Corrupt {
                reason: "invalid relative pack path segment",
            });
        }
        // Each segment is parsed on its own: a whole `"packs/p0.ctpk"` string is not one
        // path part, and `PathPart::from` would re-encode `%` and `~`.
        let mut pack_path = self.parent.clone();
        for seg in relative_path.split('/') {
            let part = PathPart::parse(seg).map_err(|_| FormatError::Corrupt {
                reason: "invalid relative pack path segment",
            })?;
            pack_path = pack_path.join(part);
        }
        Ok(pack_path)
    }

    fn configure_reader(
        &self,
        reader: ObjectStoreRangeReader,
        pack_id: [u8; 16],
    ) -> Arc<dyn AsyncRangeReader> {
        Arc::new(
            reader
                .with_pack_id(pack_id)
                .with_max_concurrency(self.max_concurrency)
                .with_max_range_bytes(self.max_range_bytes)
                .with_store_get_ranges(self.use_store_get_ranges),
        )
    }
}

impl AsyncPackResolver for ObjectStorePackResolver {
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        Box::pin(async move {
            let pack_path = self.resolve_pack_path(relative_path)?;
            let reader = open_with_suffix_or_head(
                Arc::clone(&self.store),
                pack_path,
                self.is_remote,
                PACK_DEFAULT_TAIL_HINT,
                true,
                pack_id,
            )
            .await?;
            Ok(self.configure_reader(reader, pack_id))
        })
    }

    fn open_pack_with_hint<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
        hint: Option<&'a crate::format::ExternalPackHint>,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        Box::pin(async move {
            let pack_path = self.resolve_pack_path(relative_path)?;
            if let Some(hint) = hint
                && hint.inline_toc.is_some()
            {
                return Ok(self.configure_reader(
                    ObjectStoreRangeReader::with_len(
                        Arc::clone(&self.store),
                        pack_path,
                        hint.file_len,
                        self.is_remote,
                    ),
                    pack_id,
                ));
            }
            if let Some(hint) = hint
                && let Some(hint_start) = crate::async_io::hinted_pack_tail_start(hint)
            {
                let requested = hint_start..hint.file_len;
                let opts = GetOptions {
                    range: Some(GetRange::Bounded(requested.clone())),
                    ..GetOptions::default()
                };
                match self.store.get_opts(&pack_path, opts).await {
                    Err(object_store::Error::NotFound { .. }) => {
                        return Err(FormatError::MissingPack { pack_id });
                    }
                    Ok(result) => {
                        // Validate size and exact returned range BEFORE draining bytes so a
                        // stale hint or range-ignoring proxy never buffers the whole object.
                        if result.meta.size == hint.file_len && result.range == requested {
                            let bytes = result
                                .bytes()
                                .await
                                .map_err(|e| map_store_error(&e, "object store read failed"))?;
                            if bytes.len() as u64 == hint.file_len - hint_start {
                                return Ok(self.configure_reader(
                                    ObjectStoreRangeReader::from_cached_tail(
                                        Arc::clone(&self.store),
                                        pack_path,
                                        hint.file_len,
                                        self.is_remote,
                                        hint_start,
                                        bytes,
                                    ),
                                    pack_id,
                                ));
                            }
                        }
                    }
                    Err(_) => {}
                }
            }
            let reader = open_with_suffix_or_head(
                Arc::clone(&self.store),
                pack_path,
                self.is_remote,
                PACK_DEFAULT_TAIL_HINT,
                true,
                pack_id,
            )
            .await?;
            Ok(self.configure_reader(reader, pack_id))
        })
    }
}

/// Maps an `object_store` error to a privacy-safe [`FormatError`]. `NotFound` becomes
/// `Corrupt` (`"object not found"`); every other variant becomes `Store` with `fallback_reason`.
/// The error text is never formatted: it can name buckets, endpoints or keys.
fn map_store_error(err: &object_store::Error, fallback_reason: &'static str) -> FormatError {
    match err {
        object_store::Error::NotFound { .. } => FormatError::Corrupt {
            reason: "object not found",
        },
        _ => FormatError::Store {
            reason: fallback_reason,
        },
    }
}

const HF_BASE_URL: &str = "https://huggingface.co";

/// Returns `true` for characters that never belong in an `hf://` URL.
fn is_rejected_hf_char(c: char) -> bool {
    c.is_ascii_control() || c.is_ascii_whitespace() || matches!(c, '\\' | '?' | '#')
}

fn invalid_resolved_url() -> FormatError {
    FormatError::Corrupt {
        reason: "invalid resolved huggingface https url",
    }
}

/// `true` for a percent-encoded dot segment (`%2e`, `%2e%2e`, `.%2e`, `%2e.`, case-insensitive).
/// WHATWG URL parsing collapses these, so they are rejected wherever a path part is built.
fn is_encoded_dot_segment(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "%2e" | "%2e%2e" | ".%2e" | "%2e."
    )
}

/// `true` for a percent-encoded `/` or `\` (`%2f`, `%5c`, case-insensitive). An encoded separator
/// must never turn one segment into several.
fn has_encoded_separator(seg: &str) -> bool {
    let lower = seg.to_ascii_lowercase();
    lower.contains("%2f") || lower.contains("%5c")
}

/// [`validate_hf_segment`] plus the encoded-separator rule, for org, repo and path segments.
/// A revision is exempt: `refs%2Fpr%2F1` is a valid ref name (see [`validate_hf_rev_segment`]).
fn validate_hf_name_segment(seg: &str) -> Result<(), FormatError> {
    validate_hf_segment(seg)?;
    if has_encoded_separator(seg) {
        return Err(FormatError::Corrupt {
            reason: "hf url segment contains an encoded separator",
        });
    }
    Ok(())
}

/// [`validate_hf_segment`] for a revision. A revision may hold `%2F` between ref parts
/// (`refs%2Fpr%2F1`, `feature%2Fv2`), but no `%5C`, and no `%2F`-separated part may be empty or a
/// dot segment, so a ref cannot climb out of `resolve/<rev>/`.
fn validate_hf_rev_segment(rev: &str) -> Result<(), FormatError> {
    validate_hf_segment(rev)?;
    let lower = rev.to_ascii_lowercase();
    if lower.contains("%5c") {
        return Err(FormatError::Corrupt {
            reason: "hf revision contains an encoded backslash",
        });
    }
    for part in lower.split("%2f") {
        if part.is_empty() || part == "." || part == ".." || is_encoded_dot_segment(part) {
            return Err(FormatError::Corrupt {
                reason: "hf revision contains an invalid ref part",
            });
        }
    }
    Ok(())
}

/// Validates one `/`-separated segment of an `hf://` URL or a sibling path.
fn validate_hf_segment(seg: &str) -> Result<(), FormatError> {
    if seg.is_empty() {
        return Err(FormatError::Corrupt {
            reason: "hf url contains an empty segment",
        });
    }
    if seg.chars().any(is_rejected_hf_char) {
        return Err(FormatError::Corrupt {
            reason: "hf url segment contains a forbidden character",
        });
    }
    if seg == "." || seg == ".." {
        return Err(FormatError::Corrupt {
            reason: "hf url segment is a dot segment",
        });
    }
    // A NUL byte has no place in a URL path; the encoded form is rejected the same way.
    if seg.to_ascii_lowercase().contains("%00") {
        return Err(FormatError::Corrupt {
            reason: "hf url segment contains an encoded NUL byte",
        });
    }
    // WHATWG URL parsing collapses encoded dot segments, so reject them too.
    if is_encoded_dot_segment(seg) {
        return Err(FormatError::Corrupt {
            reason: "hf url segment is an encoded dot segment",
        });
    }
    Ok(())
}

/// Checks that `https_url` is exactly the canonical form of `object_path` under `huggingface.co`,
/// so that `url::Url` neither strips, re-encodes nor collapses any part of it.
fn validate_resolved_hf_https_url(https_url: &str, object_path: &str) -> Result<(), FormatError> {
    let parsed = url::Url::parse(https_url).map_err(|_| invalid_resolved_url())?;
    let canonical = parsed.scheme() == "https"
        && parsed.host_str() == Some("huggingface.co")
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && parsed.port().is_none()
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.path() == format!("/{object_path}")
        && parsed.as_str() == https_url;
    if canonical {
        Ok(())
    } else {
        Err(invalid_resolved_url())
    }
}

/// Parsed Hugging Face Hub URL (case-preserving: NEVER passes `<org>` through `url::Url` host
/// lowercasing!).
///
/// Supported forms:
/// - `hf://datasets/<org>/<repo>[@<rev>]/<path>` -> `https://huggingface.co/datasets/<org>/<repo>/resolve/<rev_or_main>/<path>`
/// - `hf://spaces/<org>/<repo>[@<rev>]/<path>`   -> `https://huggingface.co/spaces/<org>/<repo>/resolve/<rev_or_main>/<path>`
/// - `hf://<org>/<repo>[@<rev>]/<path>` (models) -> `https://huggingface.co/<org>/<repo>/resolve/<rev_or_main>/<path>`
///
/// Rejects empty segments, `.`/`..` and percent-encoded dot-segment traversal (`%2e`, `%2e%2e`,
/// `.%2e`, `%2e.`, case-insensitive), backslashes, ASCII control characters, ASCII whitespace,
/// `?` queries, `#` fragments, empty `<rev>`, empty `<path>`, and any URL where `url::Url::parse`
/// normalizes or rejects the resolved HTTPS URL (`parsed.as_str() != https_url`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HfUrl {
    /// Base HTTPS origin (`"https://huggingface.co"`).
    pub base_url: String,
    /// Object path relative to `base_url` (e.g. `"datasets/OpenAssistant/oasst2/resolve/main/data/part-0.cetra"`).
    pub object_path: String,
    /// Full HTTPS URL (`format!("{}/{}", base_url, object_path)`), guaranteed equal to `url::Url::parse(&https_url)?.as_str()`.
    pub https_url: String,
}

impl HfUrl {
    /// Parses an `hf://` URL while preserving exact case of `<org>`, `<repo>`, `<rev>`, and `<path>`.
    pub fn parse(raw: &str) -> Result<Self, FormatError> {
        let rest = raw.strip_prefix("hf://").ok_or(FormatError::Corrupt {
            reason: "hf url must start with hf://",
        })?;
        if rest.chars().any(is_rejected_hf_char) {
            return Err(FormatError::Corrupt {
                reason: "hf url contains a forbidden character",
            });
        }

        let segs: Vec<&str> = rest.split('/').collect();
        let (bucket, body): (Option<&str>, &[&str]) = match segs.first().copied() {
            Some("datasets") => (Some("datasets"), &segs[1..]),
            Some("spaces") => (Some("spaces"), &segs[1..]),
            _ => (None, &segs[..]),
        };
        let [org, repo_and_rev, path_segments @ ..] = body else {
            return Err(FormatError::Corrupt {
                reason: "hf url must have an org, a repo and a path",
            });
        };
        if path_segments.is_empty() {
            return Err(FormatError::Corrupt {
                reason: "hf url must have a path inside the repo",
            });
        }

        validate_hf_name_segment(org)?;
        if org.contains('@') {
            return Err(FormatError::Corrupt {
                reason: "hf org cannot contain @",
            });
        }
        let (repo, rev) = match repo_and_rev.split_once('@') {
            Some((repo, rev)) => {
                validate_hf_name_segment(repo)?;
                validate_hf_rev_segment(rev)?;
                if rev.contains('@') {
                    return Err(FormatError::Corrupt {
                        reason: "hf revision cannot contain @",
                    });
                }
                (repo, rev)
            }
            None => {
                validate_hf_name_segment(repo_and_rev)?;
                (*repo_and_rev, "main")
            }
        };
        for seg in path_segments.iter().copied() {
            validate_hf_name_segment(seg)?;
        }

        let mut parts: Vec<&str> = Vec::with_capacity(body.len() + 3);
        parts.extend(bucket);
        parts.extend([*org, repo, "resolve", rev]);
        parts.extend(path_segments.iter().copied());
        let object_path = parts.join("/");
        let https_url = format!("{HF_BASE_URL}/{object_path}");
        validate_resolved_hf_https_url(&https_url, &object_path)?;
        Ok(Self {
            base_url: HF_BASE_URL.to_owned(),
            object_path,
            https_url,
        })
    }

    /// Resolves `relative_path` against this `HfUrl`'s parent directory.
    /// Structurally validates `self.base_url == "https://huggingface.co"` and `self.object_path`
    /// (`[datasets|spaces, ] <org>, <repo>, "resolve", <rev>, <path_segments...>`, `path_segments.len() >= 1`),
    /// validates `relative_path` via `validate_relative_pack_path` PLUS the `HfUrl` segment/character
    /// rules (rejecting ASCII control chars, ASCII whitespace, `?`, `#`, percent-encoded dot
    /// segments `%2e`/`%2e%2e`/`.%2e`/`%2e.`, and encoded slashes/backslashes `%2f`/`%5c`), joins onto
    /// the parent path, and re-validates via `url::Url::parse` (`parsed.as_str() == https_url`).
    pub fn resolve_sibling(&self, relative_path: &str) -> Result<Self, FormatError> {
        if self.base_url != HF_BASE_URL {
            return Err(FormatError::Corrupt {
                reason: "invalid hf base_url",
            });
        }

        let segs: Vec<&str> = self.object_path.split('/').collect();
        let idx = usize::from(matches!(segs.first().copied(), Some("datasets" | "spaces")));
        if segs.len() < idx + 5
            || segs[idx + 2] != "resolve"
            || segs[idx].contains('@')
            || segs[idx + 1].contains('@')
            || segs[idx + 3].contains('@')
        {
            return Err(FormatError::Corrupt {
                reason: "invalid hf object_path",
            });
        }
        // Each segment is checked in its role: org, repo, revision and path parts.
        validate_hf_name_segment(segs[idx])?;
        validate_hf_name_segment(segs[idx + 1])?;
        validate_hf_rev_segment(segs[idx + 3])?;
        for seg in &segs[idx + 4..] {
            validate_hf_name_segment(seg)?;
        }

        validate_relative_pack_path(relative_path)?;
        for seg in relative_path.split('/') {
            validate_hf_segment(seg)?;
            // Defense in depth: an encoded separator must never turn one segment into several.
            if has_encoded_separator(seg) {
                return Err(FormatError::Corrupt {
                    reason: "relative hf path contains an encoded separator",
                });
            }
        }

        let parent = segs[..segs.len() - 1].join("/");
        let object_path = format!("{parent}/{relative_path}");
        let https_url = format!("{HF_BASE_URL}/{object_path}");
        validate_resolved_hf_https_url(&https_url, &object_path)?;
        Ok(Self {
            base_url: self.base_url.clone(),
            object_path,
            https_url,
        })
    }
}

/// Resolves a Hugging Face bearer token from `explicit_token`, falling back to `HF_TOKEN`, then
/// `HUGGING_FACE_HUB_TOKEN`, trimming whitespace and ignoring empty/whitespace-only values so
/// `HF_TOKEN=""` falls through cleanly to `None`.
pub fn resolve_hf_bearer_token(explicit_token: Option<&str>) -> Option<String> {
    // An explicit, non-blank token wins without reading the environment.
    if let Some(token) = explicit_token
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Some(token.to_owned());
    }
    resolve_hf_bearer_token_from(
        explicit_token,
        std::env::var("HF_TOKEN").ok().as_deref(),
        std::env::var("HUGGING_FACE_HUB_TOKEN").ok().as_deref(),
    )
}

/// Pure precedence logic behind [`resolve_hf_bearer_token`]: the first non-empty trimmed value wins.
fn resolve_hf_bearer_token_from(
    explicit_token: Option<&str>,
    hf_token: Option<&str>,
    legacy_token: Option<&str>,
) -> Option<String> {
    [explicit_token, hf_token, legacy_token]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|token| !token.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::{
        CopyOptions, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutPayload, PutResult,
    };

    use super::*;

    /// How [`MockStore`] answers `get_opts`, and so `head`, `get_range` and `get_ranges`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MockMode {
        /// Delegates to the in-memory store.
        Passthrough,
        /// Every read fails with a non-`NotFound` error whose text names the object.
        FailGet,
        /// Ranged reads return one byte fewer than requested.
        ShortGet,
        /// `get_ranges` returns one element fewer than asked for.
        DropLastRange,
        /// `get_ranges` returns the second element one byte short.
        ShortSecondRange,
        /// Every read is `NotFound`.
        NotFound,
    }

    /// Wraps an [`InMemory`] store and injects the failures in [`MockMode`].
    #[derive(Debug)]
    struct MockStore {
        inner: InMemory,
        mode: MockMode,
    }

    impl fmt::Display for MockStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("MockStore")
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for MockStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            match self.mode {
                MockMode::DropLastRange => {
                    let mut out = self.inner.get_ranges(location, ranges).await?;
                    out.pop();
                    Ok(out)
                }
                MockMode::ShortSecondRange => {
                    let mut out = self.inner.get_ranges(location, ranges).await?;
                    if let Some(second) = out.get_mut(1) {
                        *second = second.slice(..second.len().saturating_sub(1));
                    }
                    Ok(out)
                }
                _ => {
                    // Sequential reads go through `get_opts`, so the per-read modes apply.
                    let mut out = Vec::with_capacity(ranges.len());
                    for range in ranges {
                        out.push(self.get_range(location, range.clone()).await?);
                    }
                    Ok(out)
                }
            }
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            match self.mode {
                MockMode::Passthrough | MockMode::DropLastRange | MockMode::ShortSecondRange => {
                    self.inner.get_opts(location, options).await
                }
                MockMode::NotFound => Err(object_store::Error::NotFound {
                    path: "secret/object.cetra".to_owned(),
                    source: "not in the mock".into(),
                }),
                MockMode::FailGet => Err(object_store::Error::Generic {
                    store: "MockStore",
                    source: "injected failure for secret/object.cetra".into(),
                }),
                MockMode::ShortGet => {
                    let ranged = options.range.is_some();
                    let result = self.inner.get_opts(location, options).await?;
                    if !ranged {
                        return Ok(result);
                    }
                    let meta = result.meta.clone();
                    let range = result.range.clone();
                    let attributes = result.attributes.clone();
                    let bytes = result.bytes().await?;
                    let short = bytes.slice(..bytes.len().saturating_sub(1));
                    Ok(GetResult {
                        payload: GetResultPayload::Stream(
                            futures::stream::once(async move {
                                Ok::<Bytes, object_store::Error>(short)
                            })
                            .boxed(),
                        ),
                        meta,
                        range,
                        attributes,
                    })
                }
            }
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    /// A store over a copy of `inner` (taken after all objects are written) in `mode`.
    fn store_with(mode: MockMode, inner: &InMemory) -> Arc<dyn ObjectStore> {
        Arc::new(MockStore {
            inner: inner.fork(),
            mode,
        })
    }

    fn err_of<T>(result: Result<T, FormatError>) -> FormatError {
        match result {
            Ok(_) => panic!("expected an error"),
            Err(err) => err,
        }
    }

    #[tokio::test]
    async fn object_store_range_reader_empty_oob_errors_and_privacy() {
        let inner = InMemory::new();
        let location = Path::from("datasets/Acme-Org/private/part-0.cetra");
        inner
            .put(&location, PutPayload::from(b"0123456789".to_vec()))
            .await
            .unwrap();
        inner
            .put(
                &Path::parse("datasets/Acme-Org/private/packs/v1~2%20a.ctpk").unwrap(),
                PutPayload::from(b"pack-bytes".to_vec()),
            )
            .await
            .unwrap();
        inner
            .put(
                &Path::parse("datasets/Acme-Org/private/resolve/refs%2Fpr%2F1/x.ctpk").unwrap(),
                PutPayload::from(b"enc-pack!".to_vec()),
            )
            .await
            .unwrap();

        // open, read and ranges on a healthy store.
        let ok_store = store_with(MockMode::Passthrough, &inner);
        let reader = ObjectStoreRangeReader::open(Arc::clone(&ok_store), location.clone(), true)
            .await
            .unwrap();
        assert_eq!(reader.file_len(), 10);
        assert!(reader.is_remote());
        assert_eq!(&reader.read_range(2..5).await.unwrap()[..], b"234");
        assert!(reader.read_range(4..4).await.unwrap().is_empty());
        assert!(matches!(
            reader.read_range(5..11).await,
            Err(FormatError::Corrupt { .. })
        ));
        let batch = reader.read_ranges(&[0..2, 4..4, 8..10]).await.unwrap();
        assert_eq!(&batch[0][..], b"01");
        assert!(batch[1].is_empty());
        assert_eq!(&batch[2][..], b"89");
        assert!(reader.read_ranges(&[]).await.unwrap().is_empty());
        assert!(matches!(
            reader.read_ranges(&[0..1, 9..12]).await,
            Err(FormatError::Corrupt { .. })
        ));
        let debug = format!("{reader:?}");
        assert!(debug.contains("file_len") && !debug.contains("Acme"));

        // NotFound: open and a read of a missing object map to Corrupt.
        let missing = Path::from("datasets/Acme-Org/private/missing.cetra");
        assert!(matches!(
            ObjectStoreRangeReader::open(Arc::clone(&ok_store), missing.clone(), false).await,
            Err(FormatError::Corrupt {
                reason: "object not found"
            })
        ));
        let stale = ObjectStoreRangeReader::with_len(Arc::clone(&ok_store), missing, 10, false);
        assert!(matches!(
            stale.read_range(0..1).await,
            Err(FormatError::Corrupt {
                reason: "object not found"
            })
        ));

        // Mixed empty and non-empty ranges on a healthy store.
        let mixed =
            ObjectStoreRangeReader::with_len(Arc::clone(&ok_store), location.clone(), 10, true);
        let batch = mixed.read_ranges(&[0..0, 2..5]).await.unwrap();
        assert!(batch[0].is_empty());
        assert_eq!(&batch[1][..], b"234");

        // Empty ranges never call the store: a failing store still answers them.
        let failing = store_with(MockMode::FailGet, &inner);
        let quiet =
            ObjectStoreRangeReader::with_len(Arc::clone(&failing), location.clone(), 10, true);
        assert!(quiet.read_range(3..3).await.unwrap().is_empty());
        let batch = quiet.read_ranges(&[0..0, 1..1]).await.unwrap();
        assert_eq!(batch.len(), 2);
        assert!(batch.iter().all(|b| b.is_empty()));

        // A non-NotFound store error maps to Store with a fixed reason that hides the object.
        let open_err = err_of(
            ObjectStoreRangeReader::open(Arc::clone(&failing), location.clone(), true).await,
        );
        assert!(matches!(
            open_err,
            FormatError::Store {
                reason: "object store head failed"
            }
        ));
        assert!(!open_err.to_string().contains("secret"));
        let read_err = err_of(quiet.read_range(0..2).await);
        assert!(matches!(
            read_err,
            FormatError::Store {
                reason: "object store read failed"
            }
        ));
        let ranges_err = err_of(quiet.read_ranges(std::slice::from_ref(&(0..2))).await);
        assert!(matches!(ranges_err, FormatError::Store { .. }));
        assert!(!ranges_err.to_string().contains("secret"));

        // A short read is Corrupt on both paths.
        let short = store_with(MockMode::ShortGet, &inner);
        let short_reader =
            ObjectStoreRangeReader::with_len(Arc::clone(&short), location.clone(), 10, true);
        assert!(matches!(
            short_reader.read_range(2..5).await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));
        assert!(matches!(
            short_reader
                .read_ranges(std::slice::from_ref(&(2..5)))
                .await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));

        // Pack resolution: NotFound is MissingPack; invalid paths are Corrupt.
        let resolver =
            ObjectStorePackResolver::for_cetra_location(Arc::clone(&ok_store), &location, true);
        assert!(matches!(
            resolver.open_pack([9; 16], "missing.ctpk").await,
            Err(FormatError::MissingPack { pack_id }) if pack_id == [9; 16]
        ));
        for bad in ["../evil.ctpk", "/abs.ctpk", "packs/bad\n.ctpk"] {
            assert!(
                matches!(
                    resolver.open_pack([9; 16], bad).await,
                    Err(FormatError::Corrupt { .. })
                ),
                "{bad:?} must be rejected"
            );
        }

        // `~` and `%20` are kept verbatim, not re-encoded.
        let pack = resolver
            .open_pack([9; 16], "packs/v1~2%20a.ctpk")
            .await
            .unwrap();
        assert_eq!(pack.file_len(), 10);
        assert_eq!(&pack.read_range(0..10).await.unwrap()[..], b"pack-bytes");

        // An already percent-encoded parent prefix is not encoded a second time.
        let enc_location =
            Path::parse("datasets/Acme-Org/private/resolve/refs%2Fpr%2F1/part-0.cetra").unwrap();
        let enc = ObjectStorePackResolver::for_cetra_location(
            Arc::clone(&ok_store),
            &enc_location,
            false,
        );
        assert!(enc.open_pack([8; 16], "x.ctpk").await.is_ok());

        // Store failures in pack resolution map to Store, and Debug never logs paths.
        let failing_resolver =
            ObjectStorePackResolver::for_cetra_location(Arc::clone(&failing), &location, true);
        let pack_err = err_of(failing_resolver.open_pack([9; 16], "x.ctpk").await);
        assert!(matches!(
            pack_err,
            FormatError::Store {
                reason: "object store head failed"
            }
        ));
        let resolver_debug = format!("{resolver:?}");
        assert!(resolver_debug.contains("is_remote"));
        assert!(!resolver_debug.contains("Acme") && !resolver_debug.contains("private"));
    }

    #[tokio::test]
    async fn object_store_range_reads_reject_short_results_and_missing_objects() {
        let inner = InMemory::new();
        let location = Path::from("datasets/Acme-Org/private/part-0.cetra");
        inner
            .put(&location, PutPayload::from(b"0123456789".to_vec()))
            .await
            .unwrap();

        // `get_ranges` answers one element fewer than asked: a single short range and a
        // multi-range batch both fail.
        let dropped = ObjectStoreRangeReader::with_len(
            store_with(MockMode::DropLastRange, &inner),
            location.clone(),
            10,
            true,
        )
        .with_store_get_ranges(true);
        assert!(matches!(
            dropped.read_ranges(std::slice::from_ref(&(2..5))).await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));
        assert!(matches!(
            dropped.read_ranges(&[0..2, 4..6]).await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));

        // A multi-range batch whose second range comes back one byte short.
        let second_short = ObjectStoreRangeReader::with_len(
            store_with(MockMode::ShortSecondRange, &inner),
            location.clone(),
            10,
            true,
        )
        .with_store_get_ranges(true);
        assert!(matches!(
            second_short.read_ranges(&[0..2, 4..6]).await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));

        // NotFound through the range reads maps to `Corrupt`, with no object name.
        let missing = ObjectStoreRangeReader::with_len(
            store_with(MockMode::NotFound, &inner),
            location.clone(),
            10,
            true,
        );
        assert!(matches!(
            missing.read_range(0..2).await,
            Err(FormatError::Corrupt {
                reason: "object not found"
            })
        ));
        assert!(matches!(
            missing.read_ranges(std::slice::from_ref(&(0..2))).await,
            Err(FormatError::Corrupt {
                reason: "object not found"
            })
        ));
        let multi_err = err_of(missing.read_ranges(&[0..2, 4..6]).await);
        assert!(matches!(
            multi_err,
            FormatError::Corrupt {
                reason: "object not found"
            }
        ));
        assert!(!multi_err.to_string().contains("secret"));
    }

    #[test]
    fn hf_url_rejects_encoded_separators_and_dot_segments_outside_the_revision() {
        for raw in [
            "hf://Org/Repo/%2e%2e%2fother",
            "hf://Org/Re%2Fpo/f.cetra",
            "hf://Org/Repo/a%5cb.cetra",
            "hf://Or%5cg/Repo/f.cetra",
            "hf://Org/Repo%2f1/f.cetra",
            "hf://Org/Repo@v1/a%2Fb.cetra",
        ] {
            assert!(
                matches!(
                    HfUrl::parse(raw),
                    Err(FormatError::Corrupt {
                        reason: "hf url segment contains an encoded separator"
                    })
                ),
                "parse must reject {raw:?}"
            );
        }
        // The revision may carry an encoded separator.
        let pr = ok(HfUrl::parse(
            "hf://datasets/Org/Repo@refs%2Fpr%2F1/part-0.cetra",
        ));
        assert_eq!(
            pr.object_path,
            "datasets/Org/Repo/resolve/refs%2Fpr%2F1/part-0.cetra"
        );
    }

    #[tokio::test]
    async fn pack_paths_reject_encoded_separators_and_nul_bytes() {
        let location = Path::from("datasets/Acme-Org/private/part-0.cetra");
        let resolver =
            ObjectStorePackResolver::for_cetra_location(Arc::new(InMemory::new()), &location, true);
        for bad in [
            "%2e%2e%2fsecret.ctpk",
            "..%2fsecret.ctpk",
            "%2e%2e%5csecret.ctpk",
            "a%2Fb.ctpk",
            "a%5cb.ctpk",
            "a%00b.ctpk",
        ] {
            assert!(
                matches!(
                    resolver.open_pack([9; 16], bad).await,
                    Err(FormatError::Corrupt {
                        reason: "invalid relative pack path segment"
                    })
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[tokio::test]
    async fn pack_paths_reject_encoded_dot_segments_before_building_the_path() {
        let location = Path::from("datasets/Acme-Org/private/part-0.cetra");
        let resolver =
            ObjectStorePackResolver::for_cetra_location(Arc::new(InMemory::new()), &location, true);
        for bad in [
            "packs/%2e%2e/x.ctpk",
            "%2E/x.ctpk",
            ".%2e/x.ctpk",
            "%2e./x.ctpk",
            "packs/%2E%2e/x.ctpk",
        ] {
            assert!(
                matches!(
                    resolver.open_pack([9; 16], bad).await,
                    Err(FormatError::Corrupt {
                        reason: "invalid relative pack path segment"
                    })
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn hf_revision_rejects_encoded_traversal_separators_and_nul() {
        for raw in [
            "hf://Org/Repo@%2e%2e%2fx/f.cetra",
            "hf://Org/Repo@refs%2F..%2F1/f.cetra",
            "hf://Org/Repo@a%5cb/f.cetra",
            "hf://Org/Repo@A%5Cb/f.cetra",
            "hf://Org/Repo@%2Frefs/f.cetra",
            "hf://Org/Repo@refs%2F/f.cetra",
            "hf://Org/Repo@refs%2F%2Fx/f.cetra",
            "hf://Org/Repo@a%00b/f.cetra",
        ] {
            assert!(HfUrl::parse(raw).is_err(), "parse must reject {raw:?}");
        }
        // Valid multi-part refs keep their encoded separators.
        for (raw, object_path) in [
            (
                "hf://Org/Repo@feature%2Fv2/f.cetra",
                "Org/Repo/resolve/feature%2Fv2/f.cetra",
            ),
            (
                "hf://Org/Repo@refs%2Fpr%2F1/f.cetra",
                "Org/Repo/resolve/refs%2Fpr%2F1/f.cetra",
            ),
        ] {
            assert_eq!(ok(HfUrl::parse(raw)).object_path, object_path);
        }
    }

    #[test]
    fn hf_sibling_rejects_mutated_object_paths_with_bad_parts() {
        let base = "https://huggingface.co";
        for object_path in [
            "datasets/Org/Repo/resolve/refs%2F..%2F1/part.cetra",
            "datasets/Org/Repo/resolve/%2e%2e%2f/part.cetra",
            "datasets/Org/Repo/resolve/a%5cb/part.cetra",
            "datasets/Or%2fg/Repo/resolve/main/part.cetra",
            "datasets/Org/Repo/resolve/main/dir%2f..%2fx/part.cetra",
            "datasets/Org/Repo/resolve/main/a%00b.cetra",
        ] {
            assert!(
                raw_hf(base, object_path)
                    .resolve_sibling("other.cetra")
                    .is_err(),
                "resolve_sibling must reject {object_path:?}"
            );
        }
    }

    fn ok<T>(result: Result<T, FormatError>) -> T {
        match result {
            Ok(value) => value,
            Err(err) => panic!("unexpected error: {err}"),
        }
    }

    fn raw_hf(base_url: &str, object_path: &str) -> HfUrl {
        HfUrl {
            base_url: base_url.to_owned(),
            object_path: object_path.to_owned(),
            https_url: format!("{base_url}/{object_path}"),
        }
    }

    #[test]
    fn hf_url_parse_case_preservation_and_sibling_resolution() {
        // datasets, default revision, case preserved.
        let hf = ok(HfUrl::parse(
            "hf://datasets/OpenAssistant/oasst2/dir/part.cetra",
        ));
        assert_eq!(hf.base_url, "https://huggingface.co");
        assert_eq!(
            hf.object_path,
            "datasets/OpenAssistant/oasst2/resolve/main/dir/part.cetra"
        );
        assert_eq!(
            hf.https_url,
            "https://huggingface.co/datasets/OpenAssistant/oasst2/resolve/main/dir/part.cetra"
        );
        let sib = ok(hf.resolve_sibling("packs/p0.ctpk"));
        assert_eq!(
            sib.object_path,
            "datasets/OpenAssistant/oasst2/resolve/main/dir/packs/p0.ctpk"
        );

        // Branch, commit SHA, and a percent-encoded revision.
        let branch = ok(HfUrl::parse("hf://datasets/Org/Repo@v1.2/sub/f.cetra"));
        assert_eq!(
            branch.object_path,
            "datasets/Org/Repo/resolve/v1.2/sub/f.cetra"
        );
        let sha = ok(HfUrl::parse(
            "hf://datasets/Org/Repo@0123456789abcdef0123456789abcdef01234567/f.cetra",
        ));
        assert_eq!(
            sha.object_path,
            "datasets/Org/Repo/resolve/0123456789abcdef0123456789abcdef01234567/f.cetra"
        );
        let pr = ok(HfUrl::parse(
            "hf://datasets/Org/Repo@refs%2Fpr%2F1/part-0.cetra",
        ));
        assert_eq!(
            pr.object_path,
            "datasets/Org/Repo/resolve/refs%2Fpr%2F1/part-0.cetra"
        );
        // The object_path is a valid object_store path, kept verbatim.
        let path = ok(
            Path::parse(&pr.object_path).map_err(|_| FormatError::Corrupt {
                reason: "object_store rejected the hf object path",
            }),
        );
        assert_eq!(path.as_ref(), pr.object_path);
        // The pack resolver keeps the encoded `refs%2Fpr%2F1` parent verbatim.
        let resolver =
            ObjectStorePackResolver::for_cetra_location(Arc::new(InMemory::new()), &path, true);
        assert_eq!(
            resolver.parent.as_ref(),
            "datasets/Org/Repo/resolve/refs%2Fpr%2F1"
        );

        // Spaces and models (no bucket prefix).
        let space = ok(HfUrl::parse("hf://spaces/Org/Space/f.cetra"));
        assert_eq!(space.object_path, "spaces/Org/Space/resolve/main/f.cetra");
        let model = ok(HfUrl::parse("hf://Org/Model/f.cetra"));
        assert_eq!(model.object_path, "Org/Model/resolve/main/f.cetra");

        // A file inside a literal `resolve/` subdirectory.
        let nested = ok(HfUrl::parse("hf://Org/Repo/resolve/sub/part.cetra"));
        assert_eq!(
            nested.object_path,
            "Org/Repo/resolve/main/resolve/sub/part.cetra"
        );
        let nested_sib = ok(nested.resolve_sibling("x.ctpk"));
        assert_eq!(
            nested_sib.object_path,
            "Org/Repo/resolve/main/resolve/sub/x.ctpk"
        );

        // A root-in-repo file: sibling is a bare UUID-named pack.
        let root = ok(HfUrl::parse("hf://Org/Model/part.cetra"));
        let uuid_sib = ok(root.resolve_sibling("0190a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b.ctpk"));
        assert_eq!(
            uuid_sib.object_path,
            "Org/Model/resolve/main/0190a1b2-3c4d-7e5f-8a9b-0c1d2e3f4a5b.ctpk"
        );

        // Malformed `hf://` inputs are rejected by parse.
        let bad_parse = [
            "https://huggingface.co/Org/Repo/f.cetra",
            "hf://",
            "hf:///Repo/f.cetra",
            "hf://Org//f.cetra",
            "hf://Org/Repo",
            "hf://Org/Repo/",
            "hf://Org/Repo@/f.cetra",
            "hf://Org/Repo@a@b/f.cetra",
            "hf://Or@g/Repo/f.cetra",
            "hf://Org/Repo/.",
            "hf://Org/Repo/..",
            "hf://Org/Repo/%2e",
            "hf://Org/Repo/%2E",
            "hf://Org/Repo/%2e%2e",
            "hf://Org/Repo/%2E%2E",
            "hf://Org/Repo/.%2e",
            "hf://Org/Repo/%2e.",
            "hf://Org/Repo\\f.cetra",
            "hf://Org/Repo/f\0.cetra",
            "hf://Org/Repo/f\r.cetra",
            "hf://Org/Repo/f\n.cetra",
            "hf://Org/Repo/f\t.cetra",
            "hf://Org/Repo/my file.cetra",
            "hf://Org/Repo/f.cetra?x=1",
            "hf://Org/Repo/f.cetra#frag",
        ];
        for raw in bad_parse {
            assert!(
                matches!(HfUrl::parse(raw), Err(FormatError::Corrupt { .. })),
                "parse must reject {raw:?}"
            );
        }

        // Malformed relative paths are rejected by resolve_sibling.
        let base = ok(HfUrl::parse("hf://datasets/Org/Repo/dir/f.cetra"));
        let bad_sibling = [
            "",
            "/abs.ctpk",
            "a/../b.ctpk",
            "a/./b.ctpk",
            "a\\b.ctpk",
            "a\0b.ctpk",
            "a\nb.ctpk",
            "a b.ctpk",
            "a?q.ctpk",
            "a#f.ctpk",
            "%2e%2e",
            "%2E%2E",
            ".%2e",
            "%2e.",
            "%2e%2e%2fother",
            "a/%2F.ctpk",
            "a/%2f.ctpk",
            "x%5cy.ctpk",
            "a%2Fb.ctpk",
        ];
        for rel in bad_sibling {
            assert!(
                matches!(base.resolve_sibling(rel), Err(FormatError::Corrupt { .. })),
                "resolve_sibling must reject {rel:?}"
            );
        }

        // Manually constructed HfUrls with a bad base_url or object_path are rejected.
        for bad_base in [
            "https://evil@huggingface.co",
            "https://huggingface.co:8443",
            "https://huggingface.co/",
        ] {
            let hf = raw_hf(bad_base, "Org/Repo/resolve/main/f.cetra");
            assert!(
                matches!(
                    hf.resolve_sibling("x.ctpk"),
                    Err(FormatError::Corrupt { .. })
                ),
                "resolve_sibling must reject base_url {bad_base:?}"
            );
        }
        for bad_object in [
            "resolve/main/f.cetra",
            "Org/Repo/resolve//f.cetra",
            "Org/../resolve/main/f.cetra",
        ] {
            let hf = raw_hf(HF_BASE_URL, bad_object);
            assert!(
                matches!(
                    hf.resolve_sibling("x.ctpk"),
                    Err(FormatError::Corrupt { .. })
                ),
                "resolve_sibling must reject object_path {bad_object:?}"
            );
        }
        // Sanity check: the well-formed manual HfUrl resolves.
        let good = raw_hf(HF_BASE_URL, "Org/Repo/resolve/main/f.cetra");
        assert_eq!(
            ok(good.resolve_sibling("x.ctpk")).object_path,
            "Org/Repo/resolve/main/x.ctpk"
        );

        // Token precedence: explicit, then HF_TOKEN, then HUGGING_FACE_HUB_TOKEN; trimmed;
        // empty and whitespace-only values fall through.
        assert_eq!(
            resolve_hf_bearer_token(Some("  hf_explicit  ")),
            Some("hf_explicit".to_owned())
        );
        assert_eq!(
            resolve_hf_bearer_token_from(Some("explicit"), Some("hf"), Some("legacy")),
            Some("explicit".to_owned())
        );
        assert_eq!(
            resolve_hf_bearer_token_from(None, Some("  hf  "), Some("legacy")),
            Some("hf".to_owned())
        );
        assert_eq!(
            resolve_hf_bearer_token_from(None, None, Some(" legacy ")),
            Some("legacy".to_owned())
        );
        assert_eq!(
            resolve_hf_bearer_token_from(Some("   "), Some(""), Some("legacy")),
            Some("legacy".to_owned())
        );
        assert_eq!(
            resolve_hf_bearer_token_from(Some(""), Some("  "), None),
            None
        );
        assert_eq!(resolve_hf_bearer_token_from(None, None, None), None);
    }

    #[cfg(feature = "write")]
    mod write_fixtures {
        use std::io::Cursor;

        use super::*;
        use crate::writer::test_spans_write_options;
        use crate::{
            AsyncCetraReader, CetraWriter, ChunkPackBuilder, DecodedBatch, DecodedColumn,
            DecodedFlat, DecodedFlatColumn, EmbeddedPackOptions, FormatField, FormatSchema,
            PackMode, PackWriteOptions, PhysicalType, ScanRequest, TimeUnit, Utf8Buffer,
            WriteProfile, format_pack_uuid,
        };

        pub(super) const PACK_ID: [u8; 16] = [0x42; 16];

        /// Where the packed chunks of a fixture live.
        #[derive(Clone, Copy)]
        pub(super) enum Layout {
            Embedded,
            /// External pack at `<uuid>.ctpk` next to the file (no explicit pack paths).
            ExternalUuid,
            /// External pack at an explicit relative path (`FLAG_HAS_PACK_PATHS`).
            ExternalPath(&'static str),
        }

        /// Builds a 300-row `.cetra` file (sorted by `start_time`, with values large enough to
        /// spill into external packs) and returns its bytes and, for external layouts, its pack.
        pub(super) fn build(layout: Layout) -> (Vec<u8>, Option<Vec<u8>>) {
            let n = 300usize;
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
                FormatField::new("input", PhysicalType::Utf8, false),
            ])
            .unwrap();
            let starts: Vec<i64> = (0..n).map(|i| 10_000 + i as i64 * 100).collect();
            let filler = "p".repeat(2_000);
            let inputs: Vec<String> = (0..n).map(|i| format!("row_{i}_{filler}")).collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();

            let mut opts = test_spans_write_options(WriteProfile::L1Compact);
            opts.sort_cols = vec![0];
            opts.row_group_size = 96;
            opts.mini_block_size = 32;
            match layout {
                Layout::Embedded => {
                    opts.pack_mode = PackMode::Embedded(EmbeddedPackOptions::default());
                    let mut out = Vec::new();
                    let mut writer =
                        CetraWriter::new(Cursor::new(&mut out), schema, opts, None).unwrap();
                    writer.write_batch(&batch).unwrap();
                    writer.finish().unwrap();
                    (out, None)
                }
                Layout::ExternalUuid | Layout::ExternalPath(_) => {
                    opts.pack_id = Some(PACK_ID);
                    if let Layout::ExternalPath(path) = layout {
                        opts.pack_paths = vec![path.to_owned()];
                    }
                    let pb = ChunkPackBuilder::new_streaming(
                        PACK_ID,
                        PackWriteOptions {
                            target_frame_raw_bytes: 32 * 1024,
                            ..PackWriteOptions::default()
                        },
                        Cursor::new(Vec::new()),
                    )
                    .unwrap();
                    let mut writer = CetraWriter::new_with_owned_pack(
                        Cursor::new(Vec::new()),
                        schema,
                        opts,
                        Some(pb),
                    )
                    .unwrap();
                    writer.write_batch(&batch).unwrap();
                    let (cetra, _stats, owned_pack) = writer.finish_into_inner().unwrap();
                    let (pack, _pack_stats) = owned_pack.unwrap();
                    (cetra.into_inner(), Some(pack.into_inner()))
                }
            }
        }

        fn request() -> ScanRequest {
            ScanRequest {
                projection: Some(vec![0, 1]),
                ..ScanRequest::default()
            }
        }

        fn row_count(batches: &[DecodedBatch]) -> usize {
            batches
                .iter()
                .map(|b| b.compact().unwrap().num_rows())
                .sum()
        }

        #[tokio::test]
        async fn object_store_reader_and_pack_resolver_in_memory_store() {
            let cases = [
                (Layout::Embedded, "data/2026/part-0.cetra"),
                (Layout::ExternalUuid, "data/2026/part-0.cetra"),
                (Layout::ExternalUuid, "part-0.cetra"),
                (
                    Layout::ExternalPath("packs/p0.ctpk"),
                    "data/2026/part-0.cetra",
                ),
            ];
            for (layout, key) in cases {
                let (cetra, pack) = build(layout);
                let location = Path::from(key);
                let inner = InMemory::new();
                inner.put(&location, PutPayload::from(cetra)).await.unwrap();
                if let Some(pack_bytes) = pack {
                    // The pack sits next to the file: same prefix, relative path appended.
                    let prefix = key
                        .rsplit_once('/')
                        .map_or(String::new(), |(dir, _)| format!("{dir}/"));
                    let rel = match layout {
                        Layout::ExternalPath(path) => path.to_owned(),
                        _ => format!("{}.ctpk", format_pack_uuid(PACK_ID)),
                    };
                    inner
                        .put(
                            &Path::parse(format!("{prefix}{rel}")).unwrap(),
                            PutPayload::from(pack_bytes),
                        )
                        .await
                        .unwrap();
                }
                let store: Arc<dyn ObjectStore> = Arc::new(inner);

                let file = ObjectStoreRangeReader::open(Arc::clone(&store), location.clone(), true)
                    .await
                    .unwrap();
                let file: Arc<dyn AsyncRangeReader> = Arc::new(file);
                let resolver = ObjectStorePackResolver::for_cetra_location(
                    Arc::clone(&store),
                    &location,
                    true,
                );
                let resolver: Arc<dyn AsyncPackResolver> = Arc::new(resolver);
                let reader = AsyncCetraReader::open(file, Some(Arc::clone(&resolver)))
                    .await
                    .unwrap();

                let scanned = reader.scan(request()).await.unwrap();
                assert_eq!(row_count(&scanned), 300, "{key}");
                let taken = reader.take_rows(&[7, 250], request()).await.unwrap();
                assert_eq!(row_count(&taken), 2, "{key}");

                // A pack id that is not stored resolves to MissingPack, not Store.
                assert!(matches!(
                    resolver.open_pack([0x11; 16], "nope.ctpk").await,
                    Err(FormatError::MissingPack { pack_id }) if pack_id == [0x11; 16]
                ));
            }
        }

        #[tokio::test]
        async fn suffix_open_is_one_rtt_with_zero_head_and_zero_extra_open_get() {
            let n = 300usize;
            let schema = FormatSchema::try_new_arc(vec![
                FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
                FormatField::new("input", PhysicalType::Utf8, false),
            ])
            .unwrap();
            let starts: Vec<i64> = (0..n).map(|i| 10_000 + i as i64 * 100).collect();
            // Build deterministic incompressible-ish payloads so the `.ctpk` pack exceeds
            // `PACK_DEFAULT_TAIL_HINT` (256 KiB) while staying `<= 4 MiB`.
            let inputs: Vec<String> = (0..n)
                .map(|i| {
                    let mut s = format!("row_{i:04}_");
                    let mut x =
                        (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0x517c_c1b7_2722_0a95;
                    while s.len() < 1600 {
                        x ^= x << 13;
                        x ^= x >> 7;
                        x ^= x << 17;
                        let ch = (b'a' + (x % 26) as u8) as char;
                        s.push(ch);
                    }
                    s
                })
                .collect();
            let batch = DecodedBatch::try_new_all(
                Arc::clone(&schema),
                vec![
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Timestamp {
                                values: starts,
                                unit: TimeUnit::Nanosecond,
                                tz: Some("UTC".to_owned()),
                            },
                            None,
                        )
                        .unwrap(),
                    ),
                    DecodedColumn::Flat(
                        DecodedFlatColumn::try_new(
                            DecodedFlat::Utf8(
                                Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str))
                                    .unwrap(),
                            ),
                            None,
                        )
                        .unwrap(),
                    ),
                ],
                n,
            )
            .unwrap();

            let mut opts = test_spans_write_options(WriteProfile::L1Compact);
            opts.sort_cols = vec![0];
            opts.row_group_size = 96;
            opts.mini_block_size = 32;
            opts.pack_id = Some(PACK_ID);
            let mut pb = ChunkPackBuilder::new_streaming(
                PACK_ID,
                PackWriteOptions {
                    target_frame_raw_bytes: 32 * 1024,
                    ..PackWriteOptions::default()
                },
                Cursor::new(Vec::new()),
            )
            .unwrap();
            let mut writer =
                CetraWriter::new(Cursor::new(Vec::new()), schema, opts, Some(&mut pb)).unwrap();
            writer.write_batch(&batch).unwrap();
            let (cetra_cur, _stats, _) = writer.finish_into_inner().unwrap();
            let (pack_cur, _pack_stats) = pb.finish_into_inner().unwrap();
            let cetra_bytes = cetra_cur.into_inner();
            let pack_bytes = pack_cur.into_inner();
            assert!(
                pack_bytes.len() > PACK_DEFAULT_TAIL_HINT as usize
                    && pack_bytes.len() <= 4 * 1024 * 1024,
                "pack_bytes len {} must be in (256 KiB .. 4 MiB]",
                pack_bytes.len()
            );

            let cetra_loc = Path::from("data/2026/part-0.cetra");
            let pack_rel = format!("{}.ctpk", format_pack_uuid(PACK_ID));
            let pack_loc = Path::parse(format!("data/2026/{pack_rel}")).unwrap();
            let inner = InMemory::new();
            inner
                .put(&cetra_loc, PutPayload::from(cetra_bytes))
                .await
                .unwrap();
            inner
                .put(&pack_loc, PutPayload::from(pack_bytes))
                .await
                .unwrap();

            let store = Arc::new(CountingStore::new(inner));
            let store_dyn: Arc<dyn ObjectStore> = store.clone();
            let reader =
                ObjectStoreRangeReader::open(Arc::clone(&store_dyn), cetra_loc.clone(), true)
                    .await
                    .unwrap();
            assert_eq!(store.head_calls(&cetra_loc), 0);
            assert_eq!(store.suffix_calls(&cetra_loc), 1);
            assert_eq!(store.bounded_calls(&cetra_loc), 0);
            assert!(reader.cached_tail_len().is_some());

            let resolver = Arc::new(ObjectStorePackResolver::for_cetra_location(
                store_dyn, &cetra_loc, true,
            ));
            let async_reader = AsyncCetraReader::open(Arc::new(reader), Some(resolver))
                .await
                .unwrap();
            assert_eq!(store.head_calls(&cetra_loc), 0);
            assert_eq!(store.suffix_calls(&cetra_loc), 1);
            assert_eq!(store.bounded_calls(&cetra_loc), 0);

            // Scan payload column to trigger `open_pack_async` -> `ObjectStorePackResolver::open_pack`
            // and `PackOpenMachine` with `pack_reader.cached_tail_len()`.
            let batches = async_reader.scan(request()).await.unwrap();
            assert_eq!(row_count(&batches), 300);

            assert_eq!(store.head_calls(&pack_loc), 0);
            assert_eq!(store.suffix_calls(&pack_loc), 1);
            assert_eq!(store.get_ranges_calls(), 0);
            // Every bounded GET on the `.ctpk` must be frame data (< data_end), never a TOC re-read.
            let pack_toc_start = pack_loc_len(&async_reader, &store, &pack_loc);
            let bounded = store.bounded_ranges(&pack_loc);
            assert!(!bounded.is_empty(), "scan must read pack frames");
            for r in &bounded {
                assert!(
                    r.end <= pack_toc_start,
                    "unexpected bounded open/TOC GET {r:?} beyond data_end/tail ({pack_toc_start})"
                );
            }
        }

        fn pack_loc_len(_reader: &AsyncCetraReader, store: &CountingStore, pack_loc: &Path) -> u64 {
            let suffix = store.suffix_ranges(pack_loc);
            assert_eq!(suffix.len(), 1);
            suffix[0].start
        }
    }

    #[derive(Default)]
    struct PathCounters {
        head_calls: usize,
        suffix_calls: usize,
        bounded_calls: usize,
        suffix_ranges: Vec<Range<u64>>,
        bounded_ranges: Vec<Range<u64>>,
    }

    struct CountingStore {
        inner: InMemory,
        per_path: std::sync::Mutex<std::collections::HashMap<String, PathCounters>>,
        get_ranges_calls: std::sync::atomic::AtomicUsize,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        peak_in_flight: Arc<std::sync::atomic::AtomicUsize>,
        yield_on_bounded: usize,
        fail_suffix_with_not_supported: bool,
        inject_416_on_suffix: bool,
        inject_oversized_200_on_suffix: Option<Arc<std::sync::atomic::AtomicBool>>,
        inject_short_on_subrange_idx: Option<usize>,
        inject_error_on_subrange_idx: Option<usize>,
    }

    impl fmt::Debug for CountingStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("CountingStore").finish()
        }
    }

    impl fmt::Display for CountingStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("CountingStore")
        }
    }

    impl CountingStore {
        fn new(inner: InMemory) -> Self {
            Self {
                inner,
                per_path: std::sync::Mutex::new(std::collections::HashMap::new()),
                get_ranges_calls: std::sync::atomic::AtomicUsize::new(0),
                in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                peak_in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                yield_on_bounded: 0,
                fail_suffix_with_not_supported: false,
                inject_416_on_suffix: false,
                inject_oversized_200_on_suffix: None,
                inject_short_on_subrange_idx: None,
                inject_error_on_subrange_idx: None,
            }
        }

        fn head_calls(&self, path: &Path) -> usize {
            self.per_path
                .lock()
                .unwrap()
                .get(path.as_ref())
                .map_or(0, |c| c.head_calls)
        }

        fn suffix_calls(&self, path: &Path) -> usize {
            self.per_path
                .lock()
                .unwrap()
                .get(path.as_ref())
                .map_or(0, |c| c.suffix_calls)
        }

        fn bounded_calls(&self, path: &Path) -> usize {
            self.per_path
                .lock()
                .unwrap()
                .get(path.as_ref())
                .map_or(0, |c| c.bounded_calls)
        }

        fn suffix_ranges(&self, path: &Path) -> Vec<Range<u64>> {
            self.per_path
                .lock()
                .unwrap()
                .get(path.as_ref())
                .map_or_else(Vec::new, |c| c.suffix_ranges.clone())
        }

        fn bounded_ranges(&self, path: &Path) -> Vec<Range<u64>> {
            self.per_path
                .lock()
                .unwrap()
                .get(path.as_ref())
                .map_or_else(Vec::new, |c| c.bounded_ranges.clone())
        }

        fn get_ranges_calls(&self) -> usize {
            self.get_ranges_calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn peak_in_flight(&self) -> usize {
            self.peak_in_flight
                .load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    struct InFlightGuard {
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[async_trait::async_trait]
    impl ObjectStore for CountingStore {
        async fn put_opts(
            &self,
            location: &Path,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_ranges(
            &self,
            location: &Path,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            self.get_ranges_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut out = Vec::with_capacity(ranges.len());
            for r in ranges {
                out.push(self.get_range(location, r.clone()).await?);
            }
            Ok(out)
        }

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            if options.head {
                self.per_path
                    .lock()
                    .unwrap()
                    .entry(location.as_ref().to_owned())
                    .or_default()
                    .head_calls += 1;
                return self.inner.get_opts(location, options).await;
            }
            if matches!(options.range, Some(GetRange::Suffix(_))) {
                self.per_path
                    .lock()
                    .unwrap()
                    .entry(location.as_ref().to_owned())
                    .or_default()
                    .suffix_calls += 1;
                if self.fail_suffix_with_not_supported {
                    return Err(object_store::Error::NotSupported {
                        source: "suffix range not supported".into(),
                    });
                }
                if self.inject_416_on_suffix {
                    return Err(object_store::Error::Generic {
                        store: "CountingStore",
                        source: "HTTP 416 Range Not Satisfiable".into(),
                    });
                }
                if let Some(drained) = &self.inject_oversized_200_on_suffix {
                    let meta = self.inner.head(location).await?;
                    let drained = Arc::clone(drained);
                    let total = meta.size;
                    return Ok(GetResult {
                        payload: GetResultPayload::Stream(
                            futures::stream::once(async move {
                                drained.store(true, std::sync::atomic::Ordering::SeqCst);
                                Ok::<Bytes, object_store::Error>(Bytes::from(vec![
                                    0u8;
                                    total as usize
                                ]))
                            })
                            .boxed(),
                        ),
                        meta,
                        range: 0..total,
                        attributes: Default::default(),
                    });
                }
                let result = self.inner.get_opts(location, options).await?;
                self.per_path
                    .lock()
                    .unwrap()
                    .entry(location.as_ref().to_owned())
                    .or_default()
                    .suffix_ranges
                    .push(result.range.clone());
                return Ok(result);
            }
            if matches!(options.range, Some(GetRange::Bounded(_))) {
                let idx = {
                    let mut map = self.per_path.lock().unwrap();
                    let entry = map.entry(location.as_ref().to_owned()).or_default();
                    let idx = entry.bounded_calls;
                    entry.bounded_calls += 1;
                    idx
                };
                let cur = self
                    .in_flight
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                self.peak_in_flight
                    .fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
                let guard = InFlightGuard {
                    in_flight: Arc::clone(&self.in_flight),
                };
                for _ in 0..self.yield_on_bounded {
                    tokio::task::yield_now().await;
                }
                if self.inject_error_on_subrange_idx == Some(idx) {
                    return Err(object_store::Error::Generic {
                        store: "CountingStore",
                        source: "injected subrange error".into(),
                    });
                }
                let result = self.inner.get_opts(location, options).await?;
                self.per_path
                    .lock()
                    .unwrap()
                    .entry(location.as_ref().to_owned())
                    .or_default()
                    .bounded_ranges
                    .push(result.range.clone());
                let meta = result.meta.clone();
                let range = result.range.clone();
                let attributes = result.attributes.clone();
                let mut bytes = result.bytes().await?;
                if self.inject_short_on_subrange_idx == Some(idx) {
                    bytes = bytes.slice(..bytes.len().saturating_sub(1));
                }
                let stream = futures::stream::once(async move {
                    let _guard = guard;
                    Ok::<Bytes, object_store::Error>(bytes)
                })
                .boxed();
                return Ok(GetResult {
                    payload: GetResultPayload::Stream(stream),
                    meta,
                    range,
                    attributes,
                });
            }
            self.inner.get_opts(location, options).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<Path>>,
        ) -> BoxStream<'static, object_store::Result<Path>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&Path>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&Path>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &Path,
            to: &Path,
            options: CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn suffix_open_falls_back_to_head_on_not_supported_zero_byte_oversized_and_fast_fails_not_found()
     {
        let inner = InMemory::new();
        let data_loc = Path::from("obj.cetra");
        let empty_loc = Path::from("empty.cetra");
        let data: Vec<u8> = (0..300 * 1024).map(|i| (i % 251) as u8).collect();
        inner
            .put(&data_loc, PutPayload::from(data.clone()))
            .await
            .unwrap();
        inner
            .put(&empty_loc, PutPayload::from(Vec::new()))
            .await
            .unwrap();

        // 1. NotSupported on suffix -> falls back to 1 HEAD, cached_tail_len == None.
        let mut not_supported = CountingStore::new(inner.fork());
        not_supported.fail_suffix_with_not_supported = true;
        let not_supported = Arc::new(not_supported);
        let r = ObjectStoreRangeReader::open(not_supported.clone(), data_loc.clone(), true)
            .await
            .unwrap();
        assert_eq!(r.file_len(), data.len() as u64);
        assert_eq!(r.cached_tail_len(), None);
        assert_eq!(not_supported.suffix_calls(&data_loc), 1);
        assert_eq!(not_supported.head_calls(&data_loc), 1);

        // 2a. 0-byte object on InMemory -> falls back to HEAD, file_len == 0, cached_tail_len == None.
        let zero_mem = Arc::new(CountingStore::new(inner.fork()));
        let r = ObjectStoreRangeReader::open(zero_mem.clone(), empty_loc.clone(), true)
            .await
            .unwrap();
        assert_eq!(r.file_len(), 0);
        assert_eq!(r.cached_tail_len(), None);
        assert_eq!(zero_mem.suffix_calls(&empty_loc), 1);
        assert_eq!(zero_mem.head_calls(&empty_loc), 1);

        // 2b. Mock returning HTTP 416 range error on suffix -> falls back to HEAD.
        let mut err_416 = CountingStore::new(inner.fork());
        err_416.inject_416_on_suffix = true;
        let err_416 = Arc::new(err_416);
        let r = ObjectStoreRangeReader::open(err_416.clone(), empty_loc.clone(), true)
            .await
            .unwrap();
        assert_eq!(r.file_len(), 0);
        assert_eq!(r.cached_tail_len(), None);
        assert_eq!(err_416.suffix_calls(&empty_loc), 1);
        assert_eq!(err_416.head_calls(&empty_loc), 1);

        // 3. Oversized 200 OK full-object response -> rejected BEFORE draining body, falls back to HEAD.
        let drained = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut oversized = CountingStore::new(inner.fork());
        oversized.inject_oversized_200_on_suffix = Some(Arc::clone(&drained));
        let oversized = Arc::new(oversized);
        let r = ObjectStoreRangeReader::open_with_tail_hint(
            oversized.clone(),
            data_loc.clone(),
            true,
            64 * 1024,
        )
        .await
        .unwrap();
        assert!(!drained.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(r.file_len(), data.len() as u64);
        assert_eq!(r.cached_tail_len(), None);
        assert_eq!(oversized.suffix_calls(&data_loc), 1);
        assert_eq!(oversized.head_calls(&data_loc), 1);

        // 4. NotFound fast-fails with 0 HEAD retries for both reader and pack resolver.
        let missing_loc = Path::from("missing.cetra");
        let counting = Arc::new(CountingStore::new(inner));
        assert!(matches!(
            ObjectStoreRangeReader::open(counting.clone(), missing_loc.clone(), true).await,
            Err(FormatError::Corrupt {
                reason: "object not found"
            })
        ));
        assert_eq!(counting.suffix_calls(&missing_loc), 1);
        assert_eq!(counting.head_calls(&missing_loc), 0);

        let resolver =
            ObjectStorePackResolver::for_cetra_location(counting.clone(), &data_loc, true);
        let missing_pack_loc = Path::from("missing.ctpk");
        assert!(matches!(
            resolver.open_pack([0x77; 16], "missing.ctpk").await,
            Err(FormatError::MissingPack { pack_id }) if pack_id == [0x77; 16]
        ));
        assert_eq!(counting.suffix_calls(&missing_pack_loc), 1);
        assert_eq!(counting.head_calls(&missing_pack_loc), 0);
    }

    #[tokio::test]
    async fn cached_tail_serves_full_hits_and_trims_straddling_reads() {
        let inner = InMemory::new();
        let loc = Path::from("tail.cetra");
        let data: Vec<u8> = (0..300 * 1024).map(|i| ((i * 7 + 3) % 251) as u8).collect();
        inner
            .put(&loc, PutPayload::from(data.clone()))
            .await
            .unwrap();

        let hit_range = (220 * 1024)..(280 * 1024);
        let straddle_range = (150 * 1024)..(250 * 1024);
        let expected_hit = &data[hit_range.start as usize..hit_range.end as usize];
        let expected_straddle = &data[straddle_range.start as usize..straddle_range.end as usize];

        for use_get_ranges in [false, true] {
            let store = Arc::new(CountingStore::new(inner.fork()));
            let reader = ObjectStoreRangeReader::open_with_tail_hint(
                store.clone(),
                loc.clone(),
                true,
                100 * 1024,
            )
            .await
            .unwrap()
            .with_store_get_ranges(use_get_ranges);
            assert_eq!(reader.cached_tail_len(), Some(100 * 1024));

            // Full hit via read_range and read_ranges -> 0 store GETs.
            assert_eq!(
                &reader.read_range(hit_range.clone()).await.unwrap()[..],
                expected_hit
            );
            let batch_hit = reader
                .read_ranges(std::slice::from_ref(&hit_range))
                .await
                .unwrap();
            assert_eq!(&batch_hit[0][..], expected_hit);
            assert_eq!(store.bounded_calls(&loc), 0);
            assert_eq!(store.get_ranges_calls(), 0);

            // Straddling via read_range -> 1 GET for 150..200 KiB.
            let got = reader.read_range(straddle_range.clone()).await.unwrap();
            assert_eq!(&got[..], expected_straddle);
            assert_eq!(store.bounded_ranges(&loc), vec![(150 * 1024)..(200 * 1024)]);

            // Straddling via read_ranges -> 1 GET for 150..200 KiB.
            let got_batch = reader
                .read_ranges(&[hit_range.clone(), straddle_range.clone()])
                .await
                .unwrap();
            assert_eq!(&got_batch[0][..], expected_hit);
            assert_eq!(&got_batch[1][..], expected_straddle);
            assert_eq!(
                store.bounded_ranges(&loc),
                vec![(150 * 1024)..(200 * 1024), (150 * 1024)..(200 * 1024)]
            );
            assert_eq!(store.get_ranges_calls(), usize::from(use_get_ranges));
        }
    }

    #[tokio::test]
    async fn direct_concurrent_get_range_bypasses_get_ranges_splits_large_spans_and_bounds_concurrency()
     {
        let inner = InMemory::new();
        let loc = Path::from("large.cetra");
        let len = 5 * 1024 * 1024usize;
        let data: Vec<u8> = (0..len).map(|i| ((i * 13 + 5) % 251) as u8).collect();
        inner
            .put(&loc, PutPayload::from(data.clone()))
            .await
            .unwrap();

        // 1. Remote 5 MiB range splits into 2 MiB + 2 MiB + 1 MiB, get_ranges_calls == 0.
        let store = Arc::new(CountingStore::new(inner.fork()));
        let remote = ObjectStoreRangeReader::with_len(store.clone(), loc.clone(), len as u64, true);
        let got = remote.read_range(0..len as u64).await.unwrap();
        assert_eq!(&got[..], &data[..]);
        assert_eq!(store.get_ranges_calls(), 0);
        let mut ranges = store.bounded_ranges(&loc);
        ranges.sort_by_key(|r| r.start);
        assert_eq!(
            ranges,
            vec![
                0..(2 * 1024 * 1024),
                (2 * 1024 * 1024)..(4 * 1024 * 1024),
                (4 * 1024 * 1024)..(5 * 1024 * 1024),
            ]
        );

        // Also via read_ranges on a 5 MiB remote range.
        let store2 = Arc::new(CountingStore::new(inner.fork()));
        let remote2 =
            ObjectStoreRangeReader::with_len(store2.clone(), loc.clone(), len as u64, true);
        let got2 = remote2
            .read_ranges(std::slice::from_ref(&(0..len as u64)))
            .await
            .unwrap();
        assert_eq!(&got2[0][..], &data[..]);
        assert_eq!(store2.get_ranges_calls(), 0);
        assert_eq!(store2.bounded_calls(&loc), 3);

        // 2. Local (is_remote = false) 5 MiB range does NOT split (1 GET).
        let store_local = Arc::new(CountingStore::new(inner.fork()));
        let local =
            ObjectStoreRangeReader::with_len(store_local.clone(), loc.clone(), len as u64, false);
        let got_local = local.read_range(0..len as u64).await.unwrap();
        assert_eq!(&got_local[..], &data[..]);
        assert_eq!(store_local.bounded_ranges(&loc), vec![0..len as u64]);

        // 3. Peak concurrent in-flight get_range calls never exceeds with_max_concurrency(4) on 12 ranges.
        let mut store_conc = CountingStore::new(inner.fork());
        store_conc.yield_on_bounded = 2;
        let store_conc = Arc::new(store_conc);
        let reader_conc =
            ObjectStoreRangeReader::with_len(store_conc.clone(), loc.clone(), len as u64, true)
                .with_max_concurrency(4);
        let ranges: Vec<Range<u64>> = (0..12).map(|i| (i * 4096)..(i * 4096 + 1024)).collect();
        let batch = reader_conc.read_ranges(&ranges).await.unwrap();
        assert_eq!(batch.len(), 12);
        for (r, b) in ranges.iter().zip(batch.iter()) {
            assert_eq!(&b[..], &data[r.start as usize..r.end as usize]);
        }
        assert_eq!(store_conc.get_ranges_calls(), 0);
        assert!(
            store_conc.peak_in_flight() <= 4 && store_conc.peak_in_flight() > 1,
            "expected bounded concurrency in (1..=4], got {}",
            store_conc.peak_in_flight()
        );

        // 4. Short-read error on a split sub-GET returns Corrupt("short object store range read").
        let mut store_short = CountingStore::new(inner.fork());
        store_short.inject_short_on_subrange_idx = Some(1);
        let reader_short =
            ObjectStoreRangeReader::with_len(Arc::new(store_short), loc.clone(), len as u64, true);
        assert!(matches!(
            reader_short.read_range(0..len as u64).await,
            Err(FormatError::Corrupt {
                reason: "short object store range read"
            })
        ));

        // 5. Store error on one sub-GET aborts and returns FormatError::Store.
        let mut store_err = CountingStore::new(inner);
        store_err.inject_error_on_subrange_idx = Some(1);
        let reader_err =
            ObjectStoreRangeReader::with_len(Arc::new(store_err), loc, len as u64, true);
        assert!(matches!(
            reader_err.read_range(0..len as u64).await,
            Err(FormatError::Store {
                reason: "object store read failed"
            })
        ));
    }

    #[tokio::test]
    async fn split_range_straddling_cached_tail_reads_wire_prefix_in_chunks_and_appends_suffix() {
        let inner = InMemory::new();
        let loc = Path::from("split_straddle.cetra");
        let mib = 1024 * 1024u64;
        let len = (5 * mib) as usize;
        let data: Vec<u8> = (0..len).map(|i| ((i * 17 + 11) % 251) as u8).collect();
        inner
            .put(&loc, PutPayload::from(data.clone()))
            .await
            .unwrap();

        let tail_hint = 256 * 1024u32;
        let tail_start = len as u64 - u64::from(tail_hint);
        // Wire prefix is 4.75 MiB (> 2 MiB max_range_bytes -> 3 sub-GETs), suffix is 192 KiB.
        let straddle_split = 0..(len as u64 - 64 * 1024);
        let full_tail_hit = (tail_start + 32 * 1024)..(len as u64);
        let expected_split = &data[straddle_split.start as usize..straddle_split.end as usize];
        let expected_hit = &data[full_tail_hit.start as usize..full_tail_hit.end as usize];

        let expected_wire_subranges =
            vec![0..(2 * mib), (2 * mib)..(4 * mib), (4 * mib)..tail_start];

        // 1. read_range on a remote range exceeding max_range_bytes and straddling cached_tail.
        let store1 = Arc::new(CountingStore::new(inner.fork()));
        let reader1 = ObjectStoreRangeReader::open_with_tail_hint(
            store1.clone(),
            loc.clone(),
            true,
            tail_hint,
        )
        .await
        .unwrap();
        assert_eq!(reader1.cached_tail_len(), Some(tail_hint));
        let got = reader1.read_range(straddle_split.clone()).await.unwrap();
        assert_eq!(&got[..], expected_split);
        assert_eq!(store1.get_ranges_calls(), 0);
        assert_eq!(store1.bounded_calls(&loc), 3);
        let mut ranges1 = store1.bounded_ranges(&loc);
        ranges1.sort_by_key(|r| r.start);
        assert_eq!(ranges1, expected_wire_subranges);

        // 2. read_ranges on the same split+straddling range alongside a full cached-tail hit.
        let store2 = Arc::new(CountingStore::new(inner.fork()));
        let reader2 = ObjectStoreRangeReader::open_with_tail_hint(
            store2.clone(),
            loc.clone(),
            true,
            tail_hint,
        )
        .await
        .unwrap();
        let batch = reader2
            .read_ranges(&[full_tail_hit, straddle_split])
            .await
            .unwrap();
        assert_eq!(batch.len(), 2);
        assert_eq!(&batch[0][..], expected_hit);
        assert_eq!(&batch[1][..], expected_split);
        assert_eq!(store2.get_ranges_calls(), 0);
        assert_eq!(store2.bounded_calls(&loc), 3);
        let mut ranges2 = store2.bounded_ranges(&loc);
        ranges2.sort_by_key(|r| r.start);
        assert_eq!(ranges2, expected_wire_subranges);
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn open_pack_with_hint_fetches_exact_toc_dict_ts03_in_one_get_and_falls_back_on_stale_hint()
     {
        use std::io::Cursor;

        use crate::sans_io::{PackOpenMachine, PackOpenStep};
        use crate::writer::test_spans_write_options;
        use crate::{
            AsyncCetraReader, CetraFileMeta, CetraWriter, ChunkPackBuilder, DecodedBatch,
            DecodedColumn, DecodedFlat, DecodedFlatColumn, FormatField, FormatSchema,
            PackWriteOptions, PhysicalType, ScanRequest, Utf8Buffer, WriteProfile,
            format_pack_uuid,
        };

        const PACK_ID: [u8; 16] = [0x77; 16];
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("id", PhysicalType::Int64, false),
            FormatField::new("input", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let n = 1_200usize;
        let ids: Vec<i64> = (0..n as i64).collect();
        let rep_52 = "structured_observability_json_segment_".repeat(52);
        let rep_650 = "structured_observability_json_segment_".repeat(650);
        let inputs: Vec<String> = (0..n)
            .map(|i| {
                if i == 0 {
                    format!("MULTI_CHUNK_EDGE_ROW_{rep_650}")
                } else {
                    format!(
                        "{{\"role\":\"assistant\",\"model\":\"claude-3-7-sonnet\",\"span\":\"{i:06}\",\"payload\":\"{rep_52}\"}}"
                    )
                }
            })
            .collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(DecodedFlat::Int64(ids), None).unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0];
        opts.row_group_size = n;
        opts.mini_block_size = 300;
        opts.pack_id = Some(PACK_ID);
        let pb = ChunkPackBuilder::new_with_dict(
            PACK_ID,
            PackWriteOptions {
                target_frame_raw_bytes: 64 * 1024,
                ..PackWriteOptions::default()
            },
        );
        let mut writer =
            CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb))
                .unwrap();
        writer.write_batch(&batch).unwrap();
        let (cetra_cur, _stats, owned_pack) = writer.finish_into_inner().unwrap();
        let (pack_cur, _pack_stats) = owned_pack.unwrap();
        let cetra_bytes = cetra_cur.into_inner();
        let pack_bytes = pack_cur.into_inner();

        let meta = CetraFileMeta::read_from(
            &crate::io::SliceReader::new(Bytes::from(cetra_bytes.clone())),
            None,
        )
        .unwrap();
        let hint = meta
            .pack_hint(PACK_ID)
            .expect("1:1 owned pack must emit ExternalPackHint")
            .clone();
        assert!(hint.ts03_len > 0, "expected TS03 section");
        assert!(hint.has_edges, "expected EdgeTable from multi-chunk row");
        #[cfg(not(miri))]
        assert!(hint.dict_len > 0, "expected Zstd dict section");
        let expected_hint_start = crate::async_io::hinted_pack_tail_start(&hint).unwrap();
        assert!(expected_hint_start <= hint.ts03_off);

        let cetra_loc = Path::from("data/2026/hinted-part-0.cetra");
        let pack_rel = format!("{}.ctpk", format_pack_uuid(PACK_ID));
        let pack_loc = Path::parse(format!("data/2026/{pack_rel}")).unwrap();
        let inner = InMemory::new();
        inner
            .put(&cetra_loc, PutPayload::from(cetra_bytes))
            .await
            .unwrap();
        inner
            .put(&pack_loc, PutPayload::from(pack_bytes))
            .await
            .unwrap();

        // 1. AsyncCetraReader::scan uses 0 HEADs, 0 Suffix GETs, and 1 bounded GET covering ts03_off..file_len.
        let store1 = Arc::new(CountingStore::new(inner.fork()));
        let store1_dyn: Arc<dyn ObjectStore> = store1.clone();
        let cetra_reader =
            ObjectStoreRangeReader::open(Arc::clone(&store1_dyn), cetra_loc.clone(), true)
                .await
                .unwrap();
        let resolver1 = Arc::new(ObjectStorePackResolver::for_cetra_location(
            store1_dyn, &cetra_loc, true,
        ));
        let async_reader = AsyncCetraReader::open(Arc::new(cetra_reader), Some(resolver1))
            .await
            .unwrap();
        let batches = async_reader
            .scan(ScanRequest {
                projection: Some(vec![0, 1]),
                limit: Some(1),
                ..ScanRequest::default()
            })
            .await
            .unwrap();
        let total_rows: usize = batches
            .iter()
            .map(|b| b.compact().unwrap().num_rows())
            .sum();
        assert_eq!(total_rows, 1);
        assert_eq!(store1.head_calls(&pack_loc), 0);
        assert_eq!(store1.suffix_calls(&pack_loc), 0);
        let bounded = store1.bounded_ranges(&pack_loc);
        assert!(!bounded.is_empty());
        assert_eq!(bounded[0], expected_hint_start..hint.file_len);
        for r in &bounded[1..] {
            assert!(
                r.end <= expected_hint_start,
                "unexpected Dict/TS03/TOC re-read {r:?} after hinted open"
            );
        }

        // Verify PackOpenMachine receives both inline_dict_framed and inline_trigram with 0 extra GETs.
        let store2 = Arc::new(CountingStore::new(inner.fork()));
        let resolver2 = ObjectStorePackResolver::for_cetra_location(
            store2.clone() as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        let pack_reader = resolver2
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&hint))
            .await
            .unwrap();
        assert_eq!(store2.head_calls(&pack_loc), 0);
        assert_eq!(store2.suffix_calls(&pack_loc), 0);
        assert_eq!(store2.bounded_calls(&pack_loc), 1);
        let mut machine = PackOpenMachine::new(
            pack_reader.file_len(),
            pack_reader.is_remote(),
            pack_reader.cached_tail_len(),
        )
        .unwrap();
        let opened = loop {
            match machine.poll().unwrap() {
                PackOpenStep::NeedRange(range) => {
                    let bytes = pack_reader.read_range(range).await.unwrap();
                    machine.feed(bytes).unwrap();
                }
                PackOpenStep::Done(opened) => break opened,
            }
        };
        assert_eq!(store2.bounded_calls(&pack_loc), 1);
        assert!(opened.inline_trigram.is_some());
        #[cfg(not(miri))]
        assert!(opened.inline_dict_framed.is_some());

        // 2a. Stale hint with larger file_len falls back cleanly to open_with_suffix_or_head.
        let store3 = Arc::new(CountingStore::new(inner.fork()));
        let resolver3 = ObjectStorePackResolver::for_cetra_location(
            store3.clone() as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        let mut stale_larger = hint.clone();
        stale_larger.file_len = hint.file_len + 1024;
        let r3 = resolver3
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&stale_larger))
            .await
            .unwrap();
        assert_eq!(r3.file_len(), hint.file_len);
        assert_eq!(store3.suffix_calls(&pack_loc), 1);

        // 2b. Stale hint with smaller file_len (meta.size != hint.file_len) falls back cleanly.
        let store4 = Arc::new(CountingStore::new(inner.fork()));
        let resolver4 = ObjectStorePackResolver::for_cetra_location(
            store4.clone() as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        let mut stale_smaller = hint.clone();
        stale_smaller.file_len = hint.file_len - 10;
        let r4 = resolver4
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&stale_smaller))
            .await
            .unwrap();
        assert_eq!(r4.file_len(), hint.file_len);
        assert_eq!(store4.suffix_calls(&pack_loc), 1);

        // 3. Deleted pack immediately returns MissingPack with 0 fallback HEAD/suffix calls.
        inner.delete(&pack_loc).await.unwrap();
        let store5 = Arc::new(CountingStore::new(inner));
        let resolver5 = ObjectStorePackResolver::for_cetra_location(
            store5.clone() as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        let Err(err) = resolver5
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&hint))
            .await
        else {
            panic!("expected MissingPack error");
        };
        assert!(matches!(err, FormatError::MissingPack { pack_id } if pack_id == PACK_ID));
        assert_eq!(store5.head_calls(&pack_loc), 0);
        assert_eq!(store5.suffix_calls(&pack_loc), 0);
        assert_eq!(store5.bounded_calls(&pack_loc), 1);
    }

    #[cfg(feature = "write")]
    fn build_unindexed_inline_toc_fixture(pack_id: [u8; 16]) -> (Vec<u8>, Vec<u8>) {
        use std::io::Cursor;

        use crate::writer::test_spans_write_options;
        use crate::{
            CetraWriter, ChunkPackBuilder, DecodedBatch, DecodedColumn, DecodedFlat,
            DecodedFlatColumn, FormatField, FormatSchema, PackWriteOptions, PhysicalType, TimeUnit,
            Utf8Buffer, WriteProfile,
        };

        let n = 120usize;
        let schema = FormatSchema::try_new_arc(vec![
            FormatField::new("start_time", PhysicalType::timestamp_utc(), false),
            FormatField::new("input", PhysicalType::Utf8, false),
        ])
        .unwrap();
        let starts: Vec<i64> = (0..n).map(|i| 10_000 + i as i64 * 100).collect();
        let filler = "p".repeat(2_000);
        let inputs: Vec<String> = (0..n).map(|i| format!("inline_row_{i}_{filler}")).collect();
        let batch = DecodedBatch::try_new_all(
            Arc::clone(&schema),
            vec![
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Timestamp {
                            values: starts,
                            unit: TimeUnit::Nanosecond,
                            tz: Some("UTC".to_owned()),
                        },
                        None,
                    )
                    .unwrap(),
                ),
                DecodedColumn::Flat(
                    DecodedFlatColumn::try_new(
                        DecodedFlat::Utf8(
                            Utf8Buffer::try_from_slices(inputs.iter().map(String::as_str)).unwrap(),
                        ),
                        None,
                    )
                    .unwrap(),
                ),
            ],
            n,
        )
        .unwrap();

        let mut opts = test_spans_write_options(WriteProfile::L1Compact);
        opts.sort_cols = vec![0];
        opts.row_group_size = 64;
        opts.mini_block_size = 32;
        opts.pack_id = Some(pack_id);
        let pb = ChunkPackBuilder::new_streaming(
            pack_id,
            PackWriteOptions {
                enable_trigram_skip: false,
                target_frame_raw_bytes: 32 * 1024,
                ..PackWriteOptions::default()
            },
            Cursor::new(Vec::new()),
        )
        .unwrap();
        let mut writer =
            CetraWriter::new_with_owned_pack(Cursor::new(Vec::new()), schema, opts, Some(pb))
                .unwrap();
        writer.write_batch(&batch).unwrap();
        let (cetra_cur, _stats, owned_pack) = writer.finish_into_inner().unwrap();
        let (pack_cur, _pack_stats) = owned_pack.unwrap();
        (cetra_cur.into_inner(), pack_cur.into_inner())
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn inline_toc_opens_pack_with_zero_gets_and_fetches_frames() {
        use crate::{
            AsyncCetraReader, CetraFileMeta, CetraReader, InMemoryPackResolver, PackResolver,
            ScanRequest, format_pack_uuid,
        };

        const PACK_ID: [u8; 16] = [0x88; 16];
        let (cetra_bytes, pack_bytes) = build_unindexed_inline_toc_fixture(PACK_ID);
        let meta = CetraFileMeta::read_from(
            &crate::io::SliceReader::new(Bytes::from(cetra_bytes.clone())),
            None,
        )
        .unwrap();
        let hint = meta
            .pack_hint(PACK_ID)
            .expect("owned unindexed pack must emit ExternalPackHint")
            .clone();
        assert_eq!(hint.ts03_len, 0);
        assert_eq!(hint.dict_len, 0);
        assert!(hint.inline_toc.is_some());

        let cetra_loc = Path::from("data/2026/inline-part-0.cetra");
        let pack_rel = format!("{}.ctpk", format_pack_uuid(PACK_ID));
        let pack_loc = Path::parse(format!("data/2026/{pack_rel}")).unwrap();
        let inner = InMemory::new();
        inner
            .put(&cetra_loc, PutPayload::from(cetra_bytes.clone()))
            .await
            .unwrap();
        inner
            .put(&pack_loc, PutPayload::from(pack_bytes.clone()))
            .await
            .unwrap();

        let store = Arc::new(CountingStore::new(inner));
        let store_dyn: Arc<dyn ObjectStore> = store.clone();
        let cetra_reader =
            ObjectStoreRangeReader::open(Arc::clone(&store_dyn), cetra_loc.clone(), true)
                .await
                .unwrap();
        let resolver = Arc::new(ObjectStorePackResolver::for_cetra_location(
            store_dyn, &cetra_loc, true,
        ));

        // Direct resolver open with inline_toc hint must issue 0 GETs and 0 HEADs.
        let lazy_pack_reader = resolver
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&hint))
            .await
            .unwrap();
        assert_eq!(lazy_pack_reader.file_len(), hint.file_len);
        assert_eq!(store.head_calls(&pack_loc), 0);
        assert_eq!(store.suffix_calls(&pack_loc), 0);
        assert_eq!(store.bounded_calls(&pack_loc), 0);

        let async_reader = AsyncCetraReader::open(Arc::new(cetra_reader), Some(resolver))
            .await
            .unwrap();
        assert_eq!(store.head_calls(&pack_loc), 0);
        assert_eq!(store.suffix_calls(&pack_loc), 0);
        assert_eq!(store.bounded_calls(&pack_loc), 0);

        let req = ScanRequest {
            projection: Some(vec![0, 1]),
            ..ScanRequest::default()
        };
        let async_batches = async_reader.take_rows(&[42], req).await.unwrap();
        assert_eq!(store.head_calls(&pack_loc), 0);
        assert_eq!(store.suffix_calls(&pack_loc), 0);
        assert_eq!(store.bounded_calls(&pack_loc), 1);
        assert_eq!(store.get_ranges_calls(), 0);
        let data_end = hint.file_len - u64::from(hint.toc_stored_len);
        let bounded = store.bounded_ranges(&pack_loc);
        assert_eq!(bounded.len(), 1);
        assert!(
            bounded[0].end <= data_end,
            "expected frame-only GET before TOC ({data_end}), got {:?}",
            bounded[0]
        );

        let mut sync_packs = InMemoryPackResolver::new();
        sync_packs.insert_bytes(PACK_ID, pack_bytes).unwrap();
        let sync_reader = CetraReader::open(
            Arc::new(crate::io::SliceReader::new(Bytes::from(cetra_bytes))),
            Some(Arc::new(sync_packs) as Arc<dyn PackResolver>),
        )
        .unwrap();
        let sync_batches = sync_reader.take_rows(&[42], Some(&[0, 1]), 1).unwrap();

        assert_eq!(async_batches.len(), 1);
        assert_eq!(sync_batches.len(), 1);
        let a = async_batches[0].compact().unwrap();
        let s = sync_batches[0].compact().unwrap();
        assert_eq!(a.num_rows(), 1);
        assert_eq!(s.num_rows(), 1);
        for col in 0..2 {
            assert_eq!(
                a.columns()[col].get_scalar(0).unwrap(),
                s.columns()[col].get_scalar(0).unwrap()
            );
        }
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn inline_toc_deleted_pack_maps_not_found_to_missing_pack_on_both_read_modes() {
        use crate::{AsyncCetraReader, CetraFileMeta, ScanRequest, format_pack_uuid};

        const PACK_ID: [u8; 16] = [0x89; 16];
        let (cetra_bytes, _pack_bytes) = build_unindexed_inline_toc_fixture(PACK_ID);
        let meta = CetraFileMeta::read_from(
            &crate::io::SliceReader::new(Bytes::from(cetra_bytes.clone())),
            None,
        )
        .unwrap();
        let hint = meta
            .pack_hint(PACK_ID)
            .expect("owned unindexed pack must emit ExternalPackHint")
            .clone();
        assert!(hint.inline_toc.is_some());

        let cetra_loc = Path::from("data/2026/deleted-pack.cetra");
        let pack_rel = format!("{}.ctpk", format_pack_uuid(PACK_ID));
        let inner = InMemory::new();
        inner
            .put(&cetra_loc, PutPayload::from(cetra_bytes))
            .await
            .unwrap();
        // Deliberately omit `.ctpk` from `InMemory`.

        for use_store_get_ranges in [false, true] {
            let store = Arc::new(CountingStore::new(inner.fork()));
            let store_dyn: Arc<dyn ObjectStore> = store.clone();
            let cetra_reader =
                ObjectStoreRangeReader::open(Arc::clone(&store_dyn), cetra_loc.clone(), true)
                    .await
                    .unwrap()
                    .with_store_get_ranges(use_store_get_ranges);
            let resolver = Arc::new(
                ObjectStorePackResolver::for_cetra_location(store_dyn, &cetra_loc, true)
                    .with_store_get_ranges(use_store_get_ranges),
            );
            let async_reader = AsyncCetraReader::open(Arc::new(cetra_reader), Some(resolver))
                .await
                .unwrap();

            let err = async_reader
                .take_rows(
                    &[7],
                    ScanRequest {
                        projection: Some(vec![0, 1]),
                        ..ScanRequest::default()
                    },
                )
                .await
                .unwrap_err();
            assert!(
                matches!(err, FormatError::MissingPack { pack_id } if pack_id == PACK_ID),
                "use_store_get_ranges={use_store_get_ranges}: expected MissingPack, got {err:?}"
            );
            assert_eq!(store.get_ranges_calls(), usize::from(use_store_get_ranges));
        }

        // Also check direct `read_range` on a lazy pack reader when `.ctpk` is missing.
        let store = Arc::new(CountingStore::new(inner));
        let resolver = ObjectStorePackResolver::for_cetra_location(
            store as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        let lazy_pack = resolver
            .open_pack_with_hint(PACK_ID, &pack_rel, Some(&hint))
            .await
            .unwrap();
        let err = lazy_pack.read_range(0..1).await.unwrap_err();
        assert!(matches!(err, FormatError::MissingPack { pack_id } if pack_id == PACK_ID));
    }

    #[cfg(feature = "write")]
    #[tokio::test]
    async fn inline_toc_still_validates_relative_path() {
        use crate::CetraFileMeta;

        const PACK_ID: [u8; 16] = [0x8A; 16];
        let (cetra_bytes, _pack_bytes) = build_unindexed_inline_toc_fixture(PACK_ID);
        let meta =
            CetraFileMeta::read_from(&crate::io::SliceReader::new(Bytes::from(cetra_bytes)), None)
                .unwrap();
        let hint = meta
            .pack_hint(PACK_ID)
            .expect("owned unindexed pack must emit ExternalPackHint")
            .clone();
        assert!(hint.inline_toc.is_some());

        let cetra_loc = Path::from("data/2026/part-0.cetra");
        let store = Arc::new(CountingStore::new(InMemory::new()));
        let resolver = ObjectStorePackResolver::for_cetra_location(
            store as Arc<dyn ObjectStore>,
            &cetra_loc,
            true,
        );
        for bad_rel in ["../escape.ctpk", "/abs.ctpk", "a/%2e%2e/b.ctpk"] {
            let Err(err) = resolver
                .open_pack_with_hint(PACK_ID, bad_rel, Some(&hint))
                .await
            else {
                panic!("expected Corrupt for {bad_rel:?}");
            };
            assert!(
                matches!(err, FormatError::Corrupt { .. }),
                "expected Corrupt for {bad_rel:?}, got {err:?}"
            );
        }
    }
}
