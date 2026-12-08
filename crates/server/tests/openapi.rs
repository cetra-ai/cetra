//! The committed OpenAPI contract and the checks that keep it honest.
//!
//! Spec 09. Regenerate with `just openapi`.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use serde_json::Value;

use cetra_server::api::openapi::openapi;

const OPERATIONS: &[(&str, &str, &str)] = &[
    (
        "get",
        "/api/auth/authorize/{provider}",
        "get_oauth_authorize",
    ),
    ("get", "/api/auth/callback/{provider}", "get_oauth_callback"),
    ("get", "/api/auth/sso/authorize", "get_sso_authorize"),
    ("post", "/api/auth/sso/discover", "post_sso_discover"),
    ("get", "/api/auth/saml/{org_id}", "get_saml_metadata"),
    ("get", "/api/auth/saml/{org_id}/start", "get_saml_start"),
    ("post", "/api/auth/saml/{org_id}/acs", "post_saml_acs"),
    ("get", "/api/auth/config", "get_auth_config"),
    ("post", "/api/auth/setup", "post_setup"),
    ("post", "/api/auth/login", "post_login"),
    ("post", "/api/auth/logout", "post_logout"),
    ("post", "/api/auth/signup", "post_signup"),
    ("get", "/api/auth/invites/{token}", "get_invite_preview"),
    (
        "post",
        "/api/auth/invites/{token}/accept",
        "post_invite_accept",
    ),
    ("get", "/api/v1/admin/users", "list_admin_users"),
    ("post", "/api/v1/admin/users", "post_admin_user"),
    ("patch", "/api/v1/admin/users/{id}", "patch_admin_user"),
    (
        "post",
        "/api/v1/admin/users/{id}/reset-link",
        "post_admin_user_reset_link",
    ),
    ("get", "/api/v1/admin/settings", "get_admin_settings"),
    ("get", "/api/v1/admin/license", "get_admin_license"),
    ("put", "/api/v1/admin/license", "put_admin_license"),
    (
        "post",
        "/api/v1/admin/settings/test-email",
        "post_admin_settings_test_email",
    ),
    ("get", "/api/auth/me", "get_me"),
    ("post", "/api/auth/password/forgot", "post_password_forgot"),
    ("post", "/api/auth/password/reset", "post_password_reset"),
    ("post", "/api/auth/email/verify", "post_email_verify"),
    (
        "post",
        "/api/auth/email/verify/resend",
        "post_email_verify_resend",
    ),
    ("post", "/api/auth/device/code", "post_device_code"),
    ("post", "/api/auth/device/token", "post_device_token"),
    ("get", "/api/auth/device/{user_code}", "get_device_request"),
    (
        "post",
        "/api/auth/device/{user_code}/approve",
        "post_device_approve",
    ),
    (
        "post",
        "/api/auth/device/{user_code}/deny",
        "post_device_deny",
    ),
    ("patch", "/api/v1/me", "patch_me"),
    ("post", "/api/v1/me/password", "post_me_password"),
    ("get", "/api/v1/me/tokens", "list_personal_tokens"),
    ("post", "/api/v1/me/tokens", "post_personal_token"),
    (
        "delete",
        "/api/v1/me/tokens/current",
        "delete_current_token",
    ),
    ("delete", "/api/v1/me/tokens/{id}", "delete_personal_token"),
    ("get", "/api/v1/orgs", "list_orgs"),
    ("post", "/api/v1/orgs", "post_org"),
    ("get", "/api/v1/orgs/{org}", "get_org"),
    (
        "get",
        "/api/v1/orgs/{org}/entitlements",
        "get_org_entitlements",
    ),
    ("get", "/api/v1/orgs/{org}/offers", "get_org_offers"),
    ("get", "/api/v1/orgs/{org}/usage", "get_org_usage"),
    ("get", "/api/v1/orgs/{org}/sso", "get_org_sso"),
    ("get", "/api/v1/orgs/{org}/scim", "get_org_scim"),
    ("patch", "/api/v1/orgs/{org}/scim", "update_org_scim"),
    (
        "post",
        "/api/v1/orgs/{org}/scim/tokens",
        "create_org_scim_token",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/scim/tokens/{id}",
        "revoke_org_scim_token",
    ),
    (
        "get",
        "/api/v1/orgs/{org}/scim/groups",
        "list_org_scim_groups",
    ),
    (
        "put",
        "/api/v1/orgs/{org}/scim/groups/{id}/mapping",
        "put_org_scim_group_mapping",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/scim/groups/{id}/mapping",
        "delete_org_scim_group_mapping",
    ),
    ("patch", "/api/v1/orgs/{org}/sso", "patch_org_sso"),
    (
        "put",
        "/api/v1/orgs/{org}/sso/provider",
        "put_org_sso_provider",
    ),
    (
        "put",
        "/api/v1/orgs/{org}/sso/saml",
        "put_org_saml_provider",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/sso/provider",
        "delete_org_sso_provider",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/sso/domains",
        "post_org_sso_domain",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/sso/domains/{id}/verify",
        "post_org_sso_domain_verify",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/sso/domains/{id}",
        "delete_org_sso_domain",
    ),
    (
        "put",
        "/api/internal/v1/orgs/{org_id}/entitlements",
        "put_org_entitlements_token",
    ),
    ("post", "/api/internal/v1/orgs", "post_internal_org"),
    (
        "delete",
        "/api/internal/v1/orgs/{org_id}",
        "delete_internal_org",
    ),
    ("get", "/api/internal/v1/usage", "list_internal_usage"),
    (
        "get",
        "/api/internal/v1/deletions",
        "list_internal_deletions",
    ),
    (
        "post",
        "/api/internal/v1/users/revoke",
        "post_internal_user_revoke",
    ),
    (
        "post",
        "/api/internal/v1/users/disable",
        "post_internal_user_disable",
    ),
    (
        "post",
        "/api/internal/v1/users/delete",
        "post_internal_user_delete",
    ),
    (
        "post",
        "/api/internal/v1/memberships/lookup",
        "post_internal_membership_lookup",
    ),
    (
        "get",
        "/api/internal/v1/orgs/{org_id}/members",
        "list_internal_org_members",
    ),
    (
        "post",
        "/api/internal/v1/device/codes",
        "post_internal_device_code",
    ),
    ("patch", "/api/v1/orgs/{org}", "patch_org"),
    ("get", "/api/v1/orgs/{org}/members", "list_org_members"),
    (
        "patch",
        "/api/v1/orgs/{org}/members/{user}",
        "patch_org_member",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/members/{user}",
        "delete_org_member",
    ),
    ("get", "/api/v1/orgs/{org}/invites", "list_org_invites"),
    ("post", "/api/v1/orgs/{org}/invites", "post_org_invite"),
    (
        "delete",
        "/api/v1/orgs/{org}/invites/{id}",
        "delete_org_invite",
    ),
    (
        "get",
        "/api/v1/orgs/{org}/llm-connections",
        "list_llm_connections",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/llm-connections",
        "post_llm_connection",
    ),
    (
        "get",
        "/api/v1/orgs/{org}/llm-connections/{id}",
        "get_llm_connection",
    ),
    (
        "patch",
        "/api/v1/orgs/{org}/llm-connections/{id}",
        "patch_llm_connection",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/llm-connections/{id}",
        "delete_llm_connection",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/llm-connections/{id}/test",
        "post_llm_connection_test",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/llm-connections/test",
        "post_unsaved_llm_connection_test",
    ),
    ("get", "/api/v1/orgs/{org}/models", "list_org_model_prices"),
    ("post", "/api/v1/orgs/{org}/models", "post_org_model_price"),
    (
        "patch",
        "/api/v1/orgs/{org}/models/{id}",
        "patch_org_model_price",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/models/{id}",
        "delete_org_model_price",
    ),
    ("get", "/api/v1/orgs/{org}/projects", "list_projects"),
    ("post", "/api/v1/orgs/{org}/projects", "post_project"),
    (
        "get",
        "/api/v1/orgs/{org}/projects/activity",
        "get_projects_activity",
    ),
    ("get", "/api/v1/projects/{project}", "get_project"),
    ("patch", "/api/v1/projects/{project}", "patch_project"),
    (
        "get",
        "/api/v1/projects/{project}/api-keys",
        "list_api_keys",
    ),
    (
        "post",
        "/api/v1/projects/{project}/api-keys",
        "post_api_key",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/api-keys/{id}",
        "delete_api_key",
    ),
    (
        "get",
        "/api/v1/projects/{project}/members",
        "list_project_members",
    ),
    (
        "put",
        "/api/v1/projects/{project}/members/{user}",
        "put_project_member",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/members/{user}",
        "delete_project_member",
    ),
    ("get", "/api/v1/projects/{project}/traces", "list_traces"),
    (
        "get",
        "/api/v1/projects/{project}/traces/totals",
        "get_trace_totals",
    ),
    (
        "get",
        "/api/v1/projects/{project}/traces/stream",
        "stream_traces",
    ),
    (
        "get",
        "/api/v1/projects/{project}/traces/{trace_id}",
        "get_trace",
    ),
    (
        "get",
        "/api/v1/projects/{project}/traces/{trace_id}/stream",
        "stream_trace",
    ),
    (
        "get",
        "/api/v1/projects/{project}/traces/{trace_id}/spans/{span_id}",
        "get_span",
    ),
    ("get", "/api/v1/projects/{project}/spans", "list_spans"),
    (
        "get",
        "/api/v1/projects/{project}/sessions",
        "list_sessions",
    ),
    (
        "get",
        "/api/v1/projects/{project}/sessions/{session_id}",
        "get_session",
    ),
    ("get", "/api/v1/projects/{project}/users", "list_users"),
    (
        "get",
        "/api/v1/projects/{project}/users/{user_id}",
        "get_user",
    ),
    ("get", "/api/v1/projects/{project}/scores", "list_scores"),
    ("post", "/api/v1/projects/{project}/scores", "create_scores"),
    (
        "delete",
        "/api/v1/projects/{project}/scores/{score_id}",
        "delete_score",
    ),
    ("post", "/api/v1/scores", "create_key_scores"),
    ("post", "/api/public/feedback", "post_feedback"),
    ("post", "/v1/agent-context", "post_agent_context"),
    ("get", "/api/v1/projects/{project}/schema", "get_schema"),
    (
        "get",
        "/api/v1/projects/{project}/saved-views",
        "list_saved_views",
    ),
    (
        "post",
        "/api/v1/projects/{project}/saved-views",
        "create_saved_view",
    ),
    (
        "get",
        "/api/v1/projects/{project}/saved-views/{id}",
        "get_saved_view",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/saved-views/{id}",
        "update_saved_view",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/saved-views/{id}",
        "delete_saved_view",
    ),
    (
        "get",
        "/api/v1/projects/{project}/annotation-queues",
        "list_annotation_queues",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues",
        "create_annotation_queue",
    ),
    (
        "get",
        "/api/v1/projects/{project}/annotation-queues/{id}",
        "get_annotation_queue",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/annotation-queues/{id}",
        "update_annotation_queue",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/annotation-queues/{id}",
        "delete_annotation_queue",
    ),
    (
        "get",
        "/api/v1/projects/{project}/annotation-queues/{id}/items",
        "list_annotation_queue_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items",
        "add_annotation_queue_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/matching/preview",
        "preview_annotation_queue_matching",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/matching",
        "add_annotation_queue_matching",
    ),
    (
        "get",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}",
        "get_annotation_queue_item",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}",
        "remove_annotation_queue_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/next",
        "next_annotation_queue_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}/lease",
        "lease_annotation_queue_item",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}/lease",
        "release_annotation_queue_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}/complete",
        "complete_annotation_queue_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}/skip",
        "skip_annotation_queue_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/annotation-queues/{id}/items/{item_id}/reopen",
        "reopen_annotation_queue_item",
    ),
    (
        "get",
        "/api/v1/projects/{project}/dashboards",
        "list_dashboards",
    ),
    (
        "post",
        "/api/v1/projects/{project}/dashboards",
        "create_dashboard",
    ),
    (
        "get",
        "/api/v1/projects/{project}/dashboards/{id}",
        "get_dashboard",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/dashboards/{id}",
        "update_dashboard",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/dashboards/{id}",
        "delete_dashboard",
    ),
    (
        "post",
        "/api/v1/projects/{project}/dashboards/query",
        "query_widget",
    ),
    (
        "get",
        "/api/v1/projects/{project}/dashboards/overview",
        "get_overview",
    ),
    (
        "put",
        "/api/v1/projects/{project}/dashboards/overview",
        "save_overview",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/dashboards/overview",
        "reset_overview",
    ),
    ("post", "/api/v1/projects/{project}/sql", "run_sql"),
    (
        "get",
        "/api/v1/projects/{project}/channels",
        "list_channels",
    ),
    (
        "post",
        "/api/v1/projects/{project}/channels",
        "create_channel",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/channels/{id}",
        "update_channel",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/channels/{id}",
        "delete_channel",
    ),
    (
        "post",
        "/api/v1/projects/{project}/channels/{id}/test",
        "test_channel",
    ),
    (
        "get",
        "/api/v1/projects/{project}/alert-rules",
        "list_alert_rules",
    ),
    (
        "post",
        "/api/v1/projects/{project}/alert-rules",
        "create_alert_rule",
    ),
    (
        "get",
        "/api/v1/projects/{project}/alert-rules/{id}",
        "get_alert_rule",
    ),
    (
        "get",
        "/api/v1/projects/{project}/alert-rules/issue-preview",
        "get_alert_issue_preview",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/alert-rules/{id}",
        "update_alert_rule",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/alert-rules/{id}",
        "delete_alert_rule",
    ),
    (
        "get",
        "/api/v1/projects/{project}/alert-rules/{id}/events",
        "list_alert_events",
    ),
    (
        "get",
        "/api/v1/projects/{project}/alert-events",
        "list_project_alert_events",
    ),
    (
        "get",
        "/api/v1/projects/{project}/assistant/conversations",
        "list_assistant_conversations",
    ),
    (
        "post",
        "/api/v1/projects/{project}/assistant/conversations",
        "post_assistant_conversation",
    ),
    (
        "get",
        "/api/v1/projects/{project}/assistant/conversations/{id}",
        "get_assistant_conversation",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/assistant/conversations/{id}",
        "patch_assistant_conversation",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/assistant/conversations/{id}",
        "delete_assistant_conversation",
    ),
    (
        "put",
        "/api/v1/projects/{project}/assistant/conversations/{id}/messages/{seq}/feedback",
        "put_assistant_feedback",
    ),
    (
        "post",
        "/api/v1/projects/{project}/assistant/conversations/{id}/turns",
        "post_assistant_turn",
    ),
    ("get", "/api/v1/orgs/{org}/assistant", "get_org_assistant"),
    ("put", "/api/v1/orgs/{org}/assistant", "put_org_assistant"),
    (
        "post",
        "/api/v1/orgs/{org}/assistant/test",
        "post_org_assistant_test",
    ),
    (
        "get",
        "/api/v1/projects/{project}/assistant",
        "get_project_assistant",
    ),
    ("post", "/api/v1/projects/{project}/facets", "post_facets"),
    (
        "get",
        "/api/v1/projects/{project}/media/{sha256}",
        "get_media",
    ),
    (
        "get",
        "/api/v1/projects/{project}/deletions",
        "list_deletions",
    ),
    (
        "post",
        "/api/v1/projects/{project}/deletions",
        "create_deletion",
    ),
    (
        "post",
        "/api/v1/projects/{project}/deletions/preview",
        "preview_deletion",
    ),
    (
        "get",
        "/api/v1/projects/{project}/deletions/{id}",
        "get_deletion",
    ),
    ("delete", "/api/v1/projects/{project}", "delete_project"),
    ("delete", "/api/v1/orgs/{org}", "delete_org"),
    ("get", "/api/v1/orgs/{org}/deletions", "list_org_deletions"),
    (
        "get",
        "/api/v1/orgs/{org}/audit-events",
        "list_org_audit_events",
    ),
    (
        "get",
        "/api/v1/orgs/{org}/audit-events/export",
        "get_org_audit_export",
    ),
    (
        "get",
        "/api/v1/admin/audit-events",
        "list_admin_audit_events",
    ),
    (
        "get",
        "/api/v1/admin/audit-events/export",
        "get_admin_audit_export",
    ),
    (
        "get",
        "/api/v1/orgs/{org}/audit-stream",
        "get_org_audit_stream",
    ),
    (
        "put",
        "/api/v1/orgs/{org}/audit-stream",
        "put_org_audit_stream",
    ),
    (
        "delete",
        "/api/v1/orgs/{org}/audit-stream",
        "delete_org_audit_stream",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/audit-stream/secret",
        "rotate_org_audit_stream_secret",
    ),
    (
        "post",
        "/api/v1/orgs/{org}/audit-stream/test",
        "test_org_audit_stream",
    ),
    (
        "get",
        "/api/v1/admin/audit-stream",
        "get_admin_audit_stream",
    ),
    (
        "put",
        "/api/v1/admin/audit-stream",
        "put_admin_audit_stream",
    ),
    (
        "delete",
        "/api/v1/admin/audit-stream",
        "delete_admin_audit_stream",
    ),
    (
        "post",
        "/api/v1/admin/audit-stream/secret",
        "rotate_admin_audit_stream_secret",
    ),
    (
        "post",
        "/api/v1/admin/audit-stream/test",
        "test_admin_audit_stream",
    ),
    (
        "get",
        "/api/v1/projects/{project}/evaluators",
        "list_evaluators",
    ),
    (
        "post",
        "/api/v1/projects/{project}/evaluators",
        "post_evaluator",
    ),
    (
        "get",
        "/api/v1/projects/{project}/evaluators/stats",
        "get_evaluator_stats",
    ),
    (
        "get",
        "/api/v1/projects/{project}/evaluators/{id}",
        "get_evaluator",
    ),
    (
        "get",
        "/api/v1/projects/{project}/evaluators/{id}/versions",
        "list_evaluator_versions",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/evaluators/{id}",
        "patch_evaluator",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/evaluators/{id}",
        "delete_evaluator",
    ),
    (
        "get",
        "/api/v1/projects/{project}/evaluator-templates",
        "list_evaluator_templates",
    ),
    (
        "post",
        "/api/v1/projects/{project}/evaluators/test",
        "post_evaluator_test",
    ),
    (
        "get",
        "/api/v1/projects/{project}/online-rules",
        "list_online_rules",
    ),
    (
        "get",
        "/api/v1/projects/{project}/online-rules/stats",
        "get_online_rule_stats",
    ),
    (
        "get",
        "/api/v1/projects/{project}/issue-sources",
        "list_issue_sources",
    ),
    (
        "post",
        "/api/v1/projects/{project}/issue-sources",
        "post_issue_source",
    ),
    (
        "get",
        "/api/v1/projects/{project}/issue-sources/{id}",
        "get_issue_source",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/issue-sources/{id}",
        "patch_issue_source",
    ),
    (
        "post",
        "/api/v1/projects/{project}/issue-sources/{id}/refit",
        "post_issue_source_refit",
    ),
    (
        "get",
        "/api/v1/projects/{project}/issue-sources/{id}/refits",
        "list_issue_source_refits",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/issue-sources/{id}",
        "delete_issue_source",
    ),
    ("get", "/api/v1/projects/{project}/issues", "list_issues"),
    ("get", "/api/v1/projects/{project}/issues/{id}", "get_issue"),
    (
        "get",
        "/api/v1/projects/{project}/issues/{id}/occurrences",
        "get_issue_occurrences",
    ),
    (
        "get",
        "/api/v1/projects/{project}/issues/{id}/events",
        "get_issue_events",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/issues/{id}",
        "patch_issue",
    ),
    (
        "post",
        "/api/v1/projects/{project}/issues/{id}/merge",
        "post_issue_merge",
    ),
    (
        "post",
        "/api/v1/projects/{project}/issues/{id}/dataset-items",
        "post_issue_dataset_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/issues/{id}/queue-items",
        "post_issue_queue_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/online-rules",
        "post_online_rule",
    ),
    (
        "get",
        "/api/v1/projects/{project}/online-rules/{id}",
        "get_online_rule",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/online-rules/{id}",
        "patch_online_rule",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/online-rules/{id}",
        "delete_online_rule",
    ),
    (
        "post",
        "/api/v1/projects/{project}/online-rules/preview",
        "post_online_rule_preview",
    ),
    (
        "post",
        "/api/v1/projects/{project}/online-rules/{id}/resume",
        "post_online_rule_resume",
    ),
    (
        "get",
        "/api/v1/projects/{project}/eval-jobs",
        "list_eval_jobs",
    ),
    (
        "get",
        "/api/v1/projects/{project}/eval-jobs/{id}",
        "get_eval_job",
    ),
    (
        "post",
        "/api/v1/projects/{project}/evaluators/{id}/run",
        "post_evaluator_run",
    ),
    (
        "post",
        "/api/v1/projects/{project}/playground/runs",
        "post_playground_run",
    ),
    (
        "get",
        "/api/v1/projects/{project}/online-rules/{id}/backfills",
        "list_backfills",
    ),
    (
        "post",
        "/api/v1/projects/{project}/online-rules/{id}/backfills",
        "post_backfill",
    ),
    (
        "post",
        "/api/v1/projects/{project}/online-rules/{id}/backfills/estimate",
        "post_backfill_estimate",
    ),
    (
        "get",
        "/api/v1/projects/{project}/score-definitions",
        "list_score_definitions",
    ),
    (
        "post",
        "/api/v1/projects/{project}/score-definitions",
        "post_score_definition",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/score-definitions/{id}",
        "patch_score_definition",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/score-definitions/{id}",
        "delete_score_definition",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets",
        "list_datasets",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets",
        "post_dataset",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}",
        "get_dataset",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/datasets/{dataset}",
        "patch_dataset",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/datasets/{dataset}",
        "delete_dataset",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}/versions",
        "list_dataset_versions",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}/items",
        "list_dataset_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/items",
        "post_dataset_items",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}/items/{item_id}",
        "get_dataset_item",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/datasets/{dataset}/items/{item_id}",
        "patch_dataset_item",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/datasets/{dataset}/items/{item_id}",
        "delete_dataset_item",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/items/from-trace",
        "post_dataset_item_from_trace",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/import/preview",
        "post_dataset_import_preview",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/import",
        "post_dataset_import",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}/export",
        "get_dataset_export",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/datasets/{dataset}/items",
        "patch_dataset_items",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/items/delete",
        "post_dataset_items_delete",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/items/from-traces",
        "post_dataset_items_from_traces",
    ),
    (
        "post",
        "/api/v1/projects/{project}/datasets/{dataset}/restore",
        "restore_dataset",
    ),
    (
        "get",
        "/api/v1/projects/{project}/datasets/{dataset}/versions/{version}/changes",
        "list_dataset_version_changes",
    ),
    (
        "get",
        "/api/v1/projects/{project}/dataset-trends",
        "list_experiment_trends",
    ),
    (
        "get",
        "/api/v1/projects/{project}/experiments",
        "list_experiments",
    ),
    (
        "post",
        "/api/v1/projects/{project}/experiments",
        "post_experiment",
    ),
    (
        "get",
        "/api/v1/projects/{project}/experiments/{id}",
        "get_experiment",
    ),
    (
        "get",
        "/api/v1/projects/{project}/experiments/{id}/results",
        "get_experiment_results",
    ),
    (
        "get",
        "/api/v1/projects/{project}/experiments/compare",
        "compare_experiments",
    ),
    (
        "get",
        "/api/v1/projects/{project}/experiments/summaries",
        "get_experiment_summaries",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/experiments/{id}",
        "delete_experiment",
    ),
    (
        "post",
        "/api/v1/projects/{project}/experiments/{id}/items",
        "post_experiment_results",
    ),
    (
        "post",
        "/api/v1/projects/{project}/experiments/{id}/finish",
        "post_experiment_finish",
    ),
    ("get", "/api/v1/projects/{project}/models", "list_models"),
    (
        "get",
        "/api/v1/projects/{project}/models/resolve",
        "resolve_model_price",
    ),
    (
        "post",
        "/api/v1/projects/{project}/models",
        "post_model_price",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/models/{id}",
        "patch_model_price",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/models/{id}",
        "delete_model_price",
    ),
    ("get", "/api/v1/projects/{project}/prompts", "list_prompts"),
    ("post", "/api/v1/projects/{project}/prompts", "post_prompt"),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}",
        "get_prompt",
    ),
    (
        "patch",
        "/api/v1/projects/{project}/prompts/{prompt}",
        "patch_prompt",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/prompts/{prompt}",
        "delete_prompt",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}/resolve",
        "get_prompt_resolve",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}/versions",
        "list_prompt_versions",
    ),
    (
        "post",
        "/api/v1/projects/{project}/prompts/{prompt}/versions",
        "post_prompt_version",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}/versions/{version}",
        "get_prompt_version",
    ),
    (
        "put",
        "/api/v1/projects/{project}/prompts/{prompt}/labels/{label}",
        "put_prompt_label",
    ),
    (
        "delete",
        "/api/v1/projects/{project}/prompts/{prompt}/labels/{label}",
        "delete_prompt_label",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}/label-events",
        "list_prompt_label_events",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompts/{prompt}/metrics",
        "get_prompt_metrics",
    ),
    (
        "get",
        "/api/v1/projects/{project}/prompt-settings",
        "get_prompt_settings",
    ),
    (
        "put",
        "/api/v1/projects/{project}/prompt-settings",
        "put_prompt_settings",
    ),
    ("post", "/api/v1/analytics/events", "post_analytics_events"),
    ("post", "/api/v1/product-feedback", "post_product_feedback"),
];

const QUERY_OR_BODY: &[&str] = &[
    "get_org_usage",
    "list_internal_usage",
    "list_internal_deletions",
    "post_internal_user_revoke",
    "post_internal_user_disable",
    "post_internal_membership_lookup",
    "list_internal_org_members",
    "list_alert_events",
    "list_project_alert_events",
    "list_org_members",
    "list_org_invites",
    "list_llm_connections",
    "list_project_members",
    "list_projects",
    "get_projects_activity",
    "list_api_keys",
    "list_personal_tokens",
    "list_traces",
    "stream_trace",
    "get_trace",
    "list_spans",
    "list_sessions",
    "get_session",
    "list_users",
    "get_user",
    "list_scores",
    "list_saved_views",
    "get_saved_view",
    "list_dashboards",
    "get_dashboard",
    "get_overview",
    "list_deletions",
    "get_deletion",
    "list_org_deletions",
    "list_org_audit_events",
    "get_org_audit_export",
    "list_admin_audit_events",
    "get_admin_audit_export",
    "list_evaluators",
    "list_evaluator_versions",
    "list_score_definitions",
    "list_datasets",
    "list_dataset_versions",
    "list_prompts",
    "get_prompt_resolve",
    "list_prompt_versions",
    "list_prompt_label_events",
    "get_prompt_metrics",
    "list_dataset_items",
    "list_dataset_version_changes",
    "list_experiment_trends",
    "get_dataset_item",
    "list_experiments",
    "get_experiment",
    "list_models",
    "resolve_model_price",
    "list_org_model_prices",
    "list_online_rules",
    "list_issue_sources",
    "post_online_rule_preview",
    "post_backfill_estimate",
    "list_eval_jobs",
];

/// Read operations with a handler (D-G-23): their errors include 422.
const READ_OPERATIONS: &[&str] = &[
    "list_traces",
    "get_trace_totals",
    "stream_traces",
    "get_trace",
    "get_span",
    "list_spans",
    "list_sessions",
    "get_session",
    "list_users",
    "get_user",
    "list_scores",
    "get_experiment_results",
    "compare_experiments",
    "get_evaluator_stats",
    "get_online_rule_stats",
    "get_experiment_summaries",
    "list_issues",
    "get_issue",
    "get_issue_occurrences",
    "get_alert_issue_preview",
    "get_prompt_metrics",
];

const TAGS: &[&str] = &[
    "admin",
    "auth",
    "orgs",
    "llm_connections",
    "projects",
    "traces",
    "spans",
    "sessions",
    "users",
    "scores",
    "evaluation",
    "playground",
    "score_definitions",
    "datasets",
    "prompts",
    "experiments",
    "model_prices",
    "schema",
    "saved_views",
    "dashboards",
    "annotation_queues",
    "sql",
    "media",
    "internal",
    "deletions",
    "audit",
    "alerts",
    "issues",
    "assistant",
    "ingest",
    "analytics",
];

const METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace", "query",
];

#[test]
fn contract_file_is_up_to_date() {
    let rendered = rendered_document();
    let path = contract_path();
    if openapi_write_requested() {
        std::fs::write(&path, &rendered).unwrap();
        return;
    }
    let existing = std::fs::read_to_string(&path).unwrap_or_default();
    assert!(
        existing == rendered,
        "crates/server/openapi.json is out of date. Run `just openapi`."
    );
}

#[test]
fn document_lint() {
    let document: Value = serde_json::from_str(&rendered_document()).unwrap();
    let schemas = document["components"]["schemas"]
        .as_object()
        .expect("components.schemas");
    let tag_names: HashSet<&str> = document["tags"]
        .as_array()
        .expect("tags")
        .iter()
        .map(|tag| tag["name"].as_str().unwrap())
        .collect();
    assert_eq!(tag_names, TAGS.iter().copied().collect());

    let found = operations(&document);
    let expected: BTreeSet<_> = OPERATIONS
        .iter()
        .map(|(method, path, id)| (*method, *path, *id))
        .collect();
    assert_eq!(found, expected);

    let security = document["security"].as_array().expect("security");
    assert_eq!(security.len(), 2);
    assert!(security.iter().any(|item| item.get("session").is_some()));
    assert!(security.iter().any(|item| item.get("bearer").is_some()));

    for (method, path, id) in &found {
        let operation = operation(&document, method, path);
        let tags = operation["tags"].as_array().expect(id);
        assert_eq!(tags.len(), 1, "{id}");
        let tag = tags[0].as_str().unwrap();
        assert!(tag_names.contains(tag), "{id} tag {tag}");
        assert!(
            !operation["summary"].as_str().unwrap_or("").is_empty(),
            "{id}"
        );

        let operation_security = operation.get("security").and_then(Value::as_array);
        if matches!(
            *id,
            "create_key_scores"
                | "post_feedback"
                | "post_agent_context"
                | "post_internal_org"
                | "delete_internal_org"
                | "list_internal_usage"
                | "list_internal_deletions"
                | "post_internal_user_revoke"
                | "post_internal_user_disable"
                | "post_internal_user_delete"
                | "post_internal_membership_lookup"
                | "list_internal_org_members"
                | "post_internal_device_code"
        ) {
            let security = operation_security.unwrap_or_else(|| panic!("{id}"));
            assert_eq!(security.len(), 1, "{id}");
            assert!(security[0].get("bearer").is_some(), "{id}");
            assert!(security[0].get("session").is_none(), "{id}");
        } else if matches!(
            *id,
            "get_auth_config"
                | "get_oauth_authorize"
                | "get_sso_authorize"
                | "post_sso_discover"
                | "get_saml_metadata"
                | "get_saml_start"
                | "post_saml_acs"
                | "post_device_code"
                | "post_device_token"
                | "get_oauth_callback"
                | "post_setup"
                | "post_login"
                | "post_logout"
                | "post_signup"
                | "post_password_forgot"
                | "post_password_reset"
                | "post_email_verify"
                | "post_email_verify_resend"
                | "get_invite_preview"
                | "put_org_entitlements_token"
        ) {
            assert_eq!(operation_security.map(Vec::len), Some(0), "{id}");
        } else if matches!(
            *id,
            "patch_me"
                | "post_me_password"
                | "patch_org_member"
                | "delete_org_member"
                | "post_org_invite"
                | "delete_org_invite"
                | "post_invite_accept"
                | "put_project_member"
                | "delete_project_member"
                | "list_api_keys"
                | "post_api_key"
                | "delete_api_key"
                | "list_personal_tokens"
                | "post_personal_token"
                | "delete_personal_token"
                | "list_admin_users"
                | "list_admin_audit_events"
                | "get_admin_audit_export"
                | "get_admin_audit_stream"
                | "put_admin_audit_stream"
                | "delete_admin_audit_stream"
                | "rotate_admin_audit_stream_secret"
                | "test_admin_audit_stream"
                | "get_org_audit_stream"
                | "put_org_audit_stream"
                | "delete_org_audit_stream"
                | "rotate_org_audit_stream_secret"
                | "test_org_audit_stream"
                | "post_admin_user"
                | "patch_admin_user"
                | "post_admin_user_reset_link"
                | "get_admin_settings"
                | "get_admin_license"
                | "put_admin_license"
                | "post_admin_settings_test_email"
                | "get_org_sso"
                | "put_org_sso_provider"
                | "put_org_saml_provider"
                | "delete_org_sso_provider"
                | "patch_org_sso"
                | "post_org_sso_domain"
                | "post_org_sso_domain_verify"
                | "delete_org_sso_domain"
                | "get_org_scim"
                | "update_org_scim"
                | "create_org_scim_token"
                | "revoke_org_scim_token"
                | "list_org_scim_groups"
                | "put_org_scim_group_mapping"
                | "delete_org_scim_group_mapping"
                | "delete_org"
                | "delete_project"
                | "patch_issue"
                | "post_issue_merge"
                | "list_assistant_conversations"
                | "post_assistant_conversation"
                | "get_assistant_conversation"
                | "patch_assistant_conversation"
                | "delete_assistant_conversation"
                | "put_assistant_feedback"
                | "post_assistant_turn"
                | "put_org_assistant"
                | "post_org_assistant_test"
                | "get_project_assistant"
                | "get_device_request"
                | "post_device_approve"
                | "post_device_deny"
                | "post_analytics_events"
                | "post_product_feedback"
        ) {
            let security = operation_security.unwrap_or_else(|| panic!("{id}"));
            assert_eq!(security.len(), 1, "{id}");
            assert!(security[0].get("session").is_some(), "{id}");
            assert!(security[0].get("bearer").is_none(), "{id}");
        } else {
            assert!(operation_security.is_none(), "{id} overrides security");
        }

        let errors: BTreeSet<&str> = operation["responses"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|code| code.starts_with('4'))
            .map(String::as_str)
            .collect();
        let mut expected_errors = BTreeSet::new();
        if *id == "get_me" {
            expected_errors.extend(["401", "429"]);
        } else if *id == "get_oauth_authorize" {
            expected_errors.extend(["404"]);
        } else if *id == "get_sso_authorize" {
            expected_errors.extend(["429"]);
        } else if *id == "get_saml_metadata" {
            expected_errors.extend(["404"]);
        } else if *id == "get_saml_start" {
            expected_errors.extend(["429"]);
        } else if *id == "post_saml_acs" {
            expected_errors.extend(["404", "413", "429"]);
        } else if *id == "post_sso_discover" || *id == "post_device_code" {
            // `post_device_code` also documents a 503; the lint compares 4xx only.
            expected_errors.extend(["400", "429"]);
        } else if *id == "post_device_token" {
            expected_errors.extend(["400"]);
        } else if *id == "post_device_approve" || *id == "post_product_feedback" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_analytics_events" {
            // Always 204 once signed in: no 400 whatever the body held, and a caller past the
            // rate limit also gets 204.
            expected_errors.extend(["401", "403"]);
        } else if *id == "get_oauth_callback" {
            // Failure is a redirect, not a problem response.
        } else if *id == "post_setup" || *id == "post_signup" {
            expected_errors.extend(["400", "403", "409", "429"]);
        } else if *id == "post_login" {
            expected_errors.extend(["401", "403", "429"]);
        } else if *id == "put_org_entitlements_token" {
            expected_errors.extend(["400", "404", "409", "429"]);
        } else if *id == "post_internal_org" {
            expected_errors.extend(["400", "401", "403", "409", "422", "429"]);
        } else if *id == "post_internal_device_code" {
            // The handler never answers 429; the 503 is left out, as the lint compares 4xx only.
            expected_errors.extend(["400", "401", "403", "409"]);
        } else if *id == "list_internal_usage"
            || *id == "list_internal_deletions"
            || *id == "post_internal_user_delete"
            || *id == "post_internal_membership_lookup"
        {
            expected_errors.extend(["400", "401", "403", "429"]);
        } else if *id == "list_internal_org_members" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_password_reset" || *id == "post_password_forgot" {
            expected_errors.extend(["400", "403", "429"]);
        } else if *id == "post_email_verify" {
            expected_errors.extend(["400"]);
        } else if *id == "post_email_verify_resend" {
            expected_errors.extend(["400", "429"]);
        } else if *id == "patch_me" {
            expected_errors.extend(["400", "401", "403"]);
        } else if *id == "post_me_password" || *id == "post_personal_token" {
            expected_errors.extend(["400", "401", "403", "429"]);
        } else if *id == "list_orgs" {
            expected_errors.extend(["400", "401", "429"]);
        } else if *id == "post_org" {
            expected_errors.extend(["400", "401", "403", "409", "429"]);
        } else if *id == "patch_org_member" || *id == "delete_org_member" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "put_project_member"
            || *id == "delete_project_member"
            || *id == "patch_org"
            || *id == "post_api_key"
            || *id == "delete_api_key"
            || *id == "delete_org_invite"
            || *id == "delete_personal_token"
            || *id == "delete_channel"
            || *id == "test_channel"
            || *id == "get_alert_rule"
            || *id == "delete_alert_rule"
            || *id == "patch_assistant_conversation"
            || *id == "put_assistant_feedback"
            || *id == "put_org_assistant"
            || *id == "post_org_assistant_test"
            || *id == "list_org_audit_events"
            || *id == "get_org_audit_export"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "get_invite_preview" {
            expected_errors.extend(["404", "429"]);
        } else if *id == "post_org_invite" || *id == "post_project" || *id == "patch_project" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "list_admin_users"
            || *id == "post_admin_settings_test_email"
            || *id == "list_admin_audit_events"
            || *id == "get_admin_audit_export"
        {
            expected_errors.extend(["400", "401", "403", "429"]);
        } else if *id == "get_admin_settings" || *id == "get_admin_license" {
            expected_errors.extend(["401", "403", "429"]);
        } else if *id == "post_admin_user" || *id == "put_admin_license" {
            expected_errors.extend(["400", "401", "403", "409", "429"]);
        } else if *id == "patch_admin_user" || *id == "post_admin_user_reset_link" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "post_logout" {
            // The handler always answers 204. CSRF is the shared origin check.
        } else if *id == "create_scores" || *id == "create_key_scores" {
            expected_errors.extend(["400", "401", "402", "403", "404", "413", "429"]);
        } else if *id == "delete_score"
            || *id == "delete_saved_view"
            || *id == "delete_dashboard"
            || *id == "reset_overview"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "create_saved_view"
            || *id == "update_saved_view"
            || *id == "create_dashboard"
            || *id == "update_dashboard"
            || *id == "save_overview"
        {
            // 409: unsharing a view whose owner was deleted, a dashboard past its limit, or a stale version.
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "415", "429"]);
        } else if *id == "post_feedback" {
            expected_errors.extend(["400", "401", "402", "403", "404", "413", "429"]);
        } else if *id == "post_agent_context" {
            expected_errors.extend(["400", "401", "402", "403", "413"]);
        } else if *id == "get_media" {
            expected_errors.extend(["401", "403", "404", "416", "429"]);
        } else if *id == "post_llm_connection"
            || *id == "patch_llm_connection"
            || *id == "delete_llm_connection"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "get_llm_connection"
            || *id == "post_llm_connection_test"
            || *id == "post_unsaved_llm_connection_test"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "create_channel"
            || *id == "update_channel"
            || *id == "create_alert_rule"
            || *id == "update_alert_rule"
            || *id == "put_org_sso_provider"
            || *id == "put_org_saml_provider"
            || *id == "post_org_sso_domain"
            || *id == "patch_org_sso"
            || *id == "update_org_scim"
            || *id == "create_org_scim_token"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "put_org_scim_group_mapping" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_org_sso_domain_verify" || *id == "delete_org_sso_provider" {
            expected_errors.extend(["401", "403", "404", "409", "429"]);
        } else if *id == "run_sql" || *id == "query_widget" || *id == "post_facets" {
            expected_errors.extend(["400", "401", "403", "404", "413", "415", "422", "429"]);
        } else if *id == "create_deletion" {
            expected_errors.extend(["400", "401", "403", "404", "409", "422", "429"]);
        } else if *id == "delete_project"
            || *id == "delete_org"
            || *id == "post_evaluator"
            || *id == "patch_evaluator"
            || *id == "delete_evaluator"
            || *id == "post_score_definition"
            || *id == "patch_score_definition"
            || *id == "post_model_price"
            || *id == "patch_model_price"
            || *id == "delete_model_price"
            || *id == "post_org_model_price"
            || *id == "patch_org_model_price"
            || *id == "delete_org_model_price"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "get_evaluator"
            || *id == "delete_score_definition"
            || *id == "get_prompt_version"
            || *id == "delete_prompt_label"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_playground_run" {
            // The stream answers 503 when a dependency is down; the test collects 4xx codes only.
            expected_errors.extend(["400", "401", "403", "404", "413", "429"]);
        } else if *id == "post_assistant_turn" {
            // The stream answers 503 when a dependency is down; the test collects 4xx codes only.
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "429"]);
        } else if *id == "post_evaluator_test" {
            // The test only collects 4xx codes; the operation also declares 503.
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_online_rule"
            || *id == "patch_online_rule"
            || *id == "post_backfill"
            || *id == "post_issue_source"
            || *id == "patch_issue_source"
            || *id == "patch_issue"
            || *id == "post_issue_merge"
            || *id == "post_issue_dataset_items"
            || *id == "post_issue_source_refit"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "get_online_rule"
            || *id == "get_issue_source"
            || *id == "delete_issue_source"
            || *id == "get_issue_events"
            || *id == "list_issue_source_refits"
            || *id == "list_backfills"
            || *id == "delete_online_rule"
            || *id == "post_online_rule_resume"
            || *id == "get_eval_job"
            || *id == "post_evaluator_run"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_dataset"
            || *id == "patch_dataset"
            || *id == "post_dataset_items"
            || *id == "post_prompt"
            || *id == "post_prompt_version"
            || *id == "put_prompt_label"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "429"]);
        } else if *id == "patch_dataset_item"
            || *id == "patch_prompt"
            || *id == "put_prompt_settings"
        {
            expected_errors.extend(["400", "401", "403", "404", "413", "429"]);
        } else if *id == "delete_dataset_item" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_dataset_item_from_trace" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "patch_dataset_items" || *id == "post_dataset_items_delete" {
            expected_errors.extend(["400", "401", "403", "404", "413", "429"]);
        } else if *id == "post_dataset_items_from_traces" || *id == "restore_dataset" {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "429"]);
        } else if *id == "post_dataset_import_preview" {
            expected_errors.extend(["400", "401", "403", "404", "413", "429"]);
        } else if *id == "post_dataset_import" {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "415", "429"]);
        } else if *id == "get_dataset_export"
            || *id == "list_annotation_queues"
            || *id == "get_annotation_queue"
            || *id == "delete_annotation_queue"
            || *id == "list_annotation_queue_items"
            || *id == "get_annotation_queue_item"
            || *id == "remove_annotation_queue_item"
        {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "post_issue_queue_items" {
            // The test only collects 4xx codes; the operation also declares 503. No 413, 415: the body is small.
            expected_errors.extend(["400", "401", "403", "404", "422", "429"]);
        } else if *id == "add_annotation_queue_items" {
            // The test only collects 4xx codes; the add and preview operations also declare 503.
            expected_errors.extend(["400", "401", "403", "404", "413", "415", "422", "429"]);
        } else if *id == "preview_annotation_queue_matching" {
            expected_errors.extend(["400", "401", "403", "404", "413", "415", "429"]);
        } else if *id == "add_annotation_queue_matching" {
            expected_errors.extend(["400", "401", "403", "404", "413", "415", "422", "429"]);
        } else if *id == "next_annotation_queue_item" {
            expected_errors.extend(["400", "401", "403", "404", "413", "415", "429"]);
        } else if *id == "skip_annotation_queue_item" {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "415", "429"]);
        } else if *id == "lease_annotation_queue_item"
            || *id == "complete_annotation_queue_item"
            || *id == "reopen_annotation_queue_item"
        {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "release_annotation_queue_item" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id == "create_annotation_queue" || *id == "update_annotation_queue" {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "415", "429"]);
        } else if *id == "post_experiment_finish" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "post_experiment" {
            expected_errors.extend(["400", "401", "403", "404", "413", "429"]);
        } else if *id == "post_experiment_results" {
            expected_errors.extend(["400", "401", "403", "404", "409", "413", "429"]);
        } else if *id == "get_org_audit_stream" || *id == "get_admin_audit_stream" {
            expected_errors.extend(["401", "403", "404", "409", "429"]);
        } else if *id == "put_org_audit_stream" {
            expected_errors.extend(["400", "401", "403", "404", "409", "429"]);
        } else if *id == "put_admin_audit_stream" {
            expected_errors.extend(["400", "401", "403", "409", "429"]);
        } else if *id == "delete_org_audit_stream" || *id == "delete_admin_audit_stream" {
            expected_errors.extend(["401", "403", "404", "429"]);
        } else if *id == "rotate_org_audit_stream_secret"
            || *id == "rotate_admin_audit_stream_secret"
        {
            expected_errors.extend(["401", "403", "404", "409", "429"]);
        } else if *id == "test_org_audit_stream" || *id == "test_admin_audit_stream" {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if READ_OPERATIONS.contains(id)
            || *id == "preview_deletion"
            || *id == "post_online_rule_preview"
            || *id == "post_backfill_estimate"
        {
            expected_errors.extend(["400", "401", "403", "404", "422", "429"]);
        } else if *id != "get_auth_config" && QUERY_OR_BODY.contains(id) {
            expected_errors.extend(["400", "401", "403", "404", "429"]);
        } else if *id != "get_auth_config" {
            expected_errors.extend(["401", "403", "404", "429"]);
        }
        assert_eq!(errors, expected_errors, "{id}");
        for code in &errors {
            let response = &operation["responses"][code];
            let content = response["content"]["application/problem+json"]["schema"]["$ref"]
                .as_str()
                .unwrap_or("");
            assert_eq!(content, "#/components/schemas/Problem", "{id} {code}");
        }

        let mut declared = path_parameters(operation);
        if let Some(shared) = document["paths"][path]["parameters"].as_array() {
            declared.extend(parameter_names(shared, "path"));
        }
        for name in brace_names(path) {
            assert!(
                declared.contains(name),
                "{path} missing {name}: {}",
                operation["parameters"]
            );
        }
        if let Some(parameters) = operation["parameters"].as_array() {
            for parameter in parameters {
                if parameter["in"] == "path" {
                    assert_eq!(parameter["required"], true, "{path} {}", parameter["name"]);
                }
                if parameter["in"] == "query" {
                    assert!(
                        !schema_is_nullable(&parameter["schema"]),
                        "{id} query {} is nullable",
                        parameter["name"]
                    );
                }
            }
        }
        if let Some(parameters) = document["paths"][path]["parameters"].as_array() {
            for parameter in parameters {
                if parameter["in"] == "query" {
                    assert!(
                        !schema_is_nullable(&parameter["schema"]),
                        "{path} query {} is nullable",
                        parameter["name"]
                    );
                }
            }
        }
    }

    walk_refs(&document, &mut |reference| {
        let name = reference
            .strip_prefix("#/components/schemas/")
            .unwrap_or_else(|| panic!("unresolved $ref {reference}"));
        assert!(schemas.contains_key(name), "missing schema {name}");
    });

    for (name, schema) in schemas {
        assert!(is_pascal(name), "component {name}");
        // The SAML form names are fixed by SAML (`SAMLResponse`, `RelayState`), not JSON fields.
        if name != "SamlAcsForm" {
            check_property_names(schema, name);
        }
    }

    let pages = [
        ("TracePage", "TraceSummary"),
        ("SpanPage", "SpanSummary"),
        ("SessionPage", "SessionSummary"),
        ("EndUserPage", "EndUserSummary"),
        ("ScorePage", "Score"),
        ("OrgPage", "OrgMembership"),
        ("OrgMemberPage", "OrgMember"),
        ("InvitePage", "Invite"),
        ("AdminUserPage", "AdminUser"),
        ("ProjectMemberPage", "ProjectMember"),
        ("ProjectPage", "Project"),
        ("ApiKeyPage", "ApiKey"),
        ("PersonalTokenPage", "PersonalToken"),
        ("SavedViewPage", "SavedView"),
        ("DashboardPage", "DashboardSummary"),
        ("AssistantConversationPage", "AssistantConversation"),
        ("LlmConnectionPage", "LlmConnection"),
        ("DeletionPage", "Deletion"),
        ("EvaluatorPage", "Evaluator"),
        ("EvaluatorVersionPage", "EvaluatorVersion"),
        ("ScoreDefinitionPage", "ScoreDefinition"),
        ("DatasetPage", "Dataset"),
        ("DatasetVersionPage", "DatasetVersion"),
        ("DatasetItemPage", "DatasetItem"),
        ("PromptPage", "Prompt"),
        ("PromptVersionPage", "PromptVersion"),
        ("PromptLabelEventPage", "PromptLabelEvent"),
        ("ExperimentPage", "Experiment"),
        ("ModelPricePage", "ModelPrice"),
        ("ChannelPage", "NotificationChannel"),
        ("AlertRulePage", "AlertRule"),
        ("AlertEventPage", "AlertEvent"),
        ("OnlineRulePage", "OnlineRule"),
        ("IssueSourcePage", "IssueSource"),
        ("IssuePage", "Issue"),
        ("EvalJobPage", "EvalJob"),
        ("BackfillPage", "Backfill"),
    ];
    for (page, item) in pages {
        let schema = &schemas[page];
        let reference = schema["properties"]["data"]["items"]["$ref"]
            .as_str()
            .unwrap_or_else(|| panic!("{page} data items"));
        assert_eq!(reference, format!("#/components/schemas/{item}"));
        let required = schema["required"].as_array().unwrap();
        assert!(
            required.iter().any(|field| field == "next_cursor"),
            "{page}"
        );
        let cursor_types = &schema["properties"]["next_cursor"]["type"];
        assert!(
            cursor_types
                .as_array()
                .unwrap()
                .iter()
                .any(|ty| ty == "null")
        );
    }

    assert!(
        schemas["SpanSummary"]["required"]
            .as_array()
            .unwrap()
            .iter()
            .any(|field| field == "tags")
    );
    assert_ne!(schemas["MessageRole"], schemas["OrgRole"]);
    assert!(schemas.contains_key("MessageRole"));
    assert!(schemas.contains_key("OrgRole"));
    assert_nullability(schemas);
    assert_exclusions(&document);
}

fn openapi_write_requested() -> bool {
    write_requested("CETRA_OPENAPI_WRITE")
}

fn write_requested(name: &str) -> bool {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => false,
        Ok(value) if value == "1" => true,
        Ok(value) if value.is_empty() => false,
        Ok(_) | Err(_) => panic!("set {name}=1 to write, or unset it"),
    }
}

fn rendered_document() -> String {
    let json = serde_json::to_string_pretty(&openapi())
        .unwrap_or_else(|error| panic!("openapi json: {error}"));
    format!("{json}\n")
}

fn contract_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("openapi.json")
}

fn operations(document: &Value) -> BTreeSet<(&str, &str, &str)> {
    let mut found = BTreeSet::new();
    let Some(paths) = document["paths"].as_object() else {
        panic!("paths");
    };
    for (path, item) in paths {
        for method in METHODS {
            let Some(operation) = item.get(*method) else {
                continue;
            };
            let Some(id) = operation["operationId"].as_str() else {
                panic!("{method} {path} has no operationId");
            };
            found.insert((*method, path.as_str(), id));
        }
    }
    found
}

fn operation<'a>(document: &'a Value, method: &str, path: &str) -> &'a Value {
    &document["paths"][path][method]
}

fn path_parameters(operation: &Value) -> HashSet<&str> {
    operation["parameters"]
        .as_array()
        .map(|parameters| parameter_names(parameters, "path"))
        .unwrap_or_default()
}

fn parameter_names<'a>(parameters: &'a [Value], location: &str) -> HashSet<&'a str> {
    parameters
        .iter()
        .filter(|parameter| parameter["in"] == location)
        .filter_map(|parameter| parameter["name"].as_str())
        .collect()
}

fn brace_names(path: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = path;
    while let Some(start) = rest.find('{') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('}') else {
            break;
        };
        names.push(&after[..end]);
        rest = &after[end + 1..];
    }
    names
}

fn walk_refs(value: &Value, visit: &mut impl FnMut(&str)) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                visit(reference);
            }
            for child in map.values() {
                walk_refs(child, visit);
            }
        }
        Value::Array(items) => {
            for child in items {
                walk_refs(child, visit);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

fn check_property_names(schema: &Value, owner: &str) {
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (name, child) in properties {
            assert!(is_snake(name), "{owner}.{name}");
            check_property_names(child, name);
        }
    }
    for key in ["items", "additionalProperties", "not"] {
        if let Some(child) = schema.get(key).filter(|child| child.is_object()) {
            check_property_names(child, owner);
        }
    }
    for key in ["oneOf", "anyOf", "allOf"] {
        if let Some(items) = schema.get(key).and_then(Value::as_array) {
            for child in items {
                check_property_names(child, owner);
            }
        }
    }
}

fn assert_exclusions(document: &Value) {
    const EXPECTED: &[&str] = &[
        "get_session",
        "get_trace_totals",
        "get_user",
        "list_sessions",
        "list_spans",
        "list_traces",
        "list_users",
        "stream_traces",
    ];
    const TEXT: &str = "Evaluation, playground and assistant traces (`environment = cetra-eval`, `environment = cetra-playground` or `environment = cetra-assistant`) and experiment traces are excluded unless `include_eval` or `include_experiments` is set.";
    let mut found = BTreeSet::new();
    let Some(paths) = document["paths"].as_object() else {
        panic!("paths");
    };
    for (path, item) in paths {
        let Some(operations) = item.as_object() else {
            continue;
        };
        for (method, operation) in operations {
            if method == "parameters" {
                continue;
            }
            let Some(operation) = operation.as_object() else {
                continue;
            };
            let id = operation["operationId"].as_str().unwrap_or(path);
            let names: HashSet<&str> = operation
                .get("parameters")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|parameter| parameter["in"] == "query")
                .filter_map(|parameter| parameter["name"].as_str())
                .collect();
            if !names.contains("include_eval") {
                continue;
            }
            found.insert(id.to_owned());
            assert!(
                names.contains("include_experiments"),
                "{id} is missing include_experiments"
            );
            let description = operation["description"].as_str().unwrap_or("");
            assert!(
                description.starts_with(TEXT),
                "{id} description does not start with the exclusions text"
            );
        }
    }
    let expected: BTreeSet<String> = EXPECTED.iter().map(|id| (*id).to_owned()).collect();
    assert_eq!(found, expected);
}

fn assert_nullability(schemas: &serde_json::Map<String, Value>) {
    const D65: &[(&str, &[&str])] = &[
        ("Message", &["finish_reason", "name"]),
        ("ToolCallPart", &["id"]),
        ("ToolCallResponsePart", &["id"]),
        ("UriPart", &["mime_type", "modality", "transcript"]),
        ("BlobPart", &["mime_type", "modality", "transcript"]),
        ("TextPart", &[]),
        ("ReasoningPart", &[]),
        ("UnknownPart", &[]),
    ];
    // `null` is a value here, not an absent field: a PATCH clears retention with it
    // (`api/openapi.rs` NULL_IS_A_VALUE).
    const NULL_IS_A_VALUE: &[(&str, &[&str])] = &[
        ("AssistantFeedbackRequest", &["feedback"]),
        ("CreateProjectRequest", &["retention_days"]),
        ("UpdateProjectRequest", &["retention_days"]),
        (
            "UpdateDatasetRequest",
            &["description", "input_schema", "expected_schema"],
        ),
        ("UpdateIssueSourceRequest", &["filter"]),
        ("UpdateIssueRequest", &["description"]),
        ("AgentContextBody", &["repository", "branch", "user"]),
        ("UpdatePromptRequest", &["description"]),
    ];
    let allowed_names: HashSet<&str> = D65
        .iter()
        .chain(NULL_IS_A_VALUE)
        .map(|(name, _)| *name)
        .collect();
    let mut required_nullable = BTreeSet::new();
    for (name, schema) in schemas {
        if let Some((_, fields)) = D65
            .iter()
            .chain(NULL_IS_A_VALUE)
            .find(|(component, _)| *component == name)
        {
            assert_eq!(
                nullable_property_names(schema),
                fields.iter().copied().collect(),
                "{name}"
            );
        }
        collect_required_nullable(
            name,
            schema,
            allowed_names.contains(name.as_str()),
            &mut required_nullable,
        );
    }
    let pages = [
        "TracePage",
        "SpanPage",
        "SessionPage",
        "EndUserPage",
        "ScorePage",
        "OrgPage",
        "OrgMemberPage",
        "InvitePage",
        "AdminUserPage",
        "ProjectMemberPage",
        "ProjectPage",
        "ApiKeyPage",
        "PersonalTokenPage",
        "SavedViewPage",
        "DashboardPage",
        "AssistantConversationPage",
        "AnnotationQueuePage",
        "AnnotationQueueItemPage",
        "LlmConnectionPage",
        "DeletionPage",
        "EvaluatorPage",
        "EvaluatorVersionPage",
        "ScoreDefinitionPage",
        "DatasetPage",
        "DatasetVersionPage",
        "DatasetItemPage",
        "ItemChangePage",
        "PromptPage",
        "PromptVersionPage",
        "PromptLabelEventPage",
        "ExperimentPage",
        "ModelPricePage",
        "ChannelPage",
        "AlertRulePage",
        "AlertEventPage",
        "OnlineRulePage",
        "IssueSourcePage",
        "IssuePage",
        "EvalJobPage",
        "BackfillPage",
        "InternalUsagePage",
        "InternalDropPage",
        "AuditEventPage",
    ];
    let mut expected: BTreeSet<String> = pages
        .iter()
        .map(|page| format!("{page}.next_cursor"))
        .collect();
    // Answers that are not pages, with an always-present cursor (D-J-10, D-J-13).
    expected.insert("CreateExperimentResponse.next_cursor".to_owned());
    expected.insert("ExperimentResults.next_cursor".to_owned());
    expected.insert("ExperimentComparison.next_cursor".to_owned());
    assert_eq!(required_nullable, expected);
}

fn nullable_property_names(schema: &Value) -> BTreeSet<&str> {
    schema["properties"]
        .as_object()
        .map(|properties| {
            properties
                .iter()
                .filter(|(_, property)| schema_is_nullable(property))
                .map(|(name, _)| name.as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn collect_required_nullable(
    component: &str,
    schema: &Value,
    d65: bool,
    required_nullable: &mut BTreeSet<String>,
) {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return;
    };
    let required = schema["required"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>()
        })
        .unwrap_or_default();
    for (name, property) in properties {
        if schema_is_nullable(property) {
            if required.contains(name.as_str()) {
                required_nullable.insert(format!("{component}.{name}"));
            } else {
                assert!(
                    d65,
                    "{component}.{name} is nullable but not required and not a D65 field"
                );
            }
        }
        collect_required_nullable(component, property, d65, required_nullable);
        if let Some(items) = property.get("items") {
            collect_required_nullable(component, items, d65, required_nullable);
        }
    }
}

fn schema_is_nullable(schema: &Value) -> bool {
    type_includes_null(schema)
        || composite_includes_null(schema, "oneOf")
        || composite_includes_null(schema, "anyOf")
}

fn type_includes_null(schema: &Value) -> bool {
    match schema.get("type") {
        Some(Value::String(ty)) => ty == "null",
        Some(Value::Array(types)) => types.iter().any(|ty| ty.as_str() == Some("null")),
        _ => false,
    }
}

fn composite_includes_null(schema: &Value, key: &str) -> bool {
    schema
        .get(key)
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(type_includes_null))
}

fn is_snake(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|char| char.is_ascii_lowercase() || char.is_ascii_digit() || char == '_')
}

fn is_pascal(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_uppercase()
        && chars.all(|char| char.is_ascii_alphanumeric())
        && !name.contains('_')
        && !name.contains('<')
        && !name.contains('>')
}
