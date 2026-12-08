//! API key request and response types.
//!
//! Spec 08 § API keys and spec 09 § Conventions.

use cetra_core::time_serde;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use super::common::TimeParam;

/// `secret` or `public`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyKind {
    /// `sk-cetra-` and the ingest, read, and write scopes.
    Secret,
    /// `pk-cetra-` and the feedback scope.
    Public,
}

/// One scope name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApiKeyScope {
    /// OTLP and score writes.
    Ingest,
    /// Safe methods of project routes.
    Read,
    /// Datasets, experiments, scores, and trace deletion.
    Write,
    /// Public feedback.
    Feedback,
}

/// A project API key. The secret is not a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ApiKey {
    /// Key id.
    pub id: Uuid,
    /// `secret` or `public`.
    pub kind: ApiKeyKind,
    /// Display name. Omitted when the key was created without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Type prefix plus the first 6 random characters.
    pub prefix: String,
    /// Scopes, in a stable order.
    pub scopes: Vec<ApiKeyScope>,
    /// User who created the key. Omitted when that user is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<Uuid>,
    /// Creation time. JSON is RFC 3339.
    #[serde(with = "time_serde")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: i64,
    /// When the key stops working. Omitted when the key does not expire.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_time"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<i64>,
    /// Last successful authentication. Omitted until a flush has written it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_time"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_used_at: Option<i64>,
}

/// `POST /api/v1/projects/{project}/api-keys`. The response is the only place the secret appears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatedApiKey {
    /// The stored key, without the secret.
    pub key: ApiKey,
    /// The bearer value. Shown only in this response.
    pub secret: String,
}

/// `POST /api/v1/projects/{project}/api-keys` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateApiKeyRequest {
    /// `secret` or `public`.
    pub kind: ApiKeyKind,
    /// Display name, at most 100 characters. Absent when the key has none.
    #[serde(default)]
    pub name: Option<String>,
    /// Secret keys default to ingest, read, and write. Public keys default to feedback.
    #[serde(default)]
    pub scopes: Option<Vec<ApiKeyScope>>,
    /// When the key stops working. Absent when the key does not expire.
    #[serde(default)]
    pub expires_at: Option<TimeParam>,
}

/// `read` or `write` on a personal access token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PersonalTokenScope {
    /// Safe methods.
    Read,
    /// Methods other than GET and HEAD, except session-only routes.
    Write,
}

/// A personal access token. The secret is not a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct PersonalToken {
    /// Token id.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Type prefix plus the first 6 random characters.
    pub prefix: String,
    /// `read`, or `read` then `write`.
    pub scopes: Vec<PersonalTokenScope>,
    /// Creation time. JSON is RFC 3339.
    #[serde(with = "time_serde")]
    #[schema(value_type = String, format = DateTime)]
    pub created_at: i64,
    /// When the token stops working. Omitted when the token does not expire.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_time"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub expires_at: Option<i64>,
    /// Last successful authentication. Omitted until a flush has written it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_time"
    )]
    #[schema(value_type = Option<String>, format = DateTime)]
    pub last_used_at: Option<i64>,
}

/// `POST /api/v1/me/tokens`. The response is the only place the secret appears.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct CreatedPersonalToken {
    /// The stored token, without the secret.
    pub token: PersonalToken,
    /// The bearer value. Shown only in this response.
    pub secret: String,
}

/// `POST /api/v1/me/tokens` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreatePersonalTokenRequest {
    /// Display name, 1 to 100 characters.
    pub name: String,
    /// `[read]` or `[read, write]`.
    pub scopes: Vec<PersonalTokenScope>,
    /// When the token stops working. Absent when the token does not expire.
    #[serde(default)]
    pub expires_at: Option<TimeParam>,
}

pub(crate) mod optional_time {
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serializer};

    use super::time_serde;

    pub(crate) fn serialize<S: Serializer>(
        value: &Option<i64>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(ns) => time_serde::serialize(ns, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub(crate) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<i64>, D::Error> {
        match Option::<String>::deserialize(deserializer)? {
            None => Ok(None),
            Some(text) => time_serde::parse_rfc3339(&text)
                .map(Some)
                .map_err(Error::custom),
        }
    }
}

/// Cloud base URL (`https://<cell>.cetra.sh`) encoded in a key or token, if any.
///
/// Only full-format Cloud keys (`sk-cetra-<cell>-<32 base62>`, `pk-cetra-<cell>-<24 base62>`,
/// `pat-cetra-<cell>-<32 base62>` with `[a-z0-9]+` cell) return `Some`.
#[must_use]
pub fn cloud_cell_url(key: &str) -> Option<String> {
    crate::auth::secret::cloud_cell_url(key)
}

/// Whether `token` matches the format of a personal access token (`pat-cetra-(<cell>-)?<32 base62>`).
#[must_use]
pub fn is_personal_token(token: &str) -> bool {
    crate::auth::secret::parse_key(token) == Some(crate::auth::secret::KeyKind::Personal)
}

#[cfg(test)]
mod tests {
    use super::{cloud_cell_url, is_personal_token};

    #[test]
    fn cloud_cell_url_parses_cloud_keys_only() {
        let tail32 = "A".repeat(32);
        let tail24 = "B".repeat(24);
        assert_eq!(
            cloud_cell_url(&format!("sk-cetra-eu1-{tail32}")).as_deref(),
            Some("https://eu1.cetra.sh")
        );
        assert_eq!(
            cloud_cell_url(&format!("pk-cetra-eu1-{tail24}")).as_deref(),
            Some("https://eu1.cetra.sh")
        );
        assert_eq!(
            cloud_cell_url(&format!("pat-cetra-eu1-{tail32}")).as_deref(),
            Some("https://eu1.cetra.sh")
        );

        assert_eq!(cloud_cell_url(&format!("sk-cetra-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("pk-cetra-{tail24}")), None);
        assert_eq!(cloud_cell_url(&format!("pat-cetra-{tail32}")), None);
        assert_eq!(cloud_cell_url("sk-cetra-test"), None);
        assert_eq!(cloud_cell_url(&format!("sk-cetra-EU1-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("sk-cetra-eu-1-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("sk-cetra-eu_1-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("sk-cetra-eu1-{tail24}")), None);
        assert_eq!(cloud_cell_url(&format!("pk-cetra-eu1-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("scim-cetra-{tail32}")), None);
        assert_eq!(cloud_cell_url(&format!("scim-cetra-eu1-{tail32}")), None);
    }

    #[test]
    fn is_personal_token_accepts_plain_and_cloud_pats() {
        let tail32 = "A".repeat(32);
        let tail24 = "B".repeat(24);
        assert!(is_personal_token(&format!("pat-cetra-{tail32}")));
        assert!(is_personal_token(&format!("pat-cetra-eu1-{tail32}")));
        assert!(!is_personal_token(&format!("sk-cetra-{tail32}")));
        assert!(!is_personal_token(&format!("pat-cetra-EU1-{tail32}")));
        assert!(!is_personal_token(&format!("pat-cetra-eu1-{tail24}")));
    }
}
