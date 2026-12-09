//! `ApiError` as an `application/problem+json` response (spec 09).
//!
//! Extractor rejections are mapped here. axum's `Display` for a JSON or query
//! failure appends the serde error, and that text can quote the input, so the
//! detail is a fixed sentence plus the serde path.
#![cfg_attr(not(test), allow(dead_code))]

use std::error::Error as StdError;

use axum::extract::rejection::{
    BytesRejection, FailedToBufferBody, JsonRejection, PathRejection, QueryRejection,
};
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::api::common::{FieldError, Problem, ProblemCode, TextPosition};
use crate::meta::MetaError;
use cetra_storage::RunError;
use cetra_storage::error::QueryError;

const PROBLEM_JSON: HeaderValue = HeaderValue::from_static("application/problem+json");

/// Why a handler rejected a request.
///
/// `detail` is shown to the caller. It never contains a payload, an email, a
/// secret, or a token.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ApiError {
    /// The body is larger than the route's limit.
    #[error("payload too large")]
    PayloadTooLarge {
        /// Static text shown as the problem `detail`.
        detail: &'static str,
    },
    /// The request body did not arrive in time (408, D-RL-1). Answered with `Connection: close`,
    /// since the rest of the body may still be on its way.
    #[error("request timeout")]
    RequestTimeout {
        /// Static text shown as the problem `detail`.
        detail: &'static str,
    },
    /// The content type or encoding is not accepted.
    #[error("unsupported media type")]
    UnsupportedMediaType {
        /// Static text shown as the problem `detail`.
        detail: &'static str,
    },
    /// The server cannot take the request now. The client may retry after
    /// `Retry-After`.
    #[error("unavailable")]
    Unavailable {
        /// Static text shown as the problem `detail`.
        detail: &'static str,
    },
    /// Restore mode: this outbound call is off (D-N-26).
    #[error("restore mode")]
    RestoreMode {
        /// What is off, e.g. `"channel test"`. Static text.
        what: &'static str,
    },
    /// The request is malformed.
    #[error("bad request")]
    BadRequest {
        /// What is wrong, without the rejected value.
        detail: Option<String>,
        /// Field errors. Empty when the failure is not tied to one field.
        errors: Vec<FieldError>,
    },
    /// No credentials, or the credentials are invalid.
    #[error("unauthorized")]
    Unauthorized,
    /// The credentials do not allow this operation.
    ///
    /// `code` is `forbidden`, `sso_required`, or `email_not_verified`.
    #[error("forbidden")]
    Forbidden {
        /// Which 403 this is.
        code: ProblemCode,
    },
    /// A device-flow poll that has no grant yet, or never will (400 with an RFC 8628 code).
    #[error("device grant")]
    DeviceGrant {
        /// One of `AuthorizationPending`, `SlowDown`, `AccessDenied`, `ExpiredToken`.
        code: ProblemCode,
    },
    /// The org's plan limit is reached (D178).
    #[error("plan limit")]
    PlanLimit {
        /// Names the limit; never holds payload.
        detail: String,
    },
    /// The org's plan does not include the feature (D177, D-P-14). `detail` names it.
    #[error("plan required")]
    PlanRequired {
        /// Static text shown as the problem `detail`.
        detail: &'static str,
    },
    /// The org's owner cannot be that user (disabled or instance admin). Problem `owner_not_allowed`.
    #[error("owner not allowed")]
    OwnerNotAllowed,
    /// The control plane's org creation found no free slug (503, D-FR-2). Problem
    /// `slug_unavailable`; the control plane retries.
    #[error("slug unavailable")]
    SlugUnavailable,
    /// The resource does not exist.
    #[error("not found")]
    NotFound,
    /// A filter deletion would cover more than 100,000 traces (D-M-5).
    #[error("too many traces")]
    TooManyTraces,
    /// An add would take an annotation queue past 100,000 items (D-AQ-8). Nothing was added.
    #[error("too many items")]
    TooManyItems,
    /// The request conflicts with the current state.
    #[error("conflict")]
    Conflict {
        /// Static reason. Stores choose it (P6).
        detail: &'static str,
    },
    /// The member is managed by the org's identity provider (409, D-EA-18). Problem
    /// `scim_managed`.
    #[error("managed by the identity provider")]
    ScimManaged,
    /// A conflict that names the items in the way (D-I-19): each error's `field` is
    /// `rules.<rule id>` and its message says why.
    #[error("conflict")]
    ConflictWith {
        /// Static reason.
        detail: &'static str,
        /// The items in the way.
        errors: Vec<FieldError>,
    },
    /// The org reached its monthly units cap (D-P-17). `Retry-After` is the seconds to the reset.
    #[error("quota exceeded")]
    QuotaExceeded {
        /// Names the cap and the reset; never holds payload.
        detail: String,
        /// Seconds until the org's units reset. At least 1.
        retry_after_s: u64,
    },
    /// Too many requests.
    ///
    /// `RateLimit-Limit` and `RateLimit-Reset` are both this many seconds.
    /// The variant carries the reset delay and not the quota (P8).
    #[error("rate limited")]
    RateLimited {
        /// Seconds until the caller may retry. At least 1 when a limiter builds it.
        retry_after_s: u64,
    },
    /// The `Range` header does not overlap the blob. `size` is the blob's size.
    #[error("range not satisfiable")]
    RangeNotSatisfiable {
        /// Size of the whole blob, sent in `Content-Range`.
        size: u64,
    },
    /// A2 refused or failed the query (D94). The message goes to the caller and is never logged.
    #[error("query error")]
    Query(#[source] RunError),
    /// A2 refused or failed a SQL console statement (D94). Like [`Self::Query`], but an
    /// invalid statement is reported on the `query` field.
    #[error("sql error")]
    Sql(#[source] RunError),
    /// Like [`Self::Query`], but an invalid expression is reported on `field`, a path the
    /// caller names (e.g. `definition.widgets[0].query.filter`).
    #[error("query error")]
    QueryAt {
        /// The field of the invalid expression.
        field: String,
        /// The refusal.
        #[source]
        error: RunError,
    },
    /// A dashboard's or queue's `version` is not the stored one (409). `current` is the stored
    /// version; `what` names the resource in the detail.
    #[error("stale version")]
    StaleVersion {
        /// What changed, as the detail names it: `dashboard`, `annotation queue`.
        what: &'static str,
        /// The stored version.
        current: i64,
    },
    /// The server failed. The source is logged; the response detail is generic.
    #[error("internal error")]
    Internal(#[source] Box<dyn StdError + Send + Sync>),
}

impl ApiError {
    /// Logs what the caller does not see: an internal source at `error`, a query failure's
    /// kind at `error` (internal) or `info` (refused). Never a message or the query (D94).
    pub(crate) fn log(&self) {
        if let Self::Internal(source) = self {
            tracing::error!(error = %source, "internal error");
        }
        if let Self::Query(error) | Self::Sql(error) | Self::QueryAt { error, .. } = self {
            if matches!(error, RunError::Internal(_)) {
                tracing::error!(kind = error.kind(), "query failed");
            } else {
                tracing::info!(kind = error.kind(), "query refused");
            }
        }
    }

    pub(crate) fn problem(&self) -> Problem {
        match self {
            Self::PayloadTooLarge { detail } => {
                Problem::new(ProblemCode::PayloadTooLarge, Some((*detail).to_owned()))
            }
            Self::RequestTimeout { detail } => {
                Problem::new(ProblemCode::RequestTimeout, Some((*detail).to_owned()))
            }
            Self::UnsupportedMediaType { detail } => Problem::new(
                ProblemCode::UnsupportedMediaType,
                Some((*detail).to_owned()),
            ),
            Self::Unavailable { detail } => {
                Problem::new(ProblemCode::Busy, Some((*detail).to_owned()))
            }
            Self::RestoreMode { what } => Problem::new(
                ProblemCode::RestoreMode,
                Some(format!("{what} is off: this server runs in restore mode")),
            ),
            Self::BadRequest { detail, errors } => {
                let mut problem = Problem::new(ProblemCode::BadRequest, detail.clone());
                problem.errors.clone_from(errors);
                problem
            }
            Self::Unauthorized => Problem::new(ProblemCode::Unauthorized, None),
            Self::Forbidden { code } => Problem::new(*code, None),
            Self::DeviceGrant { code } => Problem::new(*code, None),
            Self::PlanLimit { detail } => {
                Problem::new(ProblemCode::PlanLimit, Some(detail.clone()))
            }
            Self::PlanRequired { detail } => {
                Problem::new(ProblemCode::PlanRequired, Some((*detail).to_owned()))
            }
            Self::OwnerNotAllowed => Problem::new(ProblemCode::OwnerNotAllowed, None),
            Self::SlugUnavailable => Problem::new(
                ProblemCode::SlugUnavailable,
                Some("no free slug was found for the organization; retry".to_owned()),
            ),
            Self::NotFound => not_found_problem(),
            Self::Conflict { detail } => {
                Problem::new(ProblemCode::Conflict, Some((*detail).to_owned()))
            }
            Self::ScimManaged => {
                let mut problem = Problem::new(
                    ProblemCode::ScimManaged,
                    Some(
                        "This member is managed by your identity provider. Change it there."
                            .to_owned(),
                    ),
                );
                problem.title = "Managed by the identity provider".to_owned();
                problem
            }
            Self::ConflictWith { detail, errors } => {
                let mut problem = Problem::new(ProblemCode::Conflict, Some((*detail).to_owned()));
                problem.errors.clone_from(errors);
                problem
            }
            Self::TooManyTraces => Problem::new(
                ProblemCode::TooManyTraces,
                Some(
                    "the filter matches more than 100,000 traces; narrow it or the time range"
                        .to_owned(),
                ),
            ),
            Self::TooManyItems => Problem::new(
                ProblemCode::TooManyItems,
                Some("the queue would hold more than 100000 items".to_owned()),
            ),
            Self::QuotaExceeded { detail, .. } => {
                Problem::new(ProblemCode::QuotaExceeded, Some(detail.clone()))
            }
            Self::RateLimited { .. } => Problem::new(ProblemCode::RateLimited, None),
            Self::RangeNotSatisfiable { .. } => {
                Problem::new(ProblemCode::RangeNotSatisfiable, None)
            }
            Self::Query(error) => query_problem(error, "filter", "invalid filter"),
            Self::Sql(error) => query_problem(error, "query", "invalid query"),
            Self::QueryAt { field, error } => query_problem(error, field, "invalid filter"),
            Self::StaleVersion { what, current } => Problem::new(
                ProblemCode::Conflict,
                Some(format!("the {what} changed; current version is {current}")),
            ),
            Self::Internal(_) => {
                Problem::new(ProblemCode::Internal, Some("internal error".to_owned()))
            }
        }
    }
}

fn query_problem(error: &RunError, field: &str, invalid_detail: &str) -> Problem {
    match error {
        RunError::Invalid(query) => {
            let mut problem =
                Problem::new(ProblemCode::InvalidFilter, Some(invalid_detail.to_owned()));
            problem.errors.push(FieldError {
                field: field.to_owned(),
                message: query.message.clone(),
                position: query.position.map(|position| TextPosition {
                    line: position.line,
                    column: position.column,
                }),
            });
            problem
        }
        RunError::InvalidRequest(message) => {
            Problem::new(ProblemCode::BadRequest, Some(message.clone()))
        }
        RunError::Failed(message) => Problem::new(ProblemCode::QueryFailed, Some(message.clone())),
        RunError::Timeout => Problem::new(ProblemCode::QueryTimeout, Some(error.to_string())),
        RunError::TooLarge => Problem::new(ProblemCode::QueryTooLarge, Some(error.to_string())),
        RunError::Busy => Problem::new(
            ProblemCode::Busy,
            Some("too many queries are running".to_owned()),
        ),
        RunError::Internal(_) => {
            Problem::new(ProblemCode::Internal, Some("internal error".to_owned()))
        }
    }
}

impl From<RunError> for ApiError {
    fn from(error: RunError) -> Self {
        match error {
            RunError::Busy => Self::Unavailable {
                detail: "too many queries are running",
            },
            other => Self::Query(other),
        }
    }
}

impl From<QueryError> for ApiError {
    fn from(error: QueryError) -> Self {
        match error {
            QueryError::Busy => Self::Unavailable {
                detail: "too many queries are running",
            },
            QueryError::Internal(error) => Self::Query(RunError::Internal(error)),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        self.to_response()
    }
}

impl ApiError {
    /// The problem response for this error, logged as [`Self::log`] does. Takes a reference, so
    /// one error can answer every request that shared it (the widget cache, D-M-11).
    pub(crate) fn to_response(&self) -> Response {
        self.log();
        let mut headers = HeaderMap::new();
        match self {
            Self::QuotaExceeded { retry_after_s, .. } => {
                headers.insert(axum::http::header::RETRY_AFTER, header_u64(*retry_after_s));
            }
            Self::RateLimited { retry_after_s } => {
                let seconds = header_u64(*retry_after_s);
                headers.insert(axum::http::header::RETRY_AFTER, seconds.clone());
                headers.insert(header("ratelimit-limit"), seconds.clone());
                headers.insert(header("ratelimit-remaining"), header_u64(0));
                headers.insert(header("ratelimit-reset"), seconds);
            }
            Self::Unavailable { .. }
            | Self::SlugUnavailable
            | Self::Query(RunError::Busy)
            | Self::Sql(RunError::Busy)
            | Self::QueryAt {
                error: RunError::Busy,
                ..
            } => {
                headers.insert(axum::http::header::RETRY_AFTER, header_u64(1));
            }
            Self::RequestTimeout { .. } => {
                headers.insert(
                    axum::http::header::CONNECTION,
                    HeaderValue::from_static("close"),
                );
            }
            Self::RangeNotSatisfiable { size } => {
                // `bytes */<size>` is ASCII, so the value is always valid.
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{size}")) {
                    headers.insert(axum::http::header::CONTENT_RANGE, value);
                }
            }
            _ => {}
        }
        problem_with_headers(&self.problem(), headers)
    }
}

impl From<MetaError> for ApiError {
    fn from(error: MetaError) -> Self {
        match error {
            MetaError::Conflict(detail) => Self::Conflict { detail },
            other => Self::Internal(Box::new(other)),
        }
    }
}

pub(crate) fn not_found_problem() -> Problem {
    Problem::new(ProblemCode::NotFound, None)
}

pub(crate) fn method_not_allowed_problem() -> Problem {
    Problem::new(
        ProblemCode::MethodNotAllowed,
        Some("method not allowed".to_owned()),
    )
}

pub(crate) fn problem_response(problem: &Problem) -> Response {
    problem_with_headers(problem, HeaderMap::new())
}

fn problem_with_headers(problem: &Problem, headers: HeaderMap) -> Response {
    // Every `ProblemCode` status is a real status code.
    let status = StatusCode::from_u16(problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let body = serde_json::to_vec(&problem).unwrap_or_else(|_| {
        br#"{"type":"about:blank","title":"Internal Server Error","status":500,"code":"internal"}"#
            .to_vec()
    });
    let mut response = (status, body).into_response();
    response
        .headers_mut()
        .insert(axum::http::header::CONTENT_TYPE, PROBLEM_JSON);
    for (name, value) in headers {
        if let Some(name) = name {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn header(name: &'static str) -> HeaderName {
    HeaderName::from_static(name)
}

fn header_u64(value: u64) -> HeaderValue {
    // A decimal integer is a valid header value.
    #[allow(clippy::expect_used)]
    HeaderValue::from_str(&value.to_string()).expect("a decimal integer is a valid header value")
}

fn bad_request(detail: String) -> ApiError {
    ApiError::BadRequest {
        detail: Some(detail),
        errors: Vec::new(),
    }
}

/// One `400 bad_request` field error. The problem has no `detail`.
pub(crate) fn field_error(field: &str, message: &str) -> ApiError {
    ApiError::BadRequest {
        detail: None,
        errors: vec![FieldError {
            field: field.to_owned(),
            message: message.to_owned(),
            position: None,
        }],
    }
}

fn with_path(sentence: &str, path: Option<String>) -> String {
    match path {
        Some(path) => format!("{sentence} at {path}"),
        None => sentence.to_owned(),
    }
}

fn serde_path<E>(err: &(dyn StdError + 'static)) -> Option<String>
where
    E: StdError + 'static,
{
    let mut current = Some(err);
    while let Some(err) = current {
        if let Some(found) = err.downcast_ref::<serde_path_to_error::Error<E>>() {
            let path = found.path().to_string();
            if path.is_empty() {
                return None;
            }
            return Some(path);
        }
        current = err.source();
    }
    None
}

/// JSON body. Rejections are problem documents, not axum's plain text.
///
/// serde_json stops at its default depth of 128 (spec 12).
#[derive(Debug)]
pub(crate) struct Json<T>(pub T);

impl<T, S> FromRequest<S> for Json<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        match axum::Json::<T>::from_request(request, state).await {
            Ok(axum::Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(json_rejection(&rejection)),
        }
    }
}

impl<T> IntoResponse for Json<T>
where
    T: Serialize,
{
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

fn json_rejection(rejection: &JsonRejection) -> ApiError {
    match rejection {
        JsonRejection::MissingJsonContentType(_) => ApiError::UnsupportedMediaType {
            detail: "expected Content-Type application/json",
        },
        JsonRejection::BytesRejection(BytesRejection::FailedToBufferBody(
            FailedToBufferBody::LengthLimitError(_),
        )) => ApiError::PayloadTooLarge {
            detail: "request body is too large",
        },
        JsonRejection::JsonDataError(_) | JsonRejection::JsonSyntaxError(_) => {
            bad_request(with_path(
                "invalid JSON body",
                serde_path::<serde_json::Error>(rejection),
            ))
        }
        JsonRejection::BytesRejection(_) => bad_request("invalid JSON body".to_owned()),
        _ => bad_request("invalid JSON body".to_owned()),
    }
}

/// Path parameters. The detail names the parameter, not its value.
#[derive(Debug)]
pub(crate) struct Path<T>(pub T);

impl<T, S> FromRequestParts<S> for Path<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Path::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Path(value)) => Ok(Self(value)),
            Err(rejection) => Err(path_rejection(&rejection)),
        }
    }
}

fn path_rejection(rejection: &PathRejection) -> ApiError {
    let PathRejection::FailedToDeserializePathParams(error) = rejection else {
        return ApiError::Internal(Box::new(MissingPathParams));
    };
    let detail = match error.kind() {
        axum::extract::path::ErrorKind::ParseErrorAtKey { key, .. }
        | axum::extract::path::ErrorKind::InvalidUtf8InPathParam { key }
        | axum::extract::path::ErrorKind::DeserializeError { key, .. } => {
            format!("invalid path parameter {key}")
        }
        axum::extract::path::ErrorKind::ParseErrorAtIndex { index, .. } => {
            format!("invalid path parameter at index {index}")
        }
        axum::extract::path::ErrorKind::UnsupportedType { .. } => {
            return ApiError::Internal(Box::new(UnsupportedPathType));
        }
        _ => "invalid path parameter".to_owned(),
    };
    bad_request(detail)
}

/// Query string. The detail is the field path, not the value.
#[derive(Debug)]
pub(crate) struct Query<T>(pub T);

impl<T, S> FromRequestParts<S> for Query<T>
where
    T: DeserializeOwned + Send,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        match axum::extract::Query::<T>::from_request_parts(parts, state).await {
            Ok(axum::extract::Query(value)) => Ok(Self(value)),
            Err(rejection) => Err(query_rejection(&rejection)),
        }
    }
}

fn query_rejection(rejection: &QueryRejection) -> ApiError {
    bad_request(with_path(
        "invalid query",
        serde_path::<serde_urlencoded::de::Error>(rejection),
    ))
}

#[derive(Debug)]
struct MissingPathParams;

impl std::fmt::Display for MissingPathParams {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("path parameters are missing")
    }
}

impl StdError for MissingPathParams {}

#[derive(Debug)]
struct UnsupportedPathType;

impl std::fmt::Display for UnsupportedPathType {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("path parameter type is not supported")
    }
}

impl StdError for UnsupportedPathType {}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use axum::http::header::RETRY_AFTER;
    use cetra_storage::error::engine_error_for_test;
    use cetra_storage::{InvalidQuery, Position};

    use super::*;

    #[test]
    fn field_error_has_no_detail() {
        let ApiError::BadRequest { detail, errors } = field_error("name", "bad") else {
            panic!("field_error is a bad request");
        };
        assert_eq!(detail, None);
        assert_eq!(
            errors,
            vec![FieldError {
                field: "name".to_owned(),
                message: "bad".to_owned(),
                position: None,
            }]
        );
    }

    #[test]
    fn invalid_filter_is_400_with_a_position() {
        let error = ApiError::Query(RunError::Invalid(InvalidQuery {
            message: "unexpected token".to_owned(),
            position: Some(Position { line: 2, column: 7 }),
        }));
        let problem = error.problem();
        assert_eq!(problem.status, 400);
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(problem.detail.as_deref(), Some("invalid filter"));
        assert_eq!(problem.errors.len(), 1);
        assert_eq!(problem.errors[0].field, "filter");
        assert_eq!(problem.errors[0].message, "unexpected token");
        assert_eq!(
            problem.errors[0].position,
            Some(TextPosition { line: 2, column: 7 })
        );
    }

    #[test]
    fn query_at_names_the_given_field_with_its_position() {
        let problem = ApiError::QueryAt {
            field: "definition.widgets[1].query.filter".to_owned(),
            error: RunError::Invalid(InvalidQuery {
                message: "unexpected token".to_owned(),
                position: Some(Position { line: 1, column: 4 }),
            }),
        }
        .problem();
        assert_eq!(problem.status, 400);
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(problem.detail.as_deref(), Some("invalid filter"));
        assert_eq!(problem.errors.len(), 1);
        assert_eq!(
            problem.errors[0].field,
            "definition.widgets[1].query.filter"
        );
        assert_eq!(problem.errors[0].message, "unexpected token");
        assert_eq!(
            problem.errors[0].position,
            Some(TextPosition { line: 1, column: 4 })
        );
    }

    #[test]
    fn stale_version_is_409_with_the_stored_version() {
        let problem = ApiError::StaleVersion {
            what: "dashboard",
            current: 7,
        }
        .problem();
        assert_eq!(problem.status, 409);
        assert_eq!(problem.code, ProblemCode::Conflict);
        assert_eq!(
            problem.detail.as_deref(),
            Some("the dashboard changed; current version is 7")
        );
        assert!(problem.errors.is_empty());
    }

    #[test]
    fn conflict_with_names_the_items_in_the_way() {
        let problem = ApiError::ConflictWith {
            detail: "online rules use this evaluator",
            errors: vec![FieldError {
                field: "rules.01900000-0000-7000-8000-000000000700".to_owned(),
                message: "Relevance on answers: uses this evaluator".to_owned(),
                position: None,
            }],
        }
        .problem();
        assert_eq!(problem.status, 409);
        assert_eq!(problem.code, ProblemCode::Conflict);
        assert_eq!(
            problem.detail.as_deref(),
            Some("online rules use this evaluator")
        );
        assert_eq!(problem.errors.len(), 1);
        assert_eq!(
            problem.errors[0].field,
            "rules.01900000-0000-7000-8000-000000000700"
        );
    }

    #[test]
    fn invalid_request_is_bad_request() {
        let problem =
            ApiError::Query(RunError::InvalidRequest("from must be before to".into())).problem();
        assert_eq!(problem.status, 400);
        assert_eq!(problem.code, ProblemCode::BadRequest);
        assert_eq!(problem.detail.as_deref(), Some("from must be before to"));
        assert!(problem.errors.is_empty());
    }

    #[test]
    fn failed_query_is_query_failed() {
        let problem = ApiError::Query(RunError::Failed("division by zero".into())).problem();
        assert_eq!(problem.status, 400);
        assert_eq!(problem.code, ProblemCode::QueryFailed);
        assert_eq!(problem.detail.as_deref(), Some("division by zero"));
    }

    #[test]
    fn timeout_is_422_query_timeout() {
        let problem = ApiError::Query(RunError::Timeout).problem();
        assert_eq!(problem.status, 422);
        assert_eq!(problem.code, ProblemCode::QueryTimeout);
        assert_eq!(
            problem.detail.as_deref(),
            Some("the query took longer than its time limit")
        );
    }

    #[test]
    fn owner_not_allowed_is_422_without_detail() {
        let problem = ApiError::OwnerNotAllowed.problem();
        assert_eq!(problem.status, 422);
        assert_eq!(problem.code, ProblemCode::OwnerNotAllowed);
        assert!(problem.detail.is_none());
        assert!(problem.errors.is_empty());
    }

    #[test]
    fn too_large_is_422_query_too_large() {
        let problem = ApiError::Query(RunError::TooLarge).problem();
        assert_eq!(problem.status, 422);
        assert_eq!(problem.code, ProblemCode::QueryTooLarge);
        assert_eq!(
            problem.detail.as_deref(),
            Some("the query needed more memory or temporary disk space than allowed")
        );
    }

    #[test]
    fn internal_query_error_hides_its_source() {
        let problem = ApiError::Query(RunError::Internal(engine_error_for_test(
            "secret plan text",
        )))
        .problem();
        assert_eq!(problem.status, 500);
        assert_eq!(problem.code, ProblemCode::Internal);
        assert_eq!(problem.detail.as_deref(), Some("internal error"));
    }

    #[tokio::test]
    async fn busy_queries_are_503_with_retry_after() {
        let error = ApiError::from(QueryError::Busy);
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");

        let run_err = ApiError::from(RunError::Busy);
        assert!(matches!(run_err, ApiError::Unavailable { .. }));
        let run_resp = run_err.into_response();
        assert_eq!(run_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(run_resp.headers().get(RETRY_AFTER).unwrap(), "1");

        let sql_resp = ApiError::Sql(RunError::Busy).into_response();
        assert_eq!(sql_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(sql_resp.headers().get(RETRY_AFTER).unwrap(), "1");
    }

    async fn problem_of(error: ApiError) -> (StatusCode, Problem) {
        let response = error.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn slug_unavailable_is_503_with_retry_after() {
        let response = ApiError::SlugUnavailable.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers().get(RETRY_AFTER).unwrap(), "1");
        let (status, problem) = problem_of(ApiError::SlugUnavailable).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(problem.code, ProblemCode::SlugUnavailable);
        assert_eq!(
            problem.detail.as_deref(),
            Some("no free slug was found for the organization; retry")
        );
    }

    #[tokio::test]
    async fn a_device_grant_answer_is_a_400_problem_with_its_code() {
        let (status, problem) = problem_of(ApiError::DeviceGrant {
            code: ProblemCode::SlowDown,
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(problem.code, ProblemCode::SlowDown);
        assert_eq!(serde_json::to_value(problem.code).unwrap(), "slow_down");
    }

    #[tokio::test]
    async fn plan_required_is_a_403_problem() {
        let (status, problem) = problem_of(ApiError::PlanRequired { detail: "x" }).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(problem.code, ProblemCode::PlanRequired);
        assert_eq!(problem.detail.as_deref(), Some("x"));
    }

    #[tokio::test]
    async fn sql_errors_name_the_query_field() {
        let error = ApiError::Sql(RunError::Invalid(InvalidQuery {
            message: "bad".into(),
            position: Some(Position { line: 1, column: 3 }),
        }));
        let (status, problem) = problem_of(error).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(problem.detail.as_deref(), Some("invalid query"));
        assert_eq!(problem.errors[0].field, "query");
        assert_eq!(
            problem.errors[0].position,
            Some(TextPosition { line: 1, column: 3 })
        );

        let error = ApiError::Query(RunError::Invalid(InvalidQuery {
            message: "bad".into(),
            position: None,
        }));
        let (_, problem) = problem_of(error).await;
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(problem.detail.as_deref(), Some("invalid filter"));
        assert_eq!(problem.errors[0].field, "filter");
    }

    #[tokio::test]
    async fn sql_timeout_and_memory_map_to_422() {
        let (status, problem) = problem_of(ApiError::Sql(RunError::Timeout)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(problem.code, ProblemCode::QueryTimeout);

        let (status, problem) = problem_of(ApiError::Sql(RunError::TooLarge)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(problem.code, ProblemCode::QueryTooLarge);

        let (status, problem) = problem_of(ApiError::Sql(RunError::Failed("x".into()))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(problem.code, ProblemCode::QueryFailed);
        assert_eq!(problem.detail.as_deref(), Some("x"));
    }
}
