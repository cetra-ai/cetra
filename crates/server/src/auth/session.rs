//! Web session cookie (spec 08).
//!
//! The database stores the SHA-256 hex. The cookie carries the plaintext.
#![cfg_attr(not(test), allow(dead_code))]

use std::net::IpAddr;
use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, header};
use axum_extra::extract::cookie::Cookie;
use cetra_core::ids::OrgId;

use super::secret::{hash_token, is_opaque_token, new_opaque_token};
use crate::analytics::actor::{Actor, Via};
use crate::analytics::catalog::{Event as CatalogEvent, SignInMethod};
use crate::analytics::record;
use crate::audit::catalog::{AuthAction, LoginMethod};
use crate::audit::{self, Event};
use crate::http::AppState;
use crate::http::error::ApiError;
use crate::meta::web_sessions::{
    NewSession, SessionRow, insert_session, session_user, touch_session,
};

/// `cetra_session`. Built from [`cetra_core::cetra_name`], the same constant as the key prefixes.
pub(crate) const SESSION_COOKIE: &str = cetra_core::cetra_name!("_session");

/// Non-secret, non-`HttpOnly` cross-subdomain hint cookie (`cetra_cell`) set on Cloud cells so
/// `cetra.sh/docs` can pre-fill `<CETRA_URL>` snippets (D200).
pub(crate) const CELL_HINT_COOKIE: &str = cetra_core::cetra_name!("_cell");

/// How long a session stays valid after it was last seen.
pub(crate) const LIFETIME: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A session slides at most once per this interval.
pub(crate) const REFRESH_AFTER: Duration = Duration::from_secs(60 * 60);

/// What signed the user in, for [`start_session`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionOrigin {
    /// A password: login, signup, setup or the first session after a reset.
    Password,
    /// A provider of the instance configuration (Google, GitHub, `[[auth.oidc]]`).
    Provider,
    /// The identity provider of this org (D-P-59).
    OrgProvider(OrgId),
}

/// Inserts a session and returns the `Set-Cookie` value.
///
/// `user_agent` is cut to 256 characters. `Secure` is set when `public_url` is https.
/// `sso_org` is the org whose identity provider signed the user in (D-P-59); `None` otherwise.
///
/// # Errors
///
/// Returns [`ApiError::Internal`] when the random source or the insert fails.
pub(crate) async fn start_session(
    state: &AppState,
    user_id: uuid::Uuid,
    user_agent: Option<&str>,
    ip: Option<IpAddr>,
    origin: SessionOrigin,
) -> Result<HeaderValue, ApiError> {
    let token = new_opaque_token().map_err(|error| ApiError::Internal(Box::new(error)))?;
    let now = state.clock.now_ns();
    let expires_at = now.saturating_add(duration_ns(LIFETIME));
    let hash = token.hash.clone();
    let ctx = audit::Ctx::for_session_user(user_id, ip, user_agent);
    let method = match origin {
        SessionOrigin::Password => LoginMethod::Password,
        SessionOrigin::Provider => LoginMethod::Provider,
        SessionOrigin::OrgProvider(_) => LoginMethod::OrgProvider,
    };
    let sso_org = match origin {
        SessionOrigin::OrgProvider(org) => Some(org),
        SessionOrigin::Password | SessionOrigin::Provider => None,
    };
    let user_agent = user_agent.map(str::to_owned);
    let ip = ip.map(|addr| addr.to_string());
    state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                insert_session(
                    conn,
                    NewSession {
                        hash,
                        user_id,
                        user_agent,
                        ip,
                        sso_org_id: sso_org,
                        via_provider: origin != SessionOrigin::Password,
                    },
                    now,
                    expires_at,
                )
                .await?;
                audit::record(conn, &ctx, Event::new(AuthAction::Login { method }), now).await?;
                if let Some(org) = sso_org {
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(AuthAction::Login { method }).org(org),
                        now,
                    )
                    .await?;
                }
                Ok(())
            })
        })
        .await?;
    let sign_in_method = match origin {
        SessionOrigin::Password => SignInMethod::Password,
        SessionOrigin::Provider => SignInMethod::Provider,
        SessionOrigin::OrgProvider(_) => SignInMethod::OrgProvider,
    };
    record(
        state,
        &CatalogEvent::UserSignedIn {
            method: sign_in_method,
        },
        &Actor {
            org_id: sso_org,
            ..Actor::user(user_id, Via::Session)
        },
    );
    Ok(set_cookie(state, &token.plaintext, LIFETIME.as_secs()))
}

/// `Max-Age=0` with the same attributes as [`start_session`].
pub(crate) fn clear_cookie(state: &AppState) -> HeaderValue {
    set_cookie(state, "", 0)
}

/// Builds `Set-Cookie` for [`CELL_HINT_COOKIE`] on a Cloud cell, or `None` outside Cloud.
///
/// Emits `cetra_cell=<cell>; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000`.
/// Intentionally omits `HttpOnly` so client-side code on `cetra.sh/docs` can read it.
pub(crate) fn cell_hint_cookie(state: &AppState) -> Option<HeaderValue> {
    let cell = state.config.cloud_cell()?;
    let text = format!(
        "{CELL_HINT_COOKIE}={cell}; Domain=.{}; Path=/; SameSite=Lax; Secure; Max-Age={}",
        super::secret::CLOUD_DOMAIN,
        LIFETIME.as_secs()
    );
    Some(header_value(&text))
}

/// Appends `session` (always first) and, on a Cloud cell, [`cell_hint_cookie`] to `headers`.
pub(crate) fn append_session_cookies(
    headers: &mut HeaderMap,
    state: &AppState,
    session: HeaderValue,
) {
    headers.append(header::SET_COOKIE, session);
    if let Some(cell) = cell_hint_cookie(state) {
        headers.append(header::SET_COOKIE, cell);
    }
}

/// Whether `headers` already carries a `cetra_cell` cookie equal to `expected_cell`.
pub(crate) fn has_cell_hint(headers: &HeaderMap, expected_cell: &str) -> bool {
    cookie_values(headers, CELL_HINT_COOKIE)
        .into_iter()
        .any(|value| value == expected_cell)
}

/// Whether `headers` already carries a `Set-Cookie` header for [`CELL_HINT_COOKIE`].
pub(crate) fn sets_cell_hint(headers: &HeaderMap) -> bool {
    let prefix = format!("{CELL_HINT_COOKIE}=");
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .any(|value| value.starts_with(&prefix))
}

/// Looks up one cookie value.
///
/// A value that is not an opaque token returns `Ok(None)` without a query.
/// When `now - last_seen_at >= REFRESH_AFTER`, the row slides and the result
/// carries a new `Set-Cookie` for the same token.
///
/// # Errors
///
/// Returns [`ApiError::Internal`] when the lookup or the slide fails.
pub(crate) async fn resolve_session(
    state: &AppState,
    cookie_value: &str,
    now: i64,
) -> Result<Option<(SessionRow, Option<HeaderValue>)>, ApiError> {
    if !is_opaque_token(cookie_value) {
        return Ok(None);
    }
    let hash = hash_token(cookie_value);
    let Some(mut row) = session_user(state.meta.reader(), &hash, now).await? else {
        return Ok(None);
    };
    if refused_under_enforcement(state, &row) {
        return Ok(None);
    }
    if now.saturating_sub(row.last_seen_at) < duration_ns(REFRESH_AFTER) {
        return Ok(Some((row, None)));
    }
    let expires_at = now.saturating_add(duration_ns(LIFETIME));
    state
        .meta
        .write({
            let hash = hash.clone();
            move |conn| Box::pin(async move { touch_session(conn, &hash, now, expires_at).await })
        })
        .await?;
    row.last_seen_at = now;
    row.expires_at = expires_at;
    Ok(Some((
        row,
        Some(set_cookie(state, cookie_value, LIFETIME.as_secs())),
    )))
}

/// Whether an enforcing org refuses this session (D-P-58): the user's domain is enforced, the
/// user is not an instance admin, and the session was not started through that org's provider.
/// The row stays for the revocation or its expiry to delete.
fn refused_under_enforcement(state: &AppState, row: &SessionRow) -> bool {
    // `auth.enforce_sso_domains` (D-P-69) has no admin exemption, as for login: a session from
    // before the domain was listed, which no provider started, stops resolving.
    if !row.via_provider && crate::ee::sso_enforcement::requires_sso(state, &row.user.email) {
        return true;
    }
    if row.user.is_instance_admin || !crate::ee::org_sso::enforces(state, &row.user.email) {
        return false;
    }
    let route_org = state
        .org_sso
        .route(&row.user.email)
        .map(|route| route.org_id);
    row.sso_org_id != route_org
}

/// The first `cetra_session` cookie in `headers` that resolves.
///
/// A request can repeat the name. Values that are not opaque tokens are skipped
/// without a query. The first one that finds a session wins.
///
/// # Errors
///
/// Returns [`ApiError::Internal`] when a lookup fails.
pub(crate) async fn resolve_cookie_header(
    state: &AppState,
    headers: &HeaderMap,
    now: i64,
) -> Result<Option<(SessionRow, Option<HeaderValue>)>, ApiError> {
    for value in session_values(headers) {
        if let Some(found) = resolve_session(state, &value, now).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

fn session_values(headers: &HeaderMap) -> Vec<String> {
    cookie_values(headers, SESSION_COOKIE)
}

fn cookie_values(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|part| {
            let cookie = Cookie::parse_encoded(part.trim().to_owned()).ok()?;
            (cookie.name() == name).then(|| cookie.value().to_owned())
        })
        .collect()
}

fn set_cookie(state: &AppState, token: &str, max_age: u64) -> HeaderValue {
    let mut text =
        format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}");
    if state.config.public_url.is_https() {
        text.push_str("; Secure");
    }
    header_value(&text)
}

fn header_value(text: &str) -> HeaderValue {
    // The name, the token alphabet, and the attributes are all ASCII.
    #[allow(clippy::expect_used)]
    HeaderValue::from_str(text).expect("session cookie is ascii")
}

fn duration_ns(duration: Duration) -> i64 {
    i64::try_from(duration.as_nanos()).unwrap_or(i64::MAX)
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::SessionOrigin;
    use std::time::Duration;

    use axum::http::{HeaderMap, HeaderValue};

    use super::{
        LIFETIME, REFRESH_AFTER, SESSION_COOKIE, clear_cookie, duration_ns, resolve_cookie_header,
        resolve_session, start_session,
    };
    use crate::auth::secret::{hash_token, new_opaque_token};
    use crate::meta::users::{NewUser, insert_user, set_disabled};
    use crate::test_support::TestApp;

    async fn user(app: &TestApp) -> uuid::Uuid {
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let row = insert_user(
                        conn,
                        NewUser {
                            email: "ada@example.com".to_owned(),
                            name: None,
                            password_hash: None,
                            email_verified_at: None,
                            email_verified_via: None,
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await?;
                    Ok(row.id)
                })
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_session_records_its_org_provider() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let org = cetra_core::ids::OrgId::new_v7();
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::orgs::insert_org(conn, org, "Acme", "acme", now).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();

        let via_org = start_session(
            &app.state,
            user_id,
            None,
            None,
            SessionOrigin::OrgProvider(org),
        )
        .await
        .unwrap();
        let (row, _) = resolve_session(&app.state, &token_of(&via_org), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.sso_org_id, Some(org));

        let by_password = start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();
        let (row, _) = resolve_session(&app.state, &token_of(&by_password), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.sso_org_id, None);
    }

    #[tokio::test]
    async fn an_org_provider_session_writes_two_login_rows() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let org = cetra_core::ids::OrgId::new_v7();
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::orgs::insert_org(conn, org, "Acme", "acme", now).await?;
                    Ok(())
                })
            })
            .await
            .unwrap();

        start_session(
            &app.state,
            user_id,
            None,
            None,
            SessionOrigin::OrgProvider(org),
        )
        .await
        .unwrap();
        start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();

        let instance_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'auth.login' \
             AND org_id IS NULL AND target_id IS NULL AND actor_id = ?",
        )
        .bind(user_id.to_string())
        .fetch_one(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(instance_rows, 2);
        let org_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT org_id, details FROM audit_events WHERE action = 'auth.login' \
             AND org_id IS NOT NULL AND actor_id = ?",
        )
        .bind(user_id.to_string())
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(org_rows.len(), 1);
        assert_eq!(org_rows[0].0, org.to_string());
        assert_eq!(org_rows[0].1, r#"{"method":"org_provider"}"#);
    }

    fn token_of(header: &HeaderValue) -> String {
        let text = header.to_str().unwrap();
        let (pair, rest) = text.split_once(';').unwrap();
        let (name, value) = pair.split_once('=').unwrap();
        assert_eq!(name, SESSION_COOKIE);
        assert!(rest.contains("Path=/"));
        assert!(rest.contains("HttpOnly"));
        assert!(rest.contains("SameSite=Lax"));
        assert!(rest.contains(&format!("Max-Age={}", LIFETIME.as_secs())));
        value.to_owned()
    }

    #[tokio::test]
    async fn start_sets_the_cookie_and_stores_only_the_hash() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let ip: IpAddr = "203.0.113.8".parse().unwrap();
        let header = start_session(
            &app.state,
            user_id,
            Some(&"a".repeat(300)),
            Some(ip),
            SessionOrigin::Password,
        )
        .await
        .unwrap();
        let text = header.to_str().unwrap();
        assert!(!text.contains("Secure"), "{text}");
        let token = token_of(&header);
        assert_eq!(token.len(), 43);

        let now = app.state.clock.now_ns();
        let (row, refresh) = resolve_session(&app.state, &token, now)
            .await
            .unwrap()
            .unwrap();
        assert!(refresh.is_none());
        assert_eq!(row.user.id, user_id);
        assert_eq!(row.user.email, "ada@example.com");
        assert_eq!(row.expires_at, now + duration_ns(LIFETIME));

        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM web_sessions")
            .fetch_all(app.state.meta.reader())
            .await
            .unwrap();
        assert_eq!(ids, vec![hash_token(&token)]);
        let stored_agent: String = sqlx::query_scalar("SELECT user_agent FROM web_sessions")
            .fetch_one(app.state.meta.reader())
            .await
            .unwrap();
        assert_eq!(stored_agent.chars().count(), 256);

        let https = TestApp::with_config(|config| {
            config.public_url = serde_json::from_str("\"https://cetra.example\"").unwrap();
        })
        .await;
        let secure = start_session(
            &https.state,
            user(&https).await,
            None,
            None,
            SessionOrigin::Password,
        )
        .await
        .unwrap();
        assert!(secure.to_str().unwrap().ends_with("; Secure"));
        let clearing = clear_cookie(&https.state);
        let clearing = clearing.to_str().unwrap();
        assert!(clearing.contains("Max-Age=0"));
        assert!(clearing.ends_with("; Secure"));
        assert!(
            !clear_cookie(&app.state)
                .to_str()
                .unwrap()
                .contains("Secure")
        );
    }

    #[tokio::test]
    async fn refresh_waits_an_hour_and_thirty_idle_days_expire() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let header = start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();
        let token = token_of(&header);
        let started = app.state.clock.now_ns();

        app.state.clock.advance(Duration::from_secs(59 * 60));
        let now = app.state.clock.now_ns();
        let (row, refresh) = resolve_session(&app.state, &token, now)
            .await
            .unwrap()
            .unwrap();
        assert!(refresh.is_none());
        assert_eq!(row.expires_at, started + duration_ns(LIFETIME));
        assert_eq!(row.last_seen_at, started);

        app.state.clock.advance(Duration::from_secs(2 * 60));
        let now = app.state.clock.now_ns();
        let (row, refresh) = resolve_session(&app.state, &token, now)
            .await
            .unwrap()
            .unwrap();
        let refresh = refresh.unwrap();
        assert!(refresh.to_str().unwrap().contains(&token));
        assert_eq!(row.last_seen_at, now);
        assert_eq!(row.expires_at, now + duration_ns(LIFETIME));
        let stored: i64 = sqlx::query_scalar("SELECT expires_at FROM web_sessions")
            .fetch_one(app.state.meta.reader())
            .await
            .unwrap();
        assert_eq!(stored, row.expires_at);

        app.state.clock.advance(LIFETIME);
        let now = app.state.clock.now_ns();
        assert!(
            resolve_session(&app.state, &token, now)
                .await
                .unwrap()
                .is_none()
        );
        assert!(Duration::from_secs(59 * 60) < REFRESH_AFTER);
        assert!(Duration::from_secs(61 * 60) > REFRESH_AFTER);
    }

    #[tokio::test]
    async fn a_disabled_user_and_a_garbage_cookie_do_not_resolve() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let header = start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();
        let token = token_of(&header);
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move { set_disabled(conn, user_id, Some(now), now).await })
            })
            .await
            .unwrap();
        assert!(
            resolve_session(&app.state, &token, now)
                .await
                .unwrap()
                .is_none()
        );

        app.state.meta.reader().close().await;
        assert!(
            resolve_session(&app.state, "abc", now)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_first_cookie_that_resolves_wins() {
        let app = TestApp::new().await;
        let user_id = user(&app).await;
        let header = start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();
        let token = token_of(&header);
        let unknown = new_opaque_token().unwrap().plaintext;
        let now = app.state.clock.now_ns();
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_str(&format!("{SESSION_COOKIE}={token}; {SESSION_COOKIE}=abc"))
                .unwrap(),
        );
        let (row, _) = resolve_cookie_header(&app.state, &headers, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.hash, hash_token(&token));

        headers.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_str(&format!(
                "{SESSION_COOKIE}={unknown}; {SESSION_COOKIE}={token}"
            ))
            .unwrap(),
        );
        let (row, _) = resolve_cookie_header(&app.state, &headers, now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.user.id, user_id);
    }

    #[tokio::test]
    async fn cell_hint_cookie_emits_cross_subdomain_cookie_only_on_cloud_cells() {
        let eu1 = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://eu1.cetra.sh\"").unwrap();
        })
        .await;
        let eu1_cookie = super::cell_hint_cookie(&eu1.state).unwrap();
        let text = eu1_cookie.to_str().unwrap();
        assert_eq!(
            text,
            "cetra_cell=eu1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000"
        );
        assert!(!text.contains("HttpOnly"), "{text}");

        let us1 = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://us1.cetra.sh\"").unwrap();
        })
        .await;
        assert_eq!(
            super::cell_hint_cookie(&us1.state)
                .unwrap()
                .to_str()
                .unwrap(),
            "cetra_cell=us1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000"
        );

        let no_cp = TestApp::with_config(|config| {
            config.entitlements.control_plane = false;
            config.public_url = serde_json::from_str("\"https://eu1.cetra.sh\"").unwrap();
        })
        .await;
        assert!(super::cell_hint_cookie(&no_cp.state).is_none());

        let custom = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://custom.example\"").unwrap();
        })
        .await;
        assert!(super::cell_hint_cookie(&custom.state).is_none());

        let default_app = TestApp::new().await;
        assert!(super::cell_hint_cookie(&default_app.state).is_none());
    }

    #[test]
    fn has_cell_hint_matches_exact_cell_value() {
        let mut headers = HeaderMap::new();
        assert!(!super::has_cell_hint(&headers, "eu1"));

        headers.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_cell=eu1"),
        );
        assert!(super::has_cell_hint(&headers, "eu1"));
        assert!(!super::has_cell_hint(&headers, "us1"));

        let mut combined = HeaderMap::new();
        combined.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_session=tok; cetra_cell=eu1"),
        );
        assert!(super::has_cell_hint(&combined, "eu1"));

        let mut multi = HeaderMap::new();
        multi.append(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_session=tok"),
        );
        multi.append(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_cell=eu1"),
        );
        assert!(super::has_cell_hint(&multi, "eu1"));

        let mut different = HeaderMap::new();
        different.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_cell=us1"),
        );
        assert!(!super::has_cell_hint(&different, "eu1"));

        let mut prefix = HeaderMap::new();
        prefix.insert(
            axum::http::header::COOKIE,
            HeaderValue::from_static("cetra_cell=eu10"),
        );
        assert!(!super::has_cell_hint(&prefix, "eu1"));
    }
}
