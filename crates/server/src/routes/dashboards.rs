//! Custom dashboards (spec 09, spec 04 § Dashboards, D-C-16).
//!
//! Reads need project view and keys read them. Writes need [`ProjectPerm::ManageDashboards`]:
//! member and above through a session or a read-write personal access token. An API key cannot
//! write (the access layer answers 403).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};

use axum::extract::{DefaultBodyLimit, Extension, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use tokio::sync::OnceCell;
use uuid::Uuid;

use cetra_core::ids::ProjectId;
use cetra_core::time_serde::parse_rfc3339;
use cetra_storage as storage;

use crate::analytics::actor::Actor;
use crate::analytics::catalog::Event as CatalogEvent;
use crate::analytics::record;
use crate::api::common::{FieldError, Page};
use crate::api::convert;
use crate::api::dashboards::{
    AggBody, ChartType, CreateDashboard, Dashboard, DashboardListParams, DashboardSummary,
    Definition, SaveOverview, UpdateDashboard, Widget, WidgetKind, WidgetQueryBody,
    WidgetQueryRequest, WidgetQueryResponse, WidgetShape, WidgetSourceBody,
};
use crate::api::metrics::{MetricsBucket, MetricsGroupBy};
use crate::audit::catalog::DashboardAction;
use crate::audit::{self, Event, TargetKind};
use crate::auth::principal::{self, Principal};
use crate::auth::roles::ProjectPerm;
use crate::http::AppState;
use crate::http::access::{Access, ProjectAccess, RouteDef};
use crate::http::error::{self, ApiError, field_error};
use crate::meta::dashboards::{
    self as store, DashboardChanges, NewDashboard, OverviewSave, UpdateOutcome,
};
use crate::routes::read::{READ_TIMEOUT, open_query, page_limit};

/// A 256 KiB definition plus the rest of the body fits (spec 04).
const DASHBOARD_BODY_LIMIT: usize = 300 * 1024;
/// A widget query is a few filters and six measures; the cache keys on the body.
const WIDGET_QUERY_BODY_LIMIT: usize = 64 * 1024;
/// The in-flight marker of a slot's expiry: a computation that has not finished never expires.
const IN_FLIGHT: i64 = i64::MAX;
/// How long a widget answer is kept, in nanoseconds (spec 05 § Dashboard queries).
const TTL_NS: i64 = 10_000_000_000;
/// Most cached widget answers. A full cache drops the expired ones, then the oldest.
const MAX_ENTRIES: usize = 256;
/// Longest serialized `definition`, in bytes (spec 04).
const MAX_DEFINITION_BYTES: usize = 256 * 1024;
/// Most widgets in one dashboard (spec 04).
const MAX_WIDGETS: usize = 50;
/// The dashboard grid's width in columns (spec 04 § Dashboards, D-C-19).
const GRID_COLUMNS: i64 = 60;
/// Longest name and widget title, in characters after trimming.
const MAX_NAME_CHARS: usize = 100;
/// Longest description, in characters.
const MAX_DESCRIPTION_CHARS: usize = 500;
/// Longest widget id, in characters.
const MAX_ID_CHARS: usize = 64;
/// Longest widget title, in characters.
const MAX_TITLE_CHARS: usize = 100;
/// Longest measure label, in characters.
const MAX_LABEL_CHARS: usize = 60;
/// Most groups a split chart draws (spec 04).
const MAX_SPLIT_GROUPS: usize = 6;
/// Measures a percentile band chart takes (spec 04).
const MIN_BAND_MEASURES: usize = 2;
const MAX_BAND_MEASURES: usize = 5;
/// Groups a radar chart takes (spec 04).
const MIN_RADAR_GROUPS: usize = 3;
const MAX_RADAR_GROUPS: usize = 8;
/// Most groups a donut chart draws (spec 04).
const MAX_DONUT_GROUPS: usize = 12;
/// Measures a treemap chart takes (spec 04).
const MIN_TREEMAP_MEASURES: usize = 1;
const MAX_TREEMAP_MEASURES: usize = 2;
/// Measures a bubble chart takes (spec 04).
const MIN_BUBBLE_MEASURES: usize = 2;
const MAX_BUBBLE_MEASURES: usize = 3;
/// Breakdown fields that represent lists (`tags`, `models`).
const LIST_BREAKDOWN_FIELDS: [&str; 2] = ["tags", "models"];

/// Dashboard routes (spec 09).
pub(crate) fn routes() -> Vec<RouteDef> {
    vec![
        RouteDef {
            method: Method::GET,
            path: "/api/v1/projects/{project}/dashboards",
            access: Access::Project {
                perm: ProjectPerm::View,
                session_only: false,
            },
            documented: true,
            handler: get(list_dashboards),
        },
        RouteDef {
            method: Method::POST,
            path: "/api/v1/projects/{project}/dashboards",
            access: Access::Project {
                perm: ProjectPerm::ManageDashboards,
                session_only: false,
            },
            documented: true,
            handler: post(create_dashboard).layer(DefaultBodyLimit::max(DASHBOARD_BODY_LIMIT)),
        },
        RouteDef {
            method: Method::GET,
            path: "/api/v1/projects/{project}/dashboards/{id}",
            access: Access::Project {
                perm: ProjectPerm::View,
                session_only: false,
            },
            documented: true,
            handler: get(get_dashboard),
        },
        RouteDef {
            method: Method::GET,
            path: "/api/v1/projects/{project}/dashboards/overview",
            access: Access::Project {
                perm: ProjectPerm::View,
                session_only: false,
            },
            documented: true,
            handler: get(get_overview),
        },
        RouteDef {
            method: Method::PUT,
            path: "/api/v1/projects/{project}/dashboards/overview",
            access: Access::Project {
                perm: ProjectPerm::ManageDashboards,
                session_only: false,
            },
            documented: true,
            handler: put(save_overview).layer(DefaultBodyLimit::max(DASHBOARD_BODY_LIMIT)),
        },
        RouteDef {
            method: Method::DELETE,
            path: "/api/v1/projects/{project}/dashboards/overview",
            access: Access::Project {
                perm: ProjectPerm::ManageDashboards,
                session_only: false,
            },
            documented: true,
            handler: delete(reset_overview),
        },
        RouteDef {
            method: Method::POST,
            path: "/api/v1/projects/{project}/dashboards/query",
            access: Access::Project {
                perm: ProjectPerm::Query,
                session_only: false,
            },
            documented: true,
            handler: post(query_widget).layer(DefaultBodyLimit::max(WIDGET_QUERY_BODY_LIMIT)),
        },
        RouteDef {
            method: Method::PATCH,
            path: "/api/v1/projects/{project}/dashboards/{id}",
            access: Access::Project {
                perm: ProjectPerm::ManageDashboards,
                session_only: false,
            },
            documented: true,
            handler: patch(update_dashboard).layer(DefaultBodyLimit::max(DASHBOARD_BODY_LIMIT)),
        },
        RouteDef {
            method: Method::DELETE,
            path: "/api/v1/projects/{project}/dashboards/{id}",
            access: Access::Project {
                perm: ProjectPerm::ManageDashboards,
                session_only: false,
            },
            documented: true,
            handler: delete(delete_dashboard),
        },
    ]
}

#[derive(Debug, Deserialize)]
struct DashboardPath {
    id: Uuid,
}

/// The key of a widget answer: everything that changes it (spec 05 § Dashboard queries).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct WidgetKey {
    project: ProjectId,
    /// The org's data window in days (D-P-21).
    data_access_days: Option<u64>,
    /// The range start and end in nanoseconds, so equal instants share a key whatever their text.
    from: i64,
    to: i64,
    /// The rest of the request body as JSON, with `from` and `to` cleared. The field order is the
    /// struct's, so equal bodies give equal text.
    body: String,
}

impl WidgetKey {
    /// The key of `body`, a request over `[from, to)` in nanoseconds (see [`query_range`]).
    fn new(
        project: ProjectId,
        data_access_days: Option<u64>,
        from: i64,
        to: i64,
        body: &WidgetQueryRequest,
    ) -> Result<Self, ApiError> {
        let mut rest = body.clone();
        rest.from.clear();
        rest.to.clear();
        Ok(Self {
            project,
            data_access_days,
            from,
            to,
            body: serde_json::to_string(&rest)
                .map_err(|error| ApiError::Internal(Box::new(error)))?,
        })
    }
}

/// The widget answers, each kept [`TTL_NS`] (spec 05 § Dashboard queries). Concurrent misses of
/// one key share one computation.
#[derive(Default)]
pub(crate) struct WidgetCache {
    entries: Mutex<HashMap<WidgetKey, Slot>>,
}

/// One key's answer. The cell is filled once, so concurrent misses of the same key share one
/// computation (single-flight), and a failure is shared by everyone waiting on it. A failed
/// slot is removed as it settles, so the next request runs the query again.
struct Slot {
    /// `IN_FLIGHT` until the computation finishes, then `TTL_NS` after that finish.
    expires_at: i64,
    answer: Arc<OnceCell<Cached>>,
}

/// A computation's outcome. An error is shared, so it is an `Arc`: waiters each answer with it.
type Cached = Result<Arc<WidgetQueryResponse>, Arc<ApiError>>;

/// The error of a cached request. It answers with the same problem response as the error it
/// wraps, whichever request it is sent to.
pub(crate) struct SharedError(Arc<ApiError>);

impl IntoResponse for SharedError {
    fn into_response(self) -> Response {
        self.0.to_response()
    }
}

impl From<ApiError> for SharedError {
    fn from(error: ApiError) -> Self {
        Self(Arc::new(error))
    }
}

impl WidgetCache {
    /// The answer for `key`: the cached one, or `compute`'s, which runs once even when
    /// identical requests miss together. `now` is read when the request starts and again when
    /// the computation finishes, which stamps the answer's expiry.
    ///
    /// # Errors
    ///
    /// Returns the error of `compute`, shared with every request that waited on it. Nothing
    /// stays cached for it.
    async fn get_or_compute<F, Fut>(
        &self,
        key: WidgetKey,
        now: impl Fn() -> i64,
        compute: F,
    ) -> Result<Arc<WidgetQueryResponse>, Arc<ApiError>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<WidgetQueryResponse, ApiError>>,
    {
        let answer = self.slot(key.clone(), now());
        let cached = answer
            .get_or_init(|| async { compute().await.map(Arc::new).map_err(Arc::new) })
            .await
            .clone();
        self.settle(&key, &answer, cached.is_err(), now());
        cached
    }

    /// The cell of `key` while it is fresh at `now`. Otherwise a new empty one replaces it.
    fn slot(&self, key: WidgetKey, now: i64) -> Arc<OnceCell<Cached>> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = entries.get(&key).filter(|slot| now < slot.expires_at) {
            return Arc::clone(&slot.answer);
        }
        if !entries.contains_key(&key) && entries.len() >= MAX_ENTRIES {
            evict(&mut entries, now);
        }
        let answer = Arc::new(OnceCell::new());
        entries.insert(
            key,
            Slot {
                expires_at: IN_FLIGHT,
                answer: Arc::clone(&answer),
            },
        );
        answer
    }

    /// Stamps the expiry of `answer` at `now`, the time its computation finished, or removes its
    /// slot when the computation failed. Only the slot that holds `answer` is touched.
    fn settle(&self, key: &WidgetKey, answer: &Arc<OnceCell<Cached>>, failed: bool, now: i64) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(slot) = entries.get_mut(key) else {
            return;
        };
        if !Arc::ptr_eq(&slot.answer, answer) {
            return;
        }
        if !failed {
            if slot.expires_at == IN_FLIGHT {
                slot.expires_at = now.saturating_add(TTL_NS);
            }
            return;
        }
        entries.remove(key);
    }

    /// Drops every cached answer of `project` (D-M-11).
    pub(crate) fn clear_project(&self, project: ProjectId) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|key, _| key.project != project);
    }
}

/// Makes room for one entry in a full cache: the expired entries go first, then the oldest.
fn evict(entries: &mut HashMap<WidgetKey, Slot>, now: i64) {
    entries.retain(|_, slot| now < slot.expires_at);
    if entries.len() < MAX_ENTRIES {
        return;
    }
    let excess = entries.len() + 1 - MAX_ENTRIES;
    let mut by_age: Vec<(i64, WidgetKey)> = entries
        .iter()
        .map(|(key, slot)| (slot.expires_at, key.clone()))
        .collect();
    by_age.sort_unstable_by_key(|(expires_at, _)| *expires_at);
    for (_, key) in by_age.into_iter().take(excess) {
        entries.remove(&key);
    }
}

async fn list_dashboards(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
    error::Query(params): error::Query<DashboardListParams>,
) -> Result<error::Json<Page<DashboardSummary>>, ApiError> {
    Ok(error::Json(dashboard_page(&state, &access, params).await?))
}

/// One page of the project's dashboards, without their definitions (`GET /dashboards`). Also served to
/// the assistant's `list_dashboards` tool (AS M2).
pub(crate) async fn dashboard_page(
    state: &AppState,
    access: &ProjectAccess,
    params: DashboardListParams,
) -> Result<Page<DashboardSummary>, ApiError> {
    let after = params.cursor.as_deref().map(decode_cursor).transpose()?;
    let page = store::list(
        state.meta.reader(),
        access.project.id,
        page_limit(params.limit),
        after.as_ref().map(|(name, id)| (name.as_str(), *id)),
    )
    .await?;
    let next_cursor = page
        .next
        .as_ref()
        .map(|(name, id)| encode_cursor(name, *id))
        .transpose()?;
    Ok(Page {
        data: page.rows.into_iter().map(DashboardSummary::from).collect(),
        next_cursor,
    })
}

async fn get_dashboard(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
    error::Path(path): error::Path<DashboardPath>,
) -> Result<error::Json<Dashboard>, ApiError> {
    Ok(error::Json(
        dashboard_detail(&state, &access, path.id).await?,
    ))
}

/// One dashboard with its definition (`GET /dashboards/{id}`). Also served to the assistant's
/// `get_dashboard` tool (AS M2).
pub(crate) async fn dashboard_detail(
    state: &AppState,
    access: &ProjectAccess,
    id: Uuid,
) -> Result<Dashboard, ApiError> {
    store::get(state.meta.reader(), access.project.id, id)
        .await?
        .map(Dashboard::from)
        .ok_or(ApiError::NotFound)
}

async fn create_dashboard(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<ProjectAccess>,
    ctx: audit::Ctx,
    error::Json(body): error::Json<CreateDashboard>,
) -> Result<Response, ApiError> {
    let user = principal::session_user(&principal)?.id;
    let project = access.project.id;
    let org = access.project.org_id;
    let mut errors = Vec::new();
    let name = checked_name(&body.name, "name", &mut errors);
    // A blank description is no description (PATCH clears with "", spec 09).
    let description = checked_description(body.description.as_deref(), "description", &mut errors)
        .filter(|text| !text.is_empty());
    check_definition(&body.definition, "definition", &mut errors);
    refuse_if_any(errors)?;
    check_expressions(&state, &access, &body.definition, "definition").await?;

    let now = state.clock.now_ns();
    let row = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let row = store::insert(
                    conn,
                    NewDashboard {
                        project_id: project,
                        name: name.unwrap_or_default(),
                        description,
                        definition: body.definition,
                        user,
                    },
                    now,
                )
                .await?;
                let event = Event::new(DashboardAction::Created)
                    .org(org)
                    .project(project)
                    .target(TargetKind::Dashboard, row.info.id);
                audit::record(conn, &ctx, event, now).await?;
                Ok(row)
            })
        })
        .await?;
    record(
        &state,
        &CatalogEvent::DashboardCreated,
        &Actor::project(&principal, &access),
    );
    Ok((StatusCode::CREATED, error::Json(Dashboard::from(row))).into_response())
}

async fn update_dashboard(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<ProjectAccess>,
    ctx: audit::Ctx,
    error::Path(path): error::Path<DashboardPath>,
    error::Json(body): error::Json<UpdateDashboard>,
) -> Result<error::Json<Dashboard>, ApiError> {
    let user = principal::session_user(&principal)?.id;
    let project = access.project.id;
    let org = access.project.org_id;
    let mut errors = Vec::new();
    let name = body
        .name
        .as_deref()
        .map(|name| checked_name(name, "name", &mut errors))
        .unwrap_or_default();
    // Omitted: unchanged. `""`: cleared (stored as NULL). Other text: replaced.
    let description = body.description.as_deref().map(|text| {
        checked_description(Some(text), "description", &mut errors).filter(|text| !text.is_empty())
    });
    if let Some(definition) = &body.definition {
        check_definition(definition, "definition", &mut errors);
    }
    refuse_if_any(errors)?;
    if let Some(definition) = &body.definition {
        check_expressions(&state, &access, definition, "definition").await?;
    }

    let changes = DashboardChanges {
        name,
        description,
        definition: body.definition,
    };
    let version = body.version;
    let id = path.id;
    let now = state.clock.now_ns();
    let outcome = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let outcome = store::update(conn, project, id, version, changes, user, now).await?;
                if let UpdateOutcome::Updated(_) = &outcome {
                    let event = Event::new(DashboardAction::Updated)
                        .org(org)
                        .project(project)
                        .target(TargetKind::Dashboard, id);
                    audit::record(conn, &ctx, event, now).await?;
                }
                Ok(outcome)
            })
        })
        .await?;
    match outcome {
        UpdateOutcome::Updated(row) => {
            record(
                &state,
                &CatalogEvent::DashboardEdited,
                &Actor::project(&principal, &access),
            );
            Ok(error::Json(Dashboard::from(row)))
        }
        UpdateOutcome::Stale(current) => Err(ApiError::StaleVersion {
            what: "dashboard",
            current,
        }),
        UpdateOutcome::Missing => Err(ApiError::NotFound),
    }
}

async fn delete_dashboard(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
    ctx: audit::Ctx,
    error::Path(path): error::Path<DashboardPath>,
) -> Result<StatusCode, ApiError> {
    let project = access.project.id;
    let org = access.project.org_id;
    let id = path.id;
    let now = state.clock.now_ns();
    let deleted = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let deleted = store::delete(conn, project, id).await?;
                if deleted {
                    let event = Event::new(DashboardAction::Deleted)
                        .org(org)
                        .project(project)
                        .target(TargetKind::Dashboard, id);
                    audit::record(conn, &ctx, event, now).await?;
                }
                Ok(deleted)
            })
        })
        .await?;
    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound)
    }
}

/// `GET /dashboards/overview`: the project's stored Overview. Without one, the preset shows and
/// the answer is 404.
async fn get_overview(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
) -> Result<error::Json<Dashboard>, ApiError> {
    store::get_overview(state.meta.reader(), access.project.id)
        .await?
        .map(|row| error::Json(Dashboard::from(row)))
        .ok_or(ApiError::NotFound)
}

/// `PUT /dashboards/overview`: stores the project's Overview. The first save (no `version`, and
/// nothing stored) creates it at version 1 and answers 201; a save with the stored version
/// updates it and answers 200. Any other version is 409 with the stored one.
async fn save_overview(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<ProjectAccess>,
    ctx: audit::Ctx,
    error::Json(body): error::Json<SaveOverview>,
) -> Result<Response, ApiError> {
    let user = principal::session_user(&principal)?.id;
    let project = access.project.id;
    let org = access.project.org_id;
    let mut errors = Vec::new();
    check_definition(&body.definition, "definition", &mut errors);
    refuse_if_any(errors)?;
    check_expressions(&state, &access, &body.definition, "definition").await?;

    let expected = body.version;
    let now = state.clock.now_ns();
    let saved = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let saved =
                    store::save_overview(conn, project, expected, &body.definition, user, now)
                        .await?;
                if let OverviewSave::Saved { row, created } = &saved {
                    let event = Event::new(DashboardAction::OverviewSaved { created: *created })
                        .org(org)
                        .project(project)
                        .target(TargetKind::Dashboard, row.info.id);
                    audit::record(conn, &ctx, event, now).await?;
                }
                Ok(saved)
            })
        })
        .await?;
    match saved {
        OverviewSave::Saved { row, created } => {
            let status = if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            };
            record(
                &state,
                &CatalogEvent::DashboardEdited,
                &Actor::project(&principal, &access),
            );
            Ok((status, error::Json(Dashboard::from(row))).into_response())
        }
        OverviewSave::Stale(current) => Err(ApiError::StaleVersion {
            what: "dashboard",
            current,
        }),
    }
}

/// `DELETE /dashboards/overview`: removes the project's stored Overview, so the preset shows
/// again. Answers 204 whether or not one was stored.
async fn reset_overview(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
    ctx: audit::Ctx,
) -> Result<StatusCode, ApiError> {
    let project = access.project.id;
    let org = access.project.org_id;
    let now = state.clock.now_ns();
    state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                if let Some(overview) = store::reset_overview(conn, project).await? {
                    let event = Event::new(DashboardAction::OverviewReset)
                        .org(org)
                        .project(project)
                        .target(TargetKind::Dashboard, overview);
                    audit::record(conn, &ctx, event, now).await?;
                }
                Ok(())
            })
        })
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The position a cursor names: the `(name, id)` of the previous page's last dashboard.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DashboardCursor {
    name: String,
    id: Uuid,
}

/// The opaque cursor of a page, URL-safe base64 of the JSON position (as alert events do).
fn encode_cursor(name: &str, id: Uuid) -> Result<String, ApiError> {
    let bytes = serde_json::to_vec(&DashboardCursor {
        name: name.to_owned(),
        id,
    })
    .map_err(|error| ApiError::Internal(Box::new(error)))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The position of a cursor. Text that does not decode is `400` on `cursor`.
fn decode_cursor(text: &str) -> Result<(String, Uuid), ApiError> {
    let invalid = || field_error("cursor", "invalid cursor");
    let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
    let cursor: DashboardCursor = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    Ok((cursor.name, cursor.id))
}

/// Answers every collected error at once as `400 bad_request`.
pub(crate) fn refuse_if_any(errors: Vec<FieldError>) -> Result<(), ApiError> {
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ApiError::BadRequest {
            detail: None,
            errors,
        })
    }
}

fn field(path: impl Into<String>, message: impl Into<String>) -> FieldError {
    FieldError {
        field: path.into(),
        message: message.into(),
        position: None,
    }
}

/// Trimmed, 1 to 100 characters. Returns the trimmed name when it is valid.
pub(crate) fn checked_name(name: &str, path: &str, errors: &mut Vec<FieldError>) -> Option<String> {
    let trimmed = name.trim();
    let length = trimmed.chars().count();
    if (1..=MAX_NAME_CHARS).contains(&length) {
        Some(trimmed.to_owned())
    } else {
        errors.push(field(path, "must be 1 to 100 characters"));
        None
    }
}

/// 0 to 500 characters after trimming. Returns the trimmed text when it is valid; blank text
/// comes back empty, which the callers store as none.
pub(crate) fn checked_description(
    text: Option<&str>,
    path: &str,
    errors: &mut Vec<FieldError>,
) -> Option<String> {
    let text = text?.trim();
    if text.chars().count() <= MAX_DESCRIPTION_CHARS {
        Some(text.to_owned())
    } else {
        errors.push(field(path, "must be at most 500 characters"));
        None
    }
}

/// Checks a whole definition: its size, its widget count, and every widget's rules. Errors are
/// appended with paths under `path`. Expressions are checked later, once the rest passed.
pub(crate) fn check_definition(definition: &Definition, path: &str, errors: &mut Vec<FieldError>) {
    match serde_json::to_vec(definition) {
        Ok(bytes) if bytes.len() <= MAX_DEFINITION_BYTES => {}
        _ => errors.push(field(path, "must be at most 262144 bytes")),
    }
    if definition.widgets.len() > MAX_WIDGETS {
        errors.push(field(
            format!("{path}.widgets"),
            "must have at most 50 widgets",
        ));
    }
    let mut ids = HashSet::new();
    for (index, widget) in definition.widgets.iter().enumerate() {
        check_widget(
            widget,
            &format!("{path}.widgets[{index}]"),
            &mut ids,
            errors,
        );
    }
}

fn check_widget(
    widget: &Widget,
    base: &str,
    ids: &mut HashSet<String>,
    errors: &mut Vec<FieldError>,
) {
    let id_ok = (1..=MAX_ID_CHARS).contains(&widget.id.chars().count())
        && widget
            .id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !id_ok {
        errors.push(field(
            format!("{base}.id"),
            "must be 1 to 64 characters of letters, digits, _ or -",
        ));
    } else if !ids.insert(widget.id.clone()) {
        errors.push(field(
            format!("{base}.id"),
            "must be unique in the dashboard",
        ));
    }

    let title_min = match widget.kind {
        WidgetKind::Chart => 0,
        WidgetKind::Heading => 1,
    };
    // A heading must hold text after trimming; a chart title keeps its raw length.
    let title_length = match widget.kind {
        WidgetKind::Chart => widget.title.chars().count(),
        WidgetKind::Heading => widget.title.trim().chars().count(),
    };
    if !(title_min..=MAX_TITLE_CHARS).contains(&title_length) {
        errors.push(field(
            format!("{base}.title"),
            if title_min == 1 {
                "a heading needs 1 to 100 characters"
            } else {
                "must be at most 100 characters"
            },
        ));
    }

    let layout = widget.layout;
    if !(0..GRID_COLUMNS).contains(&layout.x) {
        errors.push(field(
            format!("{base}.layout.x"),
            format!("must be 0 to {}", GRID_COLUMNS - 1),
        ));
    }
    if !(0..=1000).contains(&layout.y) {
        errors.push(field(format!("{base}.layout.y"), "must be 0 to 1000"));
    }
    if !(1..=GRID_COLUMNS).contains(&layout.w) {
        errors.push(field(
            format!("{base}.layout.w"),
            format!("must be 1 to {GRID_COLUMNS}"),
        ));
    } else if layout.x.saturating_add(layout.w) > GRID_COLUMNS {
        errors.push(field(
            format!("{base}.layout.w"),
            format!("x + w must be at most {GRID_COLUMNS}"),
        ));
    }
    if !(1..=40).contains(&layout.h) {
        errors.push(field(format!("{base}.layout.h"), "must be 1 to 40"));
    }

    match widget.kind {
        WidgetKind::Heading => {
            if widget.chart.is_some() {
                errors.push(field(format!("{base}.chart"), "a heading has no chart"));
            }
            if widget.query.is_some() {
                errors.push(field(format!("{base}.query"), "a heading has no query"));
            }
        }
        WidgetKind::Chart => {
            match &widget.chart {
                None => errors.push(field(format!("{base}.chart"), "a chart needs chart")),
                Some(chart) => {
                    check_chart_type(chart.chart_type, chart, base, errors);
                }
            }
            match &widget.query {
                None => errors.push(field(format!("{base}.query"), "a chart needs a query")),
                Some(query) => check_query(query, widget, base, errors),
            }
        }
    }
}

/// The per-type rules of a chart's settings.
fn check_chart_type(
    chart_type: ChartType,
    chart: &crate::api::dashboards::Chart,
    base: &str,
    errors: &mut Vec<FieldError>,
) {
    if chart.stacked.is_some() && !matches!(chart_type, ChartType::Bar | ChartType::Area) {
        errors.push(field(
            format!("{base}.chart.stacked"),
            "only bar and area charts stack",
        ));
    }
    if chart.split.is_some() && chart_type != ChartType::Line {
        errors.push(field(
            format!("{base}.chart.split"),
            "only line charts split",
        ));
    }
    if let Some(fade) = chart.fade_below {
        if chart_type != ChartType::Bar {
            errors.push(field(
                format!("{base}.chart.fade_below"),
                "only bar charts fade",
            ));
        } else if !(1..=1000).contains(&fade) {
            errors.push(field(
                format!("{base}.chart.fade_below"),
                "must be 1 to 1000",
            ));
        }
    }
    if chart.share.is_some() && chart_type != ChartType::Table {
        errors.push(field(
            format!("{base}.chart.share"),
            "only table charts show a share",
        ));
    }
    if chart.compare.is_some() && chart_type != ChartType::Radar {
        errors.push(field(
            format!("{base}.chart.compare"),
            "only radar charts compare periods",
        ));
    }
}

fn is_band_agg(agg: AggBody) -> bool {
    matches!(
        agg,
        AggBody::Min
            | AggBody::P50
            | AggBody::P75
            | AggBody::P90
            | AggBody::P95
            | AggBody::P99
            | AggBody::Max
    )
}

fn is_list_breakdown(field: &str) -> bool {
    LIST_BREAKDOWN_FIELDS.contains(&field)
}

/// The query's shape, its labels, and the chart-type rules that read the query.
fn check_query(query: &WidgetQueryBody, widget: &Widget, base: &str, errors: &mut Vec<FieldError>) {
    let query_base = format!("{base}.query");
    let storage = query.to_storage();
    if let Err(cetra_storage::WidgetError::Fields(found)) = cetra_storage::validate_shape(&storage)
    {
        for error in found {
            errors.push(field(
                format!("{query_base}.{}", error.path),
                &error.message,
            ));
        }
    }
    for (index, measure) in query.measures.iter().enumerate() {
        if let Some(label) = &measure.label
            && label.chars().count() > MAX_LABEL_CHARS
        {
            errors.push(field(
                format!("{query_base}.measures[{index}].label"),
                "must be at most 60 characters",
            ));
        }
    }
    let Some(chart) = &widget.chart else {
        return;
    };
    let stages_conflict = (query.breakdown.is_some() || query.bins.is_some())
        && query.stages.as_ref().is_some_and(|s| !s.is_empty());
    if query.stages.is_some() && chart.chart_type != ChartType::Sankey && !stages_conflict {
        errors.push(field(
            format!("{query_base}.stages"),
            "stages is only valid on sankey charts",
        ));
    }
    // A split line chart draws one small chart per group, so it needs a breakdown of at most 6.
    if chart.chart_type == ChartType::Line && chart.split == Some(true) {
        match &query.breakdown {
            None => errors.push(field(
                format!("{query_base}.breakdown"),
                "a split chart needs a breakdown",
            )),
            Some(breakdown)
                if breakdown
                    .limit
                    .unwrap_or(cetra_storage::DEFAULT_BREAKDOWN_LIMIT)
                    > MAX_SPLIT_GROUPS =>
            {
                errors.push(field(
                    format!("{query_base}.breakdown.limit"),
                    "a split chart has at most 6 groups",
                ));
            }
            Some(_) => {}
        }
    }
    let bins_conflict = query.breakdown.is_some();
    if chart.chart_type != ChartType::Heatmap && query.bins.is_some() && !bins_conflict {
        errors.push(field(
            format!("{query_base}.bins"),
            "bins is only valid on heatmap charts",
        ));
    }
    match chart.chart_type {
        ChartType::BarH if query.breakdown.is_none() => errors.push(field(
            format!("{query_base}.breakdown"),
            "a horizontal bar chart needs a breakdown",
        )),
        ChartType::Number => {
            if query.measures.len() != 1 {
                errors.push(field(
                    format!("{query_base}.measures"),
                    "a number chart has exactly one measure",
                ));
            }
            if query.breakdown.is_some() {
                errors.push(field(
                    format!("{query_base}.breakdown"),
                    "a number chart has no breakdown",
                ));
            }
        }
        ChartType::Band => check_band_query(query, &query_base, errors),
        ChartType::Radar => check_radar_query(query, &query_base, errors),
        ChartType::Treemap => check_treemap_query(query, &query_base, errors),
        ChartType::Donut => check_donut_query(query, &query_base, errors),
        ChartType::Bubble => check_bubble_query(query, &query_base, errors),
        ChartType::Heatmap => check_heatmap_query(query, &query_base, errors),
        ChartType::Sankey => check_sankey_query(query, &query_base, errors),
        _ => {}
    }
}

fn check_band_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if !(MIN_BAND_MEASURES..=MAX_BAND_MEASURES).contains(&query.measures.len()) {
        errors.push(field(
            format!("{query_base}.measures"),
            "a percentile band chart has 2 to 5 measures",
        ));
    }
    if query.breakdown.is_some() {
        errors.push(field(
            format!("{query_base}.breakdown"),
            "a percentile band chart has no breakdown",
        ));
    }
    let mut seen_aggs = Vec::new();
    let first_field = query
        .measures
        .first()
        .and_then(|measure| measure.field.as_deref());
    for (index, measure) in query.measures.iter().enumerate() {
        if !is_band_agg(measure.agg) {
            errors.push(field(
                format!("{query_base}.measures[{index}].agg"),
                "a percentile band measure must be min, max or a percentile",
            ));
        } else if seen_aggs.contains(&measure.agg) {
            errors.push(field(
                format!("{query_base}.measures[{index}].agg"),
                "percentile band measures must use distinct statistics",
            ));
        } else {
            seen_aggs.push(measure.agg);
        }
        if measure
            .condition
            .as_deref()
            .is_some_and(|where_clause| !where_clause.trim().is_empty())
        {
            errors.push(field(
                format!("{query_base}.measures[{index}].where"),
                "a percentile band measure cannot have a condition",
            ));
        }
        if index > 0
            && let (Some(expected), Some(actual)) = (first_field, measure.field.as_deref())
            && actual != expected
        {
            errors.push(field(
                format!("{query_base}.measures[{index}].field"),
                "all percentile band measures must use the same field",
            ));
        }
    }
}

fn check_radar_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if query.measures.len() != 1 {
        errors.push(field(
            format!("{query_base}.measures"),
            "a radar chart has exactly one measure",
        ));
    }
    match &query.breakdown {
        None => errors.push(field(
            format!("{query_base}.breakdown"),
            "a radar chart needs a breakdown",
        )),
        Some(breakdown) => {
            let limit = breakdown
                .limit
                .unwrap_or(cetra_storage::DEFAULT_BREAKDOWN_LIMIT);
            if !(MIN_RADAR_GROUPS..=MAX_RADAR_GROUPS).contains(&limit) {
                errors.push(field(
                    format!("{query_base}.breakdown.limit"),
                    "a radar chart has 3 to 8 groups",
                ));
            }
            if breakdown.other != Some(false) {
                errors.push(field(
                    format!("{query_base}.breakdown.other"),
                    "a radar chart does not group remaining values into other",
                ));
            }
        }
    }
}

fn check_treemap_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if !(MIN_TREEMAP_MEASURES..=MAX_TREEMAP_MEASURES).contains(&query.measures.len()) {
        errors.push(field(
            format!("{query_base}.measures"),
            "a treemap chart has 1 or 2 measures",
        ));
    }
    if let Some(first) = query.measures.first() {
        if !matches!(first.agg, AggBody::Count | AggBody::Sum) {
            errors.push(field(
                format!("{query_base}.measures[0].agg"),
                "a treemap's primary measure must be count or sum",
            ));
        }
        if first.agg == AggBody::Sum && query.source == WidgetSourceBody::Scores {
            errors.push(field(
                format!("{query_base}.measures[0].field"),
                "a treemap cannot sum signed score values",
            ));
        }
    }
    match &query.breakdown {
        None => errors.push(field(
            format!("{query_base}.breakdown"),
            "a treemap chart needs a breakdown",
        )),
        Some(breakdown) if is_list_breakdown(&breakdown.field) => errors.push(field(
            format!("{query_base}.breakdown.field"),
            "a treemap chart cannot break down by a list field",
        )),
        Some(_) => {}
    }
}

fn check_donut_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if query.measures.len() != 1 {
        errors.push(field(
            format!("{query_base}.measures"),
            "a donut chart has exactly one measure",
        ));
    }
    if let Some(first) = query.measures.first() {
        if !matches!(first.agg, AggBody::Count | AggBody::Sum) {
            errors.push(field(
                format!("{query_base}.measures[0].agg"),
                "a donut chart measure must be count or sum",
            ));
        }
        if first.agg == AggBody::Sum && query.source == WidgetSourceBody::Scores {
            errors.push(field(
                format!("{query_base}.measures[0].field"),
                "a donut chart cannot sum signed score values",
            ));
        }
    }
    match &query.breakdown {
        None => errors.push(field(
            format!("{query_base}.breakdown"),
            "a donut chart needs a breakdown",
        )),
        Some(breakdown) => {
            if is_list_breakdown(&breakdown.field) {
                errors.push(field(
                    format!("{query_base}.breakdown.field"),
                    "a donut chart cannot break down by a list field",
                ));
            }
            if breakdown
                .limit
                .unwrap_or(cetra_storage::DEFAULT_BREAKDOWN_LIMIT)
                > MAX_DONUT_GROUPS
            {
                errors.push(field(
                    format!("{query_base}.breakdown.limit"),
                    "a donut chart has at most 12 groups",
                ));
            }
        }
    }
}

fn check_bubble_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if !(MIN_BUBBLE_MEASURES..=MAX_BUBBLE_MEASURES).contains(&query.measures.len()) {
        errors.push(field(
            format!("{query_base}.measures"),
            "a bubble chart has 2 or 3 measures",
        ));
    }
    if query.breakdown.is_none() {
        errors.push(field(
            format!("{query_base}.breakdown"),
            "a bubble chart needs a breakdown",
        ));
    }
}

fn check_heatmap_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if query.measures.len() != 1 {
        errors.push(field(
            format!("{query_base}.measures"),
            "a heatmap chart has exactly one measure",
        ));
    }
    if query.bins.is_none() && query.breakdown.is_none() {
        errors.push(field(
            format!("{query_base}.bins"),
            "a heatmap chart needs either bins or a breakdown",
        ));
    }
    if query.bins.is_some()
        && let Some(first) = query.measures.first()
    {
        if first.agg != AggBody::Count {
            errors.push(field(
                format!("{query_base}.measures[0].agg"),
                "a distribution heatmap must use count",
            ));
        }
        if first
            .condition
            .as_deref()
            .is_some_and(|where_clause| !where_clause.trim().is_empty())
        {
            errors.push(field(
                format!("{query_base}.measures[0].where"),
                "a distribution heatmap measure cannot have a condition",
            ));
        }
    }
}

fn check_sankey_query(query: &WidgetQueryBody, query_base: &str, errors: &mut Vec<FieldError>) {
    if query.stages.as_ref().is_none_or(Vec::is_empty) {
        errors.push(field(
            format!("{query_base}.stages"),
            "a sankey chart has 2 or 3 stages",
        ));
    }
    if query.breakdown.is_some() {
        errors.push(field(
            format!("{query_base}.breakdown"),
            "a sankey chart has no breakdown",
        ));
    }
    if query.measures.len() != 1 {
        errors.push(field(
            format!("{query_base}.measures"),
            "a sankey chart has exactly one measure",
        ));
    }
    if let Some(first) = query.measures.first() {
        if !matches!(first.agg, AggBody::Count | AggBody::Sum) {
            errors.push(field(
                format!("{query_base}.measures[0].agg"),
                "a sankey chart measure must be count or sum",
            ));
        }
        if first.agg == AggBody::Sum && query.source == WidgetSourceBody::Scores {
            errors.push(field(
                format!("{query_base}.measures[0].field"),
                "a sankey chart cannot sum signed score values",
            ));
        }
        if first
            .condition
            .as_deref()
            .is_some_and(|where_clause| !where_clause.trim().is_empty())
        {
            errors.push(field(
                format!("{query_base}.measures[0].where"),
                "a sankey measure cannot have a condition",
            ));
        }
    }
}

/// Parses every chart widget's expressions against their views (spec 05). Runs only when the
/// shape checks passed. Stops at the first invalid expression.
pub(crate) async fn check_expressions(
    state: &AppState,
    access: &ProjectAccess,
    definition: &Definition,
    path: &str,
) -> Result<(), ApiError> {
    let queried = definition
        .widgets
        .iter()
        .enumerate()
        .filter_map(|(index, widget)| widget.query.as_ref().map(|query| (index, query)))
        .collect::<Vec<_>>();
    if queried.is_empty() {
        return Ok(());
    }
    let ctx = open_query(state, access.project.org_id, access.project.id, None).await?;
    for (index, query) in queried {
        match cetra_storage::validate_expressions(&ctx, &query.to_storage(), None) {
            Ok(()) => {}
            Err(cetra_storage::WidgetError::Expression { path: inner, error }) => {
                return Err(ApiError::QueryAt {
                    field: format!("{path}.widgets[{index}].query.{inner}"),
                    error: cetra_storage::RunError::Invalid(error),
                });
            }
            Err(cetra_storage::WidgetError::Run(error)) => return Err(error.into()),
            Err(cetra_storage::WidgetError::Fields(found)) => {
                let errors = found
                    .into_iter()
                    .map(|error| {
                        field(
                            format!("{path}.widgets[{index}].query.{}", error.path),
                            &error.message,
                        )
                    })
                    .collect();
                return Err(ApiError::BadRequest {
                    detail: None,
                    errors,
                });
            }
        }
    }
    Ok(())
}

/// `POST /dashboards/query`: one widget's data (spec 05 § Dashboard queries). A read, so a
/// read-only PAT and a `read` key may call it.
async fn query_widget(
    State(state): State<AppState>,
    Extension(access): Extension<ProjectAccess>,
    error::Json(body): error::Json<WidgetQueryRequest>,
) -> Result<error::Json<WidgetQueryResponse>, SharedError> {
    let response = widget_data(&state, &access, body)
        .await
        .map_err(SharedError)?;
    Ok(error::Json((*response).clone()))
}

/// One widget's data over `[from, to)`, cached (spec 05 § Dashboard queries). Also served to the
/// assistant's `query_metrics` tool (AS M2), which shares the cache and its errors.
///
/// # Errors
///
/// The request's problem, shared as an `Arc` because a failed computation is shared with every request
/// that waited on it.
pub(crate) async fn widget_data(
    state: &AppState,
    access: &ProjectAccess,
    body: WidgetQueryRequest,
) -> Result<Arc<WidgetQueryResponse>, Arc<ApiError>> {
    let (from, to) = query_range(&body).map_err(Arc::new)?;
    // The shape is checked before the cache, so a refused query never takes a cache slot.
    let query = body.query.to_storage();
    if body.shape != WidgetShape::Sankey && body.query.stages.as_ref().is_some_and(Vec::is_empty) {
        return Err(Arc::new(field_error(
            "query.stages",
            "stages is only valid for sankey queries",
        )));
    }
    let shape = storage_shape(body.shape);
    storage::validate_request(shape, &query).map_err(|error| Arc::new(widget_error(error)))?;
    let key = WidgetKey::new(
        access.project.id,
        crate::entitlements::of(state, access.project.org_id)
            .limits
            .data_access_days,
        from,
        to,
        &body,
    )
    .map_err(Arc::new)?;
    let (org, project) = (access.project.org_id, access.project.id);
    let clock = &state.clock;
    state
        .widget_cache
        .get_or_compute(
            key,
            || clock.now_ns(),
            || async {
                let window = storage::TimeWindow::new(from, to)?;
                let ctx = open_query(state, org, project, None).await?;
                let data = storage::widget_query(
                    &ctx,
                    storage::WidgetRequest {
                        window,
                        bucket: bucket(body.bucket),
                        dashboard_filter: body.filter.as_deref(),
                        group_by: body.group_by.map(storage_group_by),
                        include_eval: body.include_eval,
                        include_experiments: body.include_experiments,
                        query: &query,
                        shape,
                        compare: body.compare,
                        timeout: READ_TIMEOUT,
                    },
                )
                .await
                .map_err(widget_error)?;
                Ok(convert::widget_response(data))
            },
        )
        .await
}

/// The request's `[from, to)` as nanoseconds. Both are RFC 3339 and `from` is before `to`.
fn query_range(body: &WidgetQueryRequest) -> Result<(i64, i64), ApiError> {
    const RFC3339: &str = "expected an RFC 3339 timestamp";
    let from = parse_rfc3339(&body.from).map_err(|_| field_error("from", RFC3339))?;
    let to = parse_rfc3339(&body.to).map_err(|_| field_error("to", RFC3339))?;
    if from >= to {
        return Err(field_error("from", "from must be before to"));
    }
    Ok((from, to))
}

/// The storage bucket of a request's bucket width.
fn bucket(bucket: MetricsBucket) -> storage::Bucket {
    use storage::BucketWidth;
    let width = match bucket {
        MetricsBucket::Auto => return storage::Bucket::Auto,
        MetricsBucket::M1 => BucketWidth::M1,
        MetricsBucket::M5 => BucketWidth::M5,
        MetricsBucket::M10 => BucketWidth::M10,
        MetricsBucket::M15 => BucketWidth::M15,
        MetricsBucket::M30 => BucketWidth::M30,
        MetricsBucket::H1 => BucketWidth::H1,
        MetricsBucket::H6 => BucketWidth::H6,
        MetricsBucket::H12 => BucketWidth::H12,
        MetricsBucket::D1 => BucketWidth::D1,
    };
    storage::Bucket::Fixed(width)
}

/// The storage split of a request's `group_by`.
fn storage_group_by(group_by: MetricsGroupBy) -> storage::GroupBy {
    match group_by {
        MetricsGroupBy::Model => storage::GroupBy::Model,
        MetricsGroupBy::Environment => storage::GroupBy::Environment,
        MetricsGroupBy::Release => storage::GroupBy::Release,
    }
}

fn storage_shape(shape: WidgetShape) -> storage::Shape {
    match shape {
        WidgetShape::Series => storage::Shape::Series,
        WidgetShape::Total => storage::Shape::Total,
        WidgetShape::Heatmap => storage::Shape::Heatmap,
        WidgetShape::Sankey => storage::Shape::Sankey,
    }
}

/// The problem of a refused widget query. Field paths are the request's: the widget's query
/// fields sit under `query`, and the dashboard's `filter` is the request's own `filter`.
fn widget_error(error: storage::WidgetError) -> ApiError {
    match error {
        storage::WidgetError::Fields(found) => ApiError::BadRequest {
            detail: None,
            errors: found
                .into_iter()
                .map(|error| field(format!("query.{}", error.path), &error.message))
                .collect(),
        },
        storage::WidgetError::Expression { path, error } => ApiError::QueryAt {
            field: expression_field(&path),
            error: storage::RunError::Invalid(error),
        },
        storage::WidgetError::Run(error) => ApiError::Query(error),
    }
}

/// The request path of an invalid expression that the storage layer names.
fn expression_field(path: &str) -> String {
    if path == "dashboard_filter" {
        "filter".to_owned()
    } else {
        format!("query.{path}")
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use std::time::Duration;

    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};

    use super::*;
    use crate::api::common::ProblemCode;
    use crate::api::dashboards::WidgetTotalResponse;
    use crate::auth::roles::OrgRole;
    use crate::meta::projects::delete_project;
    use crate::test_support::{Seeded, TestApp, set_limits};
    use cetra_core::ids::{ProjectId, TraceId};
    use std::str::FromStr;

    fn heading(id: &str) -> Value {
        json!({
            "id": id, "title": "Traffic",
            "layout": {"x": 0, "y": 0, "w": 60, "h": 1},
            "kind": "heading"
        })
    }

    // `json!` borrows its arguments, so these helpers look unconsumed to clippy.
    #[allow(clippy::needless_pass_by_value)]
    fn query(measures: Value) -> Value {
        json!({"source": "traces", "measures": measures})
    }

    /// A chart widget with `chart` settings and `query`, at the top left.
    #[allow(clippy::needless_pass_by_value)]
    fn chart(chart: Value, query: Value) -> Value {
        json!({
            "id": "w", "title": "Chart",
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4},
            "kind": "chart", "chart": chart, "query": query
        })
    }

    fn valid_definition() -> Value {
        let mut value = valid_widgets();
        for (index, widget) in value["widgets"]
            .as_array_mut()
            .expect("widgets is an array")
            .iter_mut()
            .enumerate()
        {
            widget["id"] = json!(format!("w{index}"));
        }
        value
    }

    fn valid_widgets() -> Value {
        json!({"widgets": [
            heading("heading-traffic"),
            chart(
                json!({"type": "line"}),
                json!({
                    "source": "traces",
                    "measures": [{"agg": "count", "label": "Requests"}],
                    "breakdown": {"field": "models", "limit": 5}
                })
            ),
            chart(
                json!({"type": "number"}),
                query(json!([{"agg": "rate", "where": "error_count > 0", "label": "Errors"}]))
            ),
            chart(
                json!({"type": "table", "share": true}),
                json!({
                    "source": "traces",
                    "measures": [{"agg": "p95", "field": "duration_ns"}],
                    "breakdown": {"field": "name", "limit": 10}
                })
            ),
        ]})
    }

    fn definition(value: Value) -> Definition {
        serde_json::from_value(value).expect("test definition parses")
    }

    /// The field paths of every error `check_definition` finds.
    fn paths_of(value: Value) -> Vec<String> {
        let mut errors = Vec::new();
        check_definition(&definition(value), "definition", &mut errors);
        errors.into_iter().map(|error| error.field).collect()
    }

    #[allow(clippy::needless_pass_by_value)]
    fn one_widget(widget: Value) -> Value {
        json!({"widgets": [widget]})
    }

    #[test]
    fn the_valid_definition_has_no_errors() {
        assert!(paths_of(valid_definition()).is_empty());
    }

    #[test]
    fn widget_ids_are_checked_and_unique() {
        let bad = json!({"widgets": [heading("bad id!")]});
        assert_eq!(paths_of(bad), ["definition.widgets[0].id"]);
        let long = json!({"widgets": [heading(&"a".repeat(65))]});
        assert_eq!(paths_of(long), ["definition.widgets[0].id"]);
        let twice = json!({"widgets": [heading("same"), heading("same")]});
        assert_eq!(paths_of(twice), ["definition.widgets[1].id"]);
    }

    #[test]
    fn layout_bounds_are_checked() {
        let mut widget = heading("h");
        widget["layout"] = json!({"x": 59, "y": 0, "w": 2, "h": 1});
        assert_eq!(
            paths_of(one_widget(widget.clone())),
            ["definition.widgets[0].layout.w"]
        );
        widget["layout"] = json!({"x": -1, "y": 1001, "w": 0, "h": 41});
        assert_eq!(
            paths_of(one_widget(widget)),
            [
                "definition.widgets[0].layout.x",
                "definition.widgets[0].layout.y",
                "definition.widgets[0].layout.w",
                "definition.widgets[0].layout.h",
            ]
        );
    }

    #[test]
    fn headings_and_charts_have_their_parts() {
        let mut widget = heading("h");
        widget["chart"] = json!({"type": "line"});
        widget["query"] = query(json!([{"agg": "count"}]));
        assert_eq!(
            paths_of(one_widget(widget)),
            ["definition.widgets[0].chart", "definition.widgets[0].query"]
        );
        let bare = json!({
            "id": "c", "title": "Chart",
            "layout": {"x": 0, "y": 0, "w": 6, "h": 4}, "kind": "chart"
        });
        assert_eq!(
            paths_of(one_widget(bare)),
            ["definition.widgets[0].chart", "definition.widgets[0].query"]
        );
    }

    #[test]
    fn chart_settings_belong_to_their_type() {
        let count = query(json!([{"agg": "count"}]));
        let cases = [
            (json!({"type": "line", "stacked": true}), "chart.stacked"),
            (json!({"type": "line", "share": true}), "chart.share"),
            (json!({"type": "bar", "split": true}), "chart.split"),
            (json!({"type": "line", "fade_below": 5}), "chart.fade_below"),
            (json!({"type": "bar", "fade_below": 0}), "chart.fade_below"),
            (
                json!({"type": "bar", "fade_below": 1001}),
                "chart.fade_below",
            ),
            (json!({"type": "bar", "share": true}), "chart.share"),
        ];
        for (settings, path) in cases {
            let widget = chart(settings.clone(), count.clone());
            assert_eq!(
                paths_of(one_widget(widget)),
                [format!("definition.widgets[0].{path}")],
                "{settings}"
            );
        }
        let stacked_bar = chart(json!({"type": "bar", "stacked": true}), count);
        assert!(paths_of(one_widget(stacked_bar)).is_empty());
    }

    #[test]
    fn bar_h_needs_a_breakdown_and_number_is_one_measure() {
        let no_breakdown = chart(json!({"type": "bar_h"}), query(json!([{"agg": "count"}])));
        assert_eq!(
            paths_of(one_widget(no_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );
        let two = chart(
            json!({"type": "number"}),
            query(json!([{"agg": "count"}, {"agg": "count"}])),
        );
        assert_eq!(
            paths_of(one_widget(two)),
            ["definition.widgets[0].query.measures"]
        );
        let split = chart(
            json!({"type": "number"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(split)),
            ["definition.widgets[0].query.breakdown"]
        );
    }

    #[test]
    fn query_shape_and_labels_are_checked_with_prefixed_paths() {
        let no_measures = chart(json!({"type": "line"}), query(json!([])));
        assert_eq!(
            paths_of(one_widget(no_measures)),
            ["definition.widgets[0].query.measures"]
        );
        let count_with_field = chart(
            json!({"type": "line"}),
            query(json!([{"agg": "count", "field": "duration_ns"}])),
        );
        assert_eq!(
            paths_of(one_widget(count_with_field)),
            ["definition.widgets[0].query.measures[0].field"]
        );
        let bad_limit = chart(
            json!({"type": "bar_h"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name", "limit": 0}
            }),
        );
        assert_eq!(
            paths_of(one_widget(bad_limit)),
            ["definition.widgets[0].query.breakdown.limit"]
        );
        let long_label = chart(
            json!({"type": "line"}),
            query(json!([{"agg": "count", "label": "x".repeat(61)}])),
        );
        assert_eq!(
            paths_of(one_widget(long_label)),
            ["definition.widgets[0].query.measures[0].label"]
        );
    }

    #[test]
    fn titles_and_the_widget_count_are_checked() {
        let mut empty_heading = heading("h");
        empty_heading["title"] = json!("");
        assert_eq!(
            paths_of(one_widget(empty_heading)),
            ["definition.widgets[0].title"]
        );
        let mut long_chart = chart(json!({"type": "line"}), query(json!([{"agg": "count"}])));
        long_chart["title"] = json!("t".repeat(101));
        assert_eq!(
            paths_of(one_widget(long_chart)),
            ["definition.widgets[0].title"]
        );
        let fifty_one: Vec<Value> = (0..51).map(|i| heading(&format!("h{i}"))).collect();
        assert_eq!(
            paths_of(json!({"widgets": fifty_one})),
            ["definition.widgets"]
        );
    }

    #[test]
    fn an_oversized_definition_is_refused_at_its_path() {
        let filter = "x".repeat(MAX_DEFINITION_BYTES);
        let mut widget = chart(json!({"type": "line"}), query(json!([{"agg": "count"}])));
        widget["query"]["filter"] = json!(filter);
        assert_eq!(paths_of(one_widget(widget)), ["definition"]);
    }

    #[test]
    fn every_error_comes_back_at_once() {
        let mut bad_id = heading("bad id");
        bad_id["layout"] = json!({"x": 0, "y": 0, "w": 61, "h": 1});
        let widget = chart(json!({"type": "bar", "split": true}), query(json!([])));
        let mut bad_chart = widget;
        bad_chart["id"] = json!("bad id");
        assert_eq!(
            paths_of(json!({"widgets": [bad_id, bad_chart]})),
            [
                "definition.widgets[0].id",
                "definition.widgets[0].layout.w",
                "definition.widgets[1].id",
                "definition.widgets[1].chart.split",
                "definition.widgets[1].query.measures",
            ]
        );
    }

    #[test]
    fn names_and_descriptions_are_checked() {
        let mut errors = Vec::new();
        assert_eq!(
            checked_name("  Ada  ", "name", &mut errors),
            Some("Ada".to_owned())
        );
        assert!(checked_name("   ", "name", &mut errors).is_none());
        assert!(checked_name(&"n".repeat(101), "name", &mut errors).is_none());
        assert_eq!(
            errors.iter().map(|e| e.field.as_str()).collect::<Vec<_>>(),
            ["name", "name"]
        );
        let mut errors = Vec::new();
        assert!(checked_description(Some(&"d".repeat(501)), "description", &mut errors).is_none());
        assert_eq!(errors[0].field, "description");
        assert!(checked_description(None, "description", &mut errors).is_none());
        assert!(errors.len() == 1);
    }

    #[test]
    fn a_huge_x_is_refused_without_overflow() {
        let mut widget = heading("h");
        widget["layout"] = json!({"x": i64::MAX, "y": 0, "w": 1, "h": 1});
        assert_eq!(
            paths_of(one_widget(widget)),
            [
                "definition.widgets[0].layout.x",
                "definition.widgets[0].layout.w"
            ]
        );
    }

    #[test]
    fn a_split_line_chart_needs_a_small_breakdown() {
        let split_line = |breakdown: Value| {
            let mut query = json!({"source": "traces", "measures": [{"agg": "count"}]});
            if !breakdown.is_null() {
                query["breakdown"] = breakdown;
            }
            chart(json!({"type": "line", "split": true}), query)
        };
        assert_eq!(
            paths_of(one_widget(split_line(Value::Null))),
            ["definition.widgets[0].query.breakdown"]
        );
        assert_eq!(
            paths_of(one_widget(split_line(
                json!({"field": "models", "limit": 7})
            ))),
            ["definition.widgets[0].query.breakdown.limit"]
        );
        assert!(
            paths_of(one_widget(split_line(
                json!({"field": "models", "limit": 6})
            )))
            .is_empty()
        );
        assert!(paths_of(one_widget(split_line(json!({"field": "models"})))).is_empty());
    }

    #[test]
    fn heading_titles_and_descriptions_are_trimmed() {
        let mut blank = heading("h");
        blank["title"] = json!("   ");
        assert_eq!(paths_of(one_widget(blank)), ["definition.widgets[0].title"]);
        let mut padded = heading("h");
        padded["title"] = json!(format!(" {} ", "t".repeat(100)));
        assert!(paths_of(one_widget(padded)).is_empty());

        let mut errors = Vec::new();
        assert_eq!(
            checked_description(Some("  Bot  "), "description", &mut errors),
            Some("Bot".to_owned())
        );
        assert_eq!(
            checked_description(Some("   "), "description", &mut errors),
            Some(String::new())
        );
        assert!(errors.is_empty());
    }

    #[test]
    fn compare_option_only_on_radar() {
        let radar_query = json!({
            "source": "traces",
            "measures": [{"agg": "count"}],
            "breakdown": {"field": "name", "limit": 5, "other": false}
        });
        assert!(
            paths_of(one_widget(chart(
                json!({"type": "radar", "compare": true}),
                radar_query
            )))
            .is_empty()
        );
        assert_eq!(
            paths_of(one_widget(chart(
                json!({"type": "line", "compare": true}),
                query(json!([{"agg": "count"}]))
            ))),
            ["definition.widgets[0].chart.compare"]
        );
    }

    #[test]
    fn band_validates_measures_field_aggs_where_and_no_breakdown() {
        let valid_band = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "p50", "field": "duration_ns"},
                {"agg": "p95", "field": "duration_ns"}
            ])),
        );
        assert!(paths_of(one_widget(valid_band)).is_empty());

        let too_few = chart(
            json!({"type": "band"}),
            query(json!([{"agg": "p50", "field": "duration_ns"}])),
        );
        assert_eq!(
            paths_of(one_widget(too_few)),
            ["definition.widgets[0].query.measures"]
        );

        let too_many = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "min", "field": "duration_ns"},
                {"agg": "p50", "field": "duration_ns"},
                {"agg": "p75", "field": "duration_ns"},
                {"agg": "p90", "field": "duration_ns"},
                {"agg": "p95", "field": "duration_ns"},
                {"agg": "max", "field": "duration_ns"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(too_many)),
            ["definition.widgets[0].query.measures"]
        );

        let with_breakdown = chart(
            json!({"type": "band"}),
            json!({
                "source": "traces",
                "measures": [
                    {"agg": "p50", "field": "duration_ns"},
                    {"agg": "p95", "field": "duration_ns"}
                ],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(with_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );

        let bad_agg = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "avg", "field": "duration_ns"},
                {"agg": "p95", "field": "duration_ns"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(bad_agg)),
            ["definition.widgets[0].query.measures[0].agg"]
        );

        let dup_agg = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "p95", "field": "duration_ns"},
                {"agg": "p95", "field": "duration_ns"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(dup_agg)),
            ["definition.widgets[0].query.measures[1].agg"]
        );

        let with_where = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "p50", "field": "duration_ns", "where": "status = 'ok'"},
                {"agg": "p95", "field": "duration_ns"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(with_where)),
            ["definition.widgets[0].query.measures[0].where"]
        );

        let diff_field = chart(
            json!({"type": "band"}),
            query(json!([
                {"agg": "p50", "field": "duration_ns"},
                {"agg": "p95", "field": "cost_total"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(diff_field)),
            ["definition.widgets[0].query.measures[1].field"]
        );
    }

    #[test]
    fn radar_validates_measure_breakdown_limit_and_other_false() {
        let valid_radar = chart(
            json!({"type": "radar"}),
            json!({
                "source": "scores",
                "measures": [{"agg": "avg", "field": "value_num"}],
                "breakdown": {"field": "name", "limit": 5, "other": false}
            }),
        );
        assert!(paths_of(one_widget(valid_radar)).is_empty());

        let two_measures = chart(
            json!({"type": "radar"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}, {"agg": "sum", "field": "cost_total"}],
                "breakdown": {"field": "name", "limit": 3, "other": false}
            }),
        );
        assert_eq!(
            paths_of(one_widget(two_measures)),
            ["definition.widgets[0].query.measures"]
        );

        let no_breakdown = chart(json!({"type": "radar"}), query(json!([{"agg": "count"}])));
        assert_eq!(
            paths_of(one_widget(no_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );

        let too_few_groups = chart(
            json!({"type": "radar"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name", "limit": 2, "other": false}
            }),
        );
        assert_eq!(
            paths_of(one_widget(too_few_groups)),
            ["definition.widgets[0].query.breakdown.limit"]
        );

        let too_many_and_other = chart(
            json!({"type": "radar"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name", "limit": 9}
            }),
        );
        assert_eq!(
            paths_of(one_widget(too_many_and_other)),
            [
                "definition.widgets[0].query.breakdown.limit",
                "definition.widgets[0].query.breakdown.other",
            ]
        );
    }

    #[test]
    fn treemap_validates_measures_additive_non_negative_and_scalar_breakdown() {
        let valid_treemap = chart(
            json!({"type": "treemap"}),
            json!({
                "source": "spans",
                "measures": [
                    {"agg": "sum", "field": "cost_total"},
                    {"agg": "avg", "field": "duration_ns"}
                ],
                "breakdown": {"field": "model", "limit": 10}
            }),
        );
        assert!(paths_of(one_widget(valid_treemap)).is_empty());

        let three_measures = chart(
            json!({"type": "treemap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}, {"agg": "count"}, {"agg": "count"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(three_measures)),
            ["definition.widgets[0].query.measures"]
        );

        let non_additive = chart(
            json!({"type": "treemap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "avg", "field": "duration_ns"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(non_additive)),
            ["definition.widgets[0].query.measures[0].agg"]
        );

        let scores_sum = chart(
            json!({"type": "treemap"}),
            json!({
                "source": "scores",
                "measures": [{"agg": "sum", "field": "value_num"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(scores_sum)),
            ["definition.widgets[0].query.measures[0].field"]
        );

        let no_breakdown = chart(json!({"type": "treemap"}), query(json!([{"agg": "count"}])));
        assert_eq!(
            paths_of(one_widget(no_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );

        let list_breakdown = chart(
            json!({"type": "treemap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "models"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(list_breakdown)),
            ["definition.widgets[0].query.breakdown.field"]
        );
    }

    #[test]
    fn donut_validates_measure_additive_non_negative_scalar_breakdown_and_limit() {
        let valid_donut = chart(
            json!({"type": "donut"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "status", "limit": 12}
            }),
        );
        assert!(paths_of(one_widget(valid_donut)).is_empty());

        let two_measures = chart(
            json!({"type": "donut"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}, {"agg": "count"}],
                "breakdown": {"field": "status"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(two_measures)),
            ["definition.widgets[0].query.measures"]
        );

        let bad_agg = chart(
            json!({"type": "donut"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count_distinct", "field": "user_id"}],
                "breakdown": {"field": "status"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(bad_agg)),
            ["definition.widgets[0].query.measures[0].agg"]
        );

        let scores_sum = chart(
            json!({"type": "donut"}),
            json!({
                "source": "scores",
                "measures": [{"agg": "sum", "field": "value_num"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(scores_sum)),
            ["definition.widgets[0].query.measures[0].field"]
        );

        let no_breakdown = chart(json!({"type": "donut"}), query(json!([{"agg": "count"}])));
        assert_eq!(
            paths_of(one_widget(no_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );

        let list_and_limit = chart(
            json!({"type": "donut"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "tags", "limit": 13}
            }),
        );
        assert_eq!(
            paths_of(one_widget(list_and_limit)),
            [
                "definition.widgets[0].query.breakdown.field",
                "definition.widgets[0].query.breakdown.limit",
            ]
        );
    }

    #[test]
    fn bubble_validates_measure_count_and_breakdown() {
        let valid_bubble = chart(
            json!({"type": "bubble"}),
            json!({
                "source": "spans",
                "measures": [
                    {"agg": "avg", "field": "cost_total"},
                    {"agg": "p95", "field": "duration_ns"},
                    {"agg": "count"}
                ],
                "breakdown": {"field": "model"}
            }),
        );
        assert!(paths_of(one_widget(valid_bubble)).is_empty());

        let one_measure = chart(
            json!({"type": "bubble"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(one_measure)),
            ["definition.widgets[0].query.measures"]
        );

        let four_measures = chart(
            json!({"type": "bubble"}),
            json!({
                "source": "traces",
                "measures": [
                    {"agg": "count"},
                    {"agg": "count"},
                    {"agg": "count"},
                    {"agg": "count"}
                ],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(four_measures)),
            ["definition.widgets[0].query.measures"]
        );

        let no_breakdown = chart(
            json!({"type": "bubble"}),
            query(json!([
                {"agg": "avg", "field": "cost_total"},
                {"agg": "p95", "field": "duration_ns"}
            ])),
        );
        assert_eq!(
            paths_of(one_widget(no_breakdown)),
            ["definition.widgets[0].query.breakdown"]
        );
    }

    fn errors_of(value: Value) -> Vec<(String, String)> {
        let mut errors = Vec::new();
        check_definition(&definition(value), "definition", &mut errors);
        errors
            .into_iter()
            .map(|error| (error.field, error.message))
            .collect()
    }

    #[test]
    fn heatmap_validates_distribution_and_matrix_modes() {
        let valid_dist = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns"}
            }),
        );
        assert!(errors_of(one_widget(valid_dist)).is_empty());

        let valid_dist_explicit = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "spans",
                "measures": [{"agg": "count"}],
                "bins": {"field": "ttft_ns", "count": 8, "scale": "linear"}
            }),
        );
        assert!(errors_of(one_widget(valid_dist_explicit)).is_empty());

        let valid_matrix = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "p95", "field": "duration_ns"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert!(errors_of(one_widget(valid_matrix)).is_empty());

        let two_measures = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}, {"agg": "count"}],
                "breakdown": {"field": "name"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(two_measures)),
            [(
                "definition.widgets[0].query.measures".to_owned(),
                "a heatmap chart has exactly one measure".to_owned(),
            )]
        );

        let missing_both = chart(json!({"type": "heatmap"}), query(json!([{"agg": "count"}])));
        assert_eq!(
            errors_of(one_widget(missing_both)),
            [(
                "definition.widgets[0].query.bins".to_owned(),
                "a heatmap chart needs either bins or a breakdown".to_owned(),
            )]
        );

        let both_set = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"},
                "bins": {"field": "duration_ns"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(both_set)),
            [(
                "definition.widgets[0].query.bins".to_owned(),
                "bins and breakdown cannot both be set".to_owned(),
            )]
        );

        let non_count_dist = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "avg", "field": "duration_ns"}],
                "bins": {"field": "duration_ns"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(non_count_dist)),
            [(
                "definition.widgets[0].query.measures[0].agg".to_owned(),
                "a distribution heatmap must use count".to_owned(),
            )]
        );

        let where_dist = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count", "where": "status = 'error'"}],
                "bins": {"field": "duration_ns"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(where_dist)),
            [(
                "definition.widgets[0].query.measures[0].where".to_owned(),
                "a distribution heatmap measure cannot have a condition".to_owned(),
            )]
        );

        let bins_on_line = chart(
            json!({"type": "line"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(bins_on_line)),
            [(
                "definition.widgets[0].query.bins".to_owned(),
                "bins is only valid on heatmap charts".to_owned(),
            )]
        );

        let non_numeric_bins = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "name"}
            }),
        );
        assert_eq!(
            errors_of(one_widget(non_numeric_bins)),
            [(
                "definition.widgets[0].query.bins.field".to_owned(),
                "not a numeric field of this source".to_owned(),
            )]
        );

        let bad_bin_count = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns", "count": 3}
            }),
        );
        assert_eq!(
            errors_of(one_widget(bad_bin_count)),
            [(
                "definition.widgets[0].query.bins.count".to_owned(),
                "must be 4 to 24".to_owned(),
            )]
        );
    }

    #[test]
    fn sankey_validates_stages_scalar_fields_distinct_measures_and_no_breakdown() {
        let valid_two = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": [{"field": "name", "limit": 6}, {"field": "status", "other": false}]
            }),
        );
        assert!(paths_of(one_widget(valid_two)).is_empty());

        let valid_three_sum = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "spans",
                "measures": [{"agg": "sum", "field": "cost_total"}],
                "stages": [
                    {"field": "metadata['feature']", "limit": 12},
                    {"field": "model"},
                    {"field": "status"}
                ]
            }),
        );
        assert!(paths_of(one_widget(valid_three_sum)).is_empty());

        let empty_stages = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": []
            }),
        );
        assert_eq!(
            paths_of(one_widget(empty_stages)),
            ["definition.widgets[0].query.stages"]
        );

        let one_and_four = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": [{"field": "name"}]
            }),
        );
        assert_eq!(
            paths_of(one_widget(one_and_four)),
            ["definition.widgets[0].query.stages"]
        );

        let bad_stages = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": [
                    {"field": "tags", "limit": 0},
                    {"field": "name", "limit": 13},
                    {"field": "name"}
                ]
            }),
        );
        assert_eq!(
            paths_of(one_widget(bad_stages)),
            [
                "definition.widgets[0].query.stages[0].field",
                "definition.widgets[0].query.stages[0].limit",
                "definition.widgets[0].query.stages[1].limit",
                "definition.widgets[0].query.stages[2].field",
            ]
        );

        let two_measures_and_breakdown = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}, {"agg": "count"}],
                "breakdown": {"field": "status"}
            }),
        );
        assert_eq!(
            paths_of(one_widget(two_measures_and_breakdown)),
            [
                "definition.widgets[0].query.stages",
                "definition.widgets[0].query.breakdown",
                "definition.widgets[0].query.measures",
            ]
        );

        let bad_measure = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "avg", "field": "duration_ns", "where": "status = 'error'"}],
                "stages": [{"field": "name"}, {"field": "status"}]
            }),
        );
        assert_eq!(
            paths_of(one_widget(bad_measure)),
            [
                "definition.widgets[0].query.measures[0].agg",
                "definition.widgets[0].query.measures[0].where",
            ]
        );

        let scores_sum = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "scores",
                "measures": [{"agg": "sum", "field": "value_num"}],
                "stages": [{"field": "name"}, {"field": "source"}]
            }),
        );
        assert_eq!(
            paths_of(one_widget(scores_sum)),
            ["definition.widgets[0].query.measures[0].field"]
        );

        let non_sankey_empty_stages_with_breakdown = chart(
            json!({"type": "bar_h"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"},
                "stages": []
            }),
        );
        assert_eq!(
            paths_of(one_widget(non_sankey_empty_stages_with_breakdown)),
            ["definition.widgets[0].query.stages"]
        );

        let non_sankey_with_stages = chart(
            json!({"type": "line"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": [{"field": "name"}, {"field": "status"}]
            }),
        );
        assert_eq!(
            paths_of(one_widget(non_sankey_with_stages)),
            ["definition.widgets[0].query.stages"]
        );
    }

    #[test]
    fn bins_and_stages_cannot_both_be_set() {
        let heatmap_with_both = chart(
            json!({"type": "heatmap"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns"},
                "stages": [{"field": "name"}, {"field": "status"}]
            }),
        );
        assert_eq!(
            errors_of(one_widget(heatmap_with_both)),
            [(
                "definition.widgets[0].query.stages".to_owned(),
                "stages cannot be combined with breakdown or bins".to_owned(),
            )]
        );

        let sankey_with_both = chart(
            json!({"type": "sankey"}),
            json!({
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns"},
                "stages": [{"field": "name"}, {"field": "status"}]
            }),
        );
        assert_eq!(
            errors_of(one_widget(sankey_with_both)),
            [
                (
                    "definition.widgets[0].query.stages".to_owned(),
                    "stages cannot be combined with breakdown or bins".to_owned(),
                ),
                (
                    "definition.widgets[0].query.bins".to_owned(),
                    "bins is only valid on heatmap charts".to_owned(),
                ),
            ]
        );
    }

    // Route tests.

    fn base(seeded: &Seeded) -> String {
        format!("/api/v1/projects/{}/dashboards", seeded.project.id)
    }

    async fn send(
        app: &TestApp,
        method: Method,
        path: &str,
        cookie: &str,
        body: Option<Value>,
    ) -> crate::test_support::TestResponse {
        let request = app.request(method, path).header("cookie", cookie);
        match body {
            Some(body) => request.json(&body).send().await,
            None => request.send().await,
        }
    }

    async fn create_named(app: &TestApp, seeded: &Seeded, name: &str) -> Dashboard {
        let response = send(
            app,
            Method::POST,
            &base(seeded),
            &seeded.cookie,
            Some(json!({"name": name, "definition": valid_definition()})),
        )
        .await;
        assert_eq!(response.status, StatusCode::CREATED);
        response.json()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn create_get_patch_delete_round_trip() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let created = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "  Support  ", "description": "Bot", "definition": valid_definition()})),
        )
        .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let created: Dashboard = created.json();
        assert_eq!(created.name, "Support");
        assert_eq!(created.version, 1);
        assert_eq!(created.created_by, Some(seeded.user_id));
        assert_eq!(created.definition.widgets.len(), 4);

        let item = format!("{}/{}", base(&seeded), created.id);
        let fetched: Dashboard = send(&app, Method::GET, &item, &seeded.cookie, None)
            .await
            .json();
        assert_eq!(fetched, created);

        let listed = send(&app, Method::GET, &base(&seeded), &seeded.cookie, None).await;
        assert_eq!(listed.status, StatusCode::OK);
        let page: Value = listed.json();
        assert_eq!(page["data"].as_array().map(Vec::len), Some(1));
        assert!(page["data"][0].get("definition").is_none());

        app.state.clock.advance(Duration::from_secs(1));
        let patched = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "Renamed"})),
        )
        .await;
        assert_eq!(patched.status, StatusCode::OK);
        let patched: Dashboard = patched.json();
        assert_eq!(patched.version, 2);
        assert_eq!(patched.name, "Renamed");
        assert_eq!(patched.description.as_deref(), Some("Bot"));
        assert_eq!(patched.definition, created.definition);
        assert_eq!(patched.updated_by, Some(seeded.user_id));
        assert_eq!(patched.created_at, created.created_at);
        assert!(patched.updated_at > created.updated_at);

        let deleted = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let gone = send(&app, Method::GET, &item, &seeded.cookie, None).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
        let missing = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 2, "name": "x"})),
        )
        .await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
        let again = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(again.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_version_is_409_with_the_stored_version() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let created = create_named(&app, &seeded, "Support").await;
        let item = format!("{}/{}", base(&seeded), created.id);
        let first = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "A"})),
        )
        .await;
        assert_eq!(first.status, StatusCode::OK);

        let stale = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "B"})),
        )
        .await;
        assert_eq!(stale.status, StatusCode::CONFLICT);
        let problem = stale.problem();
        assert_eq!(problem.code, ProblemCode::Conflict);
        assert_eq!(
            problem.detail.as_deref(),
            Some("the dashboard changed; current version is 2")
        );
        let unchanged: Dashboard = send(&app, Method::GET, &item, &seeded.cookie, None)
            .await
            .json();
        assert_eq!(unchanged.name, "A");
        assert_eq!(unchanged.version, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_pages_by_name_then_id() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let b = create_named(&app, &seeded, "b").await;
        create_named(&app, &seeded, "a").await;
        create_named(&app, &seeded, "c").await;

        let first = send(
            &app,
            Method::GET,
            &format!("{}?limit=2", base(&seeded)),
            &seeded.cookie,
            None,
        )
        .await;
        let first: Value = first.json();
        let names = |page: &Value| -> Vec<String> {
            page["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["name"].as_str().unwrap().to_owned())
                .collect()
        };
        assert_eq!(names(&first), ["a", "b"]);
        let cursor = first["next_cursor"].as_str().unwrap().to_owned();
        // The cursor is opaque: it is not the id.
        assert_ne!(cursor, b.id.to_string());

        let second: Value = send(
            &app,
            Method::GET,
            &format!("{}?limit=2&cursor={cursor}", base(&seeded)),
            &seeded.cookie,
            None,
        )
        .await
        .json();
        assert_eq!(names(&second), ["c"]);
        assert!(second["next_cursor"].is_null());

        // The cursor carries its position, so a dashboard deleted since still pages on.
        let item = format!("{}/{}", base(&seeded), b.id);
        let deleted = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let after_delete: Value = send(
            &app,
            Method::GET,
            &format!("{}?cursor={cursor}", base(&seeded)),
            &seeded.cookie,
            None,
        )
        .await
        .json();
        assert_eq!(names(&after_delete), ["c"]);

        let garbage = send(
            &app,
            Method::GET,
            &format!("{}?cursor=nope", base(&seeded)),
            &seeded.cookie,
            None,
        )
        .await;
        assert_eq!(garbage.status, StatusCode::BAD_REQUEST);
        assert_eq!(garbage.problem().errors[0].field, "cursor");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn malformed_cursors_are_400_on_cursor() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        create_named(&app, &seeded, "Support").await;
        let not_json = URL_SAFE_NO_PAD.encode(b"not json");
        let bad_uuid = URL_SAFE_NO_PAD.encode(br#"{"name":"x","id":"nope"}"#);
        let no_id = URL_SAFE_NO_PAD.encode(br#"{"name":"x"}"#);
        for cursor in ["!!!", not_json.as_str(), bad_uuid.as_str(), no_id.as_str()] {
            let response = send(
                &app,
                Method::GET,
                &format!("{}?cursor={cursor}", base(&seeded)),
                &seeded.cookie,
                None,
            )
            .await;
            assert_eq!(response.status, StatusCode::BAD_REQUEST, "{cursor}");
            let problem = response.problem();
            assert_eq!(problem.code, ProblemCode::BadRequest);
            assert_eq!(problem.errors[0].field, "cursor");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn patch_and_delete_of_a_missing_id_are_404() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let item = format!("{}/{}", base(&seeded), Uuid::now_v7());
        let patched = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "x"})),
        )
        .await;
        assert_eq!(patched.status, StatusCode::NOT_FOUND);
        let deleted = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(deleted.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_description_clears_and_an_omitted_one_is_kept() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let created = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "Support", "description": "Bot", "definition": {"widgets": []}})),
        )
        .await;
        let created: Dashboard = created.json();
        assert_eq!(created.description.as_deref(), Some("Bot"));
        let item = format!("{}/{}", base(&seeded), created.id);

        let kept: Dashboard = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "Renamed"})),
        )
        .await
        .json();
        assert_eq!(kept.description.as_deref(), Some("Bot"));

        let cleared = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 2, "description": ""})),
        )
        .await;
        assert_eq!(cleared.status, StatusCode::OK);
        let cleared: Dashboard = cleared.json();
        assert_eq!(cleared.description, None);
        assert_eq!(cleared.name, "Renamed");

        let blank_on_create: Dashboard = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "Blank", "description": "", "definition": {"widgets": []}})),
        )
        .await
        .json();
        assert_eq!(blank_on_create.description, None);

        // Blank after trimming is blank: stored as none on create and on PATCH.
        let spaces_on_create: Dashboard = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "Spaces", "description": "   ", "definition": {"widgets": []}})),
        )
        .await
        .json();
        assert_eq!(spaces_on_create.description, None);
        let spaces_on_patch: Dashboard = send(
            &app,
            Method::PATCH,
            &format!("{}/{}", base(&seeded), created.id),
            &seeded.cookie,
            Some(json!({"version": 3, "description": " \t "})),
        )
        .await
        .json();
        assert_eq!(spaces_on_patch.description, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bad_definitions_answer_every_error_with_its_path() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let mut bad = heading("bad id");
        bad["layout"] = json!({"x": 0, "y": 0, "w": 61, "h": 1});
        let response = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "  ", "definition": {"widgets": [bad]}})),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        let fields: Vec<String> = response
            .problem()
            .errors
            .into_iter()
            .map(|error| error.field)
            .collect();
        assert_eq!(
            fields,
            [
                "name",
                "definition.widgets[0].id",
                "definition.widgets[0].layout.w",
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_invalid_expression_names_its_path_and_position() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let filter = json!({"widgets": [
            heading("h"),
            chart(
                json!({"type": "line"}),
                json!({"source": "traces", "filter": "error_count >", "measures": [{"agg": "count"}]})
            ),
        ]});
        let response = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "Broken", "definition": filter})),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        let problem = response.problem();
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(
            problem.errors[0].field,
            "definition.widgets[1].query.filter"
        );
        assert!(problem.errors[0].position.is_some());

        let condition = json!({"widgets": [chart(
            json!({"type": "number"}),
            json!({"source": "traces", "measures": [{"agg": "rate", "where": "error_count >"}]})
        )]});
        let response = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "Broken", "definition": condition})),
        )
        .await;
        let problem = response.problem();
        assert_eq!(problem.code, ProblemCode::InvalidFilter);
        assert_eq!(
            problem.errors[0].field,
            "definition.widgets[0].query.measures[0].where"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_hundred_and_first_dashboard_is_refused() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let project = seeded.project.id;
        let user = seeded.user_id;
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    for index in 0..store::MAX_DASHBOARDS_PER_PROJECT {
                        store::insert(
                            conn,
                            NewDashboard {
                                project_id: project,
                                name: format!("d{index}"),
                                description: None,
                                definition: definition(json!({"widgets": []})),
                                user,
                            },
                            0,
                        )
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
        let refused = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "One more", "definition": {"widgets": []}})),
        )
        .await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("too many dashboards")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn roles_and_keys_decide_who_writes() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let viewer = app
            .add_member(&seeded, "viewer@example.com", OrgRole::Viewer)
            .await;
        let member = app
            .add_member(&seeded, "member@example.com", OrgRole::Member)
            .await;
        let created = create_named(&app, &seeded, "Support").await;
        let body = json!({"name": "x", "definition": {"widgets": []}});

        let read = send(&app, Method::GET, &base(&seeded), &viewer.cookie, None).await;
        assert_eq!(read.status, StatusCode::OK);
        let refused = send(
            &app,
            Method::POST,
            &base(&seeded),
            &viewer.cookie,
            Some(body.clone()),
        )
        .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let item = format!("{}/{}", base(&seeded), created.id);
        let refused = send(
            &app,
            Method::PATCH,
            &item,
            &viewer.cookie,
            Some(json!({"version": 1, "name": "x"})),
        )
        .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let refused = send(&app, Method::DELETE, &item, &viewer.cookie, None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);

        let allowed = send(
            &app,
            Method::POST,
            &base(&seeded),
            &member.cookie,
            Some(body.clone()),
        )
        .await;
        assert_eq!(allowed.status, StatusCode::CREATED);

        let read_key = app
            .request(Method::GET, &base(&seeded))
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .send()
            .await;
        assert_eq!(read_key.status, StatusCode::OK);
        let key_write = app
            .request(Method::POST, &base(&seeded))
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .json(&body)
            .send()
            .await;
        assert_eq!(key_write.status, StatusCode::FORBIDDEN);
        assert_eq!(key_write.header("x-test-access"), Some("denied-403"));

        let read_pat = app.personal_token(member.id, false).await;
        let read = app
            .request(Method::GET, &base(&seeded))
            .header("authorization", &format!("Bearer {read_pat}"))
            .send()
            .await;
        assert_eq!(read.status, StatusCode::OK);
        let pat_write = app
            .request(Method::POST, &base(&seeded))
            .header("authorization", &format!("Bearer {read_pat}"))
            .json(&body)
            .send()
            .await;
        assert_eq!(pat_write.status, StatusCode::FORBIDDEN);

        let write_pat = app.personal_token(member.id, true).await;
        let written = app
            .request(Method::POST, &base(&seeded))
            .header("authorization", &format!("Bearer {write_pat}"))
            .json(&body)
            .send()
            .await;
        assert_eq!(written.status, StatusCode::CREATED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn another_projects_dashboard_is_not_found() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _key) = app.add_project(&seeded, "other", None).await;
        let created = create_named(&app, &seeded, "Support").await;
        let path = format!("/api/v1/projects/{}/dashboards/{}", other.id, created.id);
        let response = send(&app, Method::GET, &path, &seeded.cookie, None).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboard_create_update_delete_are_recorded() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let created = create_named(&app, &seeded, "Support").await;
        let item = format!("{}/{}", base(&seeded), created.id);

        let patched = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "Renamed"})),
        )
        .await;
        assert_eq!(patched.status, StatusCode::OK);
        // A stale version is refused, and nothing is recorded for it.
        let stale = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "Again"})),
        )
        .await;
        assert_eq!(stale.status, StatusCode::CONFLICT);
        let deleted = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(deleted.status, StatusCode::NO_CONTENT);
        let again = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(again.status, StatusCode::NOT_FOUND);

        let id = created.id.to_string();
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT action, target_id FROM audit_events WHERE target_kind = 'dashboard' \
             ORDER BY seq",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        let expected: Vec<(String, Option<String>)> = [
            "dashboard.created",
            "dashboard.updated",
            "dashboard.deleted",
        ]
        .into_iter()
        .map(|action| (action.to_owned(), Some(id.clone())))
        .collect();
        assert_eq!(rows, expected);
    }

    async fn dashboard_count(app: &TestApp, project: ProjectId) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM dashboards WHERE project_id = ?")
            .bind(project.to_string())
            .fetch_one(app.state.meta.reader())
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_project_deletes_its_dashboards() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _key) = app.add_project(&seeded, "other", None).await;
        let project = other.id;
        let user = seeded.user_id;
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    store::insert(
                        conn,
                        NewDashboard {
                            project_id: project,
                            name: "kept until the project goes".to_owned(),
                            description: None,
                            definition: definition(json!({"widgets": []})),
                            user,
                        },
                        0,
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        assert_eq!(dashboard_count(&app, project).await, 1);
        app.state
            .meta
            .write(move |conn| Box::pin(async move { delete_project(conn, project).await }))
            .await
            .unwrap();
        assert_eq!(dashboard_count(&app, project).await, 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stored_dashboard_is_read_back_unchanged() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let created = create_named(&app, &seeded, "Support").await;
        let project = seeded.project.id;
        let row = store::get(app.state.meta.reader(), project, created.id)
            .await
            .unwrap()
            .expect("the dashboard is stored");
        assert_eq!(row.definition, created.definition);
        assert_eq!(row.info.version, 1);
    }

    // Spec 05 § Dashboard queries. The example dataset has five traces in the window below.
    const FROM: &str = "2026-01-01T10:00:00Z";
    const TO: &str = "2026-01-01T11:00:00Z";
    const TEN_MINUTES: i64 = 600_000_000_000;
    const DAY: i64 = 86_400_000_000_000;

    /// A series over the example window: count and error rate, split by `name`.
    fn series_body() -> Value {
        json!({
            "from": FROM, "to": TO, "bucket": "10m", "shape": "series",
            "query": {
                "source": "traces",
                "measures": [
                    {"agg": "count"},
                    {"agg": "rate", "where": "error_count > 0"}
                ],
                "breakdown": {"field": "name", "limit": 3}
            }
        })
    }

    /// A total over the example window with the previous range.
    fn total_body() -> Value {
        json!({
            "from": FROM, "to": TO, "shape": "total", "compare": true,
            "query": {"source": "traces", "measures": [{"agg": "count"}]}
        })
    }

    /// A loaded example project.
    async fn loaded() -> (TestApp, Seeded) {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        app.load_example_dataset(seeded.project.id).await;
        (app, seeded)
    }

    fn query_path(project: ProjectId) -> String {
        format!("/api/v1/projects/{project}/dashboards/query")
    }

    /// POSTs `body` to the widget query of `seeded`'s project as `cookie`.
    async fn post_query(app: &TestApp, seeded: &Seeded, body: &Value) -> (StatusCode, Value) {
        let response = send(
            app,
            Method::POST,
            &query_path(seeded.project.id),
            &seeded.cookie,
            Some(body.clone()),
        )
        .await;
        (response.status, response.json())
    }

    /// Asserts a `400` with `code` and an error on `field`.
    fn assert_refused_at(status: StatusCode, body: &Value, code: &str, field: &str) {
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], code, "{body}");
        let errors = body["errors"].as_array().expect("field errors");
        assert!(
            errors.iter().any(|error| error["field"] == field),
            "{field} in {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_series_has_points_and_rows() {
        let (app, seeded) = loaded().await;
        let (status, body) = post_query(&app, &seeded, &series_body()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["shape"], "series");
        assert_eq!(body["bucket_ns"], TEN_MINUTES);
        let series = body["series"].as_array().expect("series");
        assert!(!series.is_empty(), "{body}");
        for item in series {
            assert!(item["measure"].is_u64(), "{item}");
            assert!(item["other"].is_boolean(), "{item}");
            let points = item["points"].as_array().expect("points");
            for point in points {
                assert!(point["time"].is_string(), "{point}");
                assert!(point["rows"].is_u64(), "{point}");
            }
        }
        assert!(
            series.iter().any(|item| item["group"].is_string()),
            "the breakdown names its groups: {body}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_total_has_values_and_previous() {
        let (app, seeded) = loaded().await;
        let (status, body) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["shape"], "total");
        let rows = body["rows"].as_array().expect("rows");
        assert_eq!(rows.len(), 1, "{body}");
        assert_eq!(rows[0]["values"], json!([5.0]), "{body}");
        assert_eq!(rows[0]["other"], false);
        assert!(rows[0]["previous"].is_array(), "{body}");
        assert!(rows[0].get("group").is_none(), "{body}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_without_compare_has_no_previous() {
        let (app, seeded) = loaded().await;
        let mut body = total_body();
        body["compare"] = json!(false);
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(answer["rows"][0].get("previous").is_none(), "{answer}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_sankey_round_trip_and_shape_cross_validation() {
        let (app, seeded) = loaded().await;
        let body = json!({
            "from": FROM,
            "to": TO,
            "shape": "sankey",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count", "label": "Traces"}],
                "stages": [
                    {"field": "name", "limit": 5},
                    {"field": "status", "limit": 5}
                ]
            }
        });
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["shape"], "sankey");
        let stages = answer["stages"].as_array().expect("stages");
        assert_eq!(stages.len(), 2, "{answer}");
        assert_eq!(stages[0]["field"], "name");
        assert_eq!(stages[1]["field"], "status");
        let links = answer["links"].as_array().expect("links");
        assert!(!links.is_empty(), "{answer}");
        let left_sum: f64 = stages[0]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["total"].as_f64().unwrap())
            .sum();
        let right_sum: f64 = stages[1]["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["total"].as_f64().unwrap())
            .sum();
        let link_sum: f64 = links.iter().map(|l| l["value"].as_f64().unwrap()).sum();
        assert_eq!(left_sum, right_sum, "{answer}");
        assert_eq!(left_sum, link_sum, "{answer}");

        // Missing or empty stages on sankey is rejected before the cache.
        let empty_sankey = json!({
            "from": FROM,
            "to": TO,
            "shape": "sankey",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": []
            }
        });
        assert!(computed(&app, key_of(&app, &seeded, &empty_sankey)).await);
        let (status, err) = post_query(&app, &seeded, &empty_sankey).await;
        assert_refused_at(status, &err, "bad_request", "query.stages");
        assert!(
            !computed(&app, key_of(&app, &seeded, &empty_sankey)).await,
            "refused shape check ran before cache"
        );

        // Non-additive measure on sankey is rejected at query.measures[0].agg.
        let bad_agg = json!({
            "from": FROM,
            "to": TO,
            "shape": "sankey",
            "query": {
                "source": "traces",
                "measures": [{"agg": "avg", "field": "duration_ns"}],
                "stages": [{"field": "name"}, {"field": "status"}]
            }
        });
        let (status, err) = post_query(&app, &seeded, &bad_agg).await;
        assert_refused_at(status, &err, "bad_request", "query.measures[0].agg");

        // Total shape with empty stages (even paired with breakdown) is rejected at query.stages before cache.
        let total_with_empty_stages = json!({
            "from": FROM,
            "to": TO,
            "shape": "total",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"},
                "stages": []
            }
        });
        assert!(computed(&app, key_of(&app, &seeded, &total_with_empty_stages)).await);
        let (status, err) = post_query(&app, &seeded, &total_with_empty_stages).await;
        assert_refused_at(status, &err, "bad_request", "query.stages");
        assert!(
            !computed(&app, key_of(&app, &seeded, &total_with_empty_stages)).await,
            "total with empty stages refused before cache"
        );

        // Series shape with stages is rejected at query.stages.
        let series_with_stages = json!({
            "from": FROM,
            "to": TO,
            "shape": "series",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}],
                "stages": [{"field": "name"}, {"field": "status"}]
            }
        });
        let (status, err) = post_query(&app, &seeded, &series_with_stages).await;
        assert_refused_at(status, &err, "bad_request", "query.stages");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_refuses_bad_fields_at_their_paths() {
        let (app, seeded) = loaded().await;

        let mut body = series_body();
        body["query"]["measures"] = json!([{"agg": "count"}, {"agg": "sum", "field": "name"}]);
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "bad_request", "query.measures[1].field");

        let mut body = series_body();
        body["query"]["measures"] = json!([{"agg": "rate", "where": "error_count >"}]);
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "invalid_filter", "query.measures[0].where");
        assert!(
            answer["errors"][0]["position"].is_object(),
            "a DSL error has a position: {answer}"
        );

        let mut body = series_body();
        body["query"]["filter"] = json!("nope =");
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "invalid_filter", "query.filter");

        let mut body = series_body();
        body["filter"] = json!("nope =");
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "invalid_filter", "filter");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_refuses_a_bad_range_and_a_fine_bucket() {
        let (app, seeded) = loaded().await;
        let mut body = total_body();
        body["from"] = json!("not a time");
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "bad_request", "from");

        let mut body = total_body();
        body["from"] = json!(TO);
        body["to"] = json!(FROM);
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "bad_request", "from");

        // Two days of one-minute buckets is 2,880 buckets, past the 2,000 limit.
        let mut body = series_body();
        body["from"] = json!("2026-01-01T00:00:00Z");
        body["to"] = json!("2026-01-03T00:00:00Z");
        body["bucket"] = json!("1m");
        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["code"], "bad_request", "{answer}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_is_open_to_read_credentials_only() {
        let (app, seeded) = loaded().await;
        let viewer = app
            .add_member(&seeded, "viewer@example.com", OrgRole::Viewer)
            .await;
        let token = app.personal_token(viewer.id, false).await;
        let path = query_path(seeded.project.id);
        let body = total_body();

        let response = send(
            &app,
            Method::POST,
            &path,
            &viewer.cookie,
            Some(body.clone()),
        )
        .await;
        assert_eq!(response.status, StatusCode::OK, "viewer session");

        let response = app
            .request(Method::POST, &path)
            .header("authorization", &format!("Bearer {token}"))
            .json(&body)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::OK, "read-only PAT");

        let response = app
            .request(Method::POST, &path)
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .json(&body)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::OK, "read key");

        let response = app
            .request(Method::POST, &path)
            .header("authorization", &format!("Bearer {}", seeded.ingest_key))
            .json(&body)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "ingest key");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_refuses_another_projects_key_like_other_reads() {
        let (app, seeded) = loaded().await;
        let (other, _key) = app.add_project(&seeded, "other", None).await;
        let response = app
            .request(Method::POST, &query_path(other.id))
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .json(&total_body())
            .send()
            .await;
        let read = app
            .request(
                Method::GET,
                &format!("/api/v1/projects/{}/dashboards", other.id),
            )
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .send()
            .await;
        assert_eq!(response.status, read.status);
        assert_ne!(response.status, StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_answers_are_cached_for_ten_seconds() {
        let (app, seeded) = loaded().await;
        let (_, first) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(first["rows"][0]["values"], json!([5.0]));

        let trace = TraceId::from_str("a1000000000000000000000000000009").unwrap();
        app.commit_trace_at(
            &seeded.project,
            trace,
            9,
            1_767_261_600_000_000_000 + 40 * 60_000_000_000,
        )
        .await;
        let (_, cached) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(cached["rows"][0]["values"], json!([5.0]), "still cached");

        app.state.clock.advance(Duration::from_secs(11));
        let (_, fresh) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(fresh["rows"][0]["values"], json!([6.0]), "expired");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clearing_a_project_drops_its_widget_answers() {
        let (app, seeded) = loaded().await;
        let (_, first) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(first["rows"][0]["values"], json!([5.0]));

        let trace = TraceId::from_str("a1000000000000000000000000000008").unwrap();
        app.commit_trace_at(
            &seeded.project,
            trace,
            8,
            1_767_261_600_000_000_000 + 40 * 60_000_000_000,
        )
        .await;
        app.state.clear_answers(seeded.project.id);
        let (_, fresh) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(fresh["rows"][0]["values"], json!([6.0]));
    }

    /// D-P-21: the widget answer is keyed by the org's window, so a limit set within the TTL is
    /// applied at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_is_keyed_by_the_data_window() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let now = app.state.clock.now_ns();
        let old = TraceId::from_str("a9000000000000000000000000000001").unwrap();
        let fresh = TraceId::from_str("a9000000000000000000000000000002").unwrap();
        app.commit_trace_at(&seeded.project, old, 1, now - 40 * DAY)
            .await;
        app.commit_trace_at(&seeded.project, fresh, 2, now - DAY)
            .await;
        let mut body = total_body();
        body["from"] = json!("2025-11-01T00:00:00Z");
        body["to"] = json!("2026-01-02T00:00:00Z");

        let (status, first) = post_query(&app, &seeded, &body).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["rows"][0]["values"], json!([2.0]));

        set_limits(
            &app,
            seeded.org_id,
            "2026-01-01T00:00:00Z",
            &json!({"data_access_days": 30}),
        );
        let (_, limited) = post_query(&app, &seeded, &body).await;
        assert_eq!(limited["rows"][0]["values"], json!([1.0]));
    }

    /// The key the endpoint gives `body`, built as the endpoint builds it.
    fn key_of(app: &TestApp, seeded: &Seeded, body: &Value) -> WidgetKey {
        let request: WidgetQueryRequest =
            serde_json::from_value(body.clone()).expect("a request body");
        let (from, to) = query_range(&request).expect("a valid range");
        let days = crate::entitlements::of(&app.state, seeded.org_id)
            .limits
            .data_access_days;
        WidgetKey::new(seeded.project.id, days, from, to, &request).expect("the key serializes")
    }

    /// Asks the widget cache for `key`. The computation counts its runs and answers an empty
    /// total. True when the key was not cached, so the computation ran.
    async fn computed(app: &TestApp, key: WidgetKey) -> bool {
        let ran = AtomicBool::new(false);
        let clock = &app.state.clock;
        let answer = app
            .state
            .widget_cache
            .get_or_compute(
                key,
                || clock.now_ns(),
                || async {
                    ran.store(true, Ordering::SeqCst);
                    Ok(WidgetQueryResponse::Total(WidgetTotalResponse {
                        rows: Vec::new(),
                    }))
                },
            )
            .await;
        assert!(answer.is_ok(), "the probe answers");
        ran.load(Ordering::SeqCst)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_body_over_64_kib_is_too_large() {
        let (app, seeded) = loaded().await;
        let mut body = total_body();
        body["filter"] = json!("x".repeat(70 * 1024));
        let response = send(
            &app,
            Method::POST,
            &query_path(seeded.project.id),
            &seeded.cookie,
            Some(body),
        )
        .await;
        assert_eq!(response.status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// The shape is checked before the cache: a cached answer under the refused body's key is
    /// not served, and the refusal does not touch the cache.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_shape_is_checked_before_the_cache() {
        let (app, seeded) = loaded().await;
        let mut body = series_body();
        body["query"]["measures"] = json!([{"agg": "sum", "field": "name"}]);
        assert!(computed(&app, key_of(&app, &seeded, &body)).await);

        let (status, answer) = post_query(&app, &seeded, &body).await;
        assert_refused_at(status, &answer, "bad_request", "query.measures[0].field");
        assert!(
            !computed(&app, key_of(&app, &seeded, &body)).await,
            "the seeded entry is still cached"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dashboards_query_heatmap_round_trip_and_shape_cross_validation() {
        let (app, seeded) = loaded().await;
        let valid_heatmap = json!({
            "from": FROM,
            "to": TO,
            "bucket": "10m",
            "shape": "heatmap",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count", "label": "Traces"}],
                "bins": {"field": "duration_ns", "count": 8, "scale": "log"}
            }
        });
        let (status, body) = post_query(&app, &seeded, &valid_heatmap).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["shape"], "heatmap");
        assert_eq!(body["bucket_ns"], TEN_MINUTES);
        assert_eq!(body["y_field"], "duration_ns");
        assert!(body["overflow"].is_boolean(), "{body}");
        let edges = body["y_edges"].as_array().expect("y_edges");
        assert!(edges.len() >= 2, "{body}");
        for pair in edges.windows(2) {
            assert!(
                pair[0].as_f64().unwrap() < pair[1].as_f64().unwrap(),
                "y_edges must be strictly ascending: {edges:?}"
            );
        }
        let cells = body["cells"].as_array().expect("cells");
        assert!(!cells.is_empty(), "{body}");
        let num_bins = edges.len() - 1;
        for cell in cells {
            assert!(cell["time"].is_string(), "{cell}");
            let bin = cell["bin"].as_u64().unwrap() as usize;
            assert!(bin < num_bins, "{cell}");
            assert!(cell["count"].as_u64().unwrap() > 0, "{cell}");
        }

        // Cross-validation errors: heatmap missing bins.
        let missing_bins = json!({
            "from": FROM,
            "to": TO,
            "bucket": "10m",
            "shape": "heatmap",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}]
            }
        });
        let (status, answer) = post_query(&app, &seeded, &missing_bins).await;
        assert_refused_at(status, &answer, "bad_request", "query.bins");

        // Heatmap with breakdown is refused.
        let with_breakdown = json!({
            "from": FROM,
            "to": TO,
            "bucket": "10m",
            "shape": "heatmap",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}],
                "breakdown": {"field": "name"},
                "bins": {"field": "duration_ns"}
            }
        });
        let (status, answer) = post_query(&app, &seeded, &with_breakdown).await;
        assert_refused_at(status, &answer, "bad_request", "query.breakdown");

        // Heatmap with non-count agg and where is refused.
        let non_count = json!({
            "from": FROM,
            "to": TO,
            "bucket": "10m",
            "shape": "heatmap",
            "query": {
                "source": "traces",
                "measures": [{"agg": "avg", "field": "duration_ns", "where": "status = 'error'"}],
                "bins": {"field": "duration_ns"}
            }
        });
        let (status, answer) = post_query(&app, &seeded, &non_count).await;
        assert_refused_at(status, &answer, "bad_request", "query.measures[0].agg");
        assert_refused_at(status, &answer, "bad_request", "query.measures[0].where");

        // Series shape with bins is checked BEFORE the cache.
        let series_with_bins = json!({
            "from": FROM,
            "to": TO,
            "bucket": "10m",
            "shape": "series",
            "query": {
                "source": "traces",
                "measures": [{"agg": "count"}],
                "bins": {"field": "duration_ns"}
            }
        });
        assert!(computed(&app, key_of(&app, &seeded, &series_with_bins)).await);
        let (status, answer) = post_query(&app, &seeded, &series_with_bins).await;
        assert_refused_at(status, &answer, "bad_request", "query.bins");
        assert!(
            !computed(&app, key_of(&app, &seeded, &series_with_bins)).await,
            "the pre-seeded cache entry was not evicted or bypassed"
        );
    }

    /// Equal instants share one answer, whatever the text of `from` and `to`.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_range_is_keyed_by_its_instants() {
        let (app, seeded) = loaded().await;
        let (status, answer) = post_query(&app, &seeded, &total_body()).await;
        assert_eq!(status, StatusCode::OK, "{answer}");

        let mut same = total_body();
        same["from"] = json!("2026-01-01T10:00:00.000+00:00");
        same["to"] = json!("2026-01-01T11:00:00.000+00:00");
        assert!(
            !computed(&app, key_of(&app, &seeded, &same)).await,
            "the same instants are one computation"
        );
    }

    /// Bodies that differ only in an answer-changing field each compute under their own key.
    #[tokio::test(flavor = "multi_thread")]
    async fn bodies_differing_in_an_answer_field_have_different_keys() {
        let (app, seeded) = loaded().await;
        let base = total_body();
        let mut with_eval = total_body();
        with_eval["include_eval"] = json!(true);
        let mut with_experiments = total_body();
        with_experiments["include_experiments"] = json!(true);
        let mut filtered = total_body();
        filtered["filter"] = json!("name = 'x'");
        let mut grouped = total_body();
        grouped["group_by"] = json!("model");

        for body in [base.clone(), with_eval, with_experiments, filtered, grouped] {
            assert!(
                computed(&app, key_of(&app, &seeded, &body)).await,
                "a new key: {body}"
            );
        }
        assert!(
            !computed(&app, key_of(&app, &seeded, &base)).await,
            "the base body is still cached"
        );
    }

    /// A key of `project` that differs only in its start, `from`.
    fn key_at(project: ProjectId, from: i64) -> WidgetKey {
        WidgetKey {
            project,
            data_access_days: None,
            from,
            to: from + 1,
            body: String::new(),
        }
    }

    fn empty_response() -> WidgetQueryResponse {
        WidgetQueryResponse::Total(WidgetTotalResponse { rows: Vec::new() })
    }

    fn cached_keys(cache: &WidgetCache) -> Vec<WidgetKey> {
        let entries = cache.entries.lock().unwrap();
        let mut keys: Vec<WidgetKey> = entries.keys().cloned().collect();
        keys.sort_by_key(|key| (key.project, key.from));
        keys
    }

    #[tokio::test]
    async fn clear_project_drops_only_that_project() {
        let cache = WidgetCache::default();
        let (p, q) = (ProjectId::new_v7(), ProjectId::new_v7());
        for key in [key_at(p, 0), key_at(q, 0)] {
            cache
                .get_or_compute(key, || 0, || async { Ok(empty_response()) })
                .await
                .unwrap();
        }

        cache.clear_project(p);
        assert_eq!(cached_keys(&cache), vec![key_at(q, 0)]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_identical_misses_run_the_query_once() {
        let cache = Arc::new(WidgetCache::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let key = key_at(ProjectId::new_v7(), 0);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (cache, runs, key) = (Arc::clone(&cache), Arc::clone(&runs), key.clone());
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_compute(
                        key,
                        || 0,
                        || async {
                            runs.fetch_add(1, Ordering::SeqCst);
                            // Long enough that the other requests arrive while this one runs.
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            Ok(empty_response())
                        },
                    )
                    .await
            }));
        }
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_waiters_share_one_failure_and_a_later_request_retries() {
        let cache = Arc::new(WidgetCache::default());
        let runs = Arc::new(AtomicUsize::new(0));
        let key = key_at(ProjectId::new_v7(), 0);
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let (cache, runs, key) = (Arc::clone(&cache), Arc::clone(&runs), key.clone());
            tasks.push(tokio::spawn(async move {
                cache
                    .get_or_compute(
                        key,
                        || 0,
                        || async {
                            runs.fetch_add(1, Ordering::SeqCst);
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            Err(ApiError::Query(storage::RunError::Timeout))
                        },
                    )
                    .await
            }));
        }
        for task in tasks {
            let error = task.await.unwrap().expect_err("the query failed");
            assert!(
                matches!(error.as_ref(), ApiError::Query(storage::RunError::Timeout)),
                "{error:?}"
            );
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1, "the waiters share one run");

        // The failed slot was removed: the next request runs the query again and is cached.
        let answered = cache
            .get_or_compute(
                key.clone(),
                || 0,
                || async {
                    runs.fetch_add(1, Ordering::SeqCst);
                    Ok(empty_response())
                },
            )
            .await;
        assert!(answered.is_ok());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
        assert_eq!(cached_keys(&cache), vec![key]);
    }

    #[tokio::test]
    async fn expiry_is_stamped_when_the_computation_finishes() {
        const SECOND: i64 = 1_000_000_000;
        let cache = WidgetCache::default();
        let key = key_at(ProjectId::new_v7(), 0);
        let clock = Arc::new(AtomicI64::new(0));
        let now = {
            let clock = Arc::clone(&clock);
            move || clock.load(Ordering::SeqCst)
        };
        let runs = AtomicUsize::new(0);
        // The query runs from 0 to 20 s, so its answer lives until 30 s, not until TTL_NS.
        cache
            .get_or_compute(key.clone(), &now, || async {
                runs.fetch_add(1, Ordering::SeqCst);
                clock.store(20 * SECOND, Ordering::SeqCst);
                Ok(empty_response())
            })
            .await
            .unwrap();
        clock.store(25 * SECOND, Ordering::SeqCst);
        cache
            .get_or_compute(key.clone(), &now, || async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(empty_response())
            })
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 1, "still fresh at 25 s");
        clock.store(31 * SECOND, Ordering::SeqCst);
        cache
            .get_or_compute(key, &now, || async {
                runs.fetch_add(1, Ordering::SeqCst);
                Ok(empty_response())
            })
            .await
            .unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 2, "expired at 31 s");
    }

    #[tokio::test]
    async fn a_full_cache_evicts_the_oldest_answers() {
        let cache = WidgetCache::default();
        let project = ProjectId::new_v7();
        for from in 0..MAX_ENTRIES as i64 {
            cache
                .get_or_compute(
                    key_at(project, from),
                    || from,
                    || async { Ok(empty_response()) },
                )
                .await
                .unwrap();
        }
        let newest = key_at(project, MAX_ENTRIES as i64);
        cache
            .get_or_compute(
                newest.clone(),
                || MAX_ENTRIES as i64,
                || async { Ok(empty_response()) },
            )
            .await
            .unwrap();

        let keys = cached_keys(&cache);
        assert_eq!(keys.len(), MAX_ENTRIES);
        assert!(!keys.contains(&key_at(project, 0)), "the oldest stayed");
        assert!(keys.contains(&key_at(project, 1)), "a newer answer went");
        assert!(keys.contains(&newest));
    }

    #[tokio::test]
    async fn a_full_cache_drops_expired_answers_before_live_ones() {
        let cache = WidgetCache::default();
        let project = ProjectId::new_v7();
        for from in 0..MAX_ENTRIES as i64 {
            cache
                .get_or_compute(
                    key_at(project, from),
                    || 0,
                    || async { Ok(empty_response()) },
                )
                .await
                .unwrap();
        }
        // Every answer above expires at TTL_NS, so none of them is live now.
        cache
            .get_or_compute(
                key_at(project, -1),
                || TTL_NS,
                || async { Ok(empty_response()) },
            )
            .await
            .unwrap();
        assert_eq!(cached_keys(&cache), vec![key_at(project, -1)]);
    }

    // The project's Overview (D-C-18). Stored by the first save; the custom routes never see it.

    fn overview_path(seeded: &Seeded) -> String {
        format!("/api/v1/projects/{}/dashboards/overview", seeded.project.id)
    }

    async fn save_overview_as(
        app: &TestApp,
        path: &str,
        cookie: &str,
        version: Option<i64>,
    ) -> crate::test_support::TestResponse {
        let mut body = json!({"definition": valid_definition()});
        if let Some(version) = version {
            body["version"] = json!(version);
        }
        send(app, Method::PUT, path, cookie, Some(body)).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overview_is_absent_until_saved() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let response = send(
            &app,
            Method::GET,
            &overview_path(&seeded),
            &seeded.cookie,
            None,
        )
        .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn first_save_creates_the_overview_at_version_1() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        let created = save_overview_as(&app, &path, &seeded.cookie, None).await;
        assert_eq!(created.status, StatusCode::CREATED, "{:?}", created.body);
        let created: Dashboard = created.json();
        assert_eq!(created.name, "Overview");
        assert_eq!(created.version, 1);
        assert_eq!(created.definition.widgets.len(), 4);
        let read: Dashboard = send(&app, Method::GET, &path, &seeded.cookie, None)
            .await
            .json();
        assert_eq!(read.id, created.id);
        assert_eq!(read.version, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_with_the_read_version_updates_the_overview() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        save_overview_as(&app, &path, &seeded.cookie, None).await;
        let updated = save_overview_as(&app, &path, &seeded.cookie, Some(1)).await;
        assert_eq!(updated.status, StatusCode::OK, "{:?}", updated.body);
        let updated: Dashboard = updated.json();
        assert_eq!(updated.version, 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_with_a_stale_version_is_409() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        save_overview_as(&app, &path, &seeded.cookie, None).await;
        save_overview_as(&app, &path, &seeded.cookie, Some(1)).await;
        let stale = save_overview_as(&app, &path, &seeded.cookie, Some(1)).await;
        assert_eq!(stale.status, StatusCode::CONFLICT);
        assert_eq!(
            stale.problem().detail.as_deref(),
            Some("the dashboard changed; current version is 2")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_with_a_version_when_none_is_stored_is_409_with_0() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let refused =
            save_overview_as(&app, &overview_path(&seeded), &seeded.cookie, Some(1)).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("the dashboard changed; current version is 0")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_without_a_version_when_one_is_stored_is_409() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        save_overview_as(&app, &path, &seeded.cookie, None).await;
        let refused = save_overview_as(&app, &path, &seeded.cookie, None).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("the dashboard changed; current version is 1")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_invalid_overview_definition_is_400_with_paths() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let mut widget = heading("heading-traffic");
        widget["layout"]["x"] = json!(60);
        let response = send(
            &app,
            Method::PUT,
            &overview_path(&seeded),
            &seeded.cookie,
            Some(json!({"definition": {"widgets": [widget]}})),
        )
        .await;
        assert_eq!(response.status, StatusCode::BAD_REQUEST);
        let problem = response.problem();
        assert!(
            problem
                .errors
                .iter()
                .any(|error| error.field == "definition.widgets[0].layout.x"),
            "{problem:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reset_deletes_the_overview_and_is_idempotent() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        save_overview_as(&app, &path, &seeded.cookie, None).await;
        for _ in 0..2 {
            let reset = send(&app, Method::DELETE, &path, &seeded.cookie, None).await;
            assert_eq!(reset.status, StatusCode::NO_CONTENT);
        }
        let gone = send(&app, Method::GET, &path, &seeded.cookie, None).await;
        assert_eq!(gone.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_overview_is_not_in_the_list_nor_counted() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let project = seeded.project.id;
        let user = seeded.user_id;
        let overview = save_overview_as(&app, &overview_path(&seeded), &seeded.cookie, None)
            .await
            .json::<Dashboard>();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    for index in 0..store::MAX_DASHBOARDS_PER_PROJECT {
                        store::insert(
                            conn,
                            NewDashboard {
                                project_id: project,
                                name: format!("d{index}"),
                                description: None,
                                definition: definition(json!({"widgets": []})),
                                user,
                            },
                            0,
                        )
                        .await?;
                    }
                    Ok(())
                })
            })
            .await
            .unwrap();
        let refused = send(
            &app,
            Method::POST,
            &base(&seeded),
            &seeded.cookie,
            Some(json!({"name": "One more", "definition": {"widgets": []}})),
        )
        .await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        let page = store::list(app.state.meta.reader(), project, 1000, None)
            .await
            .unwrap();
        assert_eq!(page.rows.len(), 100);
        assert!(page.rows.iter().all(|row| row.id != overview.id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_overview_id_is_404_on_the_custom_routes() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let overview = save_overview_as(&app, &overview_path(&seeded), &seeded.cookie, None)
            .await
            .json::<Dashboard>();
        let item = format!("{}/{}", base(&seeded), overview.id);
        let read = send(&app, Method::GET, &item, &seeded.cookie, None).await;
        assert_eq!(read.status, StatusCode::NOT_FOUND);
        let patched = send(
            &app,
            Method::PATCH,
            &item,
            &seeded.cookie,
            Some(json!({"version": 1, "name": "x"})),
        )
        .await;
        assert_eq!(patched.status, StatusCode::NOT_FOUND);
        let deleted = send(&app, Method::DELETE, &item, &seeded.cookie, None).await;
        assert_eq!(deleted.status, StatusCode::NOT_FOUND);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overview_static_segment_wins_over_id() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        save_overview_as(&app, &overview_path(&seeded), &seeded.cookie, None).await;
        let read = send(
            &app,
            Method::GET,
            &overview_path(&seeded),
            &seeded.cookie,
            None,
        )
        .await;
        assert_eq!(read.status, StatusCode::OK);
        let read: Dashboard = read.json();
        assert_eq!(read.name, "Overview");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn overview_access_follows_the_roles_and_keys() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let path = overview_path(&seeded);
        let viewer = app
            .add_member(&seeded, "viewer@example.com", OrgRole::Viewer)
            .await;
        let member = app
            .add_member(&seeded, "member@example.com", OrgRole::Member)
            .await;
        save_overview_as(&app, &path, &seeded.cookie, None).await;

        let read = send(&app, Method::GET, &path, &viewer.cookie, None).await;
        assert_eq!(read.status, StatusCode::OK);
        let refused = save_overview_as(&app, &path, &viewer.cookie, Some(1)).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        let refused = send(&app, Method::DELETE, &path, &viewer.cookie, None).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);

        let read_key = app
            .request(Method::GET, &path)
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .send()
            .await;
        assert_eq!(read_key.status, StatusCode::OK);
        let key_write = app
            .request(Method::PUT, &path)
            .header("authorization", &format!("Bearer {}", seeded.read_key))
            .json(&json!({"version": 1, "definition": {"widgets": []}}))
            .send()
            .await;
        assert_eq!(key_write.status, StatusCode::FORBIDDEN);

        let allowed = save_overview_as(&app, &path, &member.cookie, Some(1)).await;
        assert_eq!(allowed.status, StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn project_deletion_removes_its_overview() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;
        let (other, _key) = app.add_project(&seeded, "other", None).await;
        let project = other.id;
        let path = format!("/api/v1/projects/{project}/dashboards/overview");
        let saved = send(
            &app,
            Method::PUT,
            &path,
            &seeded.cookie,
            Some(json!({"definition": valid_definition()})),
        )
        .await;
        assert_eq!(saved.status, StatusCode::CREATED);
        app.state
            .meta
            .write(move |conn| Box::pin(async move { delete_project(conn, project).await }))
            .await
            .unwrap();
        let stored: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM dashboards WHERE project_id = ? AND kind = 'overview'",
        )
        .bind(project.to_string())
        .fetch_one(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(stored, 0);
    }
}
