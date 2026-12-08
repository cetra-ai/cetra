//! Auth routes: config, setup, login, logout, signup, and the current user (spec 08, D144).
#![cfg_attr(not(test), allow(dead_code))]

use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use uuid::Uuid;

use crate::api::account::{
    AuthConfig, ForgotPasswordRequest, LoginRequest, Me, OrgMembership, OrgRole, Project,
    ResendVerificationRequest, ResetPasswordRequest, SetupRequest, SetupResponse, SignupPolicy,
    SignupRequest, SignupResponse, User, VerifyEmailRequest,
};
use crate::api::common::{FieldError, Problem, ProblemCode};
use crate::audit::catalog::{AuthAction, InviteAction, SignupMethod};
use crate::audit::{self, Actor, Event, TargetKind, Via};
use crate::auth::password::check_policy;
use crate::auth::principal::{self, Principal};
use crate::auth::reset::{ResetError, mint_reset, reset_link_tx, verification_link};
use crate::auth::roles::org_role_str;
use crate::auth::secret::{constant_time_eq, hash_token, is_opaque_token};
use crate::auth::session::{
    SessionOrigin, append_session_cookies, clear_cookie, resolve_cookie_header, start_session,
};
use crate::bootstrap::{self, BootstrapError};
use crate::email::Email;
use crate::entitlements::{over_limit, plan_limit};
use crate::http::AppState;
use crate::http::access::{Access, RouteDef};
use crate::http::client_ip::ClientIp;
use crate::http::error::{self, ApiError};
use crate::meta::email_verifications;
use crate::meta::invites;
use crate::meta::members;
use crate::meta::orgs::orgs_of_user;
use crate::meta::password_resets::{delete_user_resets, use_reset, valid_reset};
use crate::meta::personal_tokens::revoke_user_tokens;
use crate::meta::users::EmailVerifiedVia;
use crate::meta::users::{self, UserRow, normalize_email};
use crate::meta::web_sessions::{delete_session, delete_user_sessions};

/// Auth routes. CSRF still applies to every POST under `/api/auth/` (D141).
pub(crate) fn routes() -> Vec<RouteDef> {
    vec![
        RouteDef {
            method: axum::http::Method::GET,
            path: "/api/auth/config",
            access: Access::Public,
            documented: true,
            handler: get(config),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/setup",
            access: Access::Public,
            documented: true,
            handler: post(setup),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/login",
            access: Access::Public,
            documented: true,
            handler: post(login),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/logout",
            access: Access::Public,
            documented: true,
            handler: post(logout),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/signup",
            access: Access::Public,
            documented: true,
            handler: post(signup),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/password/forgot",
            access: Access::Public,
            documented: true,
            handler: post(forgot_password),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/password/reset",
            access: Access::Public,
            documented: true,
            handler: post(reset_password),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/email/verify",
            access: Access::Public,
            documented: true,
            handler: post(verify_email),
        },
        RouteDef {
            method: axum::http::Method::POST,
            path: "/api/auth/email/verify/resend",
            access: Access::Public,
            documented: true,
            handler: post(resend_verification),
        },
        RouteDef {
            method: axum::http::Method::GET,
            path: "/api/auth/me",
            access: Access::User {
                session_only: false,
            },
            documented: true,
            handler: get(me),
        },
    ]
}

async fn config(State(state): State<AppState>) -> Result<error::Json<AuthConfig>, ApiError> {
    let users = users::count_users(state.meta.reader()).await?;
    Ok(error::Json(AuthConfig {
        setup_required: users == 0,
        password_enabled: !state.config.auth.disable_password,
        signup: state.config.auth.signup,
        providers: state.providers.list(),
        smtp_enabled: state.mailer.is_some(),
        email_verification_required: state.config.auth.require_email_verification,
        org_create_allowed: state.config.orgs.user_create,
        org_create_url: state.config.orgs.create_url.clone(),
        sso_discovery: state.org_sso.discovery_enabled(),
        analytics: state.analytics.posthog_enabled(),
        feedback_enabled: state.config.feedback_email.is_some()
            && state.mailer.is_some()
            && !state.config.restore_mode,
    }))
}

async fn setup(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ctx: audit::Ctx,
    headers: HeaderMap,
    error::Json(body): error::Json<SetupRequest>,
) -> Result<Response, ApiError> {
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    if state.config.auth.disable_password {
        return Ok(forbidden(Some(
            "password setup is disabled; use an identity provider",
        )));
    }
    let Some(expected) = state.setup.token().map_err(bootstrap_error)? else {
        return Err(ApiError::Conflict {
            detail: "already set up",
        });
    };
    if !constant_time_eq(&expected, &body.setup_token) {
        return Ok(forbidden(None));
    }
    let email = normalize_email(&body.email).map_err(|_| field_error("email", "invalid email"))?;
    check_policy(&body.password, &email)
        .map_err(|error| field_error("password", &error.to_string()))?;
    let name = optional_name(body.name)?;
    let org_name = trimmed_name("org_name", &body.org_name)?;
    let project_name = trimmed_name("project_name", &body.project_name)?;
    let created = bootstrap::create_setup(
        &state,
        email,
        name,
        &body.password,
        org_name,
        project_name,
        Some(ctx),
    )
    .await
    .map_err(bootstrap_error)?;
    let Some(created) = created else {
        return Err(ApiError::Conflict {
            detail: "already set up",
        });
    };
    state.setup.clear().map_err(bootstrap_error)?;
    let user_id = created.created.user.id;
    let cookie = start_session(
        &state,
        user_id,
        headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
        Some(ip),
        SessionOrigin::Password,
    )
    .await?;
    let trace_completion_timeout_s = created.created.project.completion_timeout_s();
    let response = SetupResponse {
        user: user_view(&created.created.user),
        org: OrgMembership {
            id: created.created.org.id,
            slug: created.created.org.slug,
            name: created.created.org.name,
            role: OrgRole::Owner,
        },
        project: Project {
            id: created.created.project.id,
            org_id: created.created.project.org_id,
            slug: created.created.project.slug,
            name: created.created.project.name,
            retention_days: created.created.project.retention_days,
            trace_completion_timeout_s,
            genai_log_events: None,
            last_ingest_at: None,
            slug_changeable: None,
            role: Some(OrgRole::Owner),
            created_at: created.created.project.created_at,
        },
        secret_key: created.secret_key,
        secret_key_prefix: created.secret_key_prefix,
    };
    let mut http = (StatusCode::CREATED, error::Json(response)).into_response();
    append_session_cookies(http.headers_mut(), &state, cookie);
    Ok(http)
}

async fn login(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ctx: audit::Ctx,
    headers: HeaderMap,
    error::Json(body): error::Json<LoginRequest>,
) -> Result<Response, ApiError> {
    let Ok(email) = normalize_email(&body.email) else {
        return Err(ApiError::Unauthorized);
    };
    let now = state.clock.now_ns();
    state
        .limits
        .login
        .check(&(ip, email.clone()), now)
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    if crate::ee::sso_enforcement::requires_sso(&state, &email) {
        return Err(ApiError::Forbidden {
            code: ProblemCode::SsoRequired,
        });
    }
    let user = users::user_by_email(state.meta.reader(), &email).await?;
    let locked = state.limits.lockout.is_locked(&email, now);
    let disabled = user.as_ref().is_some_and(|user| user.disabled_at.is_some());
    let stored_hash = user.as_ref().and_then(|user| user.password_hash.clone());
    // Locked, unknown, password-less, and disabled accounts all verify once and
    // then answer the same 401. A wrong password of a real account is the only
    // failure that counts toward lockout (D145). The hasher borrow ends before
    // the lockout map is touched.
    let verified = {
        let hasher = state.passwords().await?;
        if locked || disabled || stored_hash.is_none() {
            hasher
                .verify(&body.password, None)
                .await
                .map_err(auth_error)?;
            None
        } else {
            let verified = hasher
                .verify(&body.password, stored_hash.as_deref())
                .await
                .map_err(auth_error)?;
            verified.ok.then_some(verified.needs_rehash)
        }
    };
    let accepted = if verified.is_none() && !locked && !disabled && stored_hash.is_some() {
        state.limits.lockout.record_failure(&email, now);
        None
    } else {
        verified
    };
    let Some(user) = user else {
        audit_login_failed(&state, &ctx, None).await;
        return Err(ApiError::Unauthorized);
    };
    let Some(needs_rehash) = accepted else {
        audit_login_failed(&state, &ctx, Some(user.id)).await;
        return Err(ApiError::Unauthorized);
    };
    // Checked after the password verifies, so a wrong password reveals nothing (D-P-58).
    if crate::ee::org_sso::enforces(&state, &user.email) && !user.is_instance_admin {
        return Err(ApiError::Forbidden {
            code: ProblemCode::SsoRequired,
        });
    }
    // Password login is off for everyone but instance admins, who are never linked to
    // an identity (D148, D-S-3). Checked after the password verifies, like the block above.
    if state.config.auth.disable_password && !user.is_instance_admin {
        return Err(ApiError::Forbidden {
            code: ProblemCode::Forbidden,
        });
    }
    if state.config.auth.require_email_verification && user.email_verified_at.is_none() {
        return Err(ApiError::Forbidden {
            code: ProblemCode::EmailNotVerified,
        });
    }
    if needs_rehash {
        let password_hash = {
            let hasher = state.passwords().await?;
            hasher.hash(&body.password).await.map_err(auth_error)?
        };
        let user_id = user.id;
        state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    users::set_password_hash(conn, user_id, Some(&password_hash), now).await
                })
            })
            .await?;
    }
    state.limits.lockout.clear(&email);
    let me = me_from(&state, &user).await?;
    let cookie = session_cookie(&state, user.id, &headers, Some(ip)).await?;
    Ok(json_cookie(&state, StatusCode::OK, &me, cookie))
}

async fn logout(
    State(state): State<AppState>,
    ctx: audit::Ctx,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let now = state.clock.now_ns();
    if let Some((row, _)) = resolve_cookie_header(&state, &headers, now).await? {
        let actor = Actor::User {
            id: row.user.id,
            via: Via::Session,
            credential_id: None,
        };
        let hash = row.hash;
        state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    delete_session(conn, &hash).await?;
                    audit::record(
                        conn,
                        &ctx.with_actor(actor),
                        Event::new(AuthAction::Logout),
                        now,
                    )
                    .await
                })
            })
            .await?;
    }
    let mut response = StatusCode::NO_CONTENT.into_response();
    response
        .headers_mut()
        .insert(axum::http::header::SET_COOKIE, clear_cookie(&state));
    Ok(response)
}

async fn reset_password(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ctx: audit::Ctx,
    error::Json(body): error::Json<ResetPasswordRequest>,
) -> Result<Response, ApiError> {
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    if !is_opaque_token(&body.token) {
        return Err(invalid_link());
    }
    let token_hash = hash_token(&body.token);
    let now = state.clock.now_ns();
    let Some(user_id) = valid_reset(state.meta.reader(), &token_hash, now).await? else {
        return Err(invalid_link());
    };
    let Some(user) = users::user_by_id(state.meta.reader(), user_id).await? else {
        return Err(invalid_link());
    };
    if crate::ee::sso_enforcement::requires_sso(&state, &user.email)
        || (crate::ee::org_sso::enforces(&state, &user.email) && !user.is_instance_admin)
    {
        return Err(ApiError::Forbidden {
            code: ProblemCode::SsoRequired,
        });
    }
    // Only instance admins set a password while password login is off (D-S-3); the token
    // stays unused.
    if state.config.auth.disable_password && !user.is_instance_admin {
        return Err(ApiError::Forbidden {
            code: ProblemCode::Forbidden,
        });
    }
    check_policy(&body.password, &user.email)
        .map_err(|error| field_error("password", &error.to_string()))?;
    let password_hash = {
        let hasher = state.passwords().await?;
        hasher.hash(&body.password).await.map_err(auth_error)?
    };
    let email = user.email.clone();
    let consumed = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let Some(id) = use_reset(conn, &token_hash, now).await? else {
                    return Ok(None);
                };
                users::set_password_hash(conn, id, Some(&password_hash), now).await?;
                delete_user_sessions(conn, id, None).await?;
                delete_user_resets(conn, id).await?;
                let hashes = revoke_user_tokens(conn, id, now).await?;
                let actor = Actor::User {
                    id,
                    via: Via::Session,
                    credential_id: None,
                };
                audit::record(
                    conn,
                    &ctx.with_actor(actor),
                    Event::new(AuthAction::PasswordReset).target(TargetKind::User, id),
                    now,
                )
                .await?;
                Ok(Some((id, hashes)))
            })
        })
        .await?;
    let Some((_, hashes)) = consumed else {
        return Err(invalid_link());
    };
    for hash in hashes {
        state.pat_cache.evict(&hash);
    }
    state.limits.lockout.clear(&email);
    Ok(StatusCode::NO_CONTENT.into_response())
}

fn invalid_link() -> ApiError {
    ApiError::BadRequest {
        detail: Some("invalid or expired link".to_owned()),
        errors: Vec::new(),
    }
}

fn email_not_configured() -> ApiError {
    ApiError::BadRequest {
        detail: Some("email is not configured".to_owned()),
        errors: Vec::new(),
    }
}

fn reset_error(error: ResetError) -> ApiError {
    match error {
        ResetError::Auth(error) => auth_error(error),
        ResetError::Meta(error) => ApiError::from(error),
    }
}

/// One token from the per-email mail budget. `false` means this send is skipped.
fn mail_allowed(state: &AppState, email: &str, now: i64) -> bool {
    state
        .limits
        .email_mail
        .check(&email.to_owned(), now)
        .is_ok()
}

fn send_mail(state: &AppState, to: String, message: Email) {
    if let Some(mailer) = &state.mailer {
        mailer.send_in_background(to, message);
    }
}

async fn forgot_password(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ctx: audit::Ctx,
    error::Json(body): error::Json<ForgotPasswordRequest>,
) -> Result<Response, ApiError> {
    if state.mailer.is_none() {
        return Err(email_not_configured());
    }
    if state.config.auth.disable_password {
        return Err(ApiError::Forbidden {
            code: ProblemCode::Forbidden,
        });
    }
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    let Ok(email) = normalize_email(&body.email) else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let now = state.clock.now_ns();
    if let Some(user) = users::user_by_email(state.meta.reader(), &email).await?
        && user.disabled_at.is_none()
        && !crate::ee::sso_enforcement::requires_sso(&state, &email)
        && !(crate::ee::org_sso::enforces(&state, &email) && !user.is_instance_admin)
        && mail_allowed(&state, &email, now)
    {
        let minted = mint_reset(&state.config.public_url, now).map_err(auth_error)?;
        let url = minted.url.clone();
        let user_id = user.id;
        state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    reset_link_tx(conn, &minted, user_id, now).await?;
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(AuthAction::PasswordResetRequested)
                            .target(TargetKind::User, user_id),
                        now,
                    )
                    .await
                })
            })
            .await?;
        send_mail(&state, email, Email::PasswordReset { url });
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn verify_email(
    State(state): State<AppState>,
    ctx: audit::Ctx,
    error::Json(body): error::Json<VerifyEmailRequest>,
) -> Result<Response, ApiError> {
    if !is_opaque_token(&body.token) {
        return Err(invalid_link());
    }
    let token_hash = hash_token(&body.token);
    let now = state.clock.now_ns();
    let consumed = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let Some(id) =
                    email_verifications::use_verification(conn, &token_hash, now).await?
                else {
                    return Ok(None);
                };
                users::set_email_verified(conn, id, now, EmailVerifiedVia::MailToken).await?;
                let actor = Actor::User {
                    id,
                    via: Via::Session,
                    credential_id: None,
                };
                audit::record(
                    conn,
                    &ctx.with_actor(actor),
                    Event::new(AuthAction::EmailVerified).target(TargetKind::User, id),
                    now,
                )
                .await?;
                Ok(Some(()))
            })
        })
        .await?;
    if consumed.is_none() {
        return Err(invalid_link());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn resend_verification(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    error::Json(body): error::Json<ResendVerificationRequest>,
) -> Result<Response, ApiError> {
    if state.mailer.is_none() {
        return Err(email_not_configured());
    }
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    let Ok(email) = normalize_email(&body.email) else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    let now = state.clock.now_ns();
    if let Some(user) = users::user_by_email(state.meta.reader(), &email).await?
        && user.disabled_at.is_none()
        && user.email_verified_at.is_none()
        && mail_allowed(&state, &email, now)
    {
        let url = verification_link(&state.meta, &state.config.public_url, user.id, now)
            .await
            .map_err(reset_error)?;
        send_mail(&state, email, Email::VerifyEmail { url });
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

enum InvitedSignup {
    User(UserRow),
    Missing,
    /// The org's seat limit, which the invitation's role would exceed.
    OverLimit(u64),
}

async fn pending_signup_invite(
    state: &AppState,
    token: &str,
    email: &str,
) -> Result<String, ApiError> {
    if !is_opaque_token(token) {
        return Err(field_error("invite_token", "invalid or expired invitation"));
    }
    let hash = hash_token(token);
    let Some((invite, _)) =
        invites::invite_by_hash(state.meta.reader(), &hash, state.clock.now_ns()).await?
    else {
        return Err(field_error("invite_token", "invalid or expired invitation"));
    };
    if invite.email != email {
        return Err(field_error("email", "does not match the invitation"));
    }
    if crate::ee::sso_enforcement::requires_sso(state, email)
        || crate::ee::org_sso::enforces(state, email)
    {
        return Err(ApiError::Forbidden {
            code: ProblemCode::SsoRequired,
        });
    }
    Ok(hash)
}

async fn signup(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    ctx: audit::Ctx,
    headers: HeaderMap,
    error::Json(body): error::Json<SignupRequest>,
) -> Result<Response, ApiError> {
    state
        .limits
        .ip_forms
        .check(&ip, state.clock.now_ns())
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;
    if state.config.auth.disable_password {
        return Err(ApiError::Forbidden {
            code: ProblemCode::Forbidden,
        });
    }
    if state.config.auth.signup == SignupPolicy::Disabled {
        return Ok(forbidden(Some("sign-up is disabled")));
    }
    if body.invite_token.is_none() && state.config.auth.signup == SignupPolicy::InviteOnly {
        return Ok(forbidden(Some("sign-up requires an invitation")));
    }
    let email = normalize_email(&body.email).map_err(|_| field_error("email", "invalid email"))?;
    let invited_hash = if let Some(token) = body.invite_token.as_deref() {
        Some(pending_signup_invite(&state, token, &email).await?)
    } else {
        if !state.config.auth.signup_domains.is_empty()
            && !domain_listed(&state.config.auth.signup_domains, &email)
        {
            return Err(ApiError::Forbidden {
                code: ProblemCode::Forbidden,
            });
        }
        if crate::ee::sso_enforcement::requires_sso(&state, &email)
            || crate::ee::org_sso::enforces(&state, &email)
        {
            return Err(ApiError::Forbidden {
                code: ProblemCode::SsoRequired,
            });
        }
        None
    };
    check_policy(&body.password, &email)
        .map_err(|error| field_error("password", &error.to_string()))?;
    let name = optional_name(body.name)?;
    let password_hash = {
        let hasher = state.passwords().await?;
        hasher.hash(&body.password).await.map_err(auth_error)?
    };
    let now = state.clock.now_ns();
    if let Some(hash) = invited_hash {
        let email_for_insert = email;
        let name_for_insert = name;
        let limits_state = state.clone();
        let created = state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let Some((pending, org)) = invites::invite_by_hash_tx(conn, &hash, now).await?
                    else {
                        return Ok(InvitedSignup::Missing);
                    };
                    if org.state != "active" {
                        return Ok(InvitedSignup::Missing);
                    }
                    if pending.email != email_for_insert {
                        return Ok(InvitedSignup::Missing);
                    }
                    if pending.role != OrgRole::Viewer {
                        let max_seats = limits_state
                            .entitlements
                            .resolve(pending.org_id, now)
                            .limits
                            .max_seats;
                        if let Some(limit) = max_seats {
                            let seats = members::seat_members_tx(conn, pending.org_id).await?;
                            if over_limit(Some(limit), seats, 1) {
                                return Ok(InvitedSignup::OverLimit(limit));
                            }
                        }
                    }
                    let user = users::insert_user(
                        conn,
                        users::NewUser {
                            email: email_for_insert,
                            name: name_for_insert,
                            password_hash: Some(password_hash),
                            email_verified_at: Some(now),
                            email_verified_via: Some(EmailVerifiedVia::Invite),
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await?;
                    members::add_org_member(conn, pending.org_id, user.id, pending.role, now)
                        .await?;
                    invites::mark_accepted(conn, pending.id, now).await?;
                    let actor = Actor::User {
                        id: user.id,
                        via: Via::Session,
                        credential_id: None,
                    };
                    let ctx = ctx.with_actor(actor);
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(AuthAction::Signup {
                            method: SignupMethod::Invitation,
                        })
                        .target(TargetKind::User, user.id),
                        now,
                    )
                    .await?;
                    audit::record(
                        conn,
                        &ctx,
                        Event::new(InviteAction::Accepted {
                            role: org_role_str(pending.role),
                        })
                        .org(pending.org_id)
                        .target(TargetKind::Invite, pending.id),
                        now,
                    )
                    .await?;
                    Ok(InvitedSignup::User(user))
                })
            })
            .await?;
        let user = match created {
            InvitedSignup::User(user) => user,
            InvitedSignup::Missing => {
                return Err(field_error("invite_token", "invalid or expired invitation"));
            }
            InvitedSignup::OverLimit(limit) => {
                return Err(plan_limit(limit, ("seat", "seats")));
            }
        };
        let me = me_from(&state, &user).await?;
        let cookie = session_cookie(&state, user.id, &headers, Some(ip)).await?;
        let response = SignupResponse {
            me: Some(me),
            verification_required: false,
        };
        return Ok(json_cookie(&state, StatusCode::CREATED, &response, cookie));
    }
    let email_for_insert = email.clone();
    let name_for_insert = name.clone();
    let user = state
        .meta
        .write(move |conn| {
            Box::pin(async move {
                let user = users::insert_user(
                    conn,
                    users::NewUser {
                        email: email_for_insert,
                        name: name_for_insert,
                        password_hash: Some(password_hash),
                        email_verified_at: None,
                        email_verified_via: None,
                        is_instance_admin: false,
                    },
                    now,
                )
                .await?;
                let actor = Actor::User {
                    id: user.id,
                    via: Via::Session,
                    credential_id: None,
                };
                audit::record(
                    conn,
                    &ctx.with_actor(actor),
                    Event::new(AuthAction::Signup {
                        method: SignupMethod::Password,
                    })
                    .target(TargetKind::User, user.id),
                    now,
                )
                .await?;
                Ok(user)
            })
        })
        .await?;
    if state.config.auth.require_email_verification {
        let url = verification_link(&state.meta, &state.config.public_url, user.id, now)
            .await
            .map_err(reset_error)?;
        send_mail(&state, user.email, Email::VerifyEmail { url });
        let response = SignupResponse {
            me: None,
            verification_required: true,
        };
        return Ok((StatusCode::CREATED, error::Json(response)).into_response());
    }
    let me = me_from(&state, &user).await?;
    let cookie = session_cookie(&state, user.id, &headers, Some(ip)).await?;
    let response = SignupResponse {
        me: Some(me),
        verification_required: false,
    };
    Ok(json_cookie(&state, StatusCode::CREATED, &response, cookie))
}

async fn me(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<error::Json<Me>, ApiError> {
    let user = principal::session_user(&principal)?;
    let Some(row) = users::user_by_id(state.meta.reader(), user.id).await? else {
        return Err(ApiError::Unauthorized);
    };
    Ok(error::Json(me_from(&state, &row).await?))
}

async fn me_from(state: &AppState, user: &UserRow) -> Result<Me, ApiError> {
    let orgs = orgs_of_user(state.meta.reader(), user.id).await?;
    Ok(Me {
        user: user_view(user),
        orgs: orgs
            .into_iter()
            .map(|(org, role)| OrgMembership {
                id: org.id,
                slug: org.slug,
                name: org.name,
                role,
            })
            .collect(),
    })
}

async fn session_cookie(
    state: &AppState,
    user_id: Uuid,
    headers: &HeaderMap,
    ip: Option<std::net::IpAddr>,
) -> Result<axum::http::HeaderValue, ApiError> {
    start_session(
        state,
        user_id,
        headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok()),
        ip,
        SessionOrigin::Password,
    )
    .await
}

fn json_cookie(
    state: &AppState,
    status: StatusCode,
    body: &impl serde::Serialize,
    cookie: axum::http::HeaderValue,
) -> Response {
    let mut response = (status, error::Json(body)).into_response();
    append_session_cookies(response.headers_mut(), state, cookie);
    response
}

pub(crate) fn domain_listed(domains: &[String], email: &str) -> bool {
    let Some(domain) = email.split_once('@').map(|(_, domain)| domain) else {
        return false;
    };
    domains.iter().any(|item| item == domain)
}

/// Records a failed sign-in of a known account, at most once a minute (plan P-4). An unknown
/// account has no id, so it keeps its tracing line and writes no row. A failed write is logged,
/// and the login still answers 401.
async fn audit_login_failed(state: &AppState, ctx: &audit::Ctx, user_id: Option<Uuid>) {
    let Some(user_id) = user_id else {
        tracing::info!(target: "audit", account = "unknown", "login failed");
        return;
    };
    if let Err(error) =
        audit::record_login_failed(&state.meta, ctx, user_id, state.clock.now_ns()).await
    {
        tracing::error!(error = %error, "audit write failed");
    }
}

fn auth_error(error: crate::auth::AuthError) -> ApiError {
    ApiError::Internal(Box::new(error))
}

fn user_view(user: &UserRow) -> User {
    User {
        id: user.id,
        email: user.email.clone(),
        name: user.name.clone(),
        is_instance_admin: user.is_instance_admin,
        email_verified: user.email_verified_at.is_some(),
        has_password: user.password_hash.is_some(),
    }
}

fn optional_name(value: Option<String>) -> Result<Option<String>, ApiError> {
    match value {
        None => Ok(None),
        Some(name) => Ok(Some(trimmed_name("name", &name)?)),
    }
}

fn trimmed_name(field: &str, value: &str) -> Result<String, ApiError> {
    let name = value.trim();
    let length = name.chars().count();
    if !(1..=100).contains(&length) {
        return Err(field_error(field, "must be 1 to 100 characters"));
    }
    Ok(name.to_owned())
}

fn field_error(field: &str, message: &str) -> ApiError {
    ApiError::BadRequest {
        detail: None,
        errors: vec![FieldError {
            field: field.to_owned(),
            message: message.to_owned(),
            position: None,
        }],
    }
}

fn forbidden(detail: Option<&str>) -> Response {
    error::problem_response(&Problem::new(
        ProblemCode::Forbidden,
        detail.map(str::to_owned),
    ))
}

fn bootstrap_error(error: BootstrapError) -> ApiError {
    match error {
        BootstrapError::Meta(error) => ApiError::from(error),
        other => ApiError::Internal(Box::new(other)),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::account::{AuthProvider, OrgRole, SignupPolicy};
    use crate::api::common::ProblemCode;
    use crate::auth::secret::hash_token;
    use crate::config::Secret;
    use crate::meta::members::org_role;
    use crate::meta::projects::project_by_slugs;
    use crate::meta::users::{count_users, user_by_email};
    use crate::test_support::mock_idp::MockIdp;
    use crate::test_support::{
        TestApp, TestResponse, assert_logs_clean, capture_logs, configure_org_sso, license_key,
        make_instance_admin, org_sso_app, org_sso_app_with, second_org, set_limits,
    };

    const PASSWORD: &str = "cetra-ok-1";

    #[tokio::test]
    async fn restore_mode_lists_no_identity_providers() {
        let base = "http://127.0.0.1:9";
        let github = |config: &mut crate::config::ServerConfig| {
            config.auth.github = Some(crate::config::GithubAuth {
                client_id: "gh".to_owned(),
                client_secret: Secret::new("gh-secret".to_owned()),
                link_existing_by_email: true,
            });
        };
        let app = TestApp::with_github(base, github).await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert_eq!(config.providers.len(), 1);

        let app = TestApp::with_github(base, |config| {
            github(config);
            config.restore_mode = true;
        })
        .await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(config.providers.is_empty());
    }

    fn body(token: &str, password: &str) -> serde_json::Value {
        serde_json::json!({
            "setup_token": token,
            "email": "ada@example.com",
            "password": password,
            "name": " Ada ",
            "org_name": " Acme ",
            "project_name": " Support bot ",
        })
    }

    async fn prepared() -> (TestApp, String) {
        let app = TestApp::new().await;
        let (prepared, logs) = capture_logs(bootstrap::prepare(&app.state)).await;
        prepared.unwrap();
        let token = app.state.setup.token().unwrap().expect("setup token");
        assert_eq!(logs.matches(&token).count(), 1, "{logs}");
        assert!(
            logs.contains("setup required: open http://localhost:8080/setup?token="),
            "{logs}"
        );
        (app, token)
    }

    #[tokio::test]
    async fn setup_creates_the_admin_and_a_second_call_conflicts() {
        let (app, token) = prepared().await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(config.setup_required);
        assert!(config.password_enabled);
        assert_eq!(config.signup, SignupPolicy::InviteOnly);
        assert!(config.providers.is_empty());
        assert!(!config.smtp_enabled);
        assert!(!config.email_verification_required);

        let rejected = app
            .request(Method::POST, "/api/auth/setup")
            .json(&body("not-the-token", PASSWORD))
            .send()
            .await;
        assert_eq!(rejected.status, 403);

        let created = app
            .request(Method::POST, "/api/auth/setup")
            .json(&body(&token, PASSWORD))
            .send()
            .await;
        assert_eq!(created.status, 201);
        let cookie = created.headers.get(axum::http::header::SET_COOKIE).unwrap();
        let cookie = cookie.to_str().unwrap();
        assert!(
            cookie.contains(&format!("{}=", cetra_core::cetra_name!("_session"))),
            "{cookie}"
        );
        let response: SetupResponse = created.json();
        assert!(response.user.is_instance_admin);
        assert_eq!(response.user.email, "ada@example.com");
        assert_eq!(response.user.name.as_deref(), Some("Ada"));
        assert_eq!(response.org.role, OrgRole::Owner);
        assert_eq!(response.org.slug, "acme");
        assert_eq!(response.project.slug, "support-bot");
        assert_eq!(response.project.role, Some(OrgRole::Owner));
        assert!(response.secret_key_prefix.len() < response.secret_key.len());
        assert!(response.secret_key.starts_with(&response.secret_key_prefix));

        let user = user_by_email(app.state.meta.reader(), "ada@example.com")
            .await
            .unwrap()
            .unwrap();
        assert!(user.is_instance_admin);
        assert_eq!(user.email_verified_at, Some(app.state.clock.now_ns()));
        assert!(user.password_hash.unwrap().starts_with("$argon2id$"));
        assert_eq!(
            org_role(app.state.meta.reader(), response.org.id, user.id)
                .await
                .unwrap(),
            Some(OrgRole::Owner)
        );
        assert!(
            project_by_slugs(app.state.meta.reader(), "acme", "support-bot")
                .await
                .unwrap()
                .is_some()
        );
        let (hash, prefix, name, scopes): (String, String, String, String) =
            sqlx::query_as("SELECT key_hash, prefix, name, scopes FROM api_keys")
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        assert_eq!(hash, hash_token(&response.secret_key));
        assert_eq!(prefix, response.secret_key_prefix);
        assert_eq!(name, "setup");
        assert_eq!(scopes, r#"["ingest","read","write"]"#);
        let stored = format!("{hash}{prefix}{name}{scopes}");
        assert!(!stored.contains(&response.secret_key));
        let sessions: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions WHERE user_id = ?")
                .bind(user.id.to_string())
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        assert_eq!(sessions, 1);

        let again: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(!again.setup_required);
        let second = app
            .request(Method::POST, "/api/auth/setup")
            .json(&body(&token, PASSWORD))
            .send()
            .await;
        assert_eq!(second.status, 409);
        assert_eq!(second.problem().detail.as_deref(), Some("already set up"));
    }

    #[tokio::test]
    async fn two_setups_at_once_create_one_admin() {
        let (app, token) = prepared().await;
        let payload = body(&token, PASSWORD);
        let (left, right) = tokio::join!(
            app.request(Method::POST, "/api/auth/setup")
                .json(&payload)
                .send(),
            app.request(Method::POST, "/api/auth/setup")
                .json(&payload)
                .send(),
        );
        let mut statuses = [left.status.as_u16(), right.status.as_u16()];
        statuses.sort_unstable();
        assert_eq!(statuses, [201, 409]);
        assert_eq!(count_users(app.state.meta.reader()).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn a_weak_password_is_a_field_error_and_is_not_logged() {
        let (app, token) = prepared().await;
        let password = "nope-nope";
        let response = assert_logs_clean(&[password, "ada@example.com"], async {
            app.request(Method::POST, "/api/auth/setup")
                .json(&body(&token, password))
                .send()
                .await
        })
        .await;
        assert_eq!(response.status, 400);
        let problem = response.problem();
        assert_eq!(problem.errors.len(), 1);
        assert_eq!(problem.errors[0].field, "password");
        assert_eq!(problem.errors[0].message, "password is too short");
        let text = String::from_utf8_lossy(&response.body);
        assert!(!text.contains(password), "{text}");
        assert_eq!(count_users(app.state.meta.reader()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn password_setup_can_be_disabled() {
        let app = TestApp::with_config(|config| config.auth.disable_password = true).await;
        bootstrap::prepare(&app.state).await.unwrap();
        let response = app
            .request(Method::POST, "/api/auth/setup")
            .json(&body("token", PASSWORD))
            .send()
            .await;
        assert_eq!(response.status, 403);
        let problem = response.problem();
        assert_eq!(problem.code, ProblemCode::Forbidden);
        assert_eq!(
            problem.detail.as_deref(),
            Some("password setup is disabled; use an identity provider")
        );
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(!config.password_enabled);
    }

    use std::net::IpAddr;
    use std::time::Duration;

    use crate::api::account::{LoginRequest, Me, SignupRequest, SignupResponse};
    use crate::auth::password::Hasher;
    use crate::meta::members::add_org_member;
    use crate::meta::orgs::insert_org_with_derived_slug;
    use crate::meta::users::{NewUser, insert_user, set_disabled};
    use cetra_core::ids::OrgId;

    fn login_body(email: &str, password: &str) -> LoginRequest {
        LoginRequest {
            email: email.to_owned(),
            password: password.to_owned(),
        }
    }

    fn signup_body(email: &str, password: &str, name: Option<&str>) -> SignupRequest {
        SignupRequest {
            email: email.to_owned(),
            password: password.to_owned(),
            name: name.map(str::to_owned),
            invite_token: None,
        }
    }

    fn session_cookie(response: &TestResponse) -> String {
        let set = response
            .headers
            .get(axum::http::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        set.split(';').next().unwrap().to_owned()
    }

    fn verifies(app: &TestApp) -> u64 {
        app.state
            .password_hasher
            .get()
            .map(Hasher::verify_count)
            .unwrap_or(0)
    }

    async fn insert_account(
        app: &TestApp,
        email: &str,
        password: Option<&str>,
        verified: bool,
    ) -> Uuid {
        let hash = match password {
            Some(password) => Some(
                app.state
                    .passwords()
                    .await
                    .unwrap()
                    .hash(password)
                    .await
                    .unwrap(),
            ),
            None => None,
        };
        let email = email.to_owned();
        let now = app.state.clock.now_ns();
        let verified_at = verified.then_some(now);
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    insert_user(
                        conn,
                        NewUser {
                            email,
                            name: Some("Ada".to_owned()),
                            password_hash: hash,
                            email_verified_at: verified_at,
                            email_verified_via: verified_at.map(|_| EmailVerifiedVia::MailToken),
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await
                })
            })
            .await
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn login_sets_a_cookie_and_me_returns_the_user() {
        let app = TestApp::new().await;
        let user_id = insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let org =
                        insert_org_with_derived_slug(conn, OrgId::new_v7(), "Acme", now).await?;
                    add_org_member(conn, org.id, user_id, OrgRole::Owner, now).await?;
                    Ok(org)
                })
            })
            .await
            .unwrap();
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("Ada@Example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, 200);
        let cookie = session_cookie(&logged_in);
        let me: Me = logged_in.json();
        assert_eq!(me.user.email, "ada@example.com");
        assert_eq!(me.user.name.as_deref(), Some("Ada"));
        assert!(me.user.email_verified);
        assert!(me.user.has_password);
        assert_eq!(me.orgs.len(), 1);
        assert_eq!(me.orgs[0].slug, "acme");
        assert_eq!(me.orgs[0].role, OrgRole::Owner);
        let again: Me = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &cookie)
            .send()
            .await
            .json();
        assert_eq!(again, me);
    }

    #[tokio::test]
    async fn a_second_failed_login_within_a_minute_writes_no_row() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let first = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "not-the-password"))
            .send()
            .await;
        assert_eq!(first.status, 401);
        app.state.clock.advance(Duration::from_secs(10));
        let second = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "not-the-password"))
            .send()
            .await;
        assert_eq!(second.status, 401);

        let failures: Vec<String> = sqlx::query_scalar(
            "SELECT outcome FROM audit_events WHERE action = 'auth.login_failed'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(failures, vec!["failure".to_owned()]);
    }

    #[tokio::test]
    async fn failed_logins_answer_the_same_and_each_verifies_once() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let disabled = insert_account(&app, "off@example.com", Some(PASSWORD), true).await;
        insert_account(&app, "sso@example.com", None, true).await;
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move { set_disabled(conn, disabled, Some(now), now).await })
            })
            .await
            .unwrap();
        for _ in 0..20 {
            app.state
                .limits
                .lockout
                .record_failure("locked@example.com", now);
        }
        insert_account(&app, "locked@example.com", Some(PASSWORD), true).await;

        let cases = [
            login_body("missing@example.com", PASSWORD),
            login_body("ada@example.com", "not-the-password"),
            login_body("off@example.com", PASSWORD),
            login_body("sso@example.com", PASSWORD),
            login_body("locked@example.com", PASSWORD),
        ];
        let mut bodies = Vec::new();
        for case in cases {
            let before = verifies(&app);
            let response = app
                .request(Method::POST, "/api/auth/login")
                .json(&case)
                .send()
                .await;
            assert_eq!(
                response.status,
                401,
                "{}",
                String::from_utf8_lossy(&response.body)
            );
            assert_eq!(verifies(&app) - before, 1);
            bodies.push(response.body);
        }
        for body in &bodies[1..] {
            assert_eq!(body, &bodies[0]);
        }
        let before = verifies(&app);
        let invalid = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("not-an-email", PASSWORD))
            .send()
            .await;
        assert_eq!(invalid.status, 401);
        assert_eq!(invalid.body, bodies[0]);
        assert_eq!(verifies(&app), before);
    }

    #[tokio::test]
    async fn lockout_and_the_login_rate_limit() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let mut failures = 0;
        while failures < 20 {
            let response = app
                .request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", "not-the-password"))
                .send()
                .await;
            if response.status == 429 {
                app.state.clock.advance(Duration::from_secs(60));
                continue;
            }
            assert_eq!(response.status, 401);
            failures += 1;
        }
        app.state.clock.advance(Duration::from_secs(60));
        let other: IpAddr = "127.0.0.2".parse().unwrap();
        let locked = app
            .request(Method::POST, "/api/auth/login")
            .peer(other)
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(locked.status, 401);
        app.state.clock.advance(Duration::from_secs(15 * 60));
        let opened = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(opened.status, 200);

        let limited = TestApp::new().await;
        insert_account(&limited, "ada@example.com", Some(PASSWORD), true).await;
        for _ in 0..10 {
            let response = limited
                .request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", "not-the-password"))
                .send()
                .await;
            assert_eq!(response.status, 401);
        }
        let blocked = limited
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "not-the-password"))
            .send()
            .await;
        assert_eq!(blocked.status, 429);
        assert_eq!(
            blocked
                .headers
                .get(axum::http::header::RETRY_AFTER)
                .unwrap()
                .to_str()
                .unwrap(),
            "6"
        );
        let elsewhere = limited
            .request(Method::POST, "/api/auth/login")
            .peer(other)
            .json(&login_body("ada@example.com", "not-the-password"))
            .send()
            .await;
        assert_eq!(elsewhere.status, 401);
    }

    #[tokio::test]
    async fn an_sso_domain_refuses_known_and_unknown_accounts() {
        let app = TestApp::with_config(|config| {
            config.auth.enforce_sso_domains = vec!["example.com".to_owned()];
            config.license_key = Some(Secret::new(license_key(&["sso_enforcement"])));
        })
        .await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let before = verifies(&app);
        for email in ["ada@example.com", "missing@example.com"] {
            let response = app
                .request(Method::POST, "/api/auth/login")
                .json(&login_body(email, PASSWORD))
                .send()
                .await;
            assert_eq!(response.status, 403);
            assert_eq!(response.problem().code, ProblemCode::SsoRequired);
        }
        assert_eq!(verifies(&app), before);
    }

    #[tokio::test]
    async fn email_not_verified_requires_the_right_password() {
        let app = TestApp::with_config(|config| {
            config.auth.require_email_verification = true;
            config.auth.signup = SignupPolicy::Open;
        })
        .await;
        let created = app
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(created.status, 201);
        assert!(
            created
                .headers
                .get(axum::http::header::SET_COOKIE)
                .is_none()
        );
        let body: SignupResponse = created.json();
        assert!(body.me.is_none());
        assert!(body.verification_required);
        let wrong = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "not-the-password"))
            .send()
            .await;
        assert_eq!(wrong.status, 401);
        assert_eq!(wrong.problem().code, ProblemCode::Unauthorized);
        let right = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(right.status, 403);
        assert_eq!(right.problem().code, ProblemCode::EmailNotVerified);
    }

    #[tokio::test]
    async fn a_weaker_hash_is_replaced_on_login() {
        let app = TestApp::new().await;
        let hash = weak_hash(PASSWORD);
        assert!(hash.contains(",t=1,"));
        let email = "ada@example.com".to_owned();
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    insert_user(
                        conn,
                        NewUser {
                            email,
                            name: None,
                            password_hash: Some(hash),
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
        let response = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(response.status, 200);
        let stored: String = sqlx::query_scalar("SELECT password_hash FROM users")
            .fetch_one(app.state.meta.reader())
            .await
            .unwrap();
        assert!(stored.contains(",t=2,"), "{stored}");
        assert!(!stored.contains(",t=1,"), "{stored}");
    }

    #[tokio::test]
    async fn logout_deletes_the_session() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        let cookie = session_cookie(&logged_in);
        let gone = app
            .request(Method::POST, "/api/auth/logout")
            .header("cookie", &cookie)
            .send()
            .await;
        assert_eq!(gone.status, 204);
        let cleared = gone
            .headers
            .get(axum::http::header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cleared.contains("Max-Age=0"), "{cleared}");
        let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM web_sessions")
            .fetch_one(app.state.meta.reader())
            .await
            .unwrap();
        assert_eq!(sessions, 0);
        let me = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &cookie)
            .send()
            .await;
        assert_eq!(me.status, 401);
    }

    #[tokio::test]
    async fn signup_follows_the_policy_and_rejects_a_duplicate() {
        let disabled =
            TestApp::with_config(|config| config.auth.signup = SignupPolicy::Disabled).await;
        let closed = disabled
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(closed.status, 403);
        assert_eq!(
            closed.problem().detail.as_deref(),
            Some("sign-up is disabled")
        );

        let invited = TestApp::new().await;
        let needs_invite = invited
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(needs_invite.status, 403);
        assert_eq!(
            needs_invite.problem().detail.as_deref(),
            Some("sign-up requires an invitation")
        );

        let passwords_off =
            TestApp::with_config(|config| config.auth.disable_password = true).await;
        let refused = passwords_off
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(refused.status, 403);
        assert_eq!(refused.problem().code, ProblemCode::Forbidden);
        assert!(refused.problem().detail.is_none());
        let login_refused = passwords_off
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(login_refused.status, 401);
        assert_eq!(login_refused.problem().code, ProblemCode::Unauthorized);

        let open = TestApp::with_config(|config| {
            config.auth.signup = SignupPolicy::Open;
            config.auth.signup_domains = vec!["example.com".to_owned(), "sso.example".to_owned()];
            config.auth.enforce_sso_domains = vec!["sso.example".to_owned()];
            config.license_key = Some(Secret::new(license_key(&["sso_enforcement"])));
        })
        .await;
        let outside = open
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@other.test", PASSWORD, None))
            .send()
            .await;
        assert_eq!(outside.status, 403);
        assert_eq!(outside.problem().code, ProblemCode::Forbidden);
        let sso = open
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@sso.example", PASSWORD, Some("Ada")))
            .send()
            .await;
        assert_eq!(sso.status, 403);
        assert_eq!(sso.problem().code, ProblemCode::SsoRequired);
        let created = open
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("Ada@Example.com", PASSWORD, Some(" Ada ")))
            .send()
            .await;
        assert_eq!(created.status, 201);
        let cookie = session_cookie(&created);
        let response: SignupResponse = created.json();
        assert!(!response.verification_required);
        let me = response.me.unwrap();
        assert_eq!(me.user.email, "ada@example.com");
        assert_eq!(me.user.name.as_deref(), Some("Ada"));
        assert!(!me.user.is_instance_admin);
        assert!(me.orgs.is_empty());
        let me_again: Me = open
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &cookie)
            .send()
            .await
            .json();
        assert_eq!(me_again.user.id, me.user.id);
        let duplicate = open
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ADA@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(duplicate.status, 409);
        assert_eq!(
            duplicate.problem().detail.as_deref(),
            Some("email already registered")
        );
        let long_name = "n".repeat(101);
        let named = open
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("bea@example.com", PASSWORD, Some(&long_name)))
            .send()
            .await;
        assert_eq!(named.status, 400);
        assert_eq!(named.problem().errors[0].field, "name");
    }

    #[tokio::test]
    async fn a_weak_signup_password_is_a_field_error() {
        let app = TestApp::with_config(|config| config.auth.signup = SignupPolicy::Open).await;
        let password = "nope-nope";
        let response = assert_logs_clean(&[password, "ada@example.com"], async {
            app.request(Method::POST, "/api/auth/signup")
                .json(&signup_body("ada@example.com", password, None))
                .send()
                .await
        })
        .await;
        assert_eq!(response.status, 400);
        assert_eq!(response.problem().errors[0].field, "password");
        assert_eq!(
            response.problem().errors[0].message,
            "password is too short"
        );
        assert!(!String::from_utf8_lossy(&response.body).contains(password));
        assert_eq!(count_users(app.state.meta.reader()).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn login_without_origin_is_forbidden_and_passwords_are_not_logged() {
        let app = TestApp::new().await;
        let user_id = insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let missing_origin = app
            .request(Method::POST, "/api/auth/login")
            .origin(None)
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(missing_origin.status, 403);
        assert_eq!(
            missing_origin.problem().detail.as_deref(),
            Some("origin check failed")
        );
        let failed = assert_logs_clean(&[PASSWORD, "ada@example.com"], async {
            app.request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", "not-the-password"))
                .send()
                .await
        })
        .await;
        assert_eq!(failed.status, 401);
        let failures: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT outcome, target_id, actor_kind FROM audit_events \
             WHERE action = 'auth.login_failed'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            failures,
            vec![(
                "failure".to_owned(),
                Some(user_id.to_string()),
                "anonymous".to_owned()
            )]
        );
        let (_, unknown_logs) = capture_logs(async {
            app.request(Method::POST, "/api/auth/login")
                .json(&login_body("missing@example.com", PASSWORD))
                .send()
                .await
        })
        .await;
        assert!(unknown_logs.contains("login failed"), "{unknown_logs}");
        assert!(unknown_logs.contains("unknown"), "{unknown_logs}");
        assert!(
            !unknown_logs.contains("missing@example.com"),
            "{unknown_logs}"
        );
        assert!(!unknown_logs.contains(PASSWORD), "{unknown_logs}");
        let failures: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM audit_events WHERE action = 'auth.login_failed'",
        )
        .fetch_one(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(failures, 1, "an unknown account writes no row");
        let (logged_in, logs) = capture_logs(async {
            app.request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", PASSWORD))
                .send()
                .await
        })
        .await;
        assert_eq!(logged_in.status, 200, "{logs}");
        assert!(!logs.contains(PASSWORD), "{logs}");
        assert!(!logs.contains("ada@example.com"), "{logs}");
        let logins: Vec<(Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT actor_id, via, ip FROM audit_events WHERE action = 'auth.login'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            logins,
            vec![(
                Some(user_id.to_string()),
                Some("session".to_owned()),
                Some("127.0.0.1".to_owned())
            )]
        );
    }

    fn weak_hash(password: &str) -> String {
        use argon2::password_hash::PasswordHasher as _;
        use argon2::{Algorithm, Argon2, Params, Version};

        let params = Params::new(19_456, 1, 1, None).unwrap();
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
        let salt = crate::auth::secret::random_bytes(16).unwrap();
        argon2
            .hash_password_with_salt(password.as_bytes(), &salt)
            .unwrap()
            .to_string()
    }

    fn sync_clock(app: &TestApp) {
        let now = crate::clock::Clock::System.now_ns();
        let crate::clock::Clock::Manual(nanos) = &app.state.clock else {
            panic!("test clock");
        };
        nanos.store(now, std::sync::atomic::Ordering::Relaxed);
    }

    fn reset_token(url: &str) -> &str {
        url.split("token=").nth(1).expect("reset url")
    }

    #[tokio::test]
    async fn password_reset_replaces_the_password_and_drops_sessions() {
        let app = TestApp::new().await;
        sync_clock(&app);
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, 200);
        let cookie = session_cookie(&logged_in);
        let url = crate::admin::reset_password(&app.state.config, "ada@example.com")
            .await
            .unwrap();
        let token = reset_token(&url).to_owned();
        let reset = assert_logs_clean(
            &[&token, PASSWORD, "cetra-ok-2", "ada@example.com"],
            async {
                app.request(Method::POST, "/api/auth/password/reset")
                    .json(&serde_json::json!({ "token": &token, "password": "cetra-ok-2" }))
                    .send()
                    .await
            },
        )
        .await;
        assert_eq!(
            reset.status,
            204,
            "{}",
            String::from_utf8_lossy(&reset.body)
        );
        let me = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &cookie)
            .send()
            .await;
        assert_eq!(me.status, 401);
        let old = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(old.status, 401);
        let fresh = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "cetra-ok-2"))
            .send()
            .await;
        assert_eq!(fresh.status, 200);
        let again = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": token, "password": "cetra-ok-2" }))
            .send()
            .await;
        assert_eq!(again.status, 400);
        assert_eq!(
            again.problem().detail.as_deref(),
            Some("invalid or expired link")
        );
    }

    #[tokio::test]
    async fn password_reset_revokes_personal_access_tokens() {
        let app = TestApp::new().await;
        sync_clock(&app);
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, 200);
        let cookie = session_cookie(&logged_in);
        let created = app
            .request(Method::POST, "/api/v1/me/tokens")
            .header("cookie", &cookie)
            .json(&serde_json::json!({ "name": "laptop", "scopes": ["read"] }))
            .send()
            .await;
        assert_eq!(created.status, 201);
        let secret = created.json::<serde_json::Value>()["secret"]
            .as_str()
            .expect("secret")
            .to_owned();
        let bearer = format!("Bearer {secret}");
        // Use the token once so that it is in the PAT cache before the reset.
        let before = app
            .request(Method::GET, "/api/auth/me")
            .header("authorization", &bearer)
            .send()
            .await;
        assert_eq!(before.status, 200);
        let url = crate::admin::reset_password(&app.state.config, "ada@example.com")
            .await
            .unwrap();
        let token = reset_token(&url).to_owned();
        let reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": &token, "password": "cetra-ok-2" }))
            .send()
            .await;
        assert_eq!(reset.status, 204);
        let after = app
            .request(Method::GET, "/api/auth/me")
            .header("authorization", &bearer)
            .send()
            .await;
        assert_eq!(after.status, 401);
    }

    #[tokio::test]
    async fn expired_reset_link_is_rejected_and_a_weak_password_is_not_consumed() {
        let app = TestApp::new().await;
        sync_clock(&app);
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let url = crate::admin::reset_password(&app.state.config, "ada@example.com")
            .await
            .unwrap();
        app.state.clock.advance(Duration::from_secs(3600 + 5));
        let expired = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({
                "token": reset_token(&url),
                "password": "cetra-ok-2",
            }))
            .send()
            .await;
        assert_eq!(expired.status, 400);
        assert_eq!(
            expired.problem().detail.as_deref(),
            Some("invalid or expired link")
        );
        let still = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(still.status, 200);

        let fresh = TestApp::new().await;
        sync_clock(&fresh);
        insert_account(&fresh, "ada@example.com", Some(PASSWORD), true).await;
        let shaped = fresh
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": "nope", "password": "cetra-ok-2" }))
            .send()
            .await;
        assert_eq!(shaped.status, 400);
        let url = crate::admin::reset_password(&fresh.state.config, "ada@example.com")
            .await
            .unwrap();
        let token = reset_token(&url);
        let weak = fresh
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": token, "password": "nope-nope" }))
            .send()
            .await;
        assert_eq!(weak.status, 400);
        assert_eq!(weak.problem().errors[0].field, "password");
        let accepted = fresh
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": token, "password": "cetra-ok-2" }))
            .send()
            .await;
        assert_eq!(
            accepted.status,
            204,
            "{}",
            String::from_utf8_lossy(&accepted.body)
        );
        let logged_in = fresh
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "cetra-ok-2"))
            .send()
            .await;
        assert_eq!(logged_in.status, 200);
    }

    #[tokio::test]
    async fn reset_unlocks_a_locked_email() {
        let app = TestApp::new().await;
        sync_clock(&app);
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let now = app.state.clock.now_ns();
        for _ in 0..20 {
            app.state
                .limits
                .lockout
                .record_failure("ada@example.com", now);
        }
        assert!(app.state.limits.lockout.is_locked("ada@example.com", now));
        let url = crate::admin::reset_password(&app.state.config, "ada@example.com")
            .await
            .unwrap();
        let reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({
                "token": reset_token(&url),
                "password": "cetra-ok-2",
            }))
            .send()
            .await;
        assert_eq!(reset.status, 204);
        assert!(!app.state.limits.lockout.is_locked("ada@example.com", now));
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "cetra-ok-2"))
            .send()
            .await;
        assert_eq!(logged_in.status, 200);
    }

    #[tokio::test]
    async fn instance_admins_log_in_with_a_password_when_password_login_is_off() {
        let app = TestApp::with_config(|config| config.auth.disable_password = true).await;
        let admin = insert_account(&app, "root@example.com", Some(PASSWORD), true).await;
        make_instance_admin(&app, admin).await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;

        let admin_login = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("root@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(admin_login.status, 200);
        let cookie = session_cookie(&admin_login);
        let me = app
            .request(Method::GET, "/api/auth/me")
            .header(axum::http::header::COOKIE.as_str(), &cookie)
            .send()
            .await;
        assert_eq!(me.status, 200);

        let ada_login = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(ada_login.status, 403);
        assert_eq!(ada_login.problem().code, ProblemCode::Forbidden);
        assert!(ada_login.problem().detail.is_none());

        let before = verifies(&app);
        let ada_wrong = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "wrong-password-1"))
            .send()
            .await;
        assert_eq!(ada_wrong.status, 401);
        assert_eq!(ada_wrong.problem().code, ProblemCode::Unauthorized);
        assert_eq!(verifies(&app), before + 1, "the password is checked first");

        let admin_wrong = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("root@example.com", "wrong-password-1"))
            .send()
            .await;
        assert_eq!(admin_wrong.status, 401);

        let missing = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("missing@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(missing.status, 401);

        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(!config.password_enabled);
    }

    #[tokio::test]
    async fn only_instance_admins_reset_a_password_when_password_login_is_off() {
        let app = TestApp::with_config(|config| config.auth.disable_password = true).await;
        let bad = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": "nope", "password": "new-cetra-1" }))
            .send()
            .await;
        assert_eq!(bad.status, 400);
        assert_eq!(
            bad.problem().detail.as_deref(),
            Some("invalid or expired link")
        );

        let ada = insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let admin = insert_account(&app, "root@example.com", Some(PASSWORD), true).await;
        make_instance_admin(&app, admin).await;

        let now = app.state.clock.now_ns();
        let ada_token = crate::auth::secret::new_opaque_token().expect("token");
        let ada_hash = ada_token.hash.clone();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::password_resets::insert_reset(
                        conn,
                        &ada_hash,
                        ada,
                        now,
                        now + 3_600_000_000_000,
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let ada_reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({
                "token": ada_token.plaintext,
                "password": "new-cetra-1",
            }))
            .send()
            .await;
        assert_eq!(ada_reset.status, 403);
        assert_eq!(ada_reset.problem().code, ProblemCode::Forbidden);
        let ada_old = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(ada_old.status, 403);

        let admin_token = crate::auth::secret::new_opaque_token().expect("token");
        let admin_hash = admin_token.hash.clone();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::password_resets::insert_reset(
                        conn,
                        &admin_hash,
                        admin,
                        now,
                        now + 3_600_000_000_000,
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let admin_reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({
                "token": admin_token.plaintext,
                "password": "new-cetra-1",
            }))
            .send()
            .await;
        assert_eq!(admin_reset.status, 204);
        let new_login = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("root@example.com", "new-cetra-1"))
            .send()
            .await;
        assert_eq!(new_login.status, 200);
        let old_login = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("root@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(old_login.status, 401);
    }

    #[tokio::test]
    async fn signup_with_an_invite_verifies_and_skips_the_domain_list() {
        let app = TestApp::with_config(|config| {
            config.auth.signup_domains = vec!["example.com".to_owned()];
            config.auth.enforce_sso_domains = vec!["sso.example".to_owned()];
            config.license_key = Some(Secret::new(license_key(&["sso_enforcement"])));
        })
        .await;
        let (cookie, slug) = invite_owner(&app).await;
        let invited = invite_of(&app, &cookie, &slug, "guest@other.test", "member").await;
        let (created, logs) = capture_logs(async {
            app.request(Method::POST, "/api/auth/signup")
                .json(&serde_json::json!({
                    "email": "guest@other.test",
                    "password": PASSWORD,
                    "invite_token": invited.token,
                }))
                .send()
                .await
        })
        .await;
        assert!(!logs.contains(&invited.token), "{logs}");
        assert!(!logs.contains("guest@other.test"), "{logs}");
        assert_eq!(created.status, 201, "{}", text(&created));
        let response: SignupResponse = created.json();
        assert!(!response.verification_required);
        let me = response.me.unwrap();
        assert_eq!(me.user.email, "guest@other.test");
        assert_eq!(me.orgs.len(), 1);
        assert_eq!(me.orgs[0].slug, slug);
        assert_eq!(me.orgs[0].role, OrgRole::Member);
        let stored = user_by_email(app.state.meta.reader(), "guest@other.test")
            .await
            .unwrap()
            .unwrap();
        assert!(stored.email_verified_at.is_some());
        let spent = app
            .request(Method::GET, &format!("/api/auth/invites/{}", invited.token))
            .send()
            .await;
        assert_eq!(spent.status, 404);
        app.state.clock.advance(Duration::from_secs(61));

        let mismatch = invite_of(&app, &cookie, &slug, "second@other.test", "viewer").await;
        let wrong = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "someone@other.test",
                "password": PASSWORD,
                "invite_token": mismatch.token,
            }))
            .send()
            .await;
        assert_eq!(wrong.status, 400);
        assert_eq!(wrong.problem().errors[0].field, "email");
        assert_eq!(
            wrong.problem().errors[0].message,
            "does not match the invitation"
        );
        let still = app
            .request(
                Method::GET,
                &format!("/api/auth/invites/{}", mismatch.token),
            )
            .send()
            .await;
        assert_eq!(still.status, 200);
        app.state.clock.advance(Duration::from_secs(61));

        let sso = invite_of(&app, &cookie, &slug, "ada@sso.example", "member").await;
        let blocked = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "ada@sso.example",
                "password": PASSWORD,
                "invite_token": sso.token,
            }))
            .send()
            .await;
        assert_eq!(blocked.status, 403);
        assert_eq!(blocked.problem().code, ProblemCode::SsoRequired);
        app.state.clock.advance(Duration::from_secs(61));

        insert_account(&app, "taken@other.test", None, false).await;
        let duplicate = invite_of(&app, &cookie, &slug, "taken@other.test", "member").await;
        let conflict = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "taken@other.test",
                "password": PASSWORD,
                "invite_token": duplicate.token,
            }))
            .send()
            .await;
        assert_eq!(conflict.status, 409);
        let kept = app
            .request(
                Method::GET,
                &format!("/api/auth/invites/{}", duplicate.token),
            )
            .send()
            .await;
        assert_eq!(kept.status, 200);

        let closed =
            TestApp::with_config(|config| config.auth.signup = SignupPolicy::Disabled).await;
        let (closed_cookie, closed_slug) = invite_owner(&closed).await;
        let closed_invite = invite_of(
            &closed,
            &closed_cookie,
            &closed_slug,
            "guest@other.test",
            "member",
        )
        .await;
        let refused = closed
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "guest@other.test",
                "password": PASSWORD,
                "invite_token": closed_invite.token,
            }))
            .send()
            .await;
        assert_eq!(refused.status, 403);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("sign-up is disabled")
        );
        let unused = closed
            .request(
                Method::GET,
                &format!("/api/auth/invites/{}", closed_invite.token),
            )
            .send()
            .await;
        assert_eq!(unused.status, 200);

        let open = TestApp::with_config(|config| config.auth.signup = SignupPolicy::Open).await;
        let bad = open
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "ada@example.com",
                "password": PASSWORD,
                "invite_token": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            }))
            .send()
            .await;
        assert_eq!(bad.status, 400);
        assert_eq!(bad.problem().errors[0].field, "invite_token");
        assert_eq!(count_users(open.state.meta.reader()).await.unwrap(), 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn signup_with_invite_respects_seats() {
        let app = TestApp::new().await;
        let (cookie, slug) = invite_owner(&app).await;
        let member = invite_of(&app, &cookie, &slug, "guest@other.test", "member").await;
        let viewer = invite_of(&app, &cookie, &slug, "viewer@other.test", "viewer").await;
        let org = crate::meta::orgs::org_by_slug(app.state.meta.reader(), &slug)
            .await
            .unwrap()
            .unwrap();
        set_limits(
            &app,
            org.id,
            "2026-01-01T00:00:00Z",
            &serde_json::json!({"max_seats": 1}),
        );

        let refused = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "guest@other.test",
                "password": PASSWORD,
                "invite_token": member.token,
            }))
            .send()
            .await;
        assert_eq!(refused.status, 403, "{}", text(&refused));
        assert_eq!(refused.problem().code, ProblemCode::PlanLimit);
        assert_eq!(
            refused.problem().detail.as_deref(),
            Some("Your plan allows 1 seat.")
        );
        assert!(
            user_by_email(app.state.meta.reader(), "guest@other.test")
                .await
                .unwrap()
                .is_none()
        );

        let joined = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "viewer@other.test",
                "password": PASSWORD,
                "invite_token": viewer.token,
            }))
            .send()
            .await;
        assert_eq!(joined.status, 201, "{}", text(&joined));
    }

    async fn invite_owner(app: &TestApp) -> (String, String) {
        let now = app.state.clock.now_ns();
        let (user_id, slug) = app
            .state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let user = insert_user(
                        conn,
                        NewUser {
                            email: "ada@example.com".to_owned(),
                            name: None,
                            password_hash: None,
                            email_verified_at: Some(now),
                            email_verified_via: Some(EmailVerifiedVia::MailToken),
                            is_instance_admin: false,
                        },
                        now,
                    )
                    .await?;
                    let org =
                        insert_org_with_derived_slug(conn, OrgId::new_v7(), "Acme", now).await?;
                    add_org_member(conn, org.id, user.id, OrgRole::Owner, now).await?;
                    Ok((user.id, org.slug))
                })
            })
            .await
            .unwrap();
        let cookie = start_session(&app.state, user_id, None, None, SessionOrigin::Password)
            .await
            .unwrap();
        let pair = cookie
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        (pair, slug)
    }

    async fn invite_of(
        app: &TestApp,
        cookie: &str,
        slug: &str,
        email: &str,
        role: &str,
    ) -> PostedInvite {
        let response = app
            .request(Method::POST, &format!("/api/v1/orgs/{slug}/invites"))
            .header("cookie", cookie)
            .json(&serde_json::json!({ "email": email, "role": role }))
            .send()
            .await;
        assert_eq!(response.status, 201, "{}", text(&response));
        let created: crate::api::invites::CreatedInvite = response.json();
        let token = created.accept_url.rsplit('/').next().unwrap().to_owned();
        PostedInvite { token }
    }

    struct PostedInvite {
        token: String,
    }

    fn text(response: &TestResponse) -> String {
        String::from_utf8_lossy(&response.body).into_owned()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn forgot_password_sends_one_reset_and_hides_the_account() {
        let app = TestApp::with_mailer().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let ((known, unknown), logs) = capture_logs(async {
            let known = post_forgot(&app, "ada@example.com").await;
            let unknown = post_forgot(&app, "missing@example.com").await;
            wait_mail(&app, 1).await;
            (known, unknown)
        })
        .await;
        assert_eq!(known.status, 204, "{}", text(&known));
        same_response(&known, &unknown);
        let token = link_token(&app.sent()[0].text);
        assert!(app.sent()[0].text.contains("/reset?token="));
        assert_eq!(app.sent()[0].to, "ada@example.com");
        assert!(!logs.contains("ada@example.com"), "{logs}");
        assert!(!logs.contains("missing@example.com"), "{logs}");
        assert!(!logs.contains(&token), "{logs}");

        let reset = assert_logs_clean(
            &[&token, PASSWORD, "cetra-ok-2", "ada@example.com"],
            async {
                app.request(Method::POST, "/api/auth/password/reset")
                    .json(&serde_json::json!({ "token": token, "password": "cetra-ok-2" }))
                    .send()
                    .await
            },
        )
        .await;
        assert_eq!(reset.status, 204, "{}", text(&reset));
        let old = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(old.status, 401);
        let fresh = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", "cetra-ok-2"))
            .send()
            .await;
        assert_eq!(fresh.status, 200);

        post_forgot(&app, "ada@example.com").await;
        post_forgot(&app, "ada@example.com").await;
        wait_mail(&app, 3).await;
        app.state.clock.advance(Duration::from_secs(61));
        let limited = post_forgot(&app, "ada@example.com").await;
        assert_eq!(limited.status, 204, "{}", text(&limited));
        assert_eq!(settle_mail(&app).await, 3);

        let malformed = post_forgot(&app, "not-an-email").await;
        assert_eq!(malformed.status, 204);
        let off = insert_account(&app, "off@example.com", Some(PASSWORD), true).await;
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move { set_disabled(conn, off, Some(now), now).await })
            })
            .await
            .unwrap();
        let disabled = post_forgot(&app, "off@example.com").await;
        assert_eq!(disabled.status, 204);
        assert_eq!(settle_mail(&app).await, 3);
    }

    #[tokio::test]
    async fn forgot_password_is_uniform_when_email_is_unconfigured() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let known = post_forgot(&app, "ada@example.com").await;
        let unknown = post_forgot(&app, "missing@example.com").await;
        assert_eq!(known.status, 400);
        assert_eq!(known.problem().code, ProblemCode::BadRequest);
        assert_eq!(
            known.problem().detail.as_deref(),
            Some("email is not configured")
        );
        same_response(&known, &unknown);
        let resent = post_resend(&app, "ada@example.com").await;
        let resent_unknown = post_resend(&app, "missing@example.com").await;
        same_response(&known, &resent);
        same_response(&resent, &resent_unknown);
        assert!(app.sent().is_empty());
    }

    #[tokio::test]
    async fn forgot_password_is_forbidden_when_password_login_is_disabled() {
        let app = TestApp::with_mailer_config(|config| config.auth.disable_password = true).await;
        let known = post_forgot(&app, "ada@example.com").await;
        let unknown = post_forgot(&app, "missing@example.com").await;
        assert_eq!(known.status, 403);
        assert_eq!(known.problem().code, ProblemCode::Forbidden);
        same_response(&known, &unknown);
        assert!(app.sent().is_empty());

        let root = insert_account(&app, "root@example.com", Some(PASSWORD), true).await;
        make_instance_admin(&app, root).await;
        let admin_forgot = post_forgot(&app, "root@example.com").await;
        assert_eq!(admin_forgot.status, 403);
        assert!(app.sent().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn email_verification_blocks_login_until_the_link_is_used() {
        let app = TestApp::with_mailer_config(|config| {
            config.auth.require_email_verification = true;
            config.auth.signup = SignupPolicy::Open;
        })
        .await;
        let (tokens, logs) = capture_logs(async {
            let created = app
                .request(Method::POST, "/api/auth/signup")
                .json(&signup_body("ada@example.com", PASSWORD, None))
                .send()
                .await;
            assert_eq!(created.status, 201, "{}", text(&created));
            assert!(
                created
                    .headers
                    .get(axum::http::header::SET_COOKIE)
                    .is_none()
            );
            let body: SignupResponse = created.json();
            assert!(body.me.is_none());
            assert!(body.verification_required);
            wait_mail(&app, 1).await;
            let first = link_token(&app.sent()[0].text);
            assert!(app.sent()[0].text.contains("/verify?token="));

            let blocked = app
                .request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", PASSWORD))
                .send()
                .await;
            assert_eq!(blocked.status, 403);
            assert_eq!(blocked.problem().code, ProblemCode::EmailNotVerified);

            let resent = post_resend(&app, "ada@example.com").await;
            assert_eq!(resent.status, 204, "{}", text(&resent));
            wait_mail(&app, 2).await;
            let second = link_token(&app.sent()[1].text);
            assert_ne!(first, second);
            let replaced = post_verify(&app, &first).await;
            assert_eq!(replaced.status, 400);
            assert_eq!(
                replaced.problem().detail.as_deref(),
                Some("invalid or expired link")
            );

            app.state
                .clock
                .advance(Duration::from_secs(24 * 60 * 60 + 1));
            let expired = post_verify(&app, &second).await;
            assert_eq!(expired.status, 400);
            assert_eq!(
                expired.problem().detail.as_deref(),
                Some("invalid or expired link")
            );

            let renewed = post_resend(&app, "ada@example.com").await;
            assert_eq!(renewed.status, 204, "{}", text(&renewed));
            wait_mail(&app, 3).await;
            let third = link_token(&app.sent()[2].text);
            let verified = post_verify(&app, &third).await;
            assert_eq!(verified.status, 204, "{}", text(&verified));
            let session = app
                .request(Method::POST, "/api/auth/login")
                .json(&login_body("ada@example.com", PASSWORD))
                .send()
                .await;
            assert_eq!(session.status, 200);
            let reuse = post_verify(&app, &third).await;
            assert_eq!(reuse.status, 400);

            let quiet = post_resend(&app, "ada@example.com").await;
            assert_eq!(quiet.status, 204);
            assert_eq!(settle_mail(&app).await, 3);
            vec![first, second, third]
        })
        .await;
        assert!(!logs.contains("ada@example.com"), "{logs}");
        assert!(!logs.contains(PASSWORD), "{logs}");
        for token in &tokens {
            assert!(!logs.contains(token), "{logs}");
        }
    }

    #[tokio::test]
    async fn logout_is_recorded() {
        let app = TestApp::new().await;
        let user_id = insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;
        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        let cookie = session_cookie(&logged_in);
        let gone = app
            .request(Method::POST, "/api/auth/logout")
            .header("cookie", &cookie)
            .send()
            .await;
        assert_eq!(gone.status, 204);
        let logouts: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT actor_kind, actor_id, via FROM audit_events WHERE action = 'auth.logout'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            logouts,
            vec![(
                "user".to_owned(),
                Some(user_id.to_string()),
                Some("session".to_owned())
            )]
        );
    }

    #[tokio::test]
    async fn password_signup_is_recorded() {
        let app = TestApp::with_config(|config| config.auth.signup = SignupPolicy::Open).await;
        let signed_up = app
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(signed_up.status, 201, "{}", text(&signed_up));
        let user_id: String =
            sqlx::query_scalar("SELECT id FROM users WHERE email = 'ada@example.com'")
                .fetch_one(app.state.meta.reader())
                .await
                .unwrap();
        let signups: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT details, actor_id, target_kind, target_id FROM audit_events \
             WHERE action = 'auth.signup'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            signups,
            vec![(
                r#"{"method":"password"}"#.to_owned(),
                user_id.clone(),
                Some("user".to_owned()),
                Some(user_id)
            )]
        );
    }

    #[tokio::test]
    async fn invitation_signup_records_signup_and_invite() {
        let app = TestApp::new().await;
        let (cookie, slug) = invite_owner(&app).await;
        let invite = invite_of(&app, &cookie, &slug, "guest@other.test", "member").await;
        let joined = app
            .request(Method::POST, "/api/auth/signup")
            .json(&serde_json::json!({
                "email": "guest@other.test",
                "password": PASSWORD,
                "invite_token": invite.token,
            }))
            .send()
            .await;
        assert_eq!(joined.status, 201, "{}", text(&joined));
        let signups: Vec<(String, String)> = sqlx::query_as(
            "SELECT details, actor_kind FROM audit_events WHERE action = 'auth.signup'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            signups,
            vec![(r#"{"method":"invitation"}"#.to_owned(), "user".to_owned())]
        );
        let accepted: Vec<(Option<String>, String, String)> = sqlx::query_as(
            "SELECT org_id, target_kind, details FROM audit_events \
             WHERE action = 'invite.accepted'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(accepted.len(), 1);
        assert!(accepted[0].0.is_some(), "the invite names its org");
        assert_eq!(accepted[0].1, "invite");
        assert_eq!(accepted[0].2, r#"{"role":"member"}"#);
    }

    #[tokio::test]
    async fn email_verification_is_recorded() {
        let app = TestApp::with_mailer_config(|config| {
            config.auth.signup = SignupPolicy::Open;
            config.auth.require_email_verification = true;
        })
        .await;
        let signed_up = app
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("ada@example.com", PASSWORD, None))
            .send()
            .await;
        assert_eq!(signed_up.status, 201, "{}", text(&signed_up));
        wait_mail(&app, 1).await;
        let verified = post_verify(&app, &link_token(&app.sent()[0].text)).await;
        assert_eq!(verified.status, 204, "{}", text(&verified));
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT actor_kind, via, target_kind FROM audit_events \
             WHERE action = 'auth.email_verified'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "user".to_owned(),
                Some("session".to_owned()),
                Some("user".to_owned())
            )]
        );
    }

    #[tokio::test]
    async fn forgot_records_only_known_accounts() {
        let app = TestApp::with_mailer().await;
        let user_id = insert_account(&app, "ada@example.com", Some(PASSWORD), false).await;
        let known = post_forgot(&app, "ada@example.com").await;
        let unknown = post_forgot(&app, "missing@example.com").await;
        assert_eq!(known.status, 204);
        same_response(&known, &unknown);
        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT actor_kind, target_id, outcome FROM audit_events \
             WHERE action = 'auth.password_reset_requested'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "anonymous".to_owned(),
                Some(user_id.to_string()),
                "success".to_owned()
            )]
        );
    }

    #[tokio::test]
    async fn password_reset_is_recorded() {
        let app = TestApp::new().await;
        let user_id = insert_account(&app, "ada@example.com", Some(PASSWORD), false).await;
        let token = crate::auth::secret::new_opaque_token().unwrap();
        let hash = token.hash.clone();
        let now = app.state.clock.now_ns();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::password_resets::insert_reset(
                        conn,
                        &hash,
                        user_id,
                        now,
                        now + 3_600_000_000_000,
                    )
                    .await
                })
            })
            .await
            .unwrap();
        let reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({
                "token": token.plaintext,
                "password": "new-cetra-1",
            }))
            .send()
            .await;
        assert_eq!(reset.status, 204, "{}", text(&reset));
        let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT actor_kind, via, target_id FROM audit_events \
             WHERE action = 'auth.password_reset'",
        )
        .fetch_all(app.state.meta.reader())
        .await
        .unwrap();
        assert_eq!(
            rows,
            vec![(
                "user".to_owned(),
                Some("session".to_owned()),
                Some(user_id.to_string())
            )]
        );
    }

    async fn post_forgot(app: &TestApp, email: &str) -> TestResponse {
        app.request(Method::POST, "/api/auth/password/forgot")
            .json(&serde_json::json!({ "email": email }))
            .send()
            .await
    }

    async fn post_resend(app: &TestApp, email: &str) -> TestResponse {
        app.request(Method::POST, "/api/auth/email/verify/resend")
            .json(&serde_json::json!({ "email": email }))
            .send()
            .await
    }

    async fn post_verify(app: &TestApp, token: &str) -> TestResponse {
        app.request(Method::POST, "/api/auth/email/verify")
            .json(&serde_json::json!({ "token": token }))
            .send()
            .await
    }

    fn link_token(text: &str) -> String {
        text.split("token=")
            .nth(1)
            .expect("link")
            .split_whitespace()
            .next()
            .expect("token")
            .to_owned()
    }

    fn same_response(left: &TestResponse, right: &TestResponse) {
        assert_eq!(left.status, right.status);
        assert_eq!(left.body, right.body);
        assert_eq!(left.headers, right.headers);
    }

    async fn wait_mail(app: &TestApp, count: usize) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while app.sent().len() < count && tokio::time::Instant::now() < deadline {
            tokio::task::yield_now().await;
        }
        assert_eq!(app.sent().len(), count, "mail count");
    }

    async fn settle_mail(app: &TestApp) -> usize {
        for _ in 0..64 {
            tokio::task::yield_now().await;
        }
        app.sent().len()
    }

    #[tokio::test]
    async fn config_says_whether_users_may_create_orgs() {
        let app = TestApp::new().await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(config.org_create_allowed);
        assert_eq!(config.org_create_url, None);

        let app = TestApp::with_config(|config| {
            config.orgs.user_create = false;
            config.orgs.create_url = Some("https://cloud.example.com/new".to_owned());
        })
        .await;
        let response = app.request(Method::GET, "/api/auth/config").send().await;
        let json: serde_json::Value = response.json();
        assert_eq!(json["org_create_allowed"], false);
        assert_eq!(json["org_create_url"], "https://cloud.example.com/new");
    }

    #[tokio::test]
    async fn config_lists_providers_in_order() {
        let secret = |value: &str| -> Secret<String> {
            serde_json::from_str(&format!("\"{value}\"")).expect("secret")
        };
        let app = TestApp::with_config(|config| {
            config.auth.github = Some(crate::config::GithubAuth {
                client_id: "gh".to_owned(),
                client_secret: secret("gh-secret"),
                link_existing_by_email: true,
            });
            config.auth.google = Some(crate::config::GoogleAuth {
                client_id: "g".to_owned(),
                client_secret: secret("g-secret"),
                allowed_domains: Vec::new(),
                link_existing_by_email: true,
            });
            config.auth.oidc.push(crate::config::OidcAuth {
                name: "okta".to_owned(),
                display_name: "Okta".to_owned(),
                issuer: "https://acme.okta.com".to_owned(),
                client_id: "o".to_owned(),
                client_secret: secret("o-secret"),
                scopes: vec![
                    "openid".to_owned(),
                    "email".to_owned(),
                    "profile".to_owned(),
                ],
                allowed_domains: Vec::new(),
                auto_provision: None,
                link_existing_by_email: false,
            });
        })
        .await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert_eq!(
            config.providers,
            vec![
                AuthProvider {
                    id: "github".to_owned(),
                    display_name: "GitHub".to_owned(),
                },
                AuthProvider {
                    id: "google".to_owned(),
                    display_name: "Google".to_owned(),
                },
                AuthProvider {
                    id: "oidc:okta".to_owned(),
                    display_name: "Okta".to_owned(),
                },
            ]
        );
    }

    /// A user with a password, created the way signup creates one.
    async fn password_user(app: &TestApp, email: &str, admin: bool) -> Uuid {
        let hash = {
            let hasher = app.state.passwords().await.expect("hasher");
            hasher.hash(PASSWORD).await.expect("hash")
        };
        let now = app.state.clock.now_ns();
        let email = email.to_owned();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    let user = insert_user(
                        conn,
                        NewUser {
                            email,
                            name: None,
                            password_hash: Some(hash),
                            email_verified_at: Some(now),
                            email_verified_via: Some(EmailVerifiedVia::MailToken),
                            is_instance_admin: admin,
                        },
                        now,
                    )
                    .await?;
                    Ok(user.id)
                })
            })
            .await
            .expect("user")
    }

    async fn login_as(app: &TestApp, email: &str, password: &str) -> TestResponse {
        app.request(Method::POST, "/api/auth/login")
            .json(&serde_json::json!({ "email": email, "password": password }))
            .send()
            .await
    }

    #[tokio::test]
    async fn org_enforcement_refuses_password_login() {
        let idp = MockIdp::start().await;
        let (app, seeded, _owner) = org_sso_app().await;
        configure_org_sso(&app, seeded.org_id, &idp, "acme.test", true, true).await;
        password_user(&app, "ada@acme.test", false).await;

        let right = login_as(&app, "ada@acme.test", PASSWORD).await;
        assert_eq!(right.status, StatusCode::FORBIDDEN);
        assert_eq!(right.problem().code, ProblemCode::SsoRequired);
        // A wrong password answers 401 whatever the domain: nothing is revealed.
        let wrong = login_as(&app, "ada@acme.test", "wrong-password").await;
        assert_eq!(wrong.status, StatusCode::UNAUTHORIZED);

        password_user(&app, "bob@other.test", false).await;
        assert_eq!(
            login_as(&app, "bob@other.test", PASSWORD).await.status,
            StatusCode::OK
        );
        let root = password_user(&app, "root@acme.test", true).await;
        make_instance_admin(&app, root).await;
        assert_eq!(
            login_as(&app, "root@acme.test", PASSWORD).await.status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn org_enforcement_refuses_password_and_invitation_signup() {
        let idp = MockIdp::start().await;
        let (app, seeded, _owner) = org_sso_app_with(|config| {
            config.auth.signup = SignupPolicy::Open;
        })
        .await;
        configure_org_sso(&app, seeded.org_id, &idp, "acme.test", true, true).await;
        let signup = |email: &'static str, invite: Option<String>| {
            app.request(Method::POST, "/api/auth/signup")
                .json(&serde_json::json!({
                    "email": email,
                    "password": PASSWORD,
                    "name": "Ada",
                    "invite_token": invite,
                }))
        };
        let refused = signup("new@acme.test", None).send().await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.problem().code, ProblemCode::SsoRequired);

        let token = crate::auth::secret::new_opaque_token().expect("token");
        let now = app.state.clock.now_ns();
        let inviter = seeded.user_id;
        let hash = token.hash.clone();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    invites::replace_invite(
                        conn,
                        seeded.org_id,
                        "invited@acme.test",
                        OrgRole::Member,
                        &hash,
                        inviter,
                        now,
                        now + invites::INVITE_TTL_NS,
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let invited = signup("invited@acme.test", Some(token.plaintext.clone()))
            .send()
            .await;
        assert_eq!(invited.status, StatusCode::FORBIDDEN);
        assert_eq!(invited.problem().code, ProblemCode::SsoRequired);
    }

    #[tokio::test]
    async fn org_enforcement_silences_forgot_and_refuses_reset() {
        let idp = MockIdp::start().await;
        let app = TestApp::with_mailer_config(|config| {
            config.security.allow_private_network_egress = true;
            config.license_key = Some(Secret::new(license_key(&["org_sso"])));
        })
        .await;
        let seeded = app.seed().await;
        configure_org_sso(&app, seeded.org_id, &idp, "acme.test", true, true).await;
        let ada = password_user(&app, "ada@acme.test", false).await;

        let forgot = app
            .request(Method::POST, "/api/auth/password/forgot")
            .json(&serde_json::json!({ "email": "ada@acme.test" }))
            .send()
            .await;
        assert_eq!(forgot.status, StatusCode::NO_CONTENT);
        // Give a background send time to happen before asserting that none did.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(app.sent().is_empty(), "no mail for an enforced account");

        let token = crate::auth::secret::new_opaque_token().expect("token");
        let now = app.state.clock.now_ns();
        let hash = token.hash.clone();
        app.state
            .meta
            .write(move |conn| {
                Box::pin(async move {
                    crate::meta::password_resets::insert_reset(
                        conn,
                        &hash,
                        ada,
                        now,
                        now + 3_600_000_000_000,
                    )
                    .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
        let reset = app
            .request(Method::POST, "/api/auth/password/reset")
            .json(&serde_json::json!({ "token": token.plaintext, "password": "new-cetra-1" }))
            .send()
            .await;
        assert_eq!(reset.status, StatusCode::FORBIDDEN);
        assert_eq!(reset.problem().code, ProblemCode::SsoRequired);

        password_user(&app, "root@acme.test", true).await;
        let root = app
            .request(Method::POST, "/api/auth/password/forgot")
            .json(&serde_json::json!({ "email": "root@acme.test" }))
            .send()
            .await;
        assert_eq!(root.status, StatusCode::NO_CONTENT);
        // Mail is sent in the background: poll for it.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while app.sent().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(app.sent().len(), 1, "the instance admin's reset is sent");
    }

    /// D-P-54 and D-P-58: after another org takes the domain, the refusal follows the domain's
    /// route, so the old org's enforcement no longer refuses its users.
    #[tokio::test]
    async fn a_taken_over_domain_stops_refusing_password_login() {
        let idp = MockIdp::start().await;
        let (app, seeded, _owner) = org_sso_app().await;
        configure_org_sso(&app, seeded.org_id, &idp, "acme.test", true, true).await;
        password_user(&app, "x@acme.test", false).await;
        assert_eq!(
            login_as(&app, "x@acme.test", PASSWORD).await.status,
            StatusCode::FORBIDDEN
        );

        let (beta, beta_owner) = second_org(&app, "beta", "b@beta.test").await;
        configure_org_sso(&app, beta, &idp, "beta.test", true, false).await;
        let added = app
            .request(Method::POST, "/api/v1/orgs/beta/sso/domains")
            .header("cookie", &beta_owner.cookie)
            .json(&serde_json::json!({ "domain": "acme.test" }))
            .send()
            .await;
        assert_eq!(added.status, StatusCode::CREATED);
        let row = added.json::<crate::api::org_sso::OrgSso>().domains[0].clone();
        // The record of acme is gone from the answer, so the domain moves to beta.
        app.dns_txt(&row.txt_name, &[format!("\"{}\"", row.txt_value).as_str()]);
        let verified = app
            .request(
                Method::POST,
                &format!("/api/v1/orgs/beta/sso/domains/{}/verify", row.id),
            )
            .header("cookie", &beta_owner.cookie)
            .send()
            .await;
        assert_eq!(verified.status, StatusCode::OK);

        assert_eq!(
            login_as(&app, "x@acme.test", PASSWORD).await.status,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn lapse_keeps_enforcement() {
        let idp = MockIdp::start().await;
        let app = TestApp::with_config(|config| {
            config.security.allow_private_network_egress = true;
        })
        .await;
        let seeded = app.seed().await;
        configure_org_sso(&app, seeded.org_id, &idp, "acme.test", true, true).await;
        password_user(&app, "ada@acme.test", false).await;
        let refused = login_as(&app, "ada@acme.test", PASSWORD).await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert_eq!(refused.problem().code, ProblemCode::SsoRequired);
    }

    fn posthog(config: &mut crate::config::ServerConfig) {
        config.analytics.posthog_host = Some("http://127.0.0.1:9".to_owned());
        config.analytics.posthog_key = Some(Secret::new("phc_test".to_owned()));
    }

    #[tokio::test]
    async fn auth_config_says_analytics_is_off_when_nothing_runs() {
        // A test app has no PostHog sink, so the flag is off.
        let app = TestApp::new().await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(!config.analytics);
    }

    #[tokio::test]
    async fn auth_config_says_analytics_is_on_with_posthog() {
        let app = TestApp::with_config(posthog).await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(config.analytics);
    }

    #[tokio::test]
    async fn auth_config_says_analytics_is_off_in_restore_mode() {
        let app = TestApp::with_config(|config| {
            posthog(config);
            config.restore_mode = true;
        })
        .await;
        let config: AuthConfig = app
            .request(Method::GET, "/api/auth/config")
            .send()
            .await
            .json();
        assert!(!config.analytics);
    }

    const EXPECTED_EU1_CELL_COOKIE: &str =
        "cetra_cell=eu1; Domain=.cetra.sh; Path=/; SameSite=Lax; Secure; Max-Age=2592000";

    #[tokio::test]
    async fn cloud_login_sets_cell_hint_cookie_and_logout_keeps_it() {
        let app = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://eu1.cetra.sh\"").unwrap();
        })
        .await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;

        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, StatusCode::OK);
        let cookies = crate::test_support::oauth::set_cookies(&logged_in);
        assert_eq!(cookies.len(), 2, "{cookies:?}");
        assert!(cookies[0].starts_with("cetra_session="), "{cookies:?}");
        assert_eq!(cookies[1], EXPECTED_EU1_CELL_COOKIE);

        let session_pair = cookies[0].split(';').next().unwrap().to_owned();

        // Missing cetra_cell -> backfilled.
        let backfill = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &session_pair)
            .send()
            .await;
        assert_eq!(backfill.status, StatusCode::OK);
        assert_eq!(
            crate::test_support::oauth::set_cookies(&backfill),
            vec![EXPECTED_EU1_CELL_COOKIE]
        );

        // Matching cetra_cell before REFRESH_AFTER -> no redundant Set-Cookie.
        let clean = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &format!("{session_pair}; cetra_cell=eu1"))
            .send()
            .await;
        assert_eq!(clean.status, StatusCode::OK);
        assert!(
            crate::test_support::oauth::set_cookies(&clean).is_empty(),
            "{:?}",
            crate::test_support::oauth::set_cookies(&clean)
        );

        // Stale cetra_cell -> overwritten with eu1.
        let stale = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &format!("{session_pair}; cetra_cell=us1"))
            .send()
            .await;
        assert_eq!(stale.status, StatusCode::OK);
        assert_eq!(
            crate::test_support::oauth::set_cookies(&stale),
            vec![EXPECTED_EU1_CELL_COOKIE]
        );

        // Sliding refresh past REFRESH_AFTER -> refreshes both cetra_session and cetra_cell.
        app.state
            .clock
            .advance(crate::auth::session::REFRESH_AFTER + Duration::from_secs(60));
        let refreshed = app
            .request(Method::GET, "/api/auth/me")
            .header("cookie", &format!("{session_pair}; cetra_cell=eu1"))
            .send()
            .await;
        assert_eq!(refreshed.status, StatusCode::OK);
        let refreshed_cookies = crate::test_support::oauth::set_cookies(&refreshed);
        assert_eq!(refreshed_cookies.len(), 2, "{refreshed_cookies:?}");
        assert!(
            refreshed_cookies[0].starts_with("cetra_session="),
            "{refreshed_cookies:?}"
        );
        assert_eq!(refreshed_cookies[1], EXPECTED_EU1_CELL_COOKIE);

        // Logout clears only cetra_session and leaves cetra_cell untouched.
        let logged_out = app
            .request(Method::POST, "/api/auth/logout")
            .origin(Some("https://eu1.cetra.sh"))
            .header("cookie", &format!("{session_pair}; cetra_cell=eu1"))
            .send()
            .await;
        assert_eq!(logged_out.status, StatusCode::NO_CONTENT);
        let logout_cookies = crate::test_support::oauth::set_cookies(&logged_out);
        assert_eq!(logout_cookies.len(), 1, "{logout_cookies:?}");
        assert!(logout_cookies[0].starts_with("cetra_session=;"));
        assert!(logout_cookies[0].contains("Max-Age=0"));
        assert!(
            !logout_cookies
                .iter()
                .any(|c| c.starts_with("cetra_cell=") && c.contains("Max-Age=0"))
        );
    }

    #[tokio::test]
    async fn cloud_setup_and_signup_set_cell_hint_cookie() {
        let app = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://eu1.cetra.sh\"").unwrap();
            config.auth.signup = SignupPolicy::Open;
        })
        .await;
        bootstrap::prepare(&app.state).await.unwrap();
        let setup_token = app.state.setup.token().unwrap().expect("setup token");

        let setup_resp = app
            .request(Method::POST, "/api/auth/setup")
            .json(&body(&setup_token, PASSWORD))
            .send()
            .await;
        assert_eq!(setup_resp.status, StatusCode::CREATED);
        let setup_cookies = crate::test_support::oauth::set_cookies(&setup_resp);
        assert_eq!(setup_cookies.len(), 2, "{setup_cookies:?}");
        assert!(
            setup_cookies[0].starts_with("cetra_session="),
            "{setup_cookies:?}"
        );
        assert_eq!(setup_cookies[1], EXPECTED_EU1_CELL_COOKIE);

        let signup_resp = app
            .request(Method::POST, "/api/auth/signup")
            .json(&signup_body("grace@example.com", PASSWORD, Some("Grace")))
            .send()
            .await;
        assert_eq!(signup_resp.status, StatusCode::CREATED);
        let signup_cookies = crate::test_support::oauth::set_cookies(&signup_resp);
        assert_eq!(signup_cookies.len(), 2, "{signup_cookies:?}");
        assert!(
            signup_cookies[0].starts_with("cetra_session="),
            "{signup_cookies:?}"
        );
        assert_eq!(signup_cookies[1], EXPECTED_EU1_CELL_COOKIE);

        // Re-logging in while sending cetra_session without cetra_cell emits cetra_cell once
        // (no duplicate from `authenticate` middleware).
        let existing_session = signup_cookies[0].split(';').next().unwrap().to_owned();
        let relogin_resp = app
            .request(Method::POST, "/api/auth/login")
            .header("cookie", &existing_session)
            .json(&login_body("grace@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(relogin_resp.status, StatusCode::OK);
        let relogin_cookies = crate::test_support::oauth::set_cookies(&relogin_resp);
        assert_eq!(relogin_cookies.len(), 2, "{relogin_cookies:?}");
        assert!(
            relogin_cookies[0].starts_with("cetra_session="),
            "{relogin_cookies:?}"
        );
        assert_eq!(relogin_cookies[1], EXPECTED_EU1_CELL_COOKIE);
    }

    #[tokio::test]
    async fn cloud_bearer_and_unauthenticated_requests_omit_cell_hint_cookie() {
        let app = TestApp::with_config(|config| {
            config.entitlements.control_plane = true;
            config.public_url = serde_json::from_str("\"https://eu1.cetra.sh\"").unwrap();
        })
        .await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;

        let config_resp = app.request(Method::GET, "/api/auth/config").send().await;
        assert_eq!(config_resp.status, StatusCode::OK);
        assert!(
            !crate::test_support::oauth::set_cookies(&config_resp)
                .iter()
                .any(|c| c.starts_with("cetra_cell="))
        );

        let unauth_me = app.request(Method::GET, "/api/auth/me").send().await;
        assert_eq!(unauth_me.status, StatusCode::UNAUTHORIZED);
        assert!(
            !crate::test_support::oauth::set_cookies(&unauth_me)
                .iter()
                .any(|c| c.starts_with("cetra_cell="))
        );

        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, StatusCode::OK);
        let session_pair = session_cookie(&logged_in);

        let created = app
            .request(Method::POST, "/api/v1/me/tokens")
            .header("cookie", &format!("{session_pair}; cetra_cell=eu1"))
            .json(&serde_json::json!({ "name": "laptop", "scopes": ["read"] }))
            .send()
            .await;
        assert_eq!(created.status, StatusCode::CREATED);
        let pat_secret = created.json::<serde_json::Value>()["secret"]
            .as_str()
            .expect("secret")
            .to_owned();
        let bearer = format!("Bearer {pat_secret}");

        // Standalone bearer PAT -> no cetra_cell.
        let pat_only = app
            .request(Method::GET, "/api/auth/me")
            .header("authorization", &bearer)
            .send()
            .await;
        assert_eq!(pat_only.status, StatusCode::OK);
        assert!(
            !crate::test_support::oauth::set_cookies(&pat_only)
                .iter()
                .any(|c| c.starts_with("cetra_cell="))
        );

        // Bearer PAT + session cookie without cetra_cell (D140 bearer-wins) -> no cetra_cell.
        let pat_and_cookie = app
            .request(Method::GET, "/api/auth/me")
            .header("authorization", &bearer)
            .header("cookie", &session_pair)
            .send()
            .await;
        assert_eq!(pat_and_cookie.status, StatusCode::OK);
        assert!(
            !crate::test_support::oauth::set_cookies(&pat_and_cookie)
                .iter()
                .any(|c| c.starts_with("cetra_cell="))
        );
    }

    #[tokio::test]
    async fn self_hosted_login_never_sets_cell_hint_cookie() {
        let app = TestApp::new().await;
        insert_account(&app, "ada@example.com", Some(PASSWORD), true).await;

        let logged_in = app
            .request(Method::POST, "/api/auth/login")
            .json(&login_body("ada@example.com", PASSWORD))
            .send()
            .await;
        assert_eq!(logged_in.status, StatusCode::OK);
        let cookies = crate::test_support::oauth::set_cookies(&logged_in);
        assert_eq!(cookies.len(), 1, "{cookies:?}");
        assert!(cookies[0].starts_with("cetra_session="), "{cookies:?}");
        assert!(!cookies.iter().any(|c| c.starts_with("cetra_cell=")));
    }
}
