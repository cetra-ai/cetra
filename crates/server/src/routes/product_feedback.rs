//! `POST /api/v1/product-feedback`: session-authenticated in-app product feedback, delivered to
//! `feedback_email` via the configured SMTP mailer. Returns 404 when `feedback_email` is unset
//! (self-hosted default: zero phone-home).

use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::routing::post;

use crate::api::common::FieldError;
use crate::api::product_feedback::ProductFeedbackRequest;
use crate::auth::principal::{self, Principal};
use crate::email::Email;
use crate::http::AppState;
use crate::http::access::{Access, RouteDef};
use crate::http::error::{self, ApiError};
use crate::meta::members::org_role;
use crate::meta::orgs::org_by_slug;
use crate::meta::users;

/// Maximum feedback message length, in Unicode scalar values.
const MAX_MESSAGE_CHARS: usize = 4_000;
/// Maximum sanitized page path length, in Unicode scalar values.
const MAX_PAGE_CHARS: usize = 200;
/// Maximum org slug length looked up.
const MAX_ORG_BYTES: usize = 128;

/// The product feedback route.
pub(crate) fn routes() -> Vec<RouteDef> {
    vec![RouteDef {
        method: axum::http::Method::POST,
        path: "/api/v1/product-feedback",
        access: Access::User { session_only: true },
        documented: true,
        handler: post(post_product_feedback),
    }]
}

async fn post_product_feedback(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    error::Json(body): error::Json<ProductFeedbackRequest>,
) -> Result<StatusCode, ApiError> {
    let user = principal::session_user(&principal)?;
    let (Some(to), Some(mailer)) = (
        state.config.feedback_email.as_deref(),
        state.mailer.as_ref(),
    ) else {
        return Err(ApiError::NotFound);
    };
    if state.config.restore_mode {
        return Err(ApiError::NotFound);
    }

    let now = state.clock.now_ns();
    state
        .limits
        .product_feedback
        .check(&user.id, now)
        .map_err(|retry| ApiError::RateLimited {
            retry_after_s: retry.0.as_secs().max(1),
        })?;

    let message = body.message.trim().to_owned();
    let chars = message.chars().count();
    if chars == 0 {
        return Err(ApiError::BadRequest {
            detail: None,
            errors: vec![FieldError {
                field: "message".to_owned(),
                message: "feedback message cannot be empty".to_owned(),
                position: None,
            }],
        });
    }
    if chars > MAX_MESSAGE_CHARS {
        return Err(ApiError::BadRequest {
            detail: None,
            errors: vec![FieldError {
                field: "message".to_owned(),
                message: format!("feedback message cannot exceed {MAX_MESSAGE_CHARS} characters"),
                position: None,
            }],
        });
    }

    let Some(row) = users::user_by_id(state.meta.reader(), user.id).await? else {
        return Err(ApiError::Unauthorized);
    };
    let sender_name = row
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);

    let (org, plan) = resolve_org_plan(&state, user.id, body.org.as_deref(), now).await;
    let page = body.page.as_deref().and_then(sanitize_page);
    let category = body.category.label();

    mailer.send_in_background(
        to.to_owned(),
        Email::ProductFeedback {
            category,
            message,
            sender_email: row.email,
            sender_name,
            org,
            plan,
            page,
            version: env!("CARGO_PKG_VERSION"),
        },
    );
    tracing::info!(
        target: "feedback",
        user_id = %user.id,
        category,
        chars,
        "product feedback submitted"
    );
    Ok(StatusCode::NO_CONTENT)
}

/// Resolves `(org_slug, plan_name)` only when `slug` names an org the caller belongs to.
async fn resolve_org_plan(
    state: &AppState,
    user_id: uuid::Uuid,
    slug: Option<&str>,
    now: i64,
) -> (Option<String>, Option<String>) {
    let Some(slug) = slug
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= MAX_ORG_BYTES)
    else {
        return (None, None);
    };
    let Ok(Some(org)) = org_by_slug(state.meta.reader(), slug).await else {
        return (None, None);
    };
    let Ok(Some(_role)) = org_role(state.meta.reader(), org.id, user_id).await else {
        return (None, None);
    };
    let plan = state.entitlements.plan_at(org.id, now);
    let mut name = plan.name;
    for add_on in plan.add_ons {
        name.push_str(" + ");
        name.push_str(&add_on);
    }
    (Some(org.slug), Some(name))
}

/// Keeps a clean relative pathname (`/org/project/traces`), stripping query strings, fragments,
/// and ASCII control characters. Returns `None` for non-path inputs.
fn sanitize_page(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.starts_with("//") {
        return None;
    }
    let path_only = trimmed.split(['?', '#']).next().unwrap_or("");
    let cleaned: String = path_only
        .chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_PAGE_CHARS)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::Method;
    use serde_json::{Value, json};

    use crate::api::account::AuthConfig;
    use crate::test_support::TestApp;

    const PATH: &str = "/api/v1/product-feedback";

    async fn post_feedback(app: &TestApp, cookie: &str, body: &Value) -> u16 {
        app.request(Method::POST, PATH)
            .header("cookie", cookie)
            .json(body)
            .send()
            .await
            .status
            .as_u16()
    }

    async fn get_auth_config(app: &TestApp, cookie: &str) -> AuthConfig {
        let resp = app
            .request(Method::GET, "/api/auth/config")
            .header("cookie", cookie)
            .send()
            .await;
        assert_eq!(resp.status, 200);
        resp.json()
    }

    #[tokio::test]
    async fn disabled_by_default_and_returns_404() {
        let app = TestApp::new().await;
        let seeded = app.seed().await;

        let auth_cfg = get_auth_config(&app, &seeded.cookie).await;
        assert!(!auth_cfg.feedback_enabled);

        let status = post_feedback(
            &app,
            &seeded.cookie,
            &json!({ "category": "bug", "message": "hello" }),
        )
        .await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn sends_email_with_reply_to_org_plan_and_sanitized_page() {
        let app = TestApp::with_mailer_config(|config| {
            config.feedback_email = Some("feedback@cetra.example".to_owned());
        })
        .await;
        let seeded = app.seed().await;

        let auth_cfg = get_auth_config(&app, &seeded.cookie).await;
        assert!(auth_cfg.feedback_enabled);

        let status = post_feedback(
            &app,
            &seeded.cookie,
            &json!({
                "category": "idea",
                "message": "  Please add CSV export for traces.  ",
                "org": "acme",
                "page": "/acme/default/traces?secret=dropme#frag"
            }),
        )
        .await;
        assert_eq!(status, 204);

        let sent = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let items = app.sent();
                if !items.is_empty() {
                    break items;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("feedback email sent");

        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].to, "feedback@cetra.example");
        assert_eq!(sent[0].reply_to.as_deref(), Some("ada@example.com"));
        assert_eq!(sent[0].subject, "[cetra feedback] Idea");
        assert!(sent[0].text.contains("Category: Idea"));
        assert!(sent[0].text.contains("ada@example.com"));
        assert!(sent[0].text.contains("Org: acme"));
        assert!(sent[0].text.contains("Page: /acme/default/traces"));
        assert!(!sent[0].text.contains("dropme"));
        assert!(sent[0].text.contains("Please add CSV export for traces."));
    }

    #[tokio::test]
    async fn rejects_empty_and_overlong_messages() {
        let app = TestApp::with_mailer_config(|config| {
            config.feedback_email = Some("feedback@cetra.example".to_owned());
        })
        .await;
        let seeded = app.seed().await;

        let status = post_feedback(
            &app,
            &seeded.cookie,
            &json!({ "category": "bug", "message": "   \n  " }),
        )
        .await;
        assert_eq!(status, 400);

        let long = "x".repeat(4_001);
        let status = post_feedback(
            &app,
            &seeded.cookie,
            &json!({ "category": "other", "message": long }),
        )
        .await;
        assert_eq!(status, 400);
    }

    #[tokio::test]
    async fn rate_limits_after_five_submissions() {
        let app = TestApp::with_mailer_config(|config| {
            config.feedback_email = Some("feedback@cetra.example".to_owned());
        })
        .await;
        let seeded = app.seed().await;

        for i in 0..5 {
            let status = post_feedback(
                &app,
                &seeded.cookie,
                &json!({ "category": "other", "message": format!("note {i}") }),
            )
            .await;
            assert_eq!(status, 204, "attempt {i}");
        }
        let status = post_feedback(
            &app,
            &seeded.cookie,
            &json!({ "category": "other", "message": "one too many" }),
        )
        .await;
        assert_eq!(status, 429);
    }
}
