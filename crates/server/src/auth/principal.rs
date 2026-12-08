//! The caller of one request (D140).
//!
//! A bearer token wins over a cookie. When both are present the cookie is
//! ignored and the session is not refreshed. A personal access token loads the
//! user on every request, so a disabled account fails at once (D149).
#![cfg_attr(not(test), allow(dead_code))]

use std::fmt;

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use cetra_core::ids::ProjectId;
use uuid::Uuid;

use crate::api::common::ProblemCode;
use crate::auth::cache::KeyCache;
use crate::auth::roles::{KeyScope, KeyScopes};
use crate::auth::secret::{self, KeyKind};
use crate::auth::session::{
    cell_hint_cookie, has_cell_hint, resolve_cookie_header, sets_cell_hint,
};
use crate::ee::scim::store as scim_store;
use crate::http::AppState;
use crate::http::error::ApiError;
use crate::meta::api_keys::{self, LoadedApiKey};
use crate::meta::personal_tokens::{self, TokenRow};
use crate::meta::users;

/// A signed-in user. `Debug` omits the email.
#[derive(Clone)]
pub(crate) struct AuthUser {
    /// `users.id`.
    pub(crate) id: Uuid,
    /// Instance admin.
    pub(crate) is_instance_admin: bool,
    /// Held for handlers that check the password. Never logged.
    pub(crate) email: String,
}

impl fmt::Debug for AuthUser {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AuthUser")
            .field("id", &self.id)
            .field("is_instance_admin", &self.is_instance_admin)
            .finish_non_exhaustive()
    }
}

/// Who is calling. The request extensions hold `Option<Principal>`.
#[derive(Clone)]
pub(crate) enum Principal {
    /// A web session.
    Session {
        /// The user.
        user: AuthUser,
        /// SHA-256 hex of the cookie. Not the cookie value.
        session_hash: String,
        /// The org whose provider started this session, D-P-59.
        sso_org: Option<cetra_core::ids::OrgId>,
    },
    /// A project API key. `Debug` omits the hash.
    ApiKey {
        /// `api_keys.id`.
        key_id: Uuid,
        /// The key's project.
        project_id: ProjectId,
        /// `secret` or `public`.
        kind: KeyKind,
        /// Scopes stored on the key.
        scopes: KeyScopes,
    },
    /// A personal access token. `Debug` omits the email. `write` is the `write` scope.
    Pat {
        /// The token's user, loaded for this request.
        user: AuthUser,
        /// `personal_tokens.id`.
        token_id: Uuid,
        /// The token has the `write` scope.
        write: bool,
    },
    /// The cloud control plane, by a `kind: control_plane` token (D-P-24, D-P-28).
    ControlPlane {
        /// Payload `id`, for audit logs.
        token_id: Uuid,
        /// The token's scope.
        scope: String,
        /// The one method and path the token is for (D-P-71).
        method: String,
        path: String,
    },
    /// A SCIM bearer token of an org (D-EA-15). Only `Access::Scim` routes accept it.
    Scim {
        /// The token's org.
        org_id: cetra_core::ids::OrgId,
        /// `scim_tokens.id`, for audit logs.
        token_id: Uuid,
    },
}

/// A cached successful key lookup. `expires_at` is checked on every use.
#[derive(Clone, Copy)]
pub(crate) struct CachedKey {
    /// `api_keys.id`.
    pub(crate) id: Uuid,
    /// The key's project.
    pub(crate) project_id: ProjectId,
    /// `secret` or `public`.
    pub(crate) kind: KeyKind,
    /// Scopes stored on the key.
    pub(crate) scopes: KeyScopes,
    /// When the key stops working. Absent means it does not expire.
    pub(crate) expires_at: Option<i64>,
}

/// A cached successful personal-token lookup. The user is not cached.
#[derive(Clone, Copy)]
pub(crate) struct CachedPat {
    /// `personal_tokens.id`.
    pub(crate) id: Uuid,
    /// `personal_tokens.user_id`.
    pub(crate) user_id: Uuid,
    /// Scopes stored on the token.
    pub(crate) scopes: KeyScopes,
    /// When the token stops working. Absent means it does not expire.
    pub(crate) expires_at: Option<i64>,
}

/// A cached successful SCIM token lookup. The org is active when the entry is made, and a
/// revoke evicts the entry.
#[derive(Clone, Copy)]
pub(crate) struct CachedScim {
    /// `scim_tokens.id`.
    pub(crate) id: Uuid,
    /// The token's org.
    pub(crate) org_id: cetra_core::ids::OrgId,
}

impl fmt::Debug for Principal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session { user, .. } => formatter
                .debug_struct("Session")
                .field("user", user)
                .finish_non_exhaustive(),
            Self::ApiKey {
                key_id,
                project_id,
                kind,
                scopes,
            } => formatter
                .debug_struct("ApiKey")
                .field("key_id", key_id)
                .field("project_id", project_id)
                .field("kind", kind)
                .field("scopes", scopes)
                .finish(),
            Self::Pat {
                user,
                token_id,
                write,
            } => formatter
                .debug_struct("Pat")
                .field("user", user)
                .field("token_id", token_id)
                .field("write", write)
                .finish(),
            Self::ControlPlane {
                token_id,
                scope,
                method,
                path,
            } => formatter
                .debug_struct("ControlPlane")
                .field("token_id", token_id)
                .field("scope", scope)
                .field("method", method)
                .field("path", path)
                .finish(),
            Self::Scim { org_id, token_id } => formatter
                .debug_struct("Scim")
                .field("org_id", org_id)
                .field("token_id", token_id)
                .finish(),
        }
    }
}

/// The user behind a session or a personal access token. An API key is refused.
///
/// # Errors
///
/// Returns [`ApiError::Forbidden`] when `principal` is an API key.
pub(crate) fn session_user(principal: &Principal) -> Result<&AuthUser, ApiError> {
    match principal {
        Principal::Session { user, .. } | Principal::Pat { user, .. } => Ok(user),
        Principal::ApiKey { .. } | Principal::ControlPlane { .. } | Principal::Scim { .. } => {
            Err(ApiError::Forbidden {
                code: ProblemCode::Forbidden,
            })
        }
    }
}

/// Reads credentials and stores `Option<Principal>` on the request.
///
/// A resolved session may add a sliding `Set-Cookie` on the way back. A bearer
/// does not.
pub(crate) async fn authenticate(
    State(state): State<AppState>,
    mut request: Request,
    next: Next,
) -> Response {
    // A hidden control-plane route answers 404 in `enforce`, so no credential is read here.
    if crate::http::access::hidden_without_control_plane(&state, request.uri().path()) {
        return next.run(request).await;
    }
    if request
        .headers()
        .contains_key(axum::http::header::AUTHORIZATION)
    {
        let principal = match bearer_principal(&state, request.headers()).await {
            Ok(principal) => principal,
            Err(error) => return error.into_response(),
        };
        request.extensions_mut().insert(Some(principal));
        return next.run(request).await;
    }
    let resolved =
        match resolve_cookie_header(&state, request.headers(), state.clock.now_ns()).await {
            Ok(resolved) => resolved,
            Err(error) => return error.into_response(),
        };
    let (principal, refresh) = match resolved {
        Some((row, refresh)) => (
            Some(Principal::Session {
                user: AuthUser {
                    id: row.user.id,
                    is_instance_admin: row.user.is_instance_admin,
                    email: row.user.email,
                },
                session_hash: row.hash,
                sso_org: row.sso_org_id,
            }),
            refresh,
        ),
        None => (None, None),
    };
    let needs_cell_hint = principal.is_some()
        && state
            .config
            .cloud_cell()
            .is_some_and(|cell| refresh.is_some() || !has_cell_hint(request.headers(), cell));
    request.extensions_mut().insert(principal);
    let mut response = next.run(request).await;
    if let Some(cookie) = refresh {
        response
            .headers_mut()
            .append(axum::http::header::SET_COOKIE, cookie);
    }
    if needs_cell_hint
        && !sets_cell_hint(response.headers())
        && let Some(cell) = cell_hint_cookie(&state)
    {
        response
            .headers_mut()
            .append(axum::http::header::SET_COOKIE, cell);
    }
    response
}

/// The caller of a bearer token: a key, a PAT, a control-plane token, or `Unauthorized`. A
/// token that starts with the format tag is a control-plane token and is never tried as a key.
/// Shared by HTTP and gRPC.
pub(crate) async fn bearer_principal(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Principal, ApiError> {
    let token = bearer_token(headers)?;
    let now = state.clock.now_ns();
    if token
        .strip_prefix(cetra_token::TOKEN_TAG)
        .is_some_and(|rest| rest.starts_with('.'))
    {
        return control_plane_principal(state, token, now);
    }
    let Some(kind) = secret::parse_key(token) else {
        return Err(ApiError::Unauthorized);
    };
    let hash = secret::hash_token(token);
    if kind == KeyKind::Personal {
        return personal_principal(state, &hash, now).await;
    }
    if kind == KeyKind::Scim {
        return scim_principal(state, &hash, now).await;
    }
    if let Some(cached) = state.key_cache.get(&hash, now) {
        if expired(cached.expires_at, now) {
            state.key_cache.evict(&hash);
            return Err(ApiError::Unauthorized);
        }
        state.last_used.record(cached.id, now);
        return Ok(principal_from_cached(cached));
    }
    let loaded = api_keys::api_key_by_hash(state.meta.reader(), &hash).await?;
    let Some(loaded) = loaded else {
        return Err(ApiError::Unauthorized);
    };
    if loaded.key.revoked_at.is_some() || !loaded.active || expired(loaded.key.expires_at, now) {
        return Err(ApiError::Unauthorized);
    }
    let cached = cached_from(&loaded)?;
    state.key_cache.put(hash, cached, now);
    state.last_used.record(cached.id, now);
    Ok(principal_from_cached(cached))
}

/// The caller of a `control_plane` token. It must verify, name this cell as its audience,
/// live at most 5 minutes and be valid within 60 s of skew. It is not single-use, but the
/// access layer accepts it only for the method and path it names (D-P-28, D-P-71).
fn control_plane_principal(state: &AppState, token: &str, now: i64) -> Result<Principal, ApiError> {
    if !state.config.entitlements.control_plane {
        return Err(ApiError::Unauthorized);
    }
    let Ok(verified) = cetra_token::verify(token) else {
        return Err(ApiError::Unauthorized);
    };
    let cetra_token::Claims::ControlPlane(claims) = verified.claims else {
        return Err(ApiError::Unauthorized);
    };
    let five_minutes = 300 * 1_000_000_000;
    let skew = 60 * 1_000_000_000;
    if claims.audience != state.config.public_url.origin()
        || claims.expires_at <= claims.issued_at
        || claims.expires_at.saturating_sub(claims.issued_at) > five_minutes
        || now < claims.issued_at.saturating_sub(skew)
        || now >= claims.expires_at
    {
        return Err(ApiError::Unauthorized);
    }
    Ok(Principal::ControlPlane {
        token_id: claims.id,
        scope: claims.scope,
        method: claims.method,
        path: claims.path,
    })
}

/// The caller of a SCIM token (D-EA-15). A revoked token, or one whose org is not active, is
/// refused. A cache hit is not checked against the org again: a revoke evicts the entry.
async fn scim_principal(state: &AppState, hash: &str, now: i64) -> Result<Principal, ApiError> {
    let cached = if let Some(cached) = state.scim_cache.get(hash, now) {
        cached
    } else {
        let Some((row, org_active)) = scim_store::token_by_hash(state.meta.reader(), hash).await?
        else {
            return Err(ApiError::Unauthorized);
        };
        if row.revoked_at.is_some() || !org_active {
            return Err(ApiError::Unauthorized);
        }
        let cached = CachedScim {
            id: row.id,
            org_id: row.org_id,
        };
        state.scim_cache.put(hash.to_owned(), cached, now);
        cached
    };
    state.scim_last_used.record(cached.id, now);
    Ok(Principal::Scim {
        org_id: cached.org_id,
        token_id: cached.id,
    })
}

fn principal_from_cached(cached: CachedKey) -> Principal {
    Principal::ApiKey {
        key_id: cached.id,
        project_id: cached.project_id,
        kind: cached.kind,
        scopes: cached.scopes,
    }
}

fn cached_from(loaded: &LoadedApiKey) -> Result<CachedKey, ApiError> {
    Ok(CachedKey {
        id: loaded.key.id,
        project_id: loaded.key.project_id,
        kind: api_keys::stored_kind(&loaded.key.kind)?,
        scopes: KeyScopes::from_scopes(&loaded.key.scopes),
        expires_at: loaded.key.expires_at,
    })
}

async fn personal_principal(state: &AppState, hash: &str, now: i64) -> Result<Principal, ApiError> {
    if let Some(cached) = state.pat_cache.get(hash, now) {
        if expired(cached.expires_at, now) {
            state.pat_cache.evict(hash);
            return Err(ApiError::Unauthorized);
        }
        return pat_principal(state, cached, now).await;
    }
    let Some(row) = personal_tokens::token_by_hash(state.meta.reader(), hash).await? else {
        return Err(ApiError::Unauthorized);
    };
    if row.revoked_at.is_some() || expired(row.expires_at, now) {
        return Err(ApiError::Unauthorized);
    }
    let cached = cached_pat(&row);
    state.pat_cache.put(hash.to_owned(), cached, now);
    pat_principal(state, cached, now).await
}

async fn pat_principal(
    state: &AppState,
    cached: CachedPat,
    now: i64,
) -> Result<Principal, ApiError> {
    let Some(row) = users::user_by_id(state.meta.reader(), cached.user_id).await? else {
        return Err(ApiError::Unauthorized);
    };
    if row.disabled_at.is_some() {
        return Err(ApiError::Unauthorized);
    }
    // D-P-58: under enforcement a personal access token is always refused, so a token made
    // while the revocation committed does not work.
    if crate::ee::sso_enforcement::requires_sso(state, &row.email)
        || (!row.is_instance_admin && crate::ee::org_sso::enforces(state, &row.email))
    {
        return Err(ApiError::Unauthorized);
    }
    state.token_last_used.record(cached.id, now);
    Ok(Principal::Pat {
        user: AuthUser {
            id: row.id,
            is_instance_admin: row.is_instance_admin,
            email: row.email,
        },
        token_id: cached.id,
        write: cached.scopes.contains(KeyScope::Write),
    })
}

fn cached_pat(row: &TokenRow) -> CachedPat {
    CachedPat {
        id: row.id,
        user_id: row.user_id,
        scopes: KeyScopes::from_scopes(&row.scopes),
        expires_at: row.expires_at,
    }
}

fn expired(expires_at: Option<i64>, now: i64) -> bool {
    matches!(expires_at, Some(at) if at <= now)
}

fn bearer_token(headers: &HeaderMap) -> Result<&str, ApiError> {
    let Some(value) = headers.get(axum::http::header::AUTHORIZATION) else {
        return Err(ApiError::Unauthorized);
    };
    let Ok(text) = value.to_str() else {
        return Err(ApiError::Unauthorized);
    };
    let mut parts = text.splitn(2, char::is_whitespace);
    let scheme = parts.next().unwrap_or("");
    let token = parts.next().unwrap_or("").trim();
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || token.contains(char::is_whitespace)
    {
        return Err(ApiError::Unauthorized);
    }
    Ok(token)
}

/// The cache used by [`authenticate`]. Declared here so `AppState` can name it.
pub(crate) type ApiKeyCache = KeyCache<CachedKey>;

/// The personal-token cache used by [`authenticate`].
pub(crate) type PatCache = KeyCache<CachedPat>;

/// The SCIM-token cache used by [`bearer_principal`].
pub(crate) type ScimCache = KeyCache<CachedScim>;

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use axum::http::{HeaderMap, HeaderValue, header};
    use cetra_core::ids::{OrgId, ProjectId};
    use serde_json::json;

    use super::{AuthUser, Principal, bearer_principal};
    use crate::auth::roles::{KeyScope, KeyScopes};
    use crate::auth::secret::KeyKind;
    use crate::test_support::{TestApp, control_plane_token, license_key, org_token, sign_token};

    #[test]
    fn debug_omits_the_email_and_the_session_hash() {
        let principal = Principal::Session {
            user: AuthUser {
                id: Uuid::nil(),
                is_instance_admin: false,
                email: "ada@example.com".to_owned(),
            },
            session_hash: "not-a-cookie".to_owned(),
            sso_org: None,
        };
        let text = format!("{principal:?}");
        let Principal::Session {
            user,
            session_hash,
            sso_org,
        } = &principal
        else {
            panic!("expected a session");
        };
        assert_eq!(user.email, "ada@example.com");
        assert_eq!(session_hash, "not-a-cookie");
        assert_eq!(*sso_org, None);
        assert!(!text.contains(&user.email), "{text}");
        assert!(!text.contains(session_hash), "{text}");
    }

    #[test]
    fn debug_of_a_key_omits_the_secret() {
        let principal = Principal::ApiKey {
            key_id: Uuid::nil(),
            project_id: ProjectId::from_uuid(Uuid::nil()),
            kind: KeyKind::Secret,
            scopes: KeyScopes::from_scopes(&[KeyScope::Read]),
        };
        let text = format!("{principal:?}");
        assert!(!text.contains("sk-cetra-"), "{text}");
    }

    fn bearer_headers(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    /// A dev-signed `control_plane` token with the given times, audience and scope.
    fn control_plane(issued_at: &str, expires_at: &str, audience: &str, scope: &str) -> String {
        sign_token(&json!({
            "kind": "control_plane",
            "id": Uuid::now_v7().to_string(),
            "issued_at": issued_at,
            "expires_at": expires_at,
            "audience": audience,
            "scope": scope,
            "method": "GET",
            "path": "/api/internal/v1/orgs",
        }))
    }

    #[tokio::test]
    async fn control_plane_token_resolves() {
        let app = TestApp::new().await;
        let token = control_plane_token("orgs", "GET", "/api/internal/v1/orgs");
        let Ok(principal) = bearer_principal(&app.state, &bearer_headers(&token)).await else {
            panic!("a valid control-plane token resolves");
        };
        let Principal::ControlPlane { scope, .. } = principal else {
            panic!("expected a control-plane principal");
        };
        assert_eq!(scope, "orgs");
    }

    /// A new org and a SCIM token of it, minted as the token route does. Returns the org,
    /// the token id and the bearer value.
    async fn scim_token(app: &TestApp) -> (OrgId, Uuid, String) {
        let now = app.state.clock.now_ns();
        let minted = crate::auth::secret::new_key(KeyKind::Scim).unwrap();
        let plaintext = minted.plaintext.clone();
        let (org, token_id) = app
            .state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let org =
                        crate::meta::orgs::insert_org(conn, OrgId::new_v7(), "Acme", "acme", now)
                            .await?;
                    let owner = crate::meta::users::insert_user(
                        conn,
                        crate::meta::users::NewUser {
                            email: "owner@example.com".to_owned(),
                            name: None,
                            password_hash: None,
                            email_verified_at: None,
                            email_verified_via: None,
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await?;
                    let row = crate::ee::scim::store::insert_token(
                        conn,
                        org.id,
                        "test",
                        &minted.prefix,
                        &minted.hash,
                        owner.id,
                        now,
                    )
                    .await?;
                    Ok((org.id, row.id))
                })
            })
            .await
            .unwrap();
        (org, token_id, plaintext)
    }

    #[tokio::test]
    async fn a_scim_token_resolves_to_its_org() {
        let app = TestApp::new().await;
        let (org, token_id, token) = scim_token(&app).await;
        let Ok(principal) = bearer_principal(&app.state, &bearer_headers(&token)).await else {
            panic!("a live SCIM token resolves");
        };
        let Principal::Scim {
            org_id,
            token_id: resolved,
        } = principal
        else {
            panic!("expected a SCIM principal");
        };
        assert_eq!(org_id, org);
        assert_eq!(resolved, token_id);
    }

    #[tokio::test]
    async fn a_revoked_scim_token_is_refused_after_eviction() {
        let app = TestApp::new().await;
        let (org, token_id, token) = scim_token(&app).await;
        let headers = bearer_headers(&token);
        assert!(bearer_principal(&app.state, &headers).await.is_ok());
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::ee::scim::store::revoke_token(conn, org, token_id, now).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        // The cache holds the hit for 60 s; a revoke evicts it.
        app.state
            .scim_cache
            .evict(&crate::auth::secret::hash_token(&token));
        let refused = bearer_principal(&app.state, &headers).await;
        assert!(
            matches!(refused, Err(crate::http::error::ApiError::Unauthorized)),
            "a revoked SCIM token is refused"
        );
    }

    #[tokio::test]
    async fn a_scim_token_of_a_dropped_org_is_refused() {
        let app = TestApp::new().await;
        let (org, _, token) = scim_token(&app).await;
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE orgs SET state = 'deleting' WHERE id = ?")
                        .bind(org.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let refused = bearer_principal(&app.state, &bearer_headers(&token)).await;
        assert!(
            matches!(refused, Err(crate::http::error::ApiError::Unauthorized)),
            "a SCIM token of an org that is not active is refused"
        );
    }

    #[tokio::test]
    async fn control_plane_tokens_are_refused_when_off() {
        let app = TestApp::with_config(|c| c.entitlements.control_plane = false).await;
        let token = control_plane_token("orgs", "GET", "/api/internal/v1/orgs");
        let refused = bearer_principal(&app.state, &bearer_headers(&token)).await;
        assert!(
            matches!(refused, Err(crate::http::error::ApiError::Unauthorized)),
            "a control-plane token is refused when entitlements.control_plane is off"
        );
    }

    #[tokio::test]
    async fn control_plane_refusals() {
        let app = TestApp::new().await;
        let origin = app.state.config.public_url.origin().to_owned();
        let org = org_token(
            OrgId::from_uuid(Uuid::nil()),
            "2026-01-01T00:00:00Z",
            "2099-01-01T00:00:00Z",
            "2099-01-01T00:00:00Z",
            &["retention_management"],
            &json!({}),
        );
        let tampered = {
            let mut token = control_plane_token("orgs", "GET", "/api/internal/v1/orgs");
            let last = token.pop().expect("a token is not empty");
            token.push(if last == 'A' { 'B' } else { 'A' });
            token
        };
        // (case, token, whether the token itself verifies). The refusal must come from the
        // control-plane checks, not from a token that does not parse.
        let cases = [
            (
                "lifetime 6 minutes",
                control_plane(
                    "2026-01-01T00:00:00Z",
                    "2026-01-01T00:06:00Z",
                    &origin,
                    "orgs",
                ),
                true,
            ),
            (
                "before the skew window",
                control_plane(
                    "2026-01-01T00:02:00Z",
                    "2026-01-01T00:07:00Z",
                    &origin,
                    "orgs",
                ),
                true,
            ),
            (
                "expired",
                control_plane(
                    "2025-12-31T23:55:00Z",
                    "2026-01-01T00:00:00Z",
                    &origin,
                    "orgs",
                ),
                true,
            ),
            (
                "another audience",
                control_plane(
                    "2026-01-01T00:00:00Z",
                    "2026-01-01T00:05:00Z",
                    "http://other.example",
                    "orgs",
                ),
                true,
            ),
            (
                "expires before it is issued",
                control_plane(
                    "2026-01-01T00:00:30Z",
                    "2026-01-01T00:00:10Z",
                    &origin,
                    "orgs",
                ),
                true,
            ),
            ("org token", org, true),
            ("licence token", license_key(&["project_roles"]), true),
            ("bad signature", tampered, false),
        ];
        for (case, token, verifies) in cases {
            assert_eq!(cetra_token::verify(&token).is_ok(), verifies, "{case}");
            assert!(
                bearer_principal(&app.state, &bearer_headers(&token))
                    .await
                    .is_err(),
                "{case}"
            );
        }
    }
}
