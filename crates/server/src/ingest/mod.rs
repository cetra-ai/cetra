//! OTLP/HTTP ingest (spec 02 § Endpoints, D-G-2 to D-G-9).
#![cfg_attr(not(test), allow(dead_code))] // no non-test caller until the route lands (G1.7)

pub(crate) mod body;
pub(crate) mod environment;
#[cfg(test)]
mod fixtures_tests;
pub(crate) mod grpc;
pub(crate) mod last_ingest;
pub(crate) mod otlp;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use bytes::Bytes;
use cetra_core::batch::spans_to_batch;
use cetra_core::error::CoreError;
use cetra_core::ids::{OrgId, ProjectId};
use cetra_core::media::MediaBlob as CoreBlob;
use cetra_otel::{
    DecodeError, ExportTraceServiceRequest, IngestContext, IngestLimits, Normalized, PriceTable,
    count_genai_log_records, decode_json, decode_logs_json, decode_logs_protobuf, decode_protobuf,
    normalize,
};
use cetra_storage::error::{AppendError, MediaError};
use cetra_storage::{MediaBlob, Storage};
use futures::{StreamExt, stream};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::agent_context::AgentContextStore;
use crate::config::{IngestConfig, MediaConfig};
use crate::eval::pending::PendingTraces;
use crate::http::AppState;
use crate::http::error::ApiError;
use crate::live::LiveBus;
use crate::meta::projects::ProjectRow;
use crate::usage::Usage;
use body::{BodyEncoding, BodyError, BodyFormat, DecompressError, decompress};
use environment::rewrite_reserved_environment;

/// Media puts in flight per request (D-G-9).
const MEDIA_CONCURRENCY: usize = 4;

/// Ingest state shared by every request (D-G-1). Holds no `AppState`.
pub(crate) struct Ingest {
    // Boxed to keep AppState futures under clippy's large_futures limit.
    prices: Arc<crate::prices::Prices>,
    budget: Arc<Semaphore>,
    max_request_bytes: usize,
    max_spans_per_request: usize,
    limits: IngestLimits,
    commits: Arc<Commits>,
    contexts: Arc<AgentContextStore>,
}

/// Budget held by one request from before its body is read until it is answered.
#[derive(Debug)]
pub(crate) struct Reservation(OwnedSemaphorePermit);

/// Commits running in their own task, so shutdown can wait for them (D-G-38).
#[derive(Debug, Default)]
struct Commits {
    running: AtomicUsize,
    done: Notify,
}

/// One running commit. Dropping it wakes [`Ingest::wait_for_commits`] when it was the last.
pub(crate) struct CommitGuard(Arc<Commits>);

impl Commits {
    fn enter(self: &Arc<Self>) -> CommitGuard {
        self.running.fetch_add(1, Ordering::SeqCst);
        CommitGuard(Arc::clone(self))
    }

    async fn idle(&self) {
        loop {
            let notified = self.done.notified();
            tokio::pin!(notified);
            // Registered before the check, so a guard dropped in between still wakes it.
            notified.as_mut().enable();
            if self.running.load(Ordering::SeqCst) == 0 {
                return;
            }
            notified.await;
        }
    }
}

impl Drop for CommitGuard {
    fn drop(&mut self) {
        if self.0.running.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.0.done.notify_waiters();
        }
    }
}

/// What `accept` produced. Holds the request's reservation until dropped.
#[derive(Debug)]
pub(crate) struct Accepted {
    pub(crate) normalized: Normalized,
    /// Pre-built and WAL-encoded spans batch, `Some` whenever `!normalized.spans.is_empty()`.
    pub(crate) prepared_batch: Option<cetra_storage::PreparedSpansBatch>,
    /// Raw body length, for logs.
    pub(crate) request_bytes: u64,
    pub(crate) decompressed_bytes: u64,
    /// Spans whose environment was rewritten (D-G-7).
    pub(crate) rewritten: usize,
    pub(crate) reservation: Reservation,
}

/// Where a commit goes and what it counts (D-G-8, D-G-30).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CommitTarget {
    pub(crate) org_id: OrgId,
    pub(crate) project_id: ProjectId,
    /// Bytes counted in `usage_daily.bytes`. In-process commits pass 0.
    pub(crate) request_bytes: u64,
    /// The request's `now`; its UTC day is the usage day.
    pub(crate) now_ns: i64,
}

/// What `commit` stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommitReceipt {
    /// Spans appended.
    pub(crate) accepted: usize,
    /// Blobs stored (including ones that already existed).
    pub(crate) media: usize,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum IngestError {
    #[error("{0:?}")]
    Body(BodyError),
    #[error("too many spans in one request")]
    TooManySpans,
    #[error("invalid OTLP payload")]
    Decode(#[source] DecodeError),
    #[error("ingest budget is full")]
    Busy,
    #[error("storage refused the append")]
    Append(#[source] AppendError),
    #[error("storage refused a media blob")]
    Media(#[source] MediaError),
    #[error("could not build the span batch")]
    Batch(#[source] CoreError),
    #[error("normalized media has an invalid hash")]
    MediaHash,
    #[error("ingest task failed")]
    Join(#[source] tokio::task::JoinError),
}

impl Ingest {
    pub(crate) fn new(
        config: &IngestConfig,
        media: &MediaConfig,
        prices: Arc<crate::prices::Prices>,
    ) -> Self {
        // Sizes were checked by `config::validate_ingest`; a value that does not fit is clipped.
        let max_request_bytes =
            usize::try_from(config.max_request_bytes.as_u64()).unwrap_or(usize::MAX);
        let max_inflight =
            usize::try_from(config.max_inflight_bytes.as_u64()).unwrap_or(usize::MAX);
        Self {
            prices,
            budget: Arc::new(Semaphore::new(max_inflight.min(Semaphore::MAX_PERMITS))),
            max_request_bytes,
            max_spans_per_request: usize::try_from(config.max_spans_per_request)
                .unwrap_or(usize::MAX),
            limits: config.limits(media),
            commits: Arc::default(),
            contexts: Arc::new(AgentContextStore::default()),
        }
    }

    /// The price tables (D-T-9). Callers pick the table of their project or org.
    pub(crate) fn prices(&self) -> &crate::prices::Prices {
        &self.prices
    }

    /// Coding-agent session contexts (D-CA-9).
    pub(crate) fn contexts(&self) -> &Arc<AgentContextStore> {
        &self.contexts
    }

    pub(crate) fn max_request_bytes(&self) -> usize {
        self.max_request_bytes
    }

    /// The normalizer's context for an in-process commit into `project` (D-I-21). The D85 age
    /// bound is the project's retention, or `retention_cap` (the org's window plus 30 days, D-P-22)
    /// when that is shorter.
    pub(crate) fn context(
        &self,
        project: &ProjectRow,
        retention_cap: Option<u32>,
        now_ns: i64,
    ) -> IngestContext {
        IngestContext {
            project_id: project.id,
            ingest_time: now_ns,
            retention_days: crate::retention::effective_days(project.retention_days, retention_cap),
            limits: self.limits,
        }
    }

    /// Reserves budget before the body is read (D-G-5). Never waits.
    ///
    /// The amount is `Content-Length` when it is at most `max_request_bytes`, otherwise
    /// `max_request_bytes` (a chunked body, or one the read will refuse anyway).
    pub(crate) fn reserve(&self, content_length: Option<u64>) -> Result<Reservation, IngestError> {
        let amount = content_length
            .and_then(|length| usize::try_from(length).ok())
            .filter(|length| *length <= self.max_request_bytes)
            .unwrap_or(self.max_request_bytes);
        self.reserve_exact(u64::try_from(amount).unwrap_or(u64::MAX))
    }

    /// Reserves exactly `bytes` (at least 1) of budget, for gRPC, where tonic has already
    /// read the message. Never waits: a count that does not fit a `u32` or the free budget
    /// is `Busy`.
    pub(crate) fn reserve_exact(&self, bytes: u64) -> Result<Reservation, IngestError> {
        let amount = u32::try_from(bytes.max(1)).map_err(|_| IngestError::Busy)?;
        self.budget
            .clone()
            .try_acquire_many_owned(amount)
            .map(Reservation)
            .map_err(|_| IngestError::Busy)
    }

    /// Sets `reservation` to exactly `bytes` of budget (D-G-5): a larger one gives back the
    /// rest, a smaller one takes what is missing. Never waits; `Busy` when the budget is full.
    pub(crate) fn fit(
        &self,
        reservation: &mut Reservation,
        bytes: usize,
    ) -> Result<(), IngestError> {
        let held = reservation.0.num_permits();
        if held > bytes {
            drop(reservation.0.split(held - bytes));
        } else if held < bytes {
            let missing = u32::try_from(bytes - held).map_err(|_| IngestError::Busy)?;
            let extra = self
                .budget
                .clone()
                .try_acquire_many_owned(missing)
                .map_err(|_| IngestError::Busy)?;
            reservation.0.merge(extra);
        }
        Ok(())
    }

    /// Decompresses, decodes, counts, normalizes and rewrites one OTLP request (D-G-2, D-G-7).
    ///
    /// `reservation` covers the raw body; decompressed chunks are reserved as they are
    /// produced. The result keeps the reservation until it is dropped.
    #[allow(clippy::too_many_arguments)] // the body, its reservation and format, and the project and clock
    pub(crate) async fn accept(
        &self,
        raw: Bytes,
        reservation: Reservation,
        format: BodyFormat,
        encoding: BodyEncoding,
        project: &ProjectRow,
        retention_cap: Option<u32>,
        now_ns: i64,
    ) -> Result<Accepted, IngestError> {
        let request_bytes = raw.len();
        let prices: Arc<PriceTable> = self.prices.for_project(project.org_id, project.id);
        let ctx = self.context(project, retention_cap, now_ns);
        let max_spans = self.max_spans_per_request;
        let contexts = self.contexts.project(project.id);
        let ((normalized, prepared_batch, rewritten), decompressed_bytes, reservation) = self
            .inflate(raw, reservation, encoding, move |body| {
                let request = match format {
                    BodyFormat::Protobuf => decode_protobuf(&body),
                    BodyFormat::Json => decode_json(&body),
                }
                .map_err(IngestError::Decode)?;
                // Drop the decompressed buffer before normalizing so peak RSS matches the
                // two-step path on large payloads.
                drop(body);
                let (normalized, rewritten) =
                    normalize_request(request, &ctx, &prices, contexts.as_deref(), max_spans)?;
                let prepared_batch = build_prepared_batch(ctx.project_id, &normalized.spans)?;
                Ok((normalized, prepared_batch, rewritten))
            })
            .await?;
        Ok(Accepted {
            normalized,
            prepared_batch,
            request_bytes: u64::try_from(request_bytes).unwrap_or(u64::MAX),
            decompressed_bytes: u64::try_from(decompressed_bytes).unwrap_or(u64::MAX),
            rewritten,
            reservation,
        })
    }

    /// Fits `reservation` to `raw`, decompresses it (the output is reserved as it is produced)
    /// and runs `process` on the decompressed bytes off the async threads. Returns the processed
    /// value, the decompressed size and the reservation.
    async fn inflate<T: Send + 'static>(
        &self,
        raw: Bytes,
        mut reservation: Reservation,
        encoding: BodyEncoding,
        process: impl FnOnce(Bytes) -> Result<T, IngestError> + Send + 'static,
    ) -> Result<(T, usize, Reservation), IngestError> {
        self.fit(&mut reservation, raw.len())?;
        let max_bytes = self.max_request_bytes;
        let semaphore = Arc::clone(&self.budget);
        let work = tokio::task::spawn_blocking(move || -> Result<_, IngestError> {
            let decompressed = {
                let mut reserve = |bytes: usize| -> bool {
                    let Ok(count) = u32::try_from(bytes) else {
                        return false;
                    };
                    match Arc::clone(&semaphore).try_acquire_many_owned(count) {
                        Ok(extra) => {
                            reservation.0.merge(extra);
                            true
                        }
                        Err(_) => false,
                    }
                };
                decompress(raw, encoding, max_bytes, &mut reserve).map_err(|error| match error {
                    DecompressError::Body(body) => IngestError::Body(body),
                    DecompressError::Budget => IngestError::Busy,
                })?
            };
            let decompressed_bytes = decompressed.len();
            let value = process(decompressed)?;
            Ok((value, decompressed_bytes, reservation))
        });
        match work.await {
            Ok(result) => result,
            Err(error) => Err(IngestError::Join(error)),
        }
    }

    /// Decodes an OTLP logs request and returns how many of its records look like GenAI
    /// content events (D-G-40). Nothing is stored. The body is held to the same size and
    /// budget limits as a trace request.
    pub(crate) async fn count_genai_logs(
        &self,
        raw: Bytes,
        reservation: Reservation,
        format: BodyFormat,
        encoding: BodyEncoding,
    ) -> Result<u64, IngestError> {
        let (count, _, _reservation) = self
            .inflate(raw, reservation, encoding, move |body| {
                let request = match format {
                    BodyFormat::Protobuf => decode_logs_protobuf(&body),
                    BodyFormat::Json => decode_logs_json(&body),
                }
                .map_err(IngestError::Decode)?;
                Ok(count_genai_log_records(&request))
            })
            .await?;
        Ok(count)
    }

    /// Counts, normalizes and rewrites a decoded request (D-G-2, D-G-7). Used by gRPC, whose
    /// request tonic decodes.
    #[allow(clippy::too_many_arguments)] // the request, its reservation and sizes, and the project and clock
    pub(crate) async fn accept_request(
        &self,
        request: ExportTraceServiceRequest,
        reservation: Reservation,
        request_bytes: u64,
        decompressed_bytes: u64,
        project: &ProjectRow,
        retention_cap: Option<u32>,
        now_ns: i64,
    ) -> Result<Accepted, IngestError> {
        let prices: Arc<PriceTable> = self.prices.for_project(project.org_id, project.id);
        let ctx = self.context(project, retention_cap, now_ns);
        let max_spans = self.max_spans_per_request;
        let contexts = self.contexts.project(project.id);
        let work = tokio::task::spawn_blocking(move || -> Result<_, IngestError> {
            let (normalized, rewritten) =
                normalize_request(request, &ctx, &prices, contexts.as_deref(), max_spans)?;
            let prepared_batch = build_prepared_batch(ctx.project_id, &normalized.spans)?;
            Ok((normalized, prepared_batch, rewritten))
        });
        let (normalized, prepared_batch, rewritten) = match work.await {
            Ok(result) => result?,
            Err(error) => return Err(IngestError::Join(error)),
        };
        Ok(Accepted {
            normalized,
            prepared_batch,
            request_bytes,
            decompressed_bytes,
            rewritten,
            reservation,
        })
    }

    /// Stores the media, then appends the spans (D-G-8, D-G-9), then counts the billable spans
    /// ([`billable_spans`]: every span outside a reserved environment, D-I-31, D-V-34) and the
    /// request bytes (D-G-30). Nothing is appended when a blob fails, and nothing is counted
    /// then. The caller's reservation covers the spans until this returns. Then records the trace
    /// in the trigger's pending map when its project has an online rule (D-I-8; memory only).
    #[allow(clippy::too_many_arguments)] // storage, usage, live, pending, target, normalized, and optional pre-encoded batch
    pub(crate) async fn commit(
        &self,
        storage: &Storage,
        usage: &Usage,
        live: &LiveBus,
        pending: &PendingTraces,
        target: CommitTarget,
        normalized: Normalized,
        prepared_batch: Option<cetra_storage::PreparedSpansBatch>,
    ) -> Result<CommitReceipt, IngestError> {
        let Normalized { spans, media, .. } = normalized;
        let mut stored = 0_usize;
        if !media.is_empty() {
            let starts = newest_span_starts(&spans);
            let blobs = media
                .into_iter()
                .map(|blob| {
                    let newest = starts.get(&blob.sha256).copied().unwrap_or(i64::MIN);
                    store_blob(blob, newest)
                })
                .collect::<Result<Vec<_>, _>>()?;
            let mut puts = stream::iter(blobs)
                .map(|blob| storage.put_media(target.project_id, blob))
                .buffer_unordered(MEDIA_CONCURRENCY);
            while let Some(result) = puts.next().await {
                result.map_err(IngestError::Media)?;
                stored += 1;
            }
        }
        let accepted = spans.len();
        let billable = billable_spans(&spans);
        if !spans.is_empty() {
            let (prepared, spans) = match prepared_batch {
                Some(prepared) => (prepared, spans),
                None => {
                    let project_id = target.project_id;
                    tokio::task::spawn_blocking(move || {
                        let batch = spans_to_batch(&spans).map_err(IngestError::Batch)?;
                        let prepared = cetra_storage::prepare_spans_batch(project_id, batch)
                            .map_err(IngestError::Append)?;
                        Ok::<_, IngestError>((prepared, spans))
                    })
                    .await
                    .map_err(IngestError::Join)??
                }
            };
            storage
                .append_prepared_spans(prepared)
                .await
                .map_err(IngestError::Append)?;
            live.publish(target.project_id, &spans);
            pending.observe(target.project_id, &spans, target.now_ns);
        }
        usage.add(
            target.org_id,
            target.project_id,
            target.now_ns,
            u64::try_from(billable).unwrap_or(u64::MAX),
            target.request_bytes,
            0,
        );
        Ok(CommitReceipt {
            accepted,
            media: stored,
        })
    }

    /// Waits until no commit started by [`commit_in_task`] is running (D-G-38).
    pub(crate) async fn wait_for_commits(&self) {
        self.commits.idle().await;
    }

    /// Holds the commits guard until the returned guard drops, so shutdown waits for work that
    /// the caller runs in its own task (D-G-38).
    pub(crate) fn hold_commits(&self) -> CommitGuard {
        self.commits.enter()
    }
}

/// Builds and WAL-encodes the spans batch off the async reactor when `spans` is non-empty.
fn build_prepared_batch(
    project_id: ProjectId,
    spans: &[cetra_core::span::Span],
) -> Result<Option<cetra_storage::PreparedSpansBatch>, IngestError> {
    if spans.is_empty() {
        return Ok(None);
    }
    let batch = spans_to_batch(spans).map_err(IngestError::Batch)?;
    let prepared =
        cetra_storage::prepare_spans_batch(project_id, batch).map_err(IngestError::Append)?;
    Ok(Some(prepared))
}

/// Validates the span count limit, normalizes an OTLP trace request, and rewrites reserved
/// environments, returning `(normalized, rewritten)`.
fn normalize_request(
    request: ExportTraceServiceRequest,
    ctx: &IngestContext,
    prices: &PriceTable,
    contexts: Option<&std::sync::RwLock<cetra_otel::AgentContexts>>,
    max_spans: usize,
) -> Result<(Normalized, usize), IngestError> {
    let spans = request
        .resource_spans
        .iter()
        .flat_map(|resource| resource.scope_spans.iter())
        .fold(0_usize, |total, scope| {
            total.saturating_add(scope.spans.len())
        });
    if spans > max_spans {
        return Err(IngestError::TooManySpans);
    }
    let empty = cetra_otel::AgentContexts::default();
    let guard = contexts.map(|lock| {
        lock.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    });
    let agents = guard.as_deref().unwrap_or(&empty);
    let mut normalized = normalize(request, ctx, prices, agents);
    let rewritten = rewrite_reserved_environment(&mut normalized.spans);
    Ok((normalized, rewritten))
}

/// Runs [`Ingest::commit`] in its own task and waits for it (D-G-38). When the request is
/// dropped while waiting (the client went away), the task still appends, publishes and counts
/// the spans. `reservation` moves into the task: the budget covers the spans until they are
/// appended (D-G-5).
pub(crate) async fn commit_in_task(
    state: &AppState,
    target: CommitTarget,
    normalized: Normalized,
    prepared_batch: Option<cetra_storage::PreparedSpansBatch>,
    reservation: Reservation,
) -> Result<CommitReceipt, IngestError> {
    let guard = state.ingest.commits.enter();
    let state = state.clone();
    let task = tokio::spawn(async move {
        let _guard = guard;
        let result = state
            .ingest
            .commit(
                &state.storage,
                &state.usage,
                &state.live,
                &state.pending,
                target,
                normalized,
                prepared_batch,
            )
            .await;
        drop(reservation);
        result
    });
    task.await.map_err(IngestError::Join)?
}

/// The newest `start_time` of the spans that reference each blob, keyed by the blob's hash
/// (the spans' `media_refs`, hex). A blob no span references has no entry (D-P-21).
pub(crate) fn newest_span_starts(spans: &[cetra_core::span::Span]) -> HashMap<String, i64> {
    let mut newest: HashMap<String, i64> = HashMap::new();
    for span in spans {
        for sha in &span.media_refs {
            newest
                .entry(sha.clone())
                .and_modify(|start| *start = (*start).max(span.start_time))
                .or_insert(span.start_time);
        }
    }
    newest
}

/// Spans that count as units (D173, D-V-23, D-V-34): every span outside a reserved environment.
/// The one units rule; `Ingest::commit` counts with it.
pub(crate) fn billable_spans(spans: &[cetra_core::span::Span]) -> usize {
    spans
        .iter()
        .filter(|span| {
            !span
                .environment
                .as_deref()
                .is_some_and(cetra_core::names::environment::is_reserved)
        })
        .count()
}

/// Converts a normalized blob to the storage type, checking that its hash is 32 bytes.
/// `newest_span_start` is the newest `start_time` of the spans that reference it.
fn store_blob(blob: CoreBlob, newest_span_start: i64) -> Result<MediaBlob, IngestError> {
    let digest = hex::decode(&blob.sha256).map_err(|_| IngestError::MediaHash)?;
    let sha256 = <[u8; 32]>::try_from(digest.as_slice()).map_err(|_| IngestError::MediaHash)?;
    Ok(MediaBlob {
        sha256,
        mime_type: blob.mime_type,
        bytes: Bytes::from(blob.bytes),
        newest_span_start,
    })
}

fn bad_request(detail: &str) -> ApiError {
    ApiError::BadRequest {
        detail: Some(detail.to_owned()),
        errors: Vec::new(),
    }
}

/// The mapping of spec 02 § Endpoints and the design's error table.
impl From<IngestError> for ApiError {
    fn from(error: IngestError) -> Self {
        match error {
            IngestError::Body(BodyError::UnsupportedType) => ApiError::UnsupportedMediaType {
                detail: "expected Content-Type application/x-protobuf or application/json",
            },
            IngestError::Body(BodyError::UnsupportedEncoding) => ApiError::UnsupportedMediaType {
                detail: "unsupported Content-Encoding",
            },
            IngestError::Body(BodyError::TooLarge) => ApiError::PayloadTooLarge {
                detail: "request body is too large",
            },
            IngestError::TooManySpans => ApiError::PayloadTooLarge {
                detail: "too many spans in one request",
            },
            IngestError::Body(BodyError::Corrupt) => bad_request("invalid compressed body"),
            IngestError::Body(BodyError::Read) => bad_request("could not read the request body"),
            IngestError::Body(BodyError::Timeout) => ApiError::RequestTimeout {
                detail: "the request body did not arrive in time",
            },
            IngestError::Decode(error) => bad_request(&error.to_string()),
            IngestError::Media(MediaError::Invalid { .. }) => {
                bad_request("invalid media in the request")
            }
            IngestError::Busy | IngestError::Append(AppendError::Backpressure) => {
                ApiError::Unavailable {
                    detail: "server is busy, retry later",
                }
            }
            IngestError::Append(AppendError::WalFailed)
            | IngestError::Media(
                MediaError::Object(_) | MediaError::Catalog(_) | MediaError::Query(_),
            ) => ApiError::Unavailable {
                detail: "storage is unavailable",
            },
            IngestError::Append(AppendError::DiskFull)
            | IngestError::Media(MediaError::DiskFull) => ApiError::Unavailable {
                detail: "storage is out of disk space",
            },
            IngestError::Append(AppendError::ShuttingDown) => ApiError::Unavailable {
                detail: "server is shutting down",
            },
            IngestError::Append(AppendError::ProjectDropped)
            | IngestError::Media(MediaError::ProjectDropped) => ApiError::NotFound,
            error @ (IngestError::Media(
                MediaError::HashMismatch
                | MediaError::NotFound
                | MediaError::InvalidRange
                | MediaError::Fault,
            )
            | IngestError::MediaHash
            | IngestError::Append(AppendError::InvalidBatch { .. })
            | IngestError::Batch(_)
            | IngestError::Join(_)) => ApiError::Internal(Box::new(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::Path;
    use std::time::Duration;

    use crate::test_support::raw_query;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use bytesize::ByteSize;
    use cetra_core::enums::{CostSource, SpanKind};
    use cetra_core::ids::ProjectId;
    use cetra_core::media::MediaBlob as CoreBlob;
    use cetra_core::names::environment::EVAL as EVAL_ENVIRONMENT;
    use cetra_otel::{
        ExportTraceServiceRequest, PriceRow, PriceScope, Rejections, builtin_price_rows,
        decode_json,
    };
    use cetra_storage::error::ObjectError;
    use prost::Message;
    use sha2::{Digest, Sha256};
    use uuid::Uuid;

    use super::*;
    use crate::meta::model_prices;
    use crate::meta::orgs::insert_org;
    use crate::meta::projects::{ProjectRow, insert_project};
    use crate::test_support::{Seeded, TestApp, dataset_span};

    fn fixture(relative: &str) -> Vec<u8> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/otlp")
            .join(relative);
        std::fs::read(&path).expect("fixture is readable")
    }

    fn builtin_prices() -> PriceTable {
        PriceTable::new(builtin_price_rows()).expect("built-in price table")
    }

    fn span_count(request: &ExportTraceServiceRequest) -> usize {
        request
            .resource_spans
            .iter()
            .flat_map(|resource| resource.scope_spans.iter())
            .map(|scope| scope.spans.len())
            .sum()
    }

    fn encode(body: &[u8], encoding: BodyEncoding) -> Vec<u8> {
        match encoding {
            BodyEncoding::Identity => body.to_vec(),
            BodyEncoding::Gzip => {
                let mut encoder =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(body).expect("gzip write");
                encoder.finish().expect("gzip finish")
            }
            BodyEncoding::Deflate => {
                let mut encoder =
                    flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                encoder.write_all(body).expect("zlib write");
                encoder.finish().expect("zlib finish")
            }
            BodyEncoding::Zstd => zstd::stream::encode_all(body, 0).expect("zstd encode"),
        }
    }

    /// `normalize` with the context `accept` builds for `project` at `now`.
    fn expected(
        app: &TestApp,
        project: &ProjectRow,
        now: i64,
        request: &ExportTraceServiceRequest,
        prices: &PriceTable,
    ) -> Normalized {
        let ctx = IngestContext {
            project_id: project.id,
            ingest_time: now,
            retention_days: project.retention_days,
            limits: app.state.config.ingest.limits(&app.state.config.media),
        };
        normalize(
            request.clone(),
            &ctx,
            prices,
            &cetra_otel::AgentContexts::default(),
        )
    }

    /// The commit target of `project` at the app's clock, with no request bytes.
    fn target(app: &TestApp, project: &ProjectRow) -> CommitTarget {
        CommitTarget {
            org_id: project.org_id,
            project_id: project.id,
            request_bytes: 0,
            now_ns: app.state.clock.now_ns(),
        }
    }

    /// Reserves for `body` and runs `accept` on it.
    async fn accept_body(
        app: &TestApp,
        project: &ProjectRow,
        body: Vec<u8>,
        format: BodyFormat,
        encoding: BodyEncoding,
    ) -> Result<Accepted, IngestError> {
        let reservation = app.state.ingest.reserve(Some(body.len() as u64))?;
        app.state
            .ingest
            .accept(
                Bytes::from(body),
                reservation,
                format,
                encoding,
                project,
                None,
                app.state.clock.now_ns(),
            )
            .await
    }

    /// `accept` on the fixture's OTLP/JSON body, then the normalized result.
    async fn accepted_fixture(app: &TestApp, project: &ProjectRow, relative: &str) -> Normalized {
        let body = fixture(relative);
        accept_body(app, project, body, BodyFormat::Json, BodyEncoding::Identity)
            .await
            .expect("fixture is accepted")
            .normalized
    }

    /// Spans in the project, read through the storage query provider.
    async fn stored_spans(app: &TestApp, project: ProjectId) -> usize {
        raw_query(&app.state.storage, project)
            .await
            .collect_raw_spans()
            .await
            .expect("collect raw spans")
            .iter()
            .map(cetra_column::Batch::num_rows)
            .sum()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_returns_what_normalize_returns_for_json_and_protobuf() {
        let app = TestApp::new().await;
        let seeded: Seeded = app.seed().await;
        let now = app.state.clock.now_ns();
        let json = fixture("genai/openai-v2-chat-tool/input.json");
        let request = decode_json(&json).expect("fixture decodes");
        let want = expected(&app, &seeded.project, now, &request, &builtin_prices());
        let cases = [
            (BodyFormat::Json, json.clone()),
            (BodyFormat::Protobuf, request.encode_to_vec()),
        ];
        for (format, body) in cases {
            let body_len = body.len();
            let accepted = accept_body(&app, &seeded.project, body, format, BodyEncoding::Identity)
                .await
                .expect("accepted");
            assert_eq!(accepted.normalized, want, "{format:?}");
            assert_eq!(accepted.rewritten, 0);
            assert_eq!(accepted.request_bytes, u64::try_from(body_len).unwrap_or(0));
            assert_eq!(accepted.decompressed_bytes, accepted.request_bytes);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_content_encoding_decodes_to_the_same_result() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let now = app.state.clock.now_ns();
        let json = fixture("genai/openai-v2-chat-tool/input.json");
        let request = decode_json(&json).expect("fixture decodes");
        let want = expected(&app, &seeded.project, now, &request, &builtin_prices());
        let protobuf = request.encode_to_vec();
        let encodings = [
            BodyEncoding::Identity,
            BodyEncoding::Gzip,
            BodyEncoding::Deflate,
            BodyEncoding::Zstd,
        ];
        for (format, plain) in [(BodyFormat::Json, &json), (BodyFormat::Protobuf, &protobuf)] {
            for encoding in encodings {
                let body = encode(plain, encoding);
                let compressed_len = body.len();
                let accepted = accept_body(&app, &seeded.project, body, format, encoding)
                    .await
                    .expect("accepted");
                assert_eq!(accepted.normalized, want, "{format:?} {encoding:?}");
                assert_eq!(
                    accepted.request_bytes,
                    u64::try_from(compressed_len).unwrap_or(0)
                );
                assert_eq!(
                    accepted.decompressed_bytes,
                    u64::try_from(plain.len()).unwrap_or(0)
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn too_many_spans_are_refused_before_normalizing() {
        let body = fixture("cetra/input-output-formats/input.json");
        let spans = span_count(&decode_json(&body).expect("fixture decodes"));
        assert!(spans >= 3, "the fixture has {spans} spans");
        let app = TestApp::with_config(|config| config.ingest.max_spans_per_request = 2).await;
        let seeded = app.seed().await;
        let error = accept_body(
            &app,
            &seeded.project,
            body,
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect_err("over the span limit");
        assert!(matches!(error, IngestError::TooManySpans), "{error:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reserve_refuses_while_the_budget_is_held() {
        let app = TestApp::with_config(|config| {
            config.ingest.max_request_bytes = ByteSize::kib(1);
            config.ingest.max_inflight_bytes = ByteSize::kib(1);
        })
        .await;
        let ingest = &app.state.ingest;
        let held = ingest.reserve(Some(600)).expect("the first request fits");
        assert!(matches!(ingest.reserve(Some(600)), Err(IngestError::Busy)));
        drop(held);
        ingest
            .reserve(Some(600))
            .expect("fits again after the release");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_gives_back_the_unused_part_of_a_chunked_reservation() {
        let app = TestApp::with_config(|config| {
            config.ingest.max_request_bytes = ByteSize::kib(1);
            config.ingest.max_inflight_bytes = ByteSize::kib(1);
        })
        .await;
        let seeded = app.seed().await;
        let ingest = &app.state.ingest;
        assert_eq!(ingest.max_request_bytes(), 1024);
        // No Content-Length: the whole budget is reserved.
        let reservation = ingest.reserve(None).expect("the whole budget");
        assert_eq!(ingest.budget.available_permits(), 0);
        let body = format!("{:<20}", "{}");
        let accepted = ingest
            .accept(
                Bytes::from(body),
                reservation,
                BodyFormat::Json,
                BodyEncoding::Identity,
                &seeded.project,
                None,
                app.state.clock.now_ns(),
            )
            .await
            .expect("an empty request is accepted");
        assert_eq!(ingest.budget.available_permits(), 1024 - 20);
        assert!(matches!(ingest.reserve(Some(1005)), Err(IngestError::Busy)));
        drop(accepted.reservation);
        assert_eq!(ingest.budget.available_permits(), 1024);
        ingest
            .reserve(Some(1000))
            .expect("the whole budget is free again");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn decompression_reserves_its_output_against_the_budget() {
        let app = TestApp::with_config(|config| {
            config.ingest.max_request_bytes = ByteSize::kib(8);
            config.ingest.max_inflight_bytes = ByteSize::kib(2);
        })
        .await;
        let seeded = app.seed().await;
        // Small on the wire, 4 KiB once decompressed: above the 2 KiB budget.
        let compressed = encode(&vec![b' '; 4096], BodyEncoding::Gzip);
        assert!(compressed.len() < 100, "{} bytes", compressed.len());
        let error = accept_body(
            &app,
            &seeded.project,
            compressed,
            BodyFormat::Json,
            BodyEncoding::Gzip,
        )
        .await
        .expect_err("the output does not fit the budget");
        assert!(matches!(error, IngestError::Busy), "{error:?}");
        assert_eq!(app.state.ingest.budget.available_permits(), 2048);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_builtin_table_is_what_accept_uses_without_custom_rows() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let now = app.state.clock.now_ns();
        let body = fixture("edge/cost-embedding/input.json");
        let request = decode_json(&body).expect("fixture decodes");
        let priced = expected(&app, &seeded.project, now, &request, &builtin_prices());
        let empty = PriceTable::new(Vec::new()).expect("an empty table compiles");
        let unpriced = expected(&app, &seeded.project, now, &request, &empty);
        assert_ne!(priced, unpriced, "the fixture must have a built-in price");
        app.state
            .ingest
            .prices()
            .set_builtin(PriceTable::new(Vec::new()).expect("an empty table compiles"));
        let accepted = accept_body(
            &app,
            &seeded.project,
            body,
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("accepted");
        assert_eq!(accepted.normalized, unpriced);
    }

    /// Stores one catch-all row priced `input` per million tokens: in `org`'s scope, or in
    /// `project`'s when given. Then reloads the org's tables, as a price write does.
    async fn store_price(app: &TestApp, org: OrgId, project: Option<ProjectId>, input: f64) {
        let row = PriceRow {
            scope: if project.is_some() {
                PriceScope::Project
            } else {
                PriceScope::Org
            },
            model_name: "any".to_owned(),
            match_pattern: ".*".to_owned(),
            provider: None,
            valid_from: 0,
            price_input: Some(input),
            price_output: Some(input),
            price_cache_read: None,
            price_cache_write: None,
            price_reasoning: None,
            tiers: None,
        };
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    model_prices::insert_tx(conn, Uuid::now_v7(), org, project, &row, now)
                        .await
                        .map(|_| ())
                })
            })
            .await
            .unwrap();
        app.state
            .ingest
            .prices()
            .reload_org(app.state.meta.reader(), org)
            .await
            .unwrap();
    }

    /// The embedding span of the cost fixture, which has one million input tokens.
    fn embedding(normalized: &Normalized) -> &cetra_core::span::Span {
        normalized
            .spans
            .iter()
            .find(|span| span.span_kind == SpanKind::Embedding)
            .expect("the fixture has an embedding span")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_project_row_prices_that_project_only() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _) = app.add_project(&seeded, "other", None).await;
        app.state
            .ingest
            .prices()
            .set_builtin(PriceTable::new(Vec::new()).expect("an empty table compiles"));
        store_price(&app, seeded.org_id, Some(seeded.project.id), 1.0).await;
        let body = fixture("edge/cost-embedding/input.json");
        let priced = accept_body(
            &app,
            &seeded.project,
            body.clone(),
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("accepted");
        let span = embedding(&priced.normalized);
        assert_eq!(span.cost_source, Some(CostSource::Computed));
        assert_eq!(span.cost_input, Some(1.0));
        let unpriced = accept_body(&app, &other, body, BodyFormat::Json, BodyEncoding::Identity)
            .await
            .expect("accepted");
        assert_eq!(
            embedding(&unpriced.normalized).cost_source,
            Some(CostSource::None)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_org_row_prices_every_project_of_the_org() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _) = app.add_project(&seeded, "other", None).await;
        let now = app.state.clock.now_ns();
        let foreign = app
            .state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let org =
                        insert_org(conn, OrgId::new_v7(), "Elsewhere", "elsewhere", now).await?;
                    insert_project(conn, org.id, "Far", "far", None, now).await
                })
            })
            .await
            .unwrap();
        store_price(&app, seeded.org_id, None, 1.0).await;
        let body = fixture("edge/cost-embedding/input.json");
        for project in [&seeded.project, &other] {
            let accepted = accept_body(
                &app,
                project,
                body.clone(),
                BodyFormat::Json,
                BodyEncoding::Identity,
            )
            .await
            .expect("accepted");
            assert_eq!(embedding(&accepted.normalized).cost_input, Some(1.0));
        }
        let accepted = accept_body(
            &app,
            &foreign,
            body,
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("accepted");
        assert_eq!(
            embedding(&accepted.normalized).cost_source,
            Some(CostSource::Computed),
            "the built-in row prices it"
        );
        assert_ne!(embedding(&accepted.normalized).cost_input, Some(1.0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_project_row_beats_an_org_row() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _) = app.add_project(&seeded, "other", None).await;
        store_price(&app, seeded.org_id, None, 1.0).await;
        store_price(&app, seeded.org_id, Some(seeded.project.id), 2.0).await;
        let body = fixture("edge/cost-embedding/input.json");
        let own = accept_body(
            &app,
            &seeded.project,
            body.clone(),
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("accepted");
        let shared = accept_body(&app, &other, body, BodyFormat::Json, BodyEncoding::Identity)
            .await
            .expect("accepted");
        assert_eq!(embedding(&own.normalized).cost_input, Some(2.0));
        assert_eq!(embedding(&shared.normalized).cost_input, Some(1.0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_request_gives_what_accept_gives_for_the_same_bytes() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let json = fixture("genai/openai-v2-chat-tool/input.json");
        let request = decode_json(&json).expect("fixture decodes");
        let len = u64::try_from(json.len()).unwrap_or(u64::MAX);
        let reservation = app.state.ingest.reserve_exact(len).expect("reserved");
        let via_request = app
            .state
            .ingest
            .accept_request(
                request,
                reservation,
                len,
                len,
                &seeded.project,
                None,
                app.state.clock.now_ns(),
            )
            .await
            .expect("accepted");
        let via_bytes = accept_body(
            &app,
            &seeded.project,
            json,
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("accepted");
        assert_eq!(via_request.normalized, via_bytes.normalized);
        assert_eq!(via_request.rewritten, via_bytes.rewritten);
        assert_eq!(via_request.request_bytes, len);
        assert_eq!(via_request.decompressed_bytes, len);
        assert!(via_request.prepared_batch.is_some());
        assert!(via_bytes.prepared_batch.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reserve_exact_refuses_a_count_that_does_not_fit_a_u32() {
        let app = TestApp::new().await;
        let ingest = &app.state.ingest;
        assert!(matches!(
            ingest.reserve_exact(u64::MAX),
            Err(IngestError::Busy)
        ));
        let minimum = ingest.reserve_exact(0).expect("zero reserves one byte");
        assert_eq!(minimum.0.num_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_stores_media_and_spans() {
        let app = TestApp::with_config(|config| config.media.min_bytes = ByteSize::b(1)).await;
        let seeded = app.seed().await;
        let normalized =
            accepted_fixture(&app, &seeded.project, "cetra/sdk-media-bytes/input.json").await;
        let blob = normalized
            .media
            .first()
            .cloned()
            .expect("the fixture has a blob");
        let span_total = normalized.spans.len();
        let receipt = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &seeded.project),
                normalized,
                None,
            )
            .await
            .expect("committed");
        assert_eq!(
            receipt,
            CommitReceipt {
                accepted: span_total,
                media: 1
            }
        );
        let mut sha = [0_u8; 32];
        sha.copy_from_slice(&hex::decode(&blob.sha256).expect("hex"));
        let read = app
            .state
            .storage
            .get_media(seeded.project.id, &sha, None, None)
            .await
            .expect("the blob is stored");
        assert_eq!(read.bytes.as_ref(), blob.bytes.as_slice());
        assert_eq!(read.mime_type, blob.mime_type);
        assert_eq!(stored_spans(&app, seeded.project.id).await, span_total);
        // The span row carries the media reference.
        let ctx = cetra_storage::QueryContext::new(
            raw_query(&app.state.storage, seeded.project.id).await,
            None,
        )
        .expect("context");
        let json = ctx
            .sql_json(cetra_storage::SqlRequest {
                query: "SELECT media_refs FROM spans",
                params: &serde_json::Map::new(),
                limit: 100,
                timeout: Duration::from_secs(10),
            })
            .await
            .expect("sql");
        let serialized = serde_json::to_string(&json.rows).expect("json");
        assert!(
            serialized.contains(&blob.sha256),
            "the stored span does not reference the blob: {serialized}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_refuses_a_blob_whose_hash_does_not_match_and_appends_nothing() {
        let app = TestApp::with_config(|config| config.media.min_bytes = ByteSize::b(1)).await;
        let seeded = app.seed().await;
        let mut normalized =
            accepted_fixture(&app, &seeded.project, "cetra/sdk-media-bytes/input.json").await;
        normalized.media = vec![CoreBlob {
            sha256: "ab".repeat(32),
            mime_type: "image/png".to_owned(),
            bytes: b"bytes that do not hash to that".to_vec(),
        }];
        let error = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                CommitTarget {
                    request_bytes: 7,
                    ..target(&app, &seeded.project)
                },
                normalized,
                None,
            )
            .await
            .expect_err("the hash does not match");
        assert!(
            matches!(error, IngestError::Media(MediaError::HashMismatch)),
            "{error:?}"
        );
        assert_eq!(stored_spans(&app, seeded.project.id).await, 0);
        app.state
            .usage
            .flush(&app.state.meta)
            .await
            .expect("usage flushes");
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM usage_daily")
            .fetch_one(app.state.meta.reader())
            .await
            .expect("count");
        assert_eq!(rows, 0, "a failed commit counts nothing");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_refuses_an_invalid_mime_type_and_appends_nothing() {
        let app = TestApp::with_config(|config| config.media.min_bytes = ByteSize::b(1)).await;
        let seeded = app.seed().await;
        let mut normalized =
            accepted_fixture(&app, &seeded.project, "cetra/sdk-media-bytes/input.json").await;
        let bytes = b"long mime".to_vec();
        normalized.media = vec![CoreBlob {
            sha256: hex::encode(Sha256::digest(&bytes)),
            mime_type: "x".repeat(300),
            bytes,
        }];
        let error = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &seeded.project),
                normalized,
                None,
            )
            .await
            .expect_err("the MIME type is too long");
        assert!(
            matches!(error, IngestError::Media(MediaError::Invalid { .. })),
            "{error:?}"
        );
        assert_eq!(stored_spans(&app, seeded.project.id).await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_with_nothing_to_store_appends_nothing() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let receipt = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                CommitTarget {
                    request_bytes: 7,
                    ..target(&app, &seeded.project)
                },
                Normalized {
                    spans: Vec::new(),
                    media: Vec::new(),
                    rejections: Rejections::default(),
                    discarded: 0,
                },
                None,
            )
            .await
            .expect("nothing to commit is not an error");
        assert_eq!(
            receipt,
            CommitReceipt {
                accepted: 0,
                media: 0
            }
        );
        assert_eq!(stored_spans(&app, seeded.project.id).await, 0);
        app.state
            .usage
            .flush(&app.state.meta)
            .await
            .expect("usage flushes");
        let counted: (i64, i64) =
            sqlx::query_as("SELECT spans, bytes FROM usage_daily WHERE project_id = ?")
                .bind(seeded.project.id.to_string())
                .fetch_one(app.state.meta.reader())
                .await
                .expect("one usage row for the day");
        assert_eq!(counted, (0, 7));
    }

    #[test]
    fn billable_spans_skips_reserved_environments() {
        let base = dataset_span(0);
        let spans: Vec<cetra_core::span::Span> = [
            None,
            Some("production".to_owned()),
            Some(EVAL_ENVIRONMENT.to_owned()),
            Some(cetra_core::names::environment::PLAYGROUND.to_owned()),
        ]
        .into_iter()
        .map(|environment| cetra_core::span::Span {
            environment,
            ..base.clone()
        })
        .collect();
        assert_eq!(billable_spans(&spans), 2);
        assert_eq!(billable_spans(&[]), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn judge_spans_are_not_billable() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let normalized = accepted_fixture(
            &app,
            &seeded.project,
            "genai/openai-v2-chat-tool/input.json",
        )
        .await;
        let base = normalized
            .spans
            .first()
            .cloned()
            .expect("the fixture has a span");
        let spans = [
            Some(EVAL_ENVIRONMENT.to_owned()),
            Some(EVAL_ENVIRONMENT.to_owned()),
            Some("production".to_owned()),
        ]
        .into_iter()
        .map(|environment| cetra_core::span::Span {
            environment,
            ..base.clone()
        })
        .collect();
        let receipt = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &seeded.project),
                Normalized {
                    spans,
                    media: Vec::new(),
                    rejections: Rejections::default(),
                    discarded: 0,
                },
                None,
            )
            .await
            .expect("committed");
        assert_eq!(receipt.accepted, 3);
        app.state
            .usage
            .flush(&app.state.meta)
            .await
            .expect("usage flushes");
        let counted: i64 = sqlx::query_scalar("SELECT spans FROM usage_daily WHERE project_id = ?")
            .bind(seeded.project.id.to_string())
            .fetch_one(app.state.meta.reader())
            .await
            .expect("one usage row for the day");
        assert_eq!(counted, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_records_tracked_projects_only() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let normalized = accepted_fixture(
            &app,
            &seeded.project,
            "genai/openai-v2-chat-tool/input.json",
        )
        .await;
        let base = normalized
            .spans
            .first()
            .cloned()
            .expect("the fixture has a span");
        let other_trace = cetra_core::ids::TraceId::from_bytes([9; 16]).expect("not all zero");
        let production = cetra_core::span::Span {
            environment: Some("production".to_owned()),
            ..base.clone()
        };
        let judge = cetra_core::span::Span {
            environment: Some(EVAL_ENVIRONMENT.to_owned()),
            trace_id: other_trace,
            ..base.clone()
        };
        let pending = &app.state.pending;
        pending.set_tracked(std::collections::HashSet::from([seeded.project.id]));
        let commit = |spans: Vec<cetra_core::span::Span>| {
            app.state.ingest.commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                pending,
                target(&app, &seeded.project),
                Normalized {
                    spans,
                    media: Vec::new(),
                    rejections: Rejections::default(),
                    discarded: 0,
                },
                None,
            )
        };
        commit(vec![production.clone()]).await.expect("committed");
        assert_eq!(pending.len(), 1);
        commit(vec![judge]).await.expect("committed");
        assert_eq!(pending.len(), 1, "an evaluation span is not tracked");
        pending.set_tracked(std::collections::HashSet::new());
        assert_eq!(pending.len(), 0);
        commit(vec![production]).await.expect("committed");
        assert_eq!(pending.len(), 0, "an untracked project is not tracked");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn commit_after_the_project_is_dropped_is_refused() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let normalized = accepted_fixture(
            &app,
            &seeded.project,
            "genai/openai-v2-chat-tool/input.json",
        )
        .await;
        app.state
            .storage
            .drop_project(seeded.project.id)
            .await
            .expect("the project drops");
        let error = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &seeded.project),
                normalized,
                None,
            )
            .await
            .expect_err("a dropped project takes no spans");
        assert!(
            matches!(error, IngestError::Append(AppendError::ProjectDropped)),
            "{error:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_commit_finishes_after_its_request_is_dropped() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let normalized =
            accepted_fixture(&app, &seeded.project, "cetra/sdk-observe-nested/input.json").await;
        let spans = normalized.spans.len();
        assert!(spans > 0);
        // A receiver must exist, or `publish` builds nothing.
        let mut bus = app.state.live.subscribe();
        let reservation = app.state.ingest.reserve_exact(1).expect("budget");
        // Poll the commit once and drop it, as a disconnecting client does. Tokio's `timeout`
        // polls the future before checking the deadline; do not assert on the result.
        let _polled = tokio::time::timeout(
            Duration::ZERO,
            commit_in_task(
                &app.state,
                target(&app, &seeded.project),
                normalized,
                None,
                reservation,
            ),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(10), app.state.ingest.wait_for_commits())
            .await
            .expect("the commit finishes");
        assert_eq!(stored_spans(&app, seeded.project.id).await, spans);
        let event = bus.try_recv().expect("an event was published");
        assert_eq!(event.spans.len(), spans);
        app.state
            .usage
            .flush(&app.state.meta)
            .await
            .expect("usage flushes");
        let counted: i64 = sqlx::query_scalar("SELECT spans FROM usage_daily WHERE project_id = ?")
            .bind(seeded.project.id.to_string())
            .fetch_one(app.state.meta.reader())
            .await
            .expect("one usage row for the day");
        assert_eq!(counted, i64::try_from(spans).unwrap());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn wait_for_commits_returns_at_once_when_idle() {
        let app = TestApp::new().await;
        tokio::time::timeout(
            Duration::from_millis(100),
            app.state.ingest.wait_for_commits(),
        )
        .await
        .expect("idle");
    }

    /// Status, `Retry-After`, problem `code` and `detail` of the response for `error`.
    async fn problem_of(error: IngestError) -> (StatusCode, Option<String>, serde_json::Value) {
        let response = ApiError::from(error).into_response();
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .map(|value| value.to_str().expect("ascii").to_owned());
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let problem = serde_json::from_slice(&body).expect("problem JSON");
        (status, retry_after, problem)
    }

    #[tokio::test]
    async fn error_mapping_matches_the_design_table() {
        // (error, status, code, detail, Retry-After)
        type Row = (
            IngestError,
            u16,
            &'static str,
            Option<&'static str>,
            Option<&'static str>,
        );
        let cases: Vec<Row> = vec![
            (
                IngestError::Body(BodyError::UnsupportedType),
                415,
                "unsupported_media_type",
                Some("expected Content-Type application/x-protobuf or application/json"),
                None,
            ),
            (
                IngestError::Body(BodyError::UnsupportedEncoding),
                415,
                "unsupported_media_type",
                Some("unsupported Content-Encoding"),
                None,
            ),
            (
                IngestError::Body(BodyError::TooLarge),
                413,
                "payload_too_large",
                Some("request body is too large"),
                None,
            ),
            (
                IngestError::TooManySpans,
                413,
                "payload_too_large",
                Some("too many spans in one request"),
                None,
            ),
            (
                IngestError::Body(BodyError::Corrupt),
                400,
                "bad_request",
                Some("invalid compressed body"),
                None,
            ),
            (
                IngestError::Body(BodyError::Read),
                400,
                "bad_request",
                Some("could not read the request body"),
                None,
            ),
            (
                IngestError::Body(BodyError::Timeout),
                408,
                "request_timeout",
                Some("the request body did not arrive in time"),
                None,
            ),
            (
                IngestError::Media(MediaError::Invalid { reason: "mime" }),
                400,
                "bad_request",
                Some("invalid media in the request"),
                None,
            ),
            (
                IngestError::Busy,
                503,
                "busy",
                Some("server is busy, retry later"),
                Some("1"),
            ),
            (
                IngestError::Append(AppendError::Backpressure),
                503,
                "busy",
                Some("server is busy, retry later"),
                Some("1"),
            ),
            (
                IngestError::Append(AppendError::WalFailed),
                503,
                "busy",
                Some("storage is unavailable"),
                Some("1"),
            ),
            (
                IngestError::Append(AppendError::ShuttingDown),
                503,
                "busy",
                Some("server is shutting down"),
                Some("1"),
            ),
            (
                IngestError::Media(MediaError::Object(ObjectError::AlreadyExists {
                    path: "media/x".to_owned(),
                })),
                503,
                "busy",
                Some("storage is unavailable"),
                Some("1"),
            ),
            (
                IngestError::Media(MediaError::Catalog(
                    cetra_storage::error::CatalogError::Corrupt { what: "test" },
                )),
                503,
                "busy",
                Some("storage is unavailable"),
                Some("1"),
            ),
            (
                IngestError::Media(MediaError::Query(
                    cetra_storage::error::engine_error_for_test("test"),
                )),
                503,
                "busy",
                Some("storage is unavailable"),
                Some("1"),
            ),
            (
                IngestError::Append(AppendError::ProjectDropped),
                404,
                "not_found",
                None,
                None,
            ),
            (
                IngestError::Media(MediaError::ProjectDropped),
                404,
                "not_found",
                None,
                None,
            ),
            (
                IngestError::Media(MediaError::HashMismatch),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Media(MediaError::NotFound),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Media(MediaError::InvalidRange),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Media(MediaError::Fault),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::MediaHash,
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Append(AppendError::InvalidBatch { reason: "test" }),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Batch(CoreError::UnknownVariant {
                    kind: "span_kind",
                    value: "test".to_owned(),
                }),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
            (
                IngestError::Join(aborted_join_error().await),
                500,
                "internal",
                Some("internal error"),
                None,
            ),
        ];
        for (error, status, code, detail, retry_after) in cases {
            let label = format!("{error:?}");
            let (got_status, got_retry, problem) = problem_of(error).await;
            assert_eq!(got_status.as_u16(), status, "{label}");
            assert_eq!(problem["code"], code, "{label}");
            assert_eq!(problem["status"], status, "{label}");
            assert_eq!(
                problem.get("detail").and_then(|v| v.as_str()),
                detail,
                "{label}"
            );
            assert_eq!(got_retry.as_deref(), retry_after, "{label}");
        }
    }

    #[tokio::test]
    async fn a_decode_error_is_a_bad_request_with_its_own_message() {
        let error = decode_json(b"{").expect_err("not JSON");
        let (status, retry, problem) = problem_of(IngestError::Decode(error)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(retry, None);
        assert_eq!(problem["code"], "bad_request");
        let detail = problem["detail"].as_str().expect("a detail");
        assert!(detail.starts_with("invalid OTLP JSON"), "{detail}");
    }

    async fn aborted_join_error() -> tokio::task::JoinError {
        let handle = tokio::spawn(std::future::pending::<()>());
        handle.abort();
        handle.await.expect_err("an aborted task does not finish")
    }

    /// D-P-21: a blob's newest span start is the latest `start_time` of the spans that reference it.
    #[test]
    fn newest_span_starts_takes_the_latest_start_per_hash() {
        const A: &str = "aa00000000000000000000000000000000000000000000000000000000000000";
        const B: &str = "bb00000000000000000000000000000000000000000000000000000000000000";
        let span = |start: i64, refs: &[&str]| {
            let mut span = dataset_span(0);
            span.start_time = start;
            span.media_refs = refs.iter().map(|sha| (*sha).to_owned()).collect();
            span
        };
        let spans = [span(5, &[A]), span(9, &[A]), span(3, &[B])];
        let starts = newest_span_starts(&spans);
        assert_eq!(starts.len(), 2);
        assert_eq!(starts[A], 9);
        assert_eq!(starts[B], 3);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_populates_prepared_batch_only_for_non_empty_spans_and_commits_identically() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;

        let empty_accepted = accept_body(
            &app,
            &seeded.project,
            b"{}".to_vec(),
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("empty request is accepted");
        assert!(empty_accepted.normalized.spans.is_empty());
        assert!(empty_accepted.prepared_batch.is_none());

        let all_rejected = accept_body(
            &app,
            &seeded.project,
            br#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"name":"bad"}]}]}]}"#.to_vec(),
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("all-rejected request is accepted");
        assert!(all_rejected.normalized.spans.is_empty());
        assert!(all_rejected.normalized.rejections.total() > 0);
        assert!(all_rejected.prepared_batch.is_none());

        let valid_body = fixture("genai/openai-v2-chat-tool/input.json");
        let with_prepared = accept_body(
            &app,
            &seeded.project,
            valid_body.clone(),
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("valid request is accepted");
        assert!(!with_prepared.normalized.spans.is_empty());
        assert!(with_prepared.prepared_batch.is_some());

        let expected_spans = with_prepared.normalized.spans.len();
        let receipt_prepared = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &seeded.project),
                with_prepared.normalized,
                with_prepared.prepared_batch,
            )
            .await
            .expect("commit with prepared batch");
        assert_eq!(receipt_prepared.accepted, expected_spans);
        assert_eq!(stored_spans(&app, seeded.project.id).await, expected_spans);

        let (other_project, _) = app.add_project(&seeded, "other-commit", None).await;
        let without_prepared = accept_body(
            &app,
            &other_project,
            valid_body,
            BodyFormat::Json,
            BodyEncoding::Identity,
        )
        .await
        .expect("valid request is accepted");
        let receipt_fallback = app
            .state
            .ingest
            .commit(
                &app.state.storage,
                &app.state.usage,
                &app.state.live,
                &app.state.pending,
                target(&app, &other_project),
                without_prepared.normalized,
                None,
            )
            .await
            .expect("commit without prepared batch");
        assert_eq!(receipt_fallback, receipt_prepared);
        assert_eq!(stored_spans(&app, other_project.id).await, expected_spans);
    }
}
