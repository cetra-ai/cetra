//! `orgs` rows and slug rules (spec 04, spec 11).
#![cfg_attr(not(test), allow(dead_code))]

use cetra_core::ids::OrgId;
use rand::RngExt;
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::{MetaError, unique_or};
use crate::auth::{OrgRole, parse_org_role};

/// Random candidates the provisioning call tries after the derived slug (D-FR-2).
pub(crate) const PROVISIONING_RANDOM_SLUGS: usize = 5;

/// Length of a random slug suffix: `[a-z0-9]`, 36^6 values.
const RANDOM_SUFFIX_LEN: usize = 6;

const RANDOM_SUFFIX_CHARS: &[u8; 36] = b"abcdefghijklmnopqrstuvwxyz0123456789";

/// Why a slug was rejected. The message does not contain the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SlugError {
    /// The shape is wrong.
    #[error("invalid slug")]
    Invalid,
    /// The slug is reserved for a UI route.
    #[error("reserved slug")]
    Reserved,
}

/// An `orgs` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OrgRow {
    /// UUIDv7.
    pub(crate) id: OrgId,
    /// Display name.
    pub(crate) name: String,
    /// URL slug, unique across orgs.
    pub(crate) slug: String,
    /// `active` or `deleting`.
    pub(crate) state: String,
    /// Creation time, nanoseconds.
    pub(crate) created_at: i64,
    /// Last change to this row, nanoseconds.
    pub(crate) updated_at: i64,
}

/// UI routes, and the Demo org's slug `demo` (D-C-35), that an org slug must not take. Project
/// slugs use [`PROJECT_RESERVED`] instead.
const RESERVED: &[&str] = &[
    "account", "admin", "api", "assets", "demo", "device", "healthz", "invite", "login", "logout",
    "mcp", "readyz", "reset", "settings", "setup", "signup", "sso", "static", "v1", "verify",
];

/// Org-level UI routes a project slug must not take. A project `settings` would take the
/// URL prefix of `/{org}/settings/…` (spec 11).
const PROJECT_RESERVED: &[&str] = &["settings"];

#[derive(Debug, sqlx::FromRow)]
struct OrgRecord {
    id: String,
    name: String,
    slug: String,
    state: String,
    created_at: i64,
    updated_at: i64,
}

/// 2–48 characters of `[a-z0-9-]`, no leading, trailing, or doubled `-`, and not reserved.
///
/// # Errors
///
/// Returns [`SlugError::Invalid`] for the shape and [`SlugError::Reserved`] for a UI route.
pub(crate) fn validate_slug(slug: &str) -> Result<(), SlugError> {
    validate_slug_shape(slug)?;
    if RESERVED.contains(&slug) {
        return Err(SlugError::Reserved);
    }
    Ok(())
}

/// Shape and [`PROJECT_RESERVED`] for a project slug.
///
/// # Errors
///
/// Returns [`SlugError::Invalid`] for the shape and [`SlugError::Reserved`] for `settings`.
pub(crate) fn validate_project_slug(slug: &str) -> Result<(), SlugError> {
    validate_slug_shape(slug)?;
    if PROJECT_RESERVED.contains(&slug) {
        return Err(SlugError::Reserved);
    }
    Ok(())
}

/// The shape every slug has: 2–48 characters of `[a-z0-9-]` with no leading, trailing or
/// doubled `-`.
fn validate_slug_shape(slug: &str) -> Result<(), SlugError> {
    let chars: Vec<char> = slug.chars().collect();
    let length = chars.len();
    if !(2..=48).contains(&length) {
        return Err(SlugError::Invalid);
    }
    if !chars[0].is_ascii_alphanumeric() || !chars[length - 1].is_ascii_alphanumeric() {
        return Err(SlugError::Invalid);
    }
    if chars.windows(2).any(|pair| pair == ['-', '-'])
        || chars
            .iter()
            .any(|ch| !ch.is_ascii_lowercase() && !ch.is_ascii_digit() && *ch != '-')
    {
        return Err(SlugError::Invalid);
    }
    Ok(())
}

/// Lowercase, collapse non-alphanumerics to one `-`, trim, cut to 48.
///
/// Empty becomes `"org"`. A reserved result gets `-1` appended.
pub(crate) fn slug_from_name(name: &str) -> String {
    derive_slug(name, "org", RESERVED)
}

/// [`slug_from_name`] for a project: empty becomes `"project"`, and a [`PROJECT_RESERVED`]
/// result gets `-1` appended.
pub(crate) fn project_slug_from_name(name: &str) -> String {
    derive_slug(name, "project", PROJECT_RESERVED)
}

/// `base`, then `base-2` … `base-99`, each cut so the result is at most 48 characters.
pub(crate) fn slug_candidates(base: &str) -> Vec<String> {
    let mut slugs = vec![fit(base, "")];
    for suffix in 2..=99 {
        slugs.push(fit(base, &format!("-{suffix}")));
    }
    slugs
}

/// The provisioning call's slug candidates for `name` (D-FR-2): the derived slug, unless it
/// is the `org` fallback, then [`PROVISIONING_RANDOM_SLUGS`] slugs `<derived>-<suffix>`, each
/// cut to 48 characters like [`slug_candidates`]. The derived slug is left out when the name has no
/// ASCII letter or digit (the `org` fallback). Never the numbered variants.
pub(crate) fn provisioning_slug_candidates<R: rand::Rng + ?Sized>(
    name: &str,
    rng: &mut R,
) -> Vec<String> {
    let base = slug_from_name(name);
    let mut slugs = Vec::with_capacity(PROVISIONING_RANDOM_SLUGS + 1);
    if name.chars().any(|ch| ch.is_ascii_alphanumeric()) {
        slugs.push(base.clone());
    }
    for _ in 0..PROVISIONING_RANDOM_SLUGS {
        let suffix: String = (0..RANDOM_SUFFIX_LEN)
            .map(|_| {
                char::from(RANDOM_SUFFIX_CHARS[rng.random_range(0..RANDOM_SUFFIX_CHARS.len())])
            })
            .collect();
        slugs.push(fit(&base, &format!("-{suffix}")));
    }
    slugs
}

fn derive_slug(name: &str, empty: &str, reserved: &[&str]) -> String {
    let lower = name.to_lowercase();
    let mut slug = String::new();
    let mut dash = false;
    for ch in lower.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            dash = false;
            slug.push(ch);
        } else {
            dash = true;
        }
    }
    let mut slug = fit(&slug, "");
    if slug.is_empty() {
        slug = empty.to_owned();
    }
    if reserved.contains(&slug.as_str()) {
        slug.push_str("-1");
    }
    slug
}

/// `base` cut so that `base` + `suffix` is at most 48 characters, without a trailing `-`,
/// then `suffix`. `suffix` is empty or starts with `-`.
fn fit(base: &str, suffix: &str) -> String {
    let room = 48 - suffix.len();
    let mut stem: String = base.chars().take(room).collect();
    while stem.ends_with('-') {
        stem.pop();
    }
    format!("{stem}{suffix}")
}

/// Inserts an org. A duplicate slug is [`MetaError::Conflict`] `"slug taken"`.
///
/// # Errors
///
/// Returns [`MetaError`] when the insert fails.
pub(crate) async fn insert_org(
    conn: &mut SqliteConnection,
    id: OrgId,
    name: &str,
    slug: &str,
    now: i64,
) -> Result<OrgRow, MetaError> {
    let record: OrgRecord = sqlx::query_as(
        "INSERT INTO orgs (id, name, slug, created_at, updated_at) VALUES (?, ?, ?, ?, ?) \
         RETURNING id, name, slug, state, created_at, updated_at",
    )
    .bind(id.to_string())
    .bind(name)
    .bind(slug)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| unique_or(error, "slug taken"))?;
    org_row(record)
}

/// Deletes the org row; foreign keys cascade to members, invites, connections and projects.
/// The org's SSO identities go too: they reference users, not the org, so no key cascades
/// them (track P M5, D-P-52).
///
/// # Errors
///
/// Returns [`MetaError::Db`] when a delete fails.
pub(crate) async fn delete_org(conn: &mut SqliteConnection, id: OrgId) -> Result<(), MetaError> {
    sqlx::query("DELETE FROM identities WHERE provider = ?")
        .bind(format!("org:{id}"))
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM orgs WHERE id = ?")
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// `active` → `deleting`. Returns whether the row changed.
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the update fails.
pub(crate) async fn mark_org_deleting(
    conn: &mut SqliteConnection,
    id: OrgId,
    now: i64,
) -> Result<bool, MetaError> {
    let changed = sqlx::query(
        "UPDATE orgs SET state = 'deleting', updated_at = ? WHERE id = ? AND state = 'active'",
    )
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// Tries [`slug_from_name`], then `-2` … `-99`, in this transaction.
///
/// A primary-key collision also maps to [`MetaError::Conflict`], so it is retried as if it
/// were a slug collision. Callers with a chosen id check [`org_by_id_tx`] first, in the same
/// transaction.
///
/// # Errors
///
/// Returns [`MetaError::Conflict`] `"slug taken"` when every candidate is used.
pub(crate) async fn insert_org_with_derived_slug(
    conn: &mut SqliteConnection,
    id: OrgId,
    name: &str,
    now: i64,
) -> Result<OrgRow, MetaError> {
    for slug in slug_candidates(&slug_from_name(name)) {
        match insert_org(conn, id, name, &slug, now).await {
            Ok(row) => return Ok(row),
            Err(MetaError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(MetaError::Conflict("slug taken"))
}

/// Inserts the org with the first free slug of `candidates`, in this transaction. `None` when
/// every candidate is taken, and nothing is written. Callers with a chosen id check
/// [`org_by_id_tx`] first, so a conflict here is a slug conflict.
///
/// # Errors
///
/// Returns [`MetaError`] when an insert fails for another reason than a taken slug.
pub(crate) async fn insert_org_with_slug_candidates(
    conn: &mut SqliteConnection,
    id: OrgId,
    name: &str,
    candidates: &[String],
    now: i64,
) -> Result<Option<OrgRow>, MetaError> {
    for slug in candidates {
        match insert_org(conn, id, name, slug, now).await {
            Ok(row) => return Ok(Some(row)),
            Err(MetaError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

const ORG_BY_ID_SQL: &str =
    "SELECT id, name, slug, state, created_at, updated_at FROM orgs WHERE id = ?";

/// The org with this id.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or the id does not parse.
pub(crate) async fn org_by_id(pool: &SqlitePool, id: OrgId) -> Result<Option<OrgRow>, MetaError> {
    fetch_org(
        sqlx::query_as(ORG_BY_ID_SQL)
            .bind(id.to_string())
            .fetch_optional(pool)
            .await?,
    )
}

/// The org with this id, in the write transaction.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or the id does not parse.
pub(crate) async fn org_by_id_tx(
    conn: &mut SqliteConnection,
    id: OrgId,
) -> Result<Option<OrgRow>, MetaError> {
    fetch_org(
        sqlx::query_as(ORG_BY_ID_SQL)
            .bind(id.to_string())
            .fetch_optional(&mut *conn)
            .await?,
    )
}

/// The org with this slug.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or the id does not parse.
pub(crate) async fn org_by_slug(
    pool: &SqlitePool,
    slug: &str,
) -> Result<Option<OrgRow>, MetaError> {
    fetch_org(
        sqlx::query_as(
            "SELECT id, name, slug, state, created_at, updated_at FROM orgs WHERE slug = ?",
        )
        .bind(slug)
        .fetch_optional(pool)
        .await?,
    )
}

/// Replaces the display name. The slug stays.
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the update fails.
pub(crate) async fn rename_org(
    conn: &mut SqliteConnection,
    id: OrgId,
    name: &str,
    now: i64,
) -> Result<(), MetaError> {
    sqlx::query("UPDATE orgs SET name = ?, updated_at = ? WHERE id = ?")
        .bind(name)
        .bind(now)
        .bind(id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Active orgs the user belongs to, with that membership's role, ordered by name. Orgs being
/// deleted are left out.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a role or id does not decode.
pub(crate) async fn orgs_of_user(
    pool: &SqlitePool,
    user_id: Uuid,
) -> Result<Vec<(OrgRow, OrgRole)>, MetaError> {
    let records: Vec<MembershipRecord> = sqlx::query_as(
        "SELECT orgs.id, orgs.name, orgs.slug, orgs.state, orgs.created_at, orgs.updated_at, \
         org_members.role FROM org_members JOIN orgs ON orgs.id = org_members.org_id \
         WHERE org_members.user_id = ? AND orgs.state = 'active' ORDER BY orgs.name, orgs.id",
    )
    .bind(user_id.to_string())
    .fetch_all(pool)
    .await?;
    records
        .into_iter()
        .map(|record| {
            let role = parse_org_role(&record.role).ok_or(MetaError::Corrupt {
                table: "org_members",
                column: "role",
            })?;
            Ok((org_row(record.org())?, role))
        })
        .collect()
}

#[derive(Debug, sqlx::FromRow)]
struct MembershipRecord {
    id: String,
    name: String,
    slug: String,
    state: String,
    created_at: i64,
    updated_at: i64,
    role: String,
}

impl MembershipRecord {
    fn org(self) -> OrgRecord {
        OrgRecord {
            id: self.id,
            name: self.name,
            slug: self.slug,
            state: self.state,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

fn fetch_org(record: Option<OrgRecord>) -> Result<Option<OrgRow>, MetaError> {
    record.map(org_row).transpose()
}

fn org_row(record: OrgRecord) -> Result<OrgRow, MetaError> {
    let id = record.id.parse().map_err(|_| MetaError::Corrupt {
        table: "orgs",
        column: "id",
    })?;
    Ok(OrgRow {
        id,
        name: record.name,
        slug: record.slug,
        state: record.state,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    use super::*;
    use crate::meta::members::add_org_member;
    use crate::meta::test_db;
    use crate::meta::users::{NewUser, insert_user};

    #[test]
    fn slugs_match_the_shape_and_the_reserved_list() {
        assert!(validate_slug("acme").is_ok());
        assert!(validate_slug("a1").is_ok());
        for slug in ["a", "-a", "a-", "a--b", "A", &"a".repeat(49)] {
            assert_eq!(validate_slug(slug), Err(SlugError::Invalid), "{slug}");
        }
        assert_eq!(validate_slug("admin"), Err(SlugError::Reserved));
        assert_eq!(validate_slug("sso"), Err(SlugError::Reserved));
        assert_eq!(validate_slug("demo"), Err(SlugError::Reserved));
        assert_eq!(validate_slug("device"), Err(SlugError::Reserved));
        assert_eq!(slug_from_name("Demo"), "demo-1");
        assert_eq!(slug_from_name("Acme, Inc."), "acme-inc");
        assert_eq!(slug_from_name("!!!"), "org");
        assert_eq!(slug_from_name("Admin"), "admin-1");
        assert_eq!(project_slug_from_name("!!!"), "project");
        assert_eq!(project_slug_from_name("Settings"), "settings-1");
        assert_eq!(project_slug_from_name("Admin"), "admin");
    }

    #[test]
    fn project_slugs_reserve_only_settings() {
        assert!(validate_project_slug("admin").is_ok());
        assert!(validate_project_slug("support-bot").is_ok());
        assert_eq!(validate_project_slug("settings"), Err(SlugError::Reserved));
        assert_eq!(validate_project_slug("a"), Err(SlugError::Invalid));
    }

    #[tokio::test]
    async fn mark_org_deleting_changes_an_active_row_once_and_hides_it() {
        let (_dir, db) = test_db().await;
        let user = db
            .write(|conn| {
                Box::pin(async move {
                    let user = insert_user(
                        conn,
                        NewUser {
                            email: "ada@example.com".to_owned(),
                            name: None,
                            password_hash: None,
                            email_verified_at: None,
                            email_verified_via: None,
                            is_instance_admin: false,
                        },
                        1,
                    )
                    .await?;
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    add_org_member(conn, org.id, user.id, OrgRole::Owner, 1).await?;
                    Ok(user)
                })
            })
            .await
            .unwrap();
        let org = org_by_slug(db.reader(), "acme").await.unwrap().unwrap();
        assert_eq!(orgs_of_user(db.reader(), user.id).await.unwrap().len(), 1);

        let changed = db
            .write(move |conn| {
                Box::pin(async move {
                    let first = mark_org_deleting(conn, org.id, 2).await?;
                    let second = mark_org_deleting(conn, org.id, 3).await?;
                    Ok((first, second))
                })
            })
            .await
            .unwrap();
        assert_eq!(changed, (true, false));
        assert!(orgs_of_user(db.reader(), user.id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn derived_slugs_skip_taken_values() {
        let (_dir, db) = test_db().await;
        db.write(|conn| {
            Box::pin(async move {
                let first =
                    insert_org_with_derived_slug(conn, OrgId::new_v7(), "Acme, Inc.", 1).await?;
                assert_eq!(first.slug, "acme-inc");
                let second =
                    insert_org_with_derived_slug(conn, OrgId::new_v7(), "Acme, Inc.", 1).await?;
                assert_eq!(second.slug, "acme-inc-2");
                let third =
                    insert_org_with_derived_slug(conn, OrgId::new_v7(), "Acme, Inc.", 1).await?;
                assert_eq!(third.slug, "acme-inc-3");

                let bang = insert_org_with_derived_slug(conn, OrgId::new_v7(), "!!!", 1).await?;
                assert_eq!(bang.slug, "org");
                for _ in 0..98 {
                    insert_org_with_derived_slug(conn, OrgId::new_v7(), "!!!", 1).await?;
                }
                let error = insert_org_with_derived_slug(conn, OrgId::new_v7(), "!!!", 1)
                    .await
                    .unwrap_err();
                assert!(
                    matches!(error, MetaError::Conflict("slug taken")),
                    "{error}"
                );
                rename_org(conn, first.id, "Acme", 2).await?;
                Ok(())
            })
        })
        .await
        .unwrap();

        let org = org_by_slug(db.reader(), "acme-inc").await.unwrap().unwrap();
        assert_eq!(org.name, "Acme");
        assert_eq!(org.state, "active");
        assert_eq!(
            org_by_id(db.reader(), org.id).await.unwrap().unwrap().slug,
            "acme-inc"
        );
    }

    /// `slug` is `base`, then `-`, then 6 characters of `[a-z0-9]`.
    fn has_random_suffix(slug: &str, base: &str) -> bool {
        let Some(rest) = slug.strip_prefix(base) else {
            return false;
        };
        let Some(suffix) = rest.strip_prefix('-') else {
            return false;
        };
        suffix.len() == RANDOM_SUFFIX_LEN
            && suffix
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    }

    #[test]
    fn provisioning_candidates_start_with_the_derived_slug() {
        let mut rng = StdRng::seed_from_u64(7);
        let slugs = provisioning_slug_candidates("Acme, Inc.", &mut rng);
        assert_eq!(slugs.len(), PROVISIONING_RANDOM_SLUGS + 1);
        assert_eq!(slugs[0], "acme-inc");
        for slug in &slugs[1..] {
            assert!(has_random_suffix(slug, "acme-inc"), "{slug}");
            assert!(validate_slug(slug).is_ok(), "{slug}");
        }
    }

    #[test]
    fn provisioning_candidates_skip_the_org_fallback() {
        let mut rng = StdRng::seed_from_u64(7);
        for name in ["!!!", "日本"] {
            let slugs = provisioning_slug_candidates(name, &mut rng);
            assert_eq!(slugs.len(), PROVISIONING_RANDOM_SLUGS, "{name}");
            for slug in &slugs {
                assert_ne!(slug, "org", "{name}");
                assert!(has_random_suffix(slug, "org"), "{slug}");
            }
        }
    }

    #[test]
    fn provisioning_candidates_fit_48_characters() {
        let mut rng = StdRng::seed_from_u64(7);
        let name = "a".repeat(60);
        let slugs = provisioning_slug_candidates(&name, &mut rng);
        for slug in &slugs {
            assert!(slug.len() <= 48, "{slug}");
            assert!(validate_slug(slug).is_ok(), "{slug}");
            assert!(!slug.contains("--"), "{slug}");
        }
        // The base is cut to 41 characters so that the 7-character suffix fits.
        assert_eq!(&slugs[0], &"a".repeat(48));
        for slug in &slugs[1..] {
            assert_eq!(slug.len(), 48, "{slug}");
            assert!(slug.starts_with(&"a".repeat(41)), "{slug}");
            assert_eq!(slug.as_bytes()[41], b'-', "{slug}");
        }
    }

    #[test]
    fn a_name_that_derives_org_tries_it_first() {
        let mut rng = StdRng::seed_from_u64(7);
        let slugs = provisioning_slug_candidates("Org", &mut rng);
        assert_eq!(slugs.len(), PROVISIONING_RANDOM_SLUGS + 1);
        assert_eq!(slugs[0], "org");
        for slug in &slugs[1..] {
            assert!(has_random_suffix(slug, "org"), "{slug}");
        }
    }

    #[test]
    fn provisioning_candidates_keep_accent_handling() {
        let mut rng = StdRng::seed_from_u64(7);
        let slugs = provisioning_slug_candidates("José's org", &mut rng);
        assert_eq!(slugs[0], "jos-s-org");
        assert!(has_random_suffix(&slugs[1], "jos-s-org"), "{}", slugs[1]);
    }

    #[tokio::test]
    async fn slug_candidate_inserts_skip_taken_and_report_exhaustion() {
        let (_dir, db) = test_db().await;
        db.write(|conn| {
            Box::pin(async move {
                insert_org(conn, OrgId::new_v7(), "One", "a1", 1).await?;
                insert_org(conn, OrgId::new_v7(), "Two", "a2", 1).await?;
                let candidates: Vec<String> = ["a1", "a2", "a3"].map(str::to_owned).to_vec();

                let id = OrgId::new_v7();
                let row = insert_org_with_slug_candidates(conn, id, "Three", &candidates, 1)
                    .await?
                    .unwrap();
                assert_eq!(row.slug, "a3");

                let taken: Vec<String> = ["a1", "a2", "a3"].map(str::to_owned).to_vec();
                let exhausted = OrgId::new_v7();
                let none =
                    insert_org_with_slug_candidates(conn, exhausted, "Four", &taken, 1).await?;
                assert!(none.is_none());
                Ok(())
            })
        })
        .await
        .unwrap();

        let exhausted_rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM orgs WHERE name = ?")
            .bind("Four")
            .fetch_one(db.reader())
            .await
            .unwrap();
        assert_eq!(exhausted_rows, 0);
    }
}
