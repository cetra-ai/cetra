//! Org invitations: create, list, delete, preview, and accept (spec 08, D147).
#![cfg_attr(not(test), allow(dead_code))]

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde::Deserialize;
use uuid::Uuid;

use crate::analytics::actor::Actor;
use crate::analytics::catalog::Event as CatalogEvent;
use crate::analytics::record;
use crate::api::account::OrgMembership;
use crate::api::common::{Page, PageParams, Problem, ProblemCode};
use crate::api::entitlements::Feature;
use crate::api::invites::{CreateInviteRequest, CreatedInvite, Invite, InviteOrg, InvitePreview};
use crate::api::members::MemberUser;
use crate::audit::catalog::InviteAction;
use crate::audit::{self, Event, TargetKind};
use crate::auth::principal::{self, Principal};
use crate::auth::roles::{self, OrgPerm, OrgRole};
use crate::auth::secret::{hash_token, is_opaque_token, new_opaque_token};
use crate::ee::scim::domains::{in_domains, scim_domains_tx};
use crate::ee::scim::store as scim_store;
use crate::email::Email;
use crate::entitlements::{over_limit, plan_limit};
use crate::http::AppState;
use crate::http::access::{Access, OrgAccess, RouteDef};
use crate::http::client_ip::ClientIp;
use crate::http::error::{self, ApiError};
use crate::meta::MetaError;
use crate::meta::invites::{self, INVITE_TTL_NS, InviteRow, Inviter};
use crate::meta::members;
use crate::meta::users::EmailVerifiedVia;
use crate::meta::users::{self, normalize_email};

use super::orgs::page_named;

/// Invitation routes. Accept and preview sit under `/api/auth/` so CSRF applies
/// to accept (D141).
pub(crate) fn routes() -> Vec<RouteDef> {
    vec![
        RouteDef {
            method: axum::http::Method::GET,
            path: "/api/v1/orgs/{org}/invites",
            access: Access::Org {
                perm: OrgPerm::ManageMembers,
                session_only: false,
            },
            documented: true,
            handler: get(list_invites),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/v1/orgs/{org}/invites",
            access: Access::Org {
                perm: OrgPerm::ManageMembers,
                session_only: true,
            },
            documented: true,
            handler: post(create_invite),
        },
        RouteDef {
            method: axum::http::Method::DELETE,
            path: "/api/v1/orgs/{org}/invites/{id}",
            access: Access::Org {
                perm: OrgPerm::ManageMembers,
                session_only: true,
            },
            documented: true,
            handler: delete(delete_invite),
        },
        RouteDef {
            method: axum::http::Method::GET,
            path: "/api/auth/invites/{token}",
            access: Access::Public,
            documented: true,
            handler: get(preview_invite),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/invites/{token}/accept",
            access: Access::User { session_only: true },
            documented: true,
            handler: post(accept_invite),
        },
    ]
}

#[derive(Deserialize)]
struct IdPath {
    id: Uuid,
}

#[derive(Deserialize)]
struct TokenPath {
    token: String,
}

enum Created {
    Invite(InviteRow),
    Forbidden,
    /// The org's seat limit, which is what the caller hit.
    OverLimit(u64),
    /// The email is on a verified SCIM domain while SCIM locks the org (D-EA-18).
    ScimManaged,
}

enum Accepted {
    Done {
        membership: OrgMembership,
    },
    Missing,
    WrongEmail,
    OverLimit(u64),
    /// The invitation is for a verified SCIM domain while SCIM locks the org (D-EA-18).
    ScimManaged,
}

async fn list_invites(
    State(state): State<AppState>,
    Extension(access): Extension<OrgAccess>,
    error::Query(params): error::Query<PageParams>,
) -> Result<error::Json<Page<Invite>>, ApiError> {
    let pending =
        invites::pending_invites(state.meta.reader(), access.org.id, state.clock.now_ns()).await?;
    let rows = pending
        .into_iter()
        .map(|item| {
            let email = item.invite.email.clone();
            let id = item.invite.id.to_string();
            (email, id, invite_json(item.invite, item.invited_by))
        })
        .collect();
    Ok(error::Json(page_named(
        rows,
        params.cursor.as_deref(),
        params.limit.get(),
    )?))
}

async fn create_invite(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<OrgAccess>,
    ctx: audit::Ctx,
    error::Json(body): error::Json<CreateInviteRequest>,
) -> Result<(StatusCode, error::Json<CreatedInvite>), ApiError> {
    let user = principal::session_user(&principal)?;
    let email = normalize_email(&body.email).map_err(|_| field_error("email", "invalid email"))?;
    let role = body.role;
    let actor = user.id;
    let org_id = access.org.id;
    let org_name = access.org.name.clone();
    let minted = new_opaque_token().map_err(|error| ApiError::Internal(Box::new(error)))?;
    let now = state.clock.now_ns();
    state
        .limits
        .invites
        .check(&org_id, now)
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    let expires_at = now
        .checked_add(INVITE_TTL_NS)
        .ok_or_else(|| ApiError::Internal(Box::new(ExpiryOverflow)))?;
    let hash = minted.hash.clone();
    let email_for_db = email.clone();
    let inviter = users::user_by_id(state.meta.reader(), actor).await?;
    let invited_by = inviter.as_ref().map(member_user);
    let inviter_name = inviter.and_then(|user| user.name);
    let max_seats = state.entitlements.resolve(org_id, now).limits.max_seats;
    let locks = crate::ee::scim::locks(&state, org_id).await?;
    let domains_state = state.clone();
    let created = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let Some(actor_role) = members::org_role_tx(conn, org_id, actor).await? else {
                    return Ok(Created::Forbidden);
                };
                if !may_grant(actor_role, role) {
                    return Ok(Created::Forbidden);
                }
                let existing: Option<String> = sqlx::query_scalar(
                    "SELECT users.id FROM users \
                     JOIN org_members ON org_members.user_id = users.id \
                     WHERE users.email = ? AND org_members.org_id = ?",
                )
                .bind(&email_for_db)
                .bind(org_id.to_string())
                .fetch_optional(&mut *conn)
                .await?;
                if existing.is_some() {
                    return Err(MetaError::Conflict("already a member"));
                }
                if locks {
                    let listed = scim_domains_tx(&domains_state, conn, org_id, now).await?;
                    if in_domains(&listed, &email_for_db) {
                        return Ok(Created::ScimManaged);
                    }
                }
                if let Some(limit) = max_seats.filter(|_| role != OrgRole::Viewer) {
                    let seats = members::seat_members_tx(conn, org_id).await?
                        + invites::seat_invites_tx(conn, org_id, now, Some(&email_for_db)).await?;
                    if over_limit(Some(limit), seats, 1) {
                        return Ok(Created::OverLimit(limit));
                    }
                }
                let row = invites::replace_invite(
                    conn,
                    org_id,
                    &email_for_db,
                    role,
                    &hash,
                    actor,
                    now,
                    expires_at,
                )
                .await?;
                audit::record(
                    conn,
                    &ctx,
                    Event::new(InviteAction::Created {
                        role: roles::org_role_str(role),
                    })
                    .org(org_id)
                    .target(TargetKind::Invite, row.id),
                    now,
                )
                .await?;
                Ok(Created::Invite(row))
            })
        })
        .await?;
    let row = match created {
        Created::Invite(row) => row,
        Created::Forbidden => {
            return Err(ApiError::Forbidden {
                code: ProblemCode::Forbidden,
            });
        }
        Created::OverLimit(limit) => return Err(plan_limit(limit, ("seat", "seats"))),
        Created::ScimManaged => return Err(ApiError::ScimManaged),
    };
    let url = state
        .config
        .public_url
        .join(&format!("/invite/{}", minted.plaintext));
    if let Some(mailer) = &state.mailer {
        mailer.send_in_background(
            email,
            Email::Invite {
                org_name,
                inviter_name,
                role,
                url: url.clone(),
            },
        );
    }
    record(
        &state,
        &CatalogEvent::InviteCreated { role },
        &Actor::org(&principal, &access),
    );
    Ok((
        StatusCode::CREATED,
        error::Json(CreatedInvite {
            invite: invite_json(row, invited_by),
            accept_url: url,
        }),
    ))
}

async fn delete_invite(
    State(state): State<AppState>,
    Extension(access): Extension<OrgAccess>,
    ctx: audit::Ctx,
    error::Path(IdPath { id }): error::Path<IdPath>,
) -> Result<StatusCode, ApiError> {
    let org_id = access.org.id;
    let now = state.clock.now_ns();
    let removed = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let removed = invites::delete_invite(conn, org_id, id).await?;
                if removed {
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(InviteAction::Revoked)
                            .org(org_id)
                            .target(TargetKind::Invite, id),
                        now,
                    )
                    .await?;
                }
                Ok(removed)
            })
        })
        .await?;
    if !removed {
        return Err(ApiError::NotFound);
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn preview_invite(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    error::Path(TokenPath { token }): error::Path<TokenPath>,
) -> Result<error::Json<InvitePreview>, ApiError> {
    limit_forms(&state, ip)?;
    let Some((invite, org)) = pending_by_token(&state, &token).await? else {
        return Err(ApiError::NotFound);
    };
    let account_exists = users::user_by_email(state.meta.reader(), &invite.email)
        .await?
        .is_some();
    Ok(error::Json(InvitePreview {
        org: InviteOrg {
            name: org.name,
            slug: org.slug,
        },
        email: invite.email,
        role: invite.role,
        expires_at: invite.expires_at,
        account_exists,
    }))
}

async fn accept_invite(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    ctx: audit::Ctx,
    ClientIp(ip): ClientIp,
    error::Path(TokenPath { token }): error::Path<TokenPath>,
) -> Result<Response, ApiError> {
    limit_forms(&state, ip)?;
    let user = principal::session_user(&principal)?;
    if !is_opaque_token(&token) {
        return Err(ApiError::NotFound);
    }
    let hash = hash_token(&token);
    let now = state.clock.now_ns();
    let caller_id = user.id;
    let caller_email = user.email.clone();
    // The org is known only inside the transaction, so the closure resolves its limits itself.
    // The seat limit can be lowered after the invitation was sent; it applies at accept.
    let limits_state = state.clone();
    let outcome = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let mut added = false;
                let Some((invite, org)) = invites::unexpired_invite_tx(conn, &hash, now).await?
                else {
                    return Ok(Accepted::Missing);
                };
                // A suspended or deleting org takes no new members.
                if org.state != "active" {
                    return Ok(Accepted::Missing);
                }
                if invite.email != caller_email {
                    return Ok(Accepted::WrongEmail);
                }
                let role = if let Some(role) = members::org_role_tx(conn, org.id, caller_id).await?
                {
                    role
                } else if invite.accepted_at.is_some() {
                    return Ok(Accepted::Missing);
                } else {
                    // D-EA-18: the test of `ee::scim::locks`, read inside this transaction.
                    let scim_on = scim_store::org_scim_tx(conn, org.id).await?.enabled
                        && crate::entitlements::of(&limits_state, org.id).allows(Feature::Scim);
                    if scim_on {
                        let listed = scim_domains_tx(&limits_state, conn, org.id, now).await?;
                        if in_domains(&listed, &invite.email) {
                            return Ok(Accepted::ScimManaged);
                        }
                    }
                    let max_seats = limits_state
                        .entitlements
                        .resolve(org.id, now)
                        .limits
                        .max_seats;
                    if let Some(limit) = max_seats.filter(|_| invite.role != OrgRole::Viewer) {
                        let seats = members::seat_members_tx(conn, org.id).await?;
                        if over_limit(Some(limit), seats, 1) {
                            return Ok(Accepted::OverLimit(limit));
                        }
                    }
                    match members::add_org_member(conn, org.id, caller_id, invite.role, now).await {
                        Ok(()) => {
                            added = true;
                            invite.role
                        }
                        Err(MetaError::Conflict("already a member")) => {
                            match members::org_role_tx(conn, org.id, caller_id).await? {
                                Some(role) => role,
                                None => return Err(MetaError::Conflict("already a member")),
                            }
                        }
                        Err(error) => return Err(error),
                    }
                };
                invites::mark_accepted(conn, invite.id, now).await?;
                let verified: Option<i64> =
                    sqlx::query_scalar("SELECT email_verified_at FROM users WHERE id = ?")
                        .bind(caller_id.to_string())
                        .fetch_one(&mut *conn)
                        .await?;
                if verified.is_none() {
                    users::set_email_verified(conn, caller_id, now, EmailVerifiedVia::Invite)
                        .await?;
                }
                // Only a sign-up that added the membership is an acceptance; one that was
                // already a member records nothing.
                if added {
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(InviteAction::Accepted {
                            role: roles::org_role_str(role),
                        })
                        .org(org.id)
                        .target(TargetKind::Invite, invite.id),
                        now,
                    )
                    .await?;
                }
                Ok(Accepted::Done {
                    membership: OrgMembership {
                        id: org.id,
                        slug: org.slug,
                        name: org.name,
                        role,
                    },
                })
            })
        })
        .await?;
    match outcome {
        Accepted::Done { membership } => Ok(error::Json(membership).into_response()),
        Accepted::Missing => Err(ApiError::NotFound),
        Accepted::WrongEmail => Ok(error::problem_response(&Problem::new(
            ProblemCode::Forbidden,
            Some("this invitation is for another email address".to_owned()),
        ))),
        Accepted::OverLimit(limit) => Err(plan_limit(limit, ("seat", "seats"))),
        Accepted::ScimManaged => Err(ApiError::ScimManaged),
    }
}

/// No role above the caller's. `owner` only by an owner (D139).
fn may_grant(actor: OrgRole, role: OrgRole) -> bool {
    if role == OrgRole::Owner && actor != OrgRole::Owner {
        return false;
    }
    roles::org_rank(role) <= roles::org_rank(actor)
}

fn invite_json(row: InviteRow, invited_by: Option<Inviter>) -> Invite {
    Invite {
        id: row.id,
        email: row.email,
        role: row.role,
        invited_by: invited_by.map(|user| MemberUser {
            id: user.id,
            email: user.email,
            name: user.name,
        }),
        created_at: row.created_at,
        expires_at: row.expires_at,
    }
}

fn member_user(user: &users::UserRow) -> Inviter {
    Inviter {
        id: user.id,
        email: user.email.clone(),
        name: user.name.clone(),
    }
}

async fn pending_by_token(
    state: &AppState,
    token: &str,
) -> Result<Option<(InviteRow, crate::meta::orgs::OrgRow)>, ApiError> {
    if !is_opaque_token(token) {
        return Ok(None);
    }
    let hash = hash_token(token);
    Ok(invites::invite_by_hash(state.meta.reader(), &hash, state.clock.now_ns()).await?)
}

fn limit_forms(state: &AppState, ip: std::net::IpAddr) -> Result<(), ApiError> {
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })
}

fn field_error(field: &str, message: &str) -> ApiError {
    use crate::api::common::FieldError;
    ApiError::BadRequest {
        detail: None,
        errors: vec![FieldError {
            field: field.to_owned(),
            message: message.to_owned(),
            position: None,
        }],
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invite expiry overflow")]
struct ExpiryOverflow;

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::{Method, header};
    use cetra_core::ids::OrgId;
    use uuid::Uuid;

    use super::*;
    use crate::api::account::OrgRole;
    use crate::api::common::ProblemCode;
    use crate::auth::secret::hash_token;
    use crate::auth::session::start_session;
    use crate::meta::members::add_org_member;
    use crate::meta::users::{NewUser, insert_user};
    use crate::test_support::{TestApp, TestResponse, capture_logs, set_limits};

    const SEVEN_DAYS_AND_A_SECOND: Duration = Duration::from_secs(7 * 24 * 60 * 60 + 1);

    struct Posted {
        token: String,
        url: String,
        invite: Invite,
    }

    fn cookie_pair(set_cookie: &axum::http::HeaderValue) -> String {
        set_cookie
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned()
    }

    async fn signed_in(app: &TestApp, email: &str) -> (Uuid, String) {
        let email = email.to_owned();
        let now = app.state.clock.now_ns();
        let user = app
            .state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    insert_user(
                        conn,
                        NewUser {
                            email,
                            name: None,
                            password_hash: None,
                            email_verified_at: Some(now),
                            email_verified_via: Some(EmailVerifiedVia::MailToken),
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        let cookie = start_session(
            &app.state,
            user.id,
            None,
            None,
            crate::auth::session::SessionOrigin::Password,
        )
        .await
        .unwrap();
        (user.id, cookie_pair(&cookie))
    }

    async fn insert_unverified(app: &TestApp, email: &str) -> Uuid {
        let email = email.to_owned();
        let now = app.state.clock.now_ns();
        let user = app
            .state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    insert_user(
                        conn,
                        NewUser {
                            email,
                            name: None,
                            password_hash: None,
                            email_verified_at: None,
                            email_verified_via: None,
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        user.id
    }

    async fn add_member(app: &TestApp, org: OrgId, user: Uuid, role: OrgRole) {
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move { add_org_member(conn, org, user, role, now).await })
            })
            .await
            .unwrap();
    }

    async fn create_org(app: &TestApp, cookie: &str) -> OrgMembership {
        let response = app
            .request(Method::POST, "/api/v1/orgs")
            .header(header::COOKIE.as_str(), cookie)
            .json(&serde_json::json!({ "name": "Acme" }))
            .send()
            .await;
        assert_eq!(response.status, 201, "{}", body(&response));
        response.json()
    }

    async fn send_invite(
        app: &TestApp,
        cookie: &str,
        slug: &str,
        email: &str,
        role: &str,
    ) -> TestResponse {
        app.request(Method::POST, &format!("/api/v1/orgs/{slug}/invites"))
            .header(header::COOKIE.as_str(), cookie)
            .json(&serde_json::json!({ "email": email, "role": role }))
            .send()
            .await
    }

    async fn post_invite(
        app: &TestApp,
        cookie: &str,
        slug: &str,
        email: &str,
        role: &str,
    ) -> Posted {
        let response = send_invite(app, cookie, slug, email, role).await;
        assert_eq!(response.status, 201, "{}", body(&response));
        let created: CreatedInvite = response.json();
        let token = created.accept_url.rsplit('/').next().unwrap().to_owned();
        Posted {
            url: created.accept_url,
            invite: created.invite,
            token,
        }
    }

    async fn wait_for_mail(app: &TestApp, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while app.sent().len() < count && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn body(response: &TestResponse) -> String {
        String::from_utf8_lossy(&response.body).into_owned()
    }

    /// `(target_id, details)` of every audit row with `action`, oldest first.
    async fn audit_rows(app: &TestApp, action: &str) -> Vec<(Option<String>, serde_json::Value)> {
        let rows: Vec<(Option<String>, String)> = sqlx::query_as(
            "SELECT target_id, details FROM audit_events WHERE action = ? ORDER BY seq",
        )
        .bind(action)
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        rows.into_iter()
            .map(|(target, details)| (target, serde_json::from_str(&details).unwrap()))
            .collect()
    }

    #[tokio::test]
    async fn invite_create_accept_and_revoke_are_recorded() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        let guest_id = insert_unverified(&app, "guest@example.com").await;
        let guest = cookie_pair(
            &start_session(
                &app.state,
                guest_id,
                None,
                None,
                crate::auth::session::SessionOrigin::Password,
            )
            .await
            .unwrap(),
        );
        let invite = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;
        let other = post_invite(&app, &ada, &org.slug, "other@example.com", "viewer").await;

        let accepted = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::COOKIE.as_str(), &guest)
            .send()
            .await;
        assert_eq!(accepted.status, 200, "{}", body(&accepted));
        let revoked = app
            .request(
                Method::DELETE,
                &format!("/api/v1/orgs/{}/invites/{}", org.slug, other.invite.id),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await;
        assert_eq!(revoked.status, 204);

        assert_eq!(
            audit_rows(&app, "invite.created").await,
            vec![
                (
                    Some(invite.invite.id.to_string()),
                    serde_json::json!({ "role": "member" })
                ),
                (
                    Some(other.invite.id.to_string()),
                    serde_json::json!({ "role": "viewer" })
                ),
            ]
        );
        assert_eq!(
            audit_rows(&app, "invite.accepted").await,
            vec![(
                Some(invite.invite.id.to_string()),
                serde_json::json!({ "role": "member" })
            )]
        );
        assert_eq!(
            audit_rows(&app, "invite.revoked").await,
            vec![(Some(other.invite.id.to_string()), serde_json::json!({}))]
        );
    }

    #[tokio::test]
    async fn revoking_a_missing_invite_records_nothing() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;

        let missing = app
            .request(
                Method::DELETE,
                &format!("/api/v1/orgs/{}/invites/{}", org.slug, Uuid::now_v7()),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await;
        assert_eq!(missing.status, 404);
        assert!(audit_rows(&app, "invite.revoked").await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invite_stores_the_hash_and_replaces_the_previous() {
        let app = TestApp::with_mailer().await;
        let (ada_id, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        let email = "guest@example.com";
        let ((first, second), logs) = capture_logs(async {
            let first = post_invite(&app, &ada, &org.slug, email, "member").await;
            let second = post_invite(&app, &ada, &org.slug, email, "member").await;
            let old = app
                .request(Method::GET, &format!("/api/auth/invites/{}", first.token))
                .send()
                .await;
            let current = app
                .request(Method::GET, &format!("/api/auth/invites/{}", second.token))
                .send()
                .await;
            assert_eq!(old.status, 404);
            assert_eq!(current.status, 200);
            wait_for_mail(&app, 2).await;
            (first, second)
        })
        .await;
        assert!(!logs.contains(&first.token), "{logs}");
        assert!(!logs.contains(&second.token), "{logs}");
        assert!(!logs.contains(email), "{logs}");
        assert!(second.url.starts_with("http://localhost:8080/invite/"));
        assert!(second.url.ends_with(&second.token));
        assert_eq!(second.invite.email, email);
        assert_eq!(second.invite.role, OrgRole::Member);
        assert_eq!(second.invite.invited_by.unwrap().id, ada_id);
        let sent = app.sent();
        assert_eq!(sent.len(), 2, "{logs}");
        assert_eq!(sent[0].to, email);
        assert_eq!(sent[1].to, email);
        assert!(sent[0].text.contains(&first.url), "{}", sent[0].text);
        assert!(sent[1].text.contains(&second.url), "{}", sent[1].text);
        let hashes: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM invites")
            .fetch_all(app.state.meta.reader())
            .await
            .unwrap();
        assert_eq!(hashes, vec![hash_token(&second.token)]);
        assert!(!hashes[0].contains(&second.token));
        assert_ne!(hashes[0], second.token);

        let listed: Page<Invite> = app
            .request(Method::GET, &format!("/api/v1/orgs/{}/invites", org.slug))
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await
            .json();
        assert_eq!(listed.data.len(), 1);
        assert_eq!(listed.data[0].id, second.invite.id);
        assert!(listed.next_cursor.is_none());
    }

    #[tokio::test]
    async fn an_admin_cannot_grant_owner_and_a_member_conflicts() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let (admin_id, admin) = signed_in(&app, "admin@example.com").await;
        let org = create_org(&app, &ada).await;
        add_member(&app, org.id, admin_id, OrgRole::Admin).await;

        let denied = send_invite(&app, &admin, &org.slug, "guest@example.com", "owner").await;
        assert_eq!(denied.status, 403);
        assert!(denied.problem().detail.is_none());

        let granted = post_invite(&app, &ada, &org.slug, "guest@example.com", "owner").await;
        assert_eq!(granted.invite.role, OrgRole::Owner);

        let member = send_invite(&app, &admin, &org.slug, "Ada@Example.com", "member").await;
        assert_eq!(member.status, 409);
        assert_eq!(member.problem().detail.as_deref(), Some("already a member"));

        let also = post_invite(&app, &admin, &org.slug, "bea@example.com", "member").await;
        let first: Page<Invite> = app
            .request(
                Method::GET,
                &format!("/api/v1/orgs/{}/invites?limit=1", org.slug),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await
            .json();
        assert_eq!(first.data.len(), 1);
        assert_eq!(first.data[0].id, also.invite.id);
        let cursor = first.next_cursor.unwrap();
        let second: Page<Invite> = app
            .request(
                Method::GET,
                &format!("/api/v1/orgs/{}/invites?limit=1&cursor={cursor}", org.slug),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await
            .json();
        assert_eq!(second.data.len(), 1);
        assert_eq!(second.data[0].id, granted.invite.id);
        assert!(second.next_cursor.is_none());
    }

    #[tokio::test]
    async fn seats_are_limited() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        set_limits(
            &app,
            org.id,
            "2026-01-01T00:00:00Z",
            &serde_json::json!({"max_seats": 1}),
        );

        let denied = send_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;
        assert_eq!(denied.status, 403, "{}", body(&denied));
        assert_eq!(denied.problem().code, ProblemCode::PlanLimit);
        assert_eq!(
            denied.problem().detail.as_deref(),
            Some("Your plan allows 1 seat.")
        );
        let viewer = send_invite(&app, &ada, &org.slug, "guest@example.com", "viewer").await;
        assert_eq!(viewer.status, 201, "{}", body(&viewer));

        set_limits(
            &app,
            org.id,
            "2026-01-01T00:01:00Z",
            &serde_json::json!({"max_seats": 2}),
        );
        let a = send_invite(&app, &ada, &org.slug, "a@example.com", "member").await;
        assert_eq!(a.status, 201, "{}", body(&a));
        let replaced = send_invite(&app, &ada, &org.slug, "a@example.com", "member").await;
        assert_eq!(replaced.status, 201, "{}", body(&replaced));
        let b = send_invite(&app, &ada, &org.slug, "b@example.com", "member").await;
        assert_eq!(b.status, 403, "{}", body(&b));
        assert_eq!(
            b.problem().detail.as_deref(),
            Some("Your plan allows 2 seats.")
        );
        let demoted = send_invite(&app, &ada, &org.slug, "a@example.com", "viewer").await;
        assert_eq!(demoted.status, 201, "{}", body(&demoted));
        let b = send_invite(&app, &ada, &org.slug, "b@example.com", "member").await;
        assert_eq!(b.status, 201, "{}", body(&b));
    }

    /// D-RL-5: an org creates at most 100 invitations per 24 h, and a refused attempt counts too.
    #[tokio::test]
    async fn invites_are_capped_per_org() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        for n in 0..100 {
            let email = format!("guest{n}@example.com");
            let response = send_invite(&app, &ada, &org.slug, &email, "viewer").await;
            assert_eq!(response.status, 201, "{}", body(&response));
        }
        let refused = send_invite(&app, &ada, &org.slug, "late@example.com", "viewer").await;
        assert_eq!(refused.status, 429, "{}", body(&refused));
        assert_eq!(refused.problem().code, ProblemCode::RateLimited);
        assert!(refused.header("retry-after").is_some());
    }

    #[tokio::test]
    async fn accept_after_the_limit_was_lowered() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        set_limits(
            &app,
            org.id,
            "2026-01-01T00:00:00Z",
            &serde_json::json!({"max_seats": 2}),
        );
        let guest_invite = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;
        let viewer_invite =
            post_invite(&app, &ada, &org.slug, "viewer@example.com", "viewer").await;
        set_limits(
            &app,
            org.id,
            "2026-01-01T00:01:00Z",
            &serde_json::json!({"max_seats": 1}),
        );

        let (_, guest) = signed_in(&app, "guest@example.com").await;
        let refused = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", guest_invite.token),
            )
            .header(header::COOKIE.as_str(), &guest)
            .send()
            .await;
        assert_eq!(refused.status, 403, "{}", body(&refused));
        assert_eq!(refused.problem().code, ProblemCode::PlanLimit);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("Your plan allows 1 seat.")
        );

        let (_, viewer) = signed_in(&app, "viewer@example.com").await;
        let accepted = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", viewer_invite.token),
            )
            .header(header::COOKIE.as_str(), &viewer)
            .send()
            .await;
        assert_eq!(accepted.status, 200, "{}", body(&accepted));
    }

    #[tokio::test]
    async fn preview_hides_expired_and_deleted_invites() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        insert_unverified(&app, "other@example.com").await;
        let guest = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;
        let other = post_invite(&app, &ada, &org.slug, "other@example.com", "viewer").await;

        let pending = app
            .request(Method::GET, &format!("/api/auth/invites/{}", guest.token))
            .send()
            .await;
        assert_eq!(pending.status, 200);
        let preview: InvitePreview = pending.json();
        assert!(!preview.account_exists);
        assert_eq!(preview.org.slug, org.slug);
        assert_eq!(preview.org.name, org.name);
        assert_eq!(preview.email, "guest@example.com");
        assert_eq!(preview.role, OrgRole::Member);

        let exists = app
            .request(Method::GET, &format!("/api/auth/invites/{}", other.token))
            .send()
            .await;
        assert_eq!(exists.status, 200);
        let preview: InvitePreview = exists.json();
        assert!(preview.account_exists);
        assert_eq!(preview.role, OrgRole::Viewer);

        let gone = app
            .request(
                Method::DELETE,
                &format!("/api/v1/orgs/{}/invites/{}", org.slug, guest.invite.id),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await;
        assert_eq!(gone.status, 204);
        let missing = app
            .request(Method::GET, &format!("/api/auth/invites/{}", guest.token))
            .send()
            .await;
        assert_eq!(missing.status, 404);
        let unknown = app
            .request(
                Method::DELETE,
                &format!("/api/v1/orgs/{}/invites/{}", org.slug, Uuid::now_v7()),
            )
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await;
        assert_eq!(unknown.status, 404);

        app.state.clock.advance(SEVEN_DAYS_AND_A_SECOND);
        let expired = app
            .request(Method::GET, &format!("/api/auth/invites/{}", other.token))
            .send()
            .await;
        assert_eq!(expired.status, 404);
        let listed: Page<Invite> = app
            .request(Method::GET, &format!("/api/v1/orgs/{}/invites", org.slug))
            .header(header::COOKIE.as_str(), &ada)
            .send()
            .await
            .json();
        assert!(listed.data.is_empty());
        assert!(listed.next_cursor.is_none());
    }

    #[tokio::test]
    async fn an_inactive_org_takes_no_member() {
        // Review 2026-11-15 #8: accept ignored the org's state.
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        let guest_id = insert_unverified(&app, "guest@example.com").await;
        let guest_cookie = cookie_pair(
            &start_session(
                &app.state,
                guest_id,
                None,
                None,
                crate::auth::session::SessionOrigin::Password,
            )
            .await
            .unwrap(),
        );
        let invite = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;
        let org_id = org.id.to_string();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE orgs SET state = 'deleting' WHERE id = ?")
                        .bind(org_id)
                        .execute(&mut *conn)
                        .await
                        .map_err(MetaError::from)
                })
            })
            .await
            .unwrap();
        let accepted = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::COOKIE.as_str(), &guest_cookie)
            .send()
            .await;
        assert_eq!(accepted.status, 404, "{}", body(&accepted));
    }

    /// Grants `org` these features through a signed org token, as the control plane does.
    fn grant_features(app: &TestApp, org: OrgId, features: &[&str]) {
        let token = crate::test_support::org_token(
            org,
            "2026-01-01T00:00:00Z",
            "2099-01-01T00:00:00Z",
            "2099-02-01T00:00:00Z",
            features,
            &serde_json::json!({}),
        );
        let defaults = app.state.entitlements.defaults().limits;
        let (granted, grant) = crate::entitlements::tokens::grant_from_token(
            &token,
            app.state.config.public_url.origin(),
            &defaults,
        )
        .expect("the test token verifies");
        app.state.entitlements.put_grant(granted, grant);
    }

    #[tokio::test]
    async fn accepting_an_old_invite_to_a_verified_domain_is_409_while_scim_is_on() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let org = create_org(&app, &ada).await;
        let org_id = org.id;
        let now = app.state.clock.now_ns();
        let guest_id = insert_unverified(&app, "guest@example.com").await;
        let guest_cookie = cookie_pair(
            &start_session(
                &app.state,
                guest_id,
                None,
                None,
                crate::auth::session::SessionOrigin::Password,
            )
            .await
            .unwrap(),
        );
        // The domain is verified, and the invite is made while SCIM is still off.
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::ee::org_sso::store::insert_domain(
                        conn,
                        &crate::ee::org_sso::store::DomainRow {
                            id: Uuid::now_v7(),
                            org_id,
                            domain: "example.com".to_owned(),
                            token: "golden-domain-token".to_owned(),
                            verified_at: Some(now),
                            last_checked_at: Some(now),
                            created_at: now,
                        },
                    )
                    .await
                })
            })
            .await
            .unwrap();
        let invite = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;

        // Enable SCIM with the feature after the invite exists.
        grant_features(&app, org_id, &["scim"]);
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::ee::scim::store::put_org_scim(conn, org_id, true, OrgRole::Viewer, now)
                        .await
                })
            })
            .await
            .unwrap();

        let accepted = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::COOKIE.as_str(), &guest_cookie)
            .send()
            .await;
        assert_eq!(accepted.status, 409, "{}", body(&accepted));
        assert_eq!(accepted.problem().code, ProblemCode::ScimManaged);
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM org_members WHERE org_id = ? AND user_id = ?")
                .bind(org_id.to_string())
                .bind(guest_id.to_string())
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        assert_eq!(members, 0, "a refused accept adds no membership");
    }

    #[tokio::test]
    async fn accept_checks_the_email_and_is_idempotent() {
        let app = TestApp::new().await;
        let (_, ada) = signed_in(&app, "ada@example.com").await;
        let (_, other) = signed_in(&app, "other@example.com").await;
        let org = create_org(&app, &ada).await;
        let guest_id = insert_unverified(&app, "guest@example.com").await;
        let guest_cookie = cookie_pair(
            &start_session(
                &app.state,
                guest_id,
                None,
                None,
                crate::auth::session::SessionOrigin::Password,
            )
            .await
            .unwrap(),
        );
        let invite = post_invite(&app, &ada, &org.slug, "guest@example.com", "member").await;

        let wrong = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::COOKIE.as_str(), &other)
            .send()
            .await;
        assert_eq!(wrong.status, 403);
        assert_eq!(wrong.problem().code, ProblemCode::Forbidden);
        assert_eq!(
            wrong.problem().detail.as_deref(),
            Some("this invitation is for another email address")
        );

        let created = app
            .request(Method::POST, "/api/v1/me/tokens")
            .header(header::COOKIE.as_str(), &guest_cookie)
            .json(&serde_json::json!({"name": "ci", "scopes": ["read", "write"]}))
            .send()
            .await;
        assert_eq!(created.status, 201, "{}", body(&created));
        let secret = created.json::<serde_json::Value>()["secret"]
            .as_str()
            .unwrap()
            .to_owned();
        let pat = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::AUTHORIZATION.as_str(), &format!("Bearer {secret}"))
            .send()
            .await;
        assert_eq!(pat.status, 403);

        let (accepted, logs) = capture_logs(async {
            let accepted = app
                .request(
                    Method::POST,
                    &format!("/api/auth/invites/{}/accept", invite.token),
                )
                .header(header::COOKIE.as_str(), &guest_cookie)
                .send()
                .await;
            let again = app
                .request(
                    Method::POST,
                    &format!("/api/auth/invites/{}/accept", invite.token),
                )
                .header(header::COOKIE.as_str(), &guest_cookie)
                .send()
                .await;
            assert_eq!(again.status, 200, "{}", body(&again));
            accepted
        })
        .await;
        assert!(!logs.contains(&invite.token), "{logs}");
        assert!(!logs.contains("guest@example.com"), "{logs}");
        assert_eq!(accepted.status, 200, "{}", body(&accepted));
        let membership: OrgMembership = accepted.json();
        assert_eq!(membership.id, org.id);
        assert_eq!(membership.slug, org.slug);
        assert_eq!(membership.role, OrgRole::Member);
        // The first accept added the membership; the repeat was already a member.
        assert_eq!(audit_rows(&app, "invite.accepted").await.len(), 1);
        let again: OrgMembership = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", invite.token),
            )
            .header(header::COOKIE.as_str(), &guest_cookie)
            .send()
            .await
            .json();
        assert_eq!(again.role, OrgRole::Member);
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM org_members WHERE org_id = ? AND user_id = ?")
                .bind(org.id.to_string())
                .bind(guest_id.to_string())
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        assert_eq!(members, 1);
        let verified: Option<i64> =
            sqlx::query_scalar("SELECT email_verified_at FROM users WHERE id = ?")
                .bind(guest_id.to_string())
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        assert!(verified.is_some());
        let hidden = app
            .request(Method::GET, &format!("/api/auth/invites/{}", invite.token))
            .send()
            .await;
        assert_eq!(hidden.status, 404);
        app.state.clock.advance(Duration::from_secs(61));

        let existing = post_invite(&app, &ada, &org.slug, "viewer@example.com", "admin").await;
        let viewer_id = insert_unverified(&app, "viewer@example.com").await;
        add_member(&app, org.id, viewer_id, OrgRole::Viewer).await;
        let viewer_cookie = cookie_pair(
            &start_session(
                &app.state,
                viewer_id,
                None,
                None,
                crate::auth::session::SessionOrigin::Password,
            )
            .await
            .unwrap(),
        );
        let kept = app
            .request(
                Method::POST,
                &format!("/api/auth/invites/{}/accept", existing.token),
            )
            .header(header::COOKIE.as_str(), &viewer_cookie)
            .send()
            .await;
        assert_eq!(kept.status, 200, "{}", body(&kept));
        let kept: OrgMembership = kept.json();
        assert_eq!(kept.role, OrgRole::Viewer);
    }
}
