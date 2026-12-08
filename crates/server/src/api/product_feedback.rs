//! In-app product feedback request (`POST /api/v1/product-feedback`).

use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// Category of an in-app product feedback message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProductFeedbackCategory {
    /// Something is broken or behaving unexpectedly.
    Bug,
    /// A feature request or improvement suggestion.
    Idea,
    /// General feedback or question.
    Other,
}

impl ProductFeedbackCategory {
    /// Human-readable label for email subjects and templates.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Bug => "Bug",
            Self::Idea => "Idea",
            Self::Other => "Other",
        }
    }
}

/// Request body of `POST /api/v1/product-feedback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct ProductFeedbackRequest {
    /// Kind of feedback (`bug`, `idea`, or `other`).
    pub category: ProductFeedbackCategory,
    /// Feedback text (trimmed, 1 to 4000 characters).
    pub message: String,
    /// Optional current org slug, used to look up the org's plan when the caller belongs to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// Optional current route pathname (no query string or fragment, at most 200 characters).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
}
