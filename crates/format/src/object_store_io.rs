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
        );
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
        );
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
