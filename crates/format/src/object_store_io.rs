//! [`AsyncRangeReader`] and [`AsyncPackResolver`] backed by an `object_store` [`ObjectStore`].
//!
//! Compiled only with the `object_store` feature. The store is supplied by the caller (S3, R2,
//! GCS, Azure, HTTP, local files or in-memory); this module adds no cloud, TLS or runtime
//! dependency of its own.

use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use object_store::path::{Path, PathPart};
use object_store::{ObjectStore, ObjectStoreExt};

use crate::async_io::{AsyncPackResolver, AsyncRangeReader, BoxFuture};
use crate::error::FormatError;
use crate::format::validate_relative_pack_path;
use crate::io::validate_range;

/// [`AsyncRangeReader`] backed by one object in an [`ObjectStore`] (S3, R2, GCS, Azure, HTTP,
/// local files or in-memory).
/// Manual privacy-safe `fmt::Debug` (logs `file_len` and `is_remote` only, never the location).
pub struct ObjectStoreRangeReader {
    store: Arc<dyn ObjectStore>,
    location: Path,
    file_len: u64,
    is_remote: bool,
}

impl fmt::Debug for ObjectStoreRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStoreRangeReader")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreRangeReader {
    /// Issues `store.head(&location)` to discover `file_len`.
    /// Maps `object_store::Error::NotFound` to `FormatError::Corrupt { reason: "object not found" }`
    /// and all other errors to `FormatError::Store { reason: "object store head failed" }`.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        location: Path,
        is_remote: bool,
    ) -> Result<Self, FormatError> {
        let meta = store
            .head(&location)
            .await
            .map_err(|e| map_store_error(&e, "object store head failed"))?;
        Ok(Self::with_len(store, location, meta.size, is_remote))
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
        }
    }
}

impl AsyncRangeReader for ObjectStoreRangeReader {
    fn file_len(&self) -> u64 {
        self.file_len
    }

    fn read_range(&self, range: Range<u64>) -> BoxFuture<'_, Result<Bytes, FormatError>> {
        Box::pin(async move {
            validate_range(&range, self.file_len)?;
            if range.start == range.end {
                return Ok(Bytes::new());
            }
            let expected = range.end - range.start;
            let bytes = self
                .store
                .get_range(&self.location, range)
                .await
                .map_err(|e| map_store_error(&e, "object store read failed"))?;
            if bytes.len() as u64 != expected {
                return Err(FormatError::Corrupt {
                    reason: "short object store range read",
                });
            }
            Ok(bytes)
        })
    }

    fn read_ranges<'a>(
        &'a self,
        ranges: &'a [Range<u64>],
    ) -> BoxFuture<'a, Result<Vec<Bytes>, FormatError>> {
        Box::pin(async move {
            for range in ranges {
                validate_range(range, self.file_len)?;
            }
            if ranges.is_empty() {
                return Ok(Vec::new());
            }

            // Empty ranges never reach the store: only non-empty requests are sent.
            let mut non_empty_indices = Vec::with_capacity(ranges.len());
            let mut non_empty_ranges = Vec::with_capacity(ranges.len());
            for (idx, range) in ranges.iter().enumerate() {
                if range.start < range.end {
                    non_empty_indices.push(idx);
                    non_empty_ranges.push(range.clone());
                }
            }
            let mut out = vec![Bytes::new(); ranges.len()];
            if non_empty_ranges.is_empty() {
                return Ok(out);
            }

            let fetched = self
                .store
                .get_ranges(&self.location, &non_empty_ranges)
                .await
                .map_err(|e| map_store_error(&e, "object store read failed"))?;
            if fetched.len() != non_empty_ranges.len() {
                return Err(FormatError::Corrupt {
                    reason: "short object store range read",
                });
            }
            for ((slot, bytes), range) in non_empty_indices
                .into_iter()
                .zip(fetched)
                .zip(non_empty_ranges.iter())
            {
                if bytes.len() as u64 != range.end - range.start {
                    return Err(FormatError::Corrupt {
                        reason: "short object store range read",
                    });
                }
                out[slot] = bytes;
            }
            Ok(out)
        })
    }

    fn is_remote(&self) -> bool {
        self.is_remote
    }
}

/// [`AsyncPackResolver`] that resolves `<parent_prefix>/<relative_path>` inside the same
/// [`ObjectStore`] as the `.cetra` file.
/// Manual privacy-safe `fmt::Debug` (logs `is_remote` only, never the prefix or paths).
pub struct ObjectStorePackResolver {
    store: Arc<dyn ObjectStore>,
    parent: Path,
    is_remote: bool,
}

impl fmt::Debug for ObjectStorePackResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStorePackResolver")
            .field("is_remote", &self.is_remote)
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
        }
    }
}

impl AsyncPackResolver for ObjectStorePackResolver {
    fn open_pack<'a>(
        &'a self,
        pack_id: [u8; 16],
        relative_path: &'a str,
    ) -> BoxFuture<'a, Result<Arc<dyn AsyncRangeReader>, FormatError>> {
        Box::pin(async move {
            validate_relative_pack_path(relative_path)?;
            // Each segment is parsed on its own: a whole `"packs/p0.ctpk"` string is not one
            // path part, and `PathPart::from` would re-encode `%` and `~`.
            let mut pack_path = self.parent.clone();
            for seg in relative_path.split('/') {
                let part = PathPart::parse(seg).map_err(|_| FormatError::Corrupt {
                    reason: "invalid relative pack path segment",
                })?;
                pack_path = pack_path.join(part);
            }
            let meta = match self.store.head(&pack_path).await {
                Ok(meta) => meta,
                Err(object_store::Error::NotFound { .. }) => {
                    return Err(FormatError::MissingPack { pack_id });
                }
                Err(e) => return Err(map_store_error(&e, "object store head failed")),
            };
            let reader: Arc<dyn AsyncRangeReader> = Arc::new(ObjectStoreRangeReader::with_len(
                Arc::clone(&self.store),
                pack_path,
                meta.size,
                self.is_remote,
            ));
            Ok(reader)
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

#[cfg(test)]
mod tests {
    use futures::StreamExt;
    use futures::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::{
        CopyOptions, GetOptions, GetResult, GetResultPayload, ListResult, MultipartUpload,
        ObjectMeta, PutMultipartOptions, PutOptions, PutPayload, PutResult,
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

        async fn get_opts(
            &self,
            location: &Path,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            match self.mode {
                MockMode::Passthrough => self.inner.get_opts(location, options).await,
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
                    let (pack, _pack_stats) = owned_pack.unwrap().finish_into_inner().unwrap();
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
    }
}
