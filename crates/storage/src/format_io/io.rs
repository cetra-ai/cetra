//! `cetra_format::RangeReader` adapter over [`StorageIo`]: direct local `pread`
//! via [`cetra_format::FileReader`] on local disks and cancellation-aware ranged
//! `ObjectStore` reads on remote/test stores.

use std::fmt;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use cetra_column::CancelToken;
use cetra_format::{FileReader, FormatError, RangeReader};
use futures::{StreamExt, TryStreamExt};
use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, ObjectStoreExt};
use tokio::runtime::RuntimeFlavor;

use crate::objects::StorageIo;

/// Maximum concurrent in-flight `get_range` requests on raw (uncached) object stores.
const MAX_CONCURRENT_RAW_GETS: usize = 64;

/// Maximum byte span (2 MiB) per HTTP range GET on remote raw object stores.
const MAX_REMOTE_RAW_RANGE_BYTES: u64 = 2 * 1024 * 1024;

/// Runs a synchronous blocking closure that may use [`open_range_reader`] against
/// `runtime`, ensuring it never runs inside a `CurrentThread` Tokio runtime context.
pub(crate) async fn run_blocking_io<T, F>(runtime: tokio::runtime::Handle, f: F) -> Result<T, ()>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if runtime.runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::spawn_blocking(f).await.map_err(|_| ())
    } else {
        let (tx, rx) = tokio::sync::oneshot::channel();
        if std::thread::Builder::new()
            .name("statam-blocking-io".to_owned())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(f));
                let _ = tx.send(result);
            })
            .is_err()
        {
            return Err(());
        }
        match rx.await {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(_)) | Err(_) => Err(()),
        }
    }
}

/// Opens a [`RangeReader`] for `key` over `io`, choosing direct local `pread`
/// when `io.local_root()` is configured and an async-bridged [`ObjectStoreRangeReader`]
/// otherwise.
pub(crate) fn open_range_reader(
    io: &StorageIo,
    key: &str,
    expected_len: u64,
    runtime: tokio::runtime::Handle,
    cancel: CancelToken,
) -> Result<Arc<dyn RangeReader>, FormatError> {
    if cancel.is_cancelled() {
        return Err(FormatError::Cancelled);
    }
    if let Some(root) = io.local_root() {
        let reader = FileReader::open(root.join(key))?;
        return Ok(Arc::new(LocalRangeReader {
            inner: reader,
            cancel,
        }));
    }
    let path = ObjectPath::parse(key).map_err(|_| FormatError::Corrupt {
        reason: "invalid object key",
    })?;
    Ok(Arc::new(ObjectStoreRangeReader {
        store: Arc::clone(io.store()),
        path,
        file_len: expected_len,
        runtime,
        is_remote: io.is_remote(),
        use_store_get_ranges: io.has_read_cache(),
        cancel,
    }))
}

/// Direct local-disk [`RangeReader`] wrapping [`FileReader`] with cooperative cancellation.
struct LocalRangeReader {
    inner: FileReader,
    cancel: CancelToken,
}

impl fmt::Debug for LocalRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRangeReader")
            .field("file_len", &self.inner.file_len())
            .finish()
    }
}

impl RangeReader for LocalRangeReader {
    fn file_len(&self) -> u64 {
        self.inner.file_len()
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        if self.cancel.is_cancelled() {
            return Err(FormatError::Cancelled);
        }
        self.inner.read_range(range)
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        if self.cancel.is_cancelled() {
            return Err(FormatError::Cancelled);
        }
        self.inner.read_ranges(ranges)
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn supports_parallel_local_reads(&self) -> bool {
        self.inner.supports_parallel_local_reads()
    }
}

/// Cancellation-aware [`RangeReader`] backed by an async [`ObjectStore`].
struct ObjectStoreRangeReader {
    store: Arc<dyn ObjectStore>,
    path: ObjectPath,
    file_len: u64,
    runtime: tokio::runtime::Handle,
    is_remote: bool,
    use_store_get_ranges: bool,
    cancel: CancelToken,
}

impl fmt::Debug for ObjectStoreRangeReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ObjectStoreRangeReader")
            .field("file_len", &self.file_len)
            .field("is_remote", &self.is_remote)
            .field("use_store_get_ranges", &self.use_store_get_ranges)
            .finish_non_exhaustive()
    }
}

impl ObjectStoreRangeReader {
    fn validate_range(&self, range: &Range<u64>) -> Result<(), FormatError> {
        if range.start > range.end || range.end > self.file_len {
            return Err(FormatError::Corrupt {
                reason: "byte range out of object bounds",
            });
        }
        Ok(())
    }

    fn fetch_ranges_sync(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        for range in ranges {
            self.validate_range(range)?;
        }
        if ranges.is_empty() {
            return Ok(Vec::new());
        }
        if self.cancel.is_cancelled() {
            return Err(FormatError::Cancelled);
        }

        // Track empty ranges separately so every request sent to `object_store` is non-empty.
        let mut non_empty_indices = Vec::with_capacity(ranges.len());
        let mut non_empty_ranges = Vec::with_capacity(ranges.len());
        for (idx, range) in ranges.iter().enumerate() {
            if range.start < range.end {
                non_empty_indices.push(idx);
                non_empty_ranges.push(range.clone());
            }
        }
        if non_empty_ranges.is_empty() {
            return Ok(vec![Bytes::new(); ranges.len()]);
        }

        // Calling `Handle::block_on` on a `CurrentThread` runtime from inside a Tokio runtime
        // context would panic/deadlock. Reject it explicitly; `WorkerPool` threads are outside
        // Tokio, and `MultiThread` blocking threads safely execute `block_on`.
        if tokio::runtime::Handle::try_current().is_ok()
            && self.runtime.runtime_flavor() == RuntimeFlavor::CurrentThread
        {
            return Err(FormatError::Store {
                reason: "cannot block on current_thread runtime",
            });
        }

        let store = Arc::clone(&self.store);
        let path = self.path.clone();
        let file_len = self.file_len;
        let is_remote = self.is_remote;
        let use_store_get_ranges = self.use_store_get_ranges;
        let cancel = self.cancel.clone();
        let runtime = self.runtime.clone();
        let expected_lens: Vec<u64> = non_empty_ranges.iter().map(|r| r.end - r.start).collect();

        let caught = catch_unwind(AssertUnwindSafe(move || {
            runtime.block_on(fetch_ranges_async(
                store,
                path,
                non_empty_ranges,
                file_len,
                is_remote,
                use_store_get_ranges,
                cancel,
            ))
        }));

        let fetched = match caught {
            Ok(res) => res?,
            Err(_) => {
                return Err(FormatError::Corrupt {
                    reason: "decoder panicked",
                });
            }
        };

        if fetched.len() != expected_lens.len() {
            return Err(FormatError::Corrupt {
                reason: "missing or truncated object",
            });
        }
        let mut out = vec![Bytes::new(); ranges.len()];
        for ((slot, bytes), expected) in non_empty_indices
            .into_iter()
            .zip(fetched)
            .zip(expected_lens)
        {
            if bytes.len() as u64 != expected {
                return Err(FormatError::Corrupt {
                    reason: "missing or truncated object",
                });
            }
            out[slot] = bytes;
        }
        Ok(out)
    }
}

impl RangeReader for ObjectStoreRangeReader {
    fn file_len(&self) -> u64 {
        self.file_len
    }

    fn read_range(&self, range: Range<u64>) -> Result<Bytes, FormatError> {
        let mut bufs = self.fetch_ranges_sync(&[range])?;
        bufs.pop().ok_or(FormatError::Corrupt {
            reason: "missing or truncated object",
        })
    }

    fn read_ranges(&self, ranges: &[Range<u64>]) -> Result<Vec<Bytes>, FormatError> {
        self.fetch_ranges_sync(ranges)
    }

    fn is_remote(&self) -> bool {
        self.is_remote && self.runtime.runtime_flavor() == RuntimeFlavor::MultiThread
    }
}

async fn run_cancellable<F, T>(
    fut: F,
    notify: &tokio::sync::Notify,
    cancel: &CancelToken,
) -> Result<T, FormatError>
where
    F: Future<Output = T>,
{
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            _ = notify.notified() => {
                if cancel.is_cancelled() {
                    return Err(FormatError::Cancelled);
                }
            }
            res = &mut fut => return Ok(res),
        }
    }
}

async fn map_fetch_error(
    store: &Arc<dyn ObjectStore>,
    path: &ObjectPath,
    expected_file_size: u64,
    notify: &tokio::sync::Notify,
    cancel: &CancelToken,
    err: object_store::Error,
) -> FormatError {
    if crate::verify::is_corrupt_store_error(&err) {
        return FormatError::Corrupt {
            reason: "missing or truncated object",
        };
    }
    if matches!(
        &err,
        object_store::Error::Generic { store: name, .. }
            if *name == "LocalFileSystem" || *name == "InMemory"
    ) {
        let head_res = match run_cancellable(store.head(path), notify, cancel).await {
            Ok(res) => res,
            Err(cancel_err) => return cancel_err,
        };
        match head_res {
            Ok(meta) if meta.size < expected_file_size => {
                return FormatError::Corrupt {
                    reason: "missing or truncated object",
                };
            }
            Err(head_err) if crate::verify::is_corrupt_store_error(&head_err) => {
                return FormatError::Corrupt {
                    reason: "missing or truncated object",
                };
            }
            _ => {}
        }
    }
    FormatError::Store {
        reason: "object store read failed",
    }
}

fn checked_range_capacity(len: u64) -> Result<usize, FormatError> {
    usize::try_from(len)
        .ok()
        .filter(|&n| n <= isize::MAX as usize)
        .ok_or(FormatError::BoundsExceeded {
            reason: "object store range exceeds usize",
        })
}

async fn fetch_ranges_async(
    store: Arc<dyn ObjectStore>,
    path: ObjectPath,
    ranges: Vec<Range<u64>>,
    expected_file_size: u64,
    is_remote: bool,
    use_store_get_ranges: bool,
    cancel: CancelToken,
) -> Result<Vec<Bytes>, FormatError> {
    let notify = Arc::new(tokio::sync::Notify::new());
    let _cancel_guard = cancel.register_waker({
        let notify = Arc::clone(&notify);
        move || notify.notify_one()
    });
    if cancel.is_cancelled() {
        return Err(FormatError::Cancelled);
    }

    if use_store_get_ranges {
        let res = run_cancellable(store.get_ranges(&path, &ranges), &notify, &cancel).await?;
        return match res {
            Ok(bufs) => Ok(bufs),
            Err(err) => {
                Err(map_fetch_error(&store, &path, expected_file_size, &notify, &cancel, err).await)
            }
        };
    }

    let mut sub_ranges: Vec<Range<u64>> = Vec::with_capacity(ranges.len());
    let mut plan: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for range in &ranges {
        checked_range_capacity(range.end - range.start)?;
        let start_idx = sub_ranges.len();
        if is_remote && (range.end - range.start) > MAX_REMOTE_RAW_RANGE_BYTES {
            let mut pos = range.start;
            while pos < range.end {
                let end = pos
                    .saturating_add(MAX_REMOTE_RAW_RANGE_BYTES)
                    .min(range.end);
                sub_ranges.push(pos..end);
                pos = end;
            }
        } else {
            sub_ranges.push(range.clone());
        }
        plan.push((start_idx, sub_ranges.len() - start_idx));
    }

    let res = run_cancellable(
        futures::stream::iter(
            sub_ranges
                .iter()
                .cloned()
                .map(|r| store.get_range(&path, r)),
        )
        .buffered(MAX_CONCURRENT_RAW_GETS)
        .try_collect::<Vec<Bytes>>(),
        &notify,
        &cancel,
    )
    .await?;

    let sub_bufs = match res {
        Ok(bufs) => bufs,
        Err(err) => {
            return Err(
                map_fetch_error(&store, &path, expected_file_size, &notify, &cancel, err).await,
            );
        }
    };

    if sub_bufs.len() != sub_ranges.len() {
        return Err(FormatError::Corrupt {
            reason: "missing or truncated object",
        });
    }
    for (sub_buf, sub_range) in sub_bufs.iter().zip(&sub_ranges) {
        if sub_buf.len() as u64 != sub_range.end - sub_range.start {
            return Err(FormatError::Corrupt {
                reason: "missing or truncated object",
            });
        }
    }

    let mut iter = sub_bufs.into_iter();
    let mut out = Vec::with_capacity(plan.len());
    for (start_idx, count) in plan {
        if count == 1 {
            let Some(buf) = iter.next() else {
                return Err(FormatError::Corrupt {
                    reason: "missing or truncated object",
                });
            };
            out.push(buf);
        } else {
            let total_len: u64 = sub_ranges[start_idx..start_idx + count]
                .iter()
                .map(|r| r.end - r.start)
                .sum();
            let cap = checked_range_capacity(total_len)?;
            let mut buf = BytesMut::with_capacity(cap);
            for _ in 0..count {
                let Some(sub_buf) = iter.next() else {
                    return Err(FormatError::Corrupt {
                        reason: "missing or truncated object",
                    });
                };
                buf.extend_from_slice(&sub_buf);
            }
            out.push(buf.freeze());
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use object_store::memory::InMemory;
    use object_store::{
        GetOptions, GetRange, GetResult, GetResultPayload, ListResult, MultipartUpload, ObjectMeta,
        PutMultipartOptions, PutOptions, PutPayload, PutResult,
    };

    use super::*;

    const MIB: u64 = 1 << 20;

    #[derive(Debug)]
    struct RecordingStore {
        inner: Arc<InMemory>,
        get_ranges_calls: AtomicUsize,
        get_range_calls: Mutex<Vec<Range<u64>>>,
        truncate_subrange: AtomicBool,
        delay_ms: u64,
    }

    impl RecordingStore {
        fn new(inner: Arc<InMemory>) -> Self {
            Self {
                inner,
                get_ranges_calls: AtomicUsize::new(0),
                get_range_calls: Mutex::new(Vec::new()),
                truncate_subrange: AtomicBool::new(false),
                delay_ms: 0,
            }
        }

        fn clear_counts(&self) {
            self.get_ranges_calls.store(0, Ordering::Relaxed);
            self.get_range_calls.lock().unwrap().clear();
        }
    }

    impl fmt::Display for RecordingStore {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "RecordingStore")
        }
    }

    #[async_trait]
    impl ObjectStore for RecordingStore {
        async fn put_opts(
            &self,
            location: &ObjectPath,
            payload: PutPayload,
            opts: PutOptions,
        ) -> object_store::Result<PutResult> {
            self.inner.put_opts(location, payload, opts).await
        }

        async fn put_multipart_opts(
            &self,
            location: &ObjectPath,
            opts: PutMultipartOptions,
        ) -> object_store::Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, opts).await
        }

        async fn get_opts(
            &self,
            location: &ObjectPath,
            options: GetOptions,
        ) -> object_store::Result<GetResult> {
            if self.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            }
            if !options.head
                && let Some(GetRange::Bounded(range)) = &options.range
            {
                self.get_range_calls.lock().unwrap().push(range.clone());
                if self.truncate_subrange.load(Ordering::Relaxed) {
                    let res = self.inner.get_opts(location, options).await?;
                    let meta = res.meta.clone();
                    let res_range = res.range.clone();
                    let attributes = res.attributes.clone();
                    let bytes = res.bytes().await?;
                    let short = if bytes.is_empty() {
                        bytes
                    } else {
                        bytes.slice(..bytes.len() - 1)
                    };
                    return Ok(GetResult {
                        payload: GetResultPayload::Stream(Box::pin(futures::stream::once(
                            async move { Ok::<Bytes, object_store::Error>(short) },
                        ))),
                        meta,
                        range: res_range,
                        attributes,
                    });
                }
            }
            self.inner.get_opts(location, options).await
        }

        async fn get_ranges(
            &self,
            location: &ObjectPath,
            ranges: &[Range<u64>],
        ) -> object_store::Result<Vec<Bytes>> {
            self.get_ranges_calls.fetch_add(1, Ordering::Relaxed);
            self.inner.get_ranges(location, ranges).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, object_store::Result<ObjectPath>>,
        ) -> BoxStream<'static, object_store::Result<ObjectPath>> {
            self.inner.delete_stream(locations)
        }

        fn list(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> BoxStream<'static, object_store::Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(
            &self,
            prefix: Option<&ObjectPath>,
        ) -> object_store::Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        async fn copy_opts(
            &self,
            from: &ObjectPath,
            to: &ObjectPath,
            options: object_store::CopyOptions,
        ) -> object_store::Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_local_reads_opt_in_matches_reader_kind() {
        let mut tmp = tempfile::NamedTempFile::new().unwrap();
        tmp.write_all(b"statam-local-pack-bytes").unwrap();
        tmp.flush().unwrap();

        let local = LocalRangeReader {
            inner: FileReader::open(tmp.path()).unwrap(),
            cancel: CancelToken::new(),
        };
        assert!(local.supports_parallel_local_reads());
        assert!(!local.is_remote());

        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let handle = tokio::runtime::Handle::current();

        let obj_local = ObjectStoreRangeReader {
            store: Arc::clone(&store),
            path: ObjectPath::from("pack.ctpk"),
            file_len: 128,
            runtime: handle.clone(),
            is_remote: false,
            use_store_get_ranges: false,
            cancel: CancelToken::new(),
        };
        assert!(!obj_local.supports_parallel_local_reads());

        let obj_remote = ObjectStoreRangeReader {
            store,
            path: ObjectPath::from("pack.ctpk"),
            file_len: 128,
            runtime: handle,
            is_remote: true,
            use_store_get_ranges: false,
            cancel: CancelToken::new(),
        };
        assert!(!obj_remote.supports_parallel_local_reads());
        assert!(obj_remote.is_remote());
    }

    #[test]
    fn raw_store_uses_direct_get_range_and_splits_remote_2mib_while_cached_uses_get_ranges() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();

        let file_len = 7 * MIB;
        let data: Bytes = (0..file_len)
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect::<Vec<u8>>()
            .into();
        let path = ObjectPath::from("tables/spans/project=p/day=2026-11-11/0-test.cetra");

        let inner = Arc::new(InMemory::new());
        runtime
            .block_on(inner.put(&path, data.clone().into()))
            .unwrap();

        let recording = Arc::new(RecordingStore::new(Arc::clone(&inner)));
        let store: Arc<dyn ObjectStore> = Arc::clone(&recording) as Arc<dyn ObjectStore>;

        // 1. Raw + remote: splits > 2 MiB ranges into concurrent get_range calls, 0 get_ranges.
        let remote_raw = ObjectStoreRangeReader {
            store: Arc::clone(&store),
            path: path.clone(),
            file_len,
            runtime: handle.clone(),
            is_remote: true,
            use_store_get_ranges: false,
            cancel: CancelToken::new(),
        };
        let bufs = remote_raw
            .read_ranges(&[0..(5 * MIB), (6 * MIB)..(7 * MIB)])
            .unwrap();
        assert_eq!(bufs.len(), 2);
        assert_eq!(bufs[0], data.slice(0..usize::try_from(5 * MIB).unwrap()));
        assert_eq!(
            bufs[1],
            data.slice(usize::try_from(6 * MIB).unwrap()..usize::try_from(7 * MIB).unwrap())
        );
        assert_eq!(recording.get_ranges_calls.load(Ordering::Relaxed), 0);
        let mut calls = recording.get_range_calls.lock().unwrap().clone();
        calls.sort_by_key(|r| (r.start, r.end));
        assert_eq!(
            calls,
            vec![
                0..(2 * MIB),
                (2 * MIB)..(4 * MIB),
                (4 * MIB)..(5 * MIB),
                (6 * MIB)..(7 * MIB),
            ]
        );

        // Short sub-range returns Corrupt("missing or truncated object").
        recording.clear_counts();
        recording.truncate_subrange.store(true, Ordering::Relaxed);
        let err = remote_raw
            .read_ranges(std::slice::from_ref(&(0..(5 * MIB))))
            .expect_err("truncated sub-range must fail");
        assert!(matches!(
            err,
            FormatError::Corrupt {
                reason: "missing or truncated object"
            }
        ));
        recording.truncate_subrange.store(false, Ordering::Relaxed);

        // 2. Raw + local: does not split > 2 MiB ranges, still uses direct get_range (0 get_ranges).
        recording.clear_counts();
        let local_raw = ObjectStoreRangeReader {
            store: Arc::clone(&store),
            path: path.clone(),
            file_len,
            runtime: handle.clone(),
            is_remote: false,
            use_store_get_ranges: false,
            cancel: CancelToken::new(),
        };
        let bufs = local_raw
            .read_ranges(std::slice::from_ref(&(0..(5 * MIB))))
            .unwrap();
        assert_eq!(bufs, vec![data.slice(0..usize::try_from(5 * MIB).unwrap())]);
        assert_eq!(recording.get_ranges_calls.load(Ordering::Relaxed), 0);
        assert_eq!(
            *recording.get_range_calls.lock().unwrap(),
            vec![0..(5 * MIB)]
        );

        // 3. Cached mode: calls store.get_ranges (1 batch call, 0 direct get_range calls).
        recording.clear_counts();
        let cached = ObjectStoreRangeReader {
            store,
            path,
            file_len,
            runtime: handle,
            is_remote: true,
            use_store_get_ranges: true,
            cancel: CancelToken::new(),
        };
        let bufs = cached
            .read_ranges(&[0..(5 * MIB), (6 * MIB)..(7 * MIB)])
            .unwrap();
        assert_eq!(bufs[0], data.slice(0..usize::try_from(5 * MIB).unwrap()));
        assert_eq!(
            bufs[1],
            data.slice(usize::try_from(6 * MIB).unwrap()..usize::try_from(7 * MIB).unwrap())
        );
        assert_eq!(recording.get_ranges_calls.load(Ordering::Relaxed), 1);
        assert!(recording.get_range_calls.lock().unwrap().is_empty());
    }

    #[test]
    fn raw_fetch_honors_cancellation() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();

        let file_len = 5 * MIB;
        let data = Bytes::from(vec![0xAB_u8; usize::try_from(file_len).unwrap()]);
        let path = ObjectPath::from("tables/spans/project=p/day=2026-11-11/0-cancel.cetra");

        let inner = Arc::new(InMemory::new());
        runtime.block_on(inner.put(&path, data.into())).unwrap();

        let mut recording = RecordingStore::new(inner);
        recording.delay_ms = 200;
        let store: Arc<dyn ObjectStore> = Arc::new(recording);

        let cancel = CancelToken::new();
        let reader = ObjectStoreRangeReader {
            store,
            path,
            file_len,
            runtime: handle,
            is_remote: true,
            use_store_get_ranges: false,
            cancel: cancel.clone(),
        };

        let trigger = cancel;
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            trigger.cancel();
        });

        let err = reader
            .read_ranges(std::slice::from_ref(&(0..(5 * MIB))))
            .expect_err("cancelled raw fetch must return Cancelled");
        assert!(matches!(err, FormatError::Cancelled));
    }

    #[test]
    fn open_range_reader_respects_storage_io_read_cache_flag() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let key = "tables/spans/project=p/day=2026-11-11/0-io.cetra";
        let path = ObjectPath::from(key);
        let file_len = 5 * MIB;
        let data: Bytes = (0..file_len)
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect::<Vec<u8>>()
            .into();

        let inner = Arc::new(InMemory::new());
        runtime
            .block_on(inner.put(&path, data.clone().into()))
            .unwrap();
        let recording = Arc::new(RecordingStore::new(inner));

        let raw_io = StorageIo::from_remote_store(Arc::clone(&recording) as Arc<dyn ObjectStore>);
        assert!(!raw_io.has_read_cache());
        let raw_rr = open_range_reader(&raw_io, key, file_len, handle.clone(), CancelToken::new())
            .expect("open raw range reader");
        assert_eq!(raw_rr.read_range(0..file_len).unwrap(), data);
        assert_eq!(recording.get_ranges_calls.load(Ordering::Relaxed), 0);
        assert_eq!(recording.get_range_calls.lock().unwrap().len(), 3);

        let dir = tempfile::tempdir().unwrap();
        let disk = Arc::new(crate::disk::Disk::open(vec![dir.path().to_path_buf()], 0).unwrap());
        let cache = Arc::new(
            crate::read_cache::ReadCache::open(dir.path().join("cache"), 64 * MIB, disk, 0)
                .unwrap(),
        );
        let objects = crate::objects::Objects::remote_for_test(
            Arc::clone(&recording) as Arc<dyn ObjectStore>,
            dir.path(),
            crate::hooks::Hooks::default(),
            crate::objects::PutSizes::S3,
        )
        .unwrap()
        .with_read_cache(Arc::clone(&cache));

        recording.clear_counts();
        let bypassed_io = objects.raw_io();
        assert!(!bypassed_io.has_read_cache());
        let bypassed_rr = open_range_reader(
            &bypassed_io,
            key,
            file_len,
            handle.clone(),
            CancelToken::new(),
        )
        .expect("open bypassed range reader");
        assert_eq!(bypassed_rr.read_range(0..file_len).unwrap(), data);
        assert_eq!(cache.stats().blocks, 0);
        assert_eq!(recording.get_ranges_calls.load(Ordering::Relaxed), 0);

        recording.clear_counts();
        let cached_io = objects.io();
        assert!(cached_io.has_read_cache());
        let cached_rr = open_range_reader(&cached_io, key, file_len, handle, CancelToken::new())
            .expect("open cached range reader");
        assert_eq!(cached_rr.read_range(0..file_len).unwrap(), data);
        assert_eq!(cache.stats().blocks, 5);
        assert_eq!(cache.stats().misses, 5);

        recording.clear_counts();
        assert_eq!(cached_rr.read_range(0..file_len).unwrap(), data);
        assert!(recording.get_range_calls.lock().unwrap().is_empty());
        assert_eq!(cache.stats().hits, 5);
    }
}
