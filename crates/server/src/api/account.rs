//! Account, organization, and project types.
//!
//! Spec 08 § Sign-up policy and § Authorization, spec 09 § Endpoints.

use cetra_core::ids::{OrgId, ProjectId};
use serde::Deserializer;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

/// Login methods the UI should offer.
///
/// `GET /api/auth/config`. Spec 08 § Sign-up policy and spec 09 § Auth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuthConfig {
    /// No user exists yet, so the UI shows the setup page.
    pub setup_required: bool,
    /// Password login is enabled for everyone. False when `CETRA_AUTH_DISABLE_PASSWORD` is
    /// set; instance admins then still sign in with a password at `/login?password=1` (D-S-4).
    pub password_enabled: bool,
    /// Who may create an account after bootstrap.
    pub signup: SignupPolicy,
    /// Configured OAuth and OIDC providers.
    pub providers: Vec<AuthProvider>,
    /// SMTP is configured, so password reset and verification email can be sent.
    pub smtp_enabled: bool,
    /// New accounts must verify their email before signing in.
    pub email_verification_required: bool,
    /// Users may create orgs (D-P-31).
    pub org_create_allowed: bool,
    /// Where "New organization" goes when users may not create orgs. Omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_create_url: Option<String>,
    /// The login page asks for the email first: some domain signs in through an org's
    /// provider (D-P-60).
    pub sso_discovery: bool,
    /// Product analytics are on: the UI sends its catalog events to
    /// `POST /api/v1/analytics/events` (track TL M6, D-TL-14). True only when the PostHog sink
    /// runs (`[analytics]` set, not restore mode); self-hosted installs send no events.
    pub analytics: bool,
    /// In-app product feedback is on: `POST /api/v1/product-feedback` delivers notes to
    /// `feedback_email`. False on self-hosted installs by default (zero phone-home).
    pub feedback_enabled: bool,
}

/// Who may register after the first user exists.
///
/// Spec 08 `CETRA_AUTH_SIGNUP`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SignupPolicy {
    /// Anyone may register.
    Open,
    /// Only invited emails may register.
    InviteOnly,
    /// Registration is closed.
    Disabled,
}

/// One OAuth or OIDC provider the UI can start a login with.
///
/// Spec 08 § OAuth / OIDC. `id` matches `identities.provider`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuthProvider {
    /// Provider id: `github`, `google`, or `oidc:<name>`.
    pub id: String,
    /// Name shown on the login button.
    pub display_name: String,
}

/// The signed-in user and the orgs they belong to.
///
/// `GET /api/auth/me`. Spec 09 § Auth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Me {
    /// The signed-in user.
    pub user: User,
    /// Orgs the user belongs to, with their org role.
    pub orgs: Vec<OrgMembership>,
}

/// A user account.
///
/// Spec 04 `users` and spec 08.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct User {
    /// User id.
    pub id: Uuid,
    /// Email address.
    pub email: String,
    /// Display name. Omitted when the user has not set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Instance administrator, allowed to manage instance settings.
    pub is_instance_admin: bool,
    /// The address has been verified.
    pub email_verified: bool,
    /// A password is set. SSO-only accounts are false.
    pub has_password: bool,
}

/// One org membership of the signed-in user.
///
/// Spec 04 `org_members`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct OrgMembership {
    /// Org id.
    pub id: OrgId,
    /// URL slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Org role. A project override of `none` hides that project and is never returned.
    pub role: OrgRole,
}

/// `POST /api/v1/orgs`: the new org, the caller's role (owner) and its first project (D-FR-1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatedOrg {
    /// Org id.
    pub id: OrgId,
    /// URL slug.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// The caller's role: always `owner`.
    pub role: OrgRole,
    /// The org's first project.
    pub project: Project,
}

/// Role on an org, and the caller's effective role on a project.
///
/// Spec 04 `org_members.role` and spec 08 § Authorization. `none` is not a response value:
/// a project override of `none` hides the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OrgRole {
    /// Org owner. At project level this is the effective role when no override is set.
    Owner,
    /// Org or project admin.
    Admin,
    /// Member.
    Member,
    /// Read-only.
    Viewer,
}

/// A project the caller can see.
///
/// Spec 04 `projects` and spec 09 § Orgs, projects, members, keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct Project {
    /// Project id.
    pub id: ProjectId,
    /// Owning org.
    pub org_id: OrgId,
    /// URL slug, unique within the org.
    pub slug: String,
    /// Display name.
    pub name: String,
    /// Days to keep data. Omitted when data is kept forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// Seconds without a new span after which a trace counts as complete for online rules (D-I-7).
    /// 10 to 3600; 60 unless set.
    pub trace_completion_timeout_s: u32,
    /// GenAI content log records received on `/v1/logs` and dropped since the project was
    /// created (D-G-40). Present when one project is read or updated; omitted in lists and
    /// when the project is created.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genai_log_events: Option<u64>,
    /// When the server last committed spans sent over OTLP to this project (D-C-20). Kept in
    /// memory: absent until the first batch after the server starts. Present when one project
    /// is read; lists omit it. `GET /orgs/{org}/projects/activity` also returns it per project
    /// (D-C-27).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "crate::api::keys::optional_time"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_ingest_at: Option<i64>,
    /// Whether `PATCH` may change the slug: true while no API key was ever created for the
    /// project, revoked keys included (D-FR-6). Present when one project is read
    /// (`GET /projects/{project}`) by a project admin or above; absent for other roles, API
    /// keys, lists and the other answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug_changeable: Option<bool>,
    /// The caller's effective role. Omitted when the caller is an API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<OrgRole>,
    /// Creation time, nanoseconds since the Unix epoch. JSON is RFC 3339.
    #[serde(with = "cetra_core::time_serde")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: i64,
}

/// `POST /api/auth/setup`. The token is the one logged at startup (D144).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SetupRequest {
    /// The setup token from the startup log.
    pub setup_token: String,
    /// Email address of the first admin.
    pub email: String,
    /// Password of the first admin.
    pub password: String,
    /// Display name. Absent when the admin does not set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Name of the first organization.
    pub org_name: String,
    /// Name of the first project.
    pub project_name: String,
}

/// The first admin, org, project, and the secret key shown once.
///
/// `POST /api/auth/setup` returns 201. `secret_key` is not stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SetupResponse {
    /// The instance admin.
    pub user: User,
    /// The org, with the owner role.
    pub org: OrgMembership,
    /// The project, with the owner role.
    pub project: Project,
    /// Secret API key. Shown once.
    pub secret_key: String,
    /// Type prefix plus the first 6 characters of the key tail.
    pub secret_key_prefix: String,
}

/// `POST /api/auth/login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct LoginRequest {
    /// Email address.
    pub email: String,
    /// Password.
    pub password: String,
}

/// `POST /api/auth/signup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct SignupRequest {
    /// Email address.
    pub email: String,
    /// Password.
    pub password: String,
    /// Display name. Absent when the user does not set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Invitation token. When set, sign-up joins that org and the address is already verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invite_token: Option<String>,
}

/// `POST /api/auth/signup` returns 201.
///
/// `me` is present when a session was started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct SignupResponse {
    /// The new user and their orgs, when a session was started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me: Option<Me>,
    /// The account cannot sign in until the email is verified.
    pub verification_required: bool,
}

/// `POST /api/auth/password/reset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResetPasswordRequest {
    /// The token from the reset link.
    pub token: String,
    /// The new password.
    pub password: String,
}

/// `POST /api/auth/password/forgot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ForgotPasswordRequest {
    /// Email address.
    pub email: String,
}

/// `POST /api/auth/email/verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct VerifyEmailRequest {
    /// The token from the verification link.
    pub token: String,
}

/// `POST /api/auth/email/verify/resend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResendVerificationRequest {
    /// Email address.
    pub email: String,
}

/// `PATCH /api/v1/me`.
///
/// A missing `name` and JSON null both clear the display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateMeRequest {
    /// Display name. Null or omitted clears it. A present value is trimmed to 1–100 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `POST /api/v1/orgs`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateOrgRequest {
    /// Display name. Trimmed to 1–100 characters.
    pub name: String,
    /// URL slug. Absent derives one from the name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Name of the org's first project. Trimmed to 1–100 characters; its slug is derived from
    /// it. Absent names it "Default", slug `default` (D-FR-1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_name: Option<String>,
}

/// `PATCH /api/v1/orgs/{org}`. The slug does not change.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateOrgRequest {
    /// Display name. Trimmed to 1–100 characters.
    pub name: String,
}

/// `POST /api/v1/orgs/{org}/projects`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateProjectRequest {
    /// Display name. Trimmed to 1–100 characters.
    pub name: String,
    /// URL slug. Absent derives one from the name. `settings` is reserved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Days to keep data, from 1 to 36500. Null or absent keeps data forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(minimum = 1, maximum = 36500)]
    pub retention_days: Option<u32>,
}

/// `PATCH /api/v1/projects/{project}`.
///
/// `retention_days: null` keeps data forever. Omitting the field leaves retention unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateProjectRequest {
    /// Display name. Absent leaves the name unchanged. A present value is trimmed to 1–100 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New URL slug, under the rules of project creation (2–48 characters of `[a-z0-9-]`, not
    /// `-` at either end or doubled, never `settings`). Accepted while no API key was ever
    /// created for the project (`slug_changeable`); otherwise `409`. A slug another project of
    /// the org uses is `409` with a `slug` field error. The current slug is accepted and changes
    /// nothing. Absent leaves the slug unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    /// Days to keep data, from 1 to 36500. Null keeps data forever. Absent leaves retention unchanged.
    #[serde(default, deserialize_with = "optional_retention")]
    #[schema(value_type = Option<u32>, minimum = 1, maximum = 36500)]
    pub retention_days: Option<Option<u32>>,
    /// Seconds without a new span after which a trace counts as complete for online rules, 10 to 3600.
    /// Absent leaves it unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_completion_timeout_s: Option<u32>,
}

/// Present JSON is `Some(value)`, including null. An absent field stays the default `None`.
fn optional_retention<'de, D>(deserializer: D) -> Result<Option<Option<u32>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<u32>::deserialize(deserializer)?))
}

/// `POST /api/v1/me/password`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangePasswordRequest {
    /// The current password. Required when the account has one, and absent when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_password: Option<String>,
    /// The replacement password.
    pub new_password: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CREATED_AT: i64 = 1_767_261_600_000_000_000;

    fn org_id() -> OrgId {
        "01900000-0000-7000-8000-000000000010".parse().unwrap()
    }

    fn project_id() -> ProjectId {
        "01900000-0000-7000-8000-000000000001".parse().unwrap()
    }

    fn user() -> User {
        User {
            id: "01900000-0000-7000-8000-000000000100".parse().unwrap(),
            email: "ada@example.com".to_owned(),
            name: Some("Ada Example".to_owned()),
            is_instance_admin: true,
            email_verified: true,
            has_password: true,
        }
    }

    #[test]
    fn enum_spellings() {
        let policies = [
            (SignupPolicy::Open, "open"),
            (SignupPolicy::InviteOnly, "invite_only"),
            (SignupPolicy::Disabled, "disabled"),
        ];
        for (policy, spelling) in policies {
            let json = serde_json::to_value(policy).unwrap();
            assert_eq!(json, spelling);
            assert_eq!(
                serde_json::from_value::<SignupPolicy>(json).unwrap(),
                policy
            );
        }
        let roles = [
            (OrgRole::Owner, "owner"),
            (OrgRole::Admin, "admin"),
            (OrgRole::Member, "member"),
            (OrgRole::Viewer, "viewer"),
        ];
        for (role, spelling) in roles {
            let json = serde_json::to_value(role).unwrap();
            assert_eq!(json, spelling);
            assert_eq!(serde_json::from_value::<OrgRole>(json).unwrap(), role);
        }
    }

    #[test]
    fn account_types_snapshot() {
        let config = AuthConfig {
            setup_required: false,
            password_enabled: true,
            signup: SignupPolicy::InviteOnly,
            providers: vec![
                AuthProvider {
                    id: "github".to_owned(),
                    display_name: "GitHub".to_owned(),
                },
                AuthProvider {
                    id: "oidc:okta".to_owned(),
                    display_name: "Okta".to_owned(),
                },
            ],
            smtp_enabled: false,
            email_verification_required: false,
            org_create_allowed: true,
            org_create_url: None,
            sso_discovery: false,
            analytics: false,
            feedback_enabled: false,
        };
        let me = Me {
            user: user(),
            orgs: vec![OrgMembership {
                id: org_id(),
                slug: "acme".to_owned(),
                name: "Acme".to_owned(),
                role: OrgRole::Owner,
            }],
        };
        let project = Project {
            id: project_id(),
            org_id: org_id(),
            slug: "support-bot".to_owned(),
            name: "Support bot".to_owned(),
            retention_days: Some(30),
            trace_completion_timeout_s: 60,
            genai_log_events: None,
            last_ingest_at: None,
            slug_changeable: None,
            role: Some(OrgRole::Owner),
            created_at: CREATED_AT,
        };
        let unnamed = User {
            name: None,
            ..user()
        };

        insta::with_settings!({
            snapshot_path => "../../tests/snapshots",
            prepend_module_to_snapshot => false,
        }, {
            insta::assert_snapshot!("auth_config", serde_json::to_string_pretty(&config).unwrap());
            insta::assert_snapshot!("me", serde_json::to_string_pretty(&me).unwrap());
            insta::assert_snapshot!("project", serde_json::to_string_pretty(&project).unwrap());
            insta::assert_snapshot!("user_without_name", serde_json::to_string_pretty(&unnamed).unwrap());
        });
    }
}
