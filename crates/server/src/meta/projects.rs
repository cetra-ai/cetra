//! `projects` rows (spec 04).
#![cfg_attr(not(test), allow(dead_code))]

use cetra_core::ids::{OrgId, ProjectId};
use sqlx::{SqliteConnection, SqlitePool};
use uuid::Uuid;

use super::orgs::{project_slug_from_name, slug_candidates};
use super::{MetaError, unique_or};

/// Default seconds without a new span before a trace counts as complete (D-I-7).
pub(crate) const COMPLETION_TIMEOUT_DEFAULT_S: u32 = 60;
pub(crate) const COMPLETION_TIMEOUT_MIN_S: u32 = 10;
pub(crate) const COMPLETION_TIMEOUT_MAX_S: u32 = 3600;

/// Name of an org's first project when none is given (D-FR-1).
pub(crate) const FIRST_PROJECT_NAME: &str = "Default";
/// Slug of an org's first project when no name is given (D-FR-1).
pub(crate) const FIRST_PROJECT_SLUG: &str = "default";

/// A `projects` row. Of `settings`, only `trace_completion_timeout_s` is read (D-I-7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProjectRow {
    /// UUIDv7.
    pub(crate) id: ProjectId,
    /// Owning org.
    pub(crate) org_id: OrgId,
    /// Display name.
    pub(crate) name: String,
    /// URL slug, unique inside the org.
    pub(crate) slug: String,
    /// Days to keep data. Absent means no expiry.
    pub(crate) retention_days: Option<u32>,
    /// `settings.trace_completion_timeout_s`; `None` means the default (D-I-7).
    pub(crate) trace_completion_timeout_s: Option<u32>,
    /// `active` or `deleting`.
    pub(crate) state: String,
    /// Creation time, nanoseconds.
    pub(crate) created_at: i64,
    /// Last change to this row, nanoseconds.
    pub(crate) updated_at: i64,
}

impl ProjectRow {
    /// Seconds without a new span after which a trace counts as complete (D-I-7).
    pub(crate) fn completion_timeout_s(&self) -> u32 {
        self.trace_completion_timeout_s
            .unwrap_or(COMPLETION_TIMEOUT_DEFAULT_S)
    }
}

/// Fields [`update_project`] writes. An outer `None` leaves the column alone.
/// `retention_days: Some(None)` clears it.
#[derive(Debug, Clone)]
pub(crate) struct ProjectPatch {
    /// New display name.
    pub(crate) name: Option<String>,
    /// New retention, or clear it.
    pub(crate) retention_days: Option<Option<u32>>,
    /// New completion timeout, already range-checked.
    pub(crate) trace_completion_timeout_s: Option<u32>,
}

#[derive(Debug, sqlx::FromRow)]
struct ProjectRecord {
    id: String,
    org_id: String,
    name: String,
    slug: String,
    retention_days: Option<i64>,
    trace_completion_timeout_s: Option<i64>,
    state: String,
    created_at: i64,
    updated_at: i64,
}
/// Inserts a project. A duplicate `(org_id, slug)` is [`MetaError::Conflict`] `"slug taken"`.
///
/// # Errors
///
/// Returns [`MetaError`] when the insert fails or `retention_days` is outside `1..=36500`.
pub(crate) async fn insert_project(
    conn: &mut SqliteConnection,
    org_id: OrgId,
    name: &str,
    slug: &str,
    retention_days: Option<u32>,
    now: i64,
) -> Result<ProjectRow, MetaError> {
    let retention = encode_retention(retention_days)?;
    let id = ProjectId::from_uuid(Uuid::now_v7());
    let record: ProjectRecord = sqlx::query_as(
        "INSERT INTO projects (id, org_id, name, slug, retention_days, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         RETURNING id, org_id, name, slug, retention_days, \
         CAST(CASE WHEN json_valid(settings) AND json_type(settings) = 'object' THEN json_extract(settings, '$.trace_completion_timeout_s') END AS INTEGER) AS trace_completion_timeout_s, \
         state, created_at, updated_at",
    )
    .bind(id.to_string())
    .bind(org_id.to_string())
    .bind(name)
    .bind(slug)
    .bind(retention)
    .bind(now)
    .bind(now)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| unique_or(error, "slug taken"))?;
    project_row(record)
}

/// Tries [`project_slug_from_name`], then `-2` … `-99`, in this transaction.
///
/// # Errors
///
/// Returns [`MetaError::Conflict`] `"slug taken"` when every candidate is used.
pub(crate) async fn insert_project_with_derived_slug(
    conn: &mut SqliteConnection,
    org_id: OrgId,
    name: &str,
    retention_days: Option<u32>,
    now: i64,
) -> Result<ProjectRow, MetaError> {
    for slug in slug_candidates(&project_slug_from_name(name)) {
        match insert_project(conn, org_id, name, &slug, retention_days, now).await {
            Ok(row) => return Ok(row),
            Err(MetaError::Conflict(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(MetaError::Conflict("slug taken"))
}

/// The project with this id.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a stored value does not decode.
pub(crate) async fn project_by_id(
    pool: &SqlitePool,
    id: ProjectId,
) -> Result<Option<ProjectRow>, MetaError> {
    fetch_project(
        sqlx::query_as(
            "SELECT id, org_id, name, slug, retention_days, \
             CAST(CASE WHEN json_valid(settings) AND json_type(settings) = 'object' THEN json_extract(settings, '$.trace_completion_timeout_s') END AS INTEGER) AS trace_completion_timeout_s, \
             state, created_at, updated_at \
             FROM projects WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(pool)
        .await?,
    )
}

/// Deletes the project row; foreign keys cascade to its keys, overrides and every
/// project-owned table (D-M-7). A missing row is not an error.
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the delete fails.
pub(crate) async fn delete_project(
    conn: &mut SqliteConnection,
    id: ProjectId,
) -> Result<(), MetaError> {
    sqlx::query("DELETE FROM projects WHERE id = ?")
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
pub(crate) async fn mark_project_deleting(
    conn: &mut SqliteConnection,
    id: ProjectId,
    now: i64,
) -> Result<bool, MetaError> {
    let changed = sqlx::query(
        "UPDATE projects SET state = 'deleting', updated_at = ? WHERE id = ? AND state = 'active'",
    )
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?
    .rows_affected();
    Ok(changed == 1)
}

/// Active projects of the org (a deleting project takes no slot).
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the query fails.
pub(crate) async fn active_projects_tx(
    conn: &mut SqliteConnection,
    org_id: OrgId,
) -> Result<u64, MetaError> {
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM projects WHERE org_id = ? AND state = 'active'")
            .bind(org_id.to_string())
            .fetch_one(&mut *conn)
            .await?;
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Every project id of the org, whatever its state, ordered by id.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a stored id does not parse.
pub(crate) async fn project_ids_of_org<'e, E>(
    executor: E,
    org: OrgId,
) -> Result<Vec<ProjectId>, MetaError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let texts: Vec<String> =
        sqlx::query_scalar("SELECT id FROM projects WHERE org_id = ? ORDER BY id")
            .bind(org.to_string())
            .fetch_all(executor)
            .await?;
    texts
        .iter()
        .map(|text| {
            text.parse::<ProjectId>().map_err(|_| MetaError::Corrupt {
                table: "projects",
                column: "id",
            })
        })
        .collect()
}

/// The project addressed by org slug and project slug.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a stored value does not decode.
pub(crate) async fn project_by_slugs(
    pool: &SqlitePool,
    org_slug: &str,
    project_slug: &str,
) -> Result<Option<ProjectRow>, MetaError> {
    fetch_project(
        sqlx::query_as(
            "SELECT projects.id, projects.org_id, projects.name, projects.slug, \
             projects.retention_days, \
             CAST(CASE WHEN json_valid(projects.settings) AND json_type(projects.settings) = 'object' THEN json_extract(projects.settings, '$.trace_completion_timeout_s') END AS INTEGER) AS trace_completion_timeout_s, \
             projects.state, projects.created_at, projects.updated_at \
             FROM projects JOIN orgs ON orgs.id = projects.org_id \
             WHERE orgs.slug = ? AND projects.slug = ?",
        )
        .bind(org_slug)
        .bind(project_slug)
        .fetch_optional(pool)
        .await?,
    )
}

/// Projects in the org, ordered by name.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a stored value does not decode.
pub(crate) async fn projects_of_org(
    pool: &SqlitePool,
    org_id: OrgId,
) -> Result<Vec<ProjectRow>, MetaError> {
    let records: Vec<ProjectRecord> = sqlx::query_as(
        "SELECT id, org_id, name, slug, retention_days, \
         CAST(CASE WHEN json_valid(settings) AND json_type(settings) = 'object' THEN json_extract(settings, '$.trace_completion_timeout_s') END AS INTEGER) AS trace_completion_timeout_s, \
         state, created_at, updated_at \
         FROM projects WHERE org_id = ? ORDER BY name, id",
    )
    .bind(org_id.to_string())
    .fetch_all(pool)
    .await?;
    records.into_iter().map(project_row).collect()
}

/// `(org, project, retention_days)` of every project with `state = 'active'` in an active
/// org, ordered by project id. Projects without retention are included: an org cap
/// (D-M-15) applies to them too.
///
/// # Errors
///
/// Returns [`MetaError`] when the query fails or a value does not decode.
pub(crate) async fn projects_for_retention(
    pool: &SqlitePool,
) -> Result<Vec<(OrgId, ProjectId, Option<u32>)>, MetaError> {
    let rows: Vec<(String, String, Option<i64>)> = sqlx::query_as(
        "SELECT projects.org_id, projects.id, projects.retention_days \
         FROM projects JOIN orgs ON orgs.id = projects.org_id \
         WHERE projects.state = 'active' AND orgs.state = 'active' \
         ORDER BY projects.id",
    )
    .fetch_all(pool)
    .await?;
    rows.into_iter()
        .map(|(org_id, id, days)| {
            let org_id = org_id.parse().map_err(|_| MetaError::Corrupt {
                table: "projects",
                column: "org_id",
            })?;
            let id = id.parse().map_err(|_| MetaError::Corrupt {
                table: "projects",
                column: "id",
            })?;
            Ok((org_id, id, decode_retention(days)?))
        })
        .collect()
}

/// Applies the patch and sets `updated_at`.
///
/// # Errors
///
/// Returns [`MetaError`] when the update fails or retention is outside `1..=36500`.
pub(crate) async fn update_project(
    conn: &mut SqliteConnection,
    id: ProjectId,
    patch: ProjectPatch,
    now: i64,
) -> Result<(), MetaError> {
    let retention = match patch.retention_days {
        Some(days) => encode_retention(days)?,
        None => None,
    };
    sqlx::query(
        "UPDATE projects SET
           name = COALESCE(?1, name),
           retention_days = CASE WHEN ?2 THEN ?3 ELSE retention_days END,
           settings = CASE WHEN ?4 IS NULL THEN settings
                           ELSE json_set(CASE WHEN json_valid(settings) AND json_type(settings) = 'object' THEN settings ELSE '{}' END,
                                         '$.trace_completion_timeout_s', ?4) END,
           updated_at = ?5
         WHERE id = ?6",
    )
    .bind(patch.name.as_deref())
    .bind(patch.retention_days.is_some())
    .bind(retention)
    .bind(patch.trace_completion_timeout_s.map(i64::from))
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// What [`change_project_slug`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SlugChange {
    /// The slug is the new one.
    Changed,
    /// An API key was created for the project (or the row is gone): nothing changed (D-FR-6).
    Fixed,
    /// Another project of the org has the slug: nothing changed.
    Taken,
}

/// Whether any API key was ever created for the project: a row of `api_keys`, secret or
/// public, revoked or expired included (D-FR-6).
///
/// # Errors
///
/// Returns [`MetaError::Db`] when the query fails.
pub(crate) async fn project_had_a_key<'e, E>(executor: E, id: ProjectId) -> Result<bool, MetaError>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    let exists: i64 =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM api_keys WHERE project_id = ?)")
            .bind(id.to_string())
            .fetch_one(executor)
            .await?;
    Ok(exists == 1)
}

/// Sets the slug and `updated_at` unless an API key was ever created for the project, in one
/// statement, so a key inserted in the same `meta.db` write (or committed before it) wins
/// (D-FR-6). The caller has validated `slug` with `validate_project_slug`.
///
/// # Errors
///
/// Returns [`MetaError`] when the update fails for another reason than a taken slug.
pub(crate) async fn change_project_slug(
    conn: &mut SqliteConnection,
    id: ProjectId,
    slug: &str,
    now: i64,
) -> Result<SlugChange, MetaError> {
    let result = sqlx::query(
        "UPDATE projects SET slug = ?1, updated_at = ?2 \
         WHERE id = ?3 AND NOT EXISTS (SELECT 1 FROM api_keys WHERE project_id = ?3)",
    )
    .bind(slug)
    .bind(now)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await;
    match result {
        Ok(done) if done.rows_affected() == 1 => Ok(SlugChange::Changed),
        Ok(_) => Ok(SlugChange::Fixed),
        Err(error) => match unique_or(error, "slug taken") {
            MetaError::Conflict(_) => Ok(SlugChange::Taken),
            other => Err(other),
        },
    }
}

fn encode_retention(days: Option<u32>) -> Result<Option<i64>, MetaError> {
    match days {
        None => Ok(None),
        Some(days) if (1..=36_500).contains(&days) => Ok(Some(i64::from(days))),
        Some(_) => Err(MetaError::Corrupt {
            table: "projects",
            column: "retention_days",
        }),
    }
}

/// Decodes a stored `retention_days`: NULL is `None`, `1..=36_500` is `Some`, anything else is corrupt.
fn decode_retention(value: Option<i64>) -> Result<Option<u32>, MetaError> {
    let corrupt = MetaError::Corrupt {
        table: "projects",
        column: "retention_days",
    };
    match value {
        None => Ok(None),
        Some(days) if (1..=36_500).contains(&days) => {
            Ok(Some(u32::try_from(days).map_err(|_| corrupt)?))
        }
        Some(_) => Err(corrupt),
    }
}

/// Keeps a stored timeout inside `COMPLETION_TIMEOUT_MIN_S..=COMPLETION_TIMEOUT_MAX_S`. Anything
/// else (including a hand-edited value) reads as the default: the setting is advisory.
fn decode_timeout(value: Option<i64>) -> Option<u32> {
    let seconds = u32::try_from(value?).ok()?;
    (COMPLETION_TIMEOUT_MIN_S..=COMPLETION_TIMEOUT_MAX_S)
        .contains(&seconds)
        .then_some(seconds)
}

fn fetch_project(record: Option<ProjectRecord>) -> Result<Option<ProjectRow>, MetaError> {
    record.map(project_row).transpose()
}

fn project_row(record: ProjectRecord) -> Result<ProjectRow, MetaError> {
    let id = record.id.parse().map_err(|_| MetaError::Corrupt {
        table: "projects",
        column: "id",
    })?;
    let org_id = record.org_id.parse().map_err(|_| MetaError::Corrupt {
        table: "projects",
        column: "org_id",
    })?;
    let retention_days = decode_retention(record.retention_days)?;
    Ok(ProjectRow {
        id,
        org_id,
        name: record.name,
        slug: record.slug,
        retention_days,
        trace_completion_timeout_s: decode_timeout(record.trace_completion_timeout_s),
        state: record.state,
        created_at: record.created_at,
        updated_at: record.updated_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meta::orgs::insert_org;
    use crate::meta::test_db;

    #[tokio::test]
    async fn slugs_are_unique_per_org_and_patches_round_trip() {
        let (_dir, db) = test_db().await;
        let (left, right, project) = db
            .write(|conn| {
                Box::pin(async move {
                    let left = insert_org(conn, OrgId::new_v7(), "Left", "left", 1).await?;
                    let right = insert_org(conn, OrgId::new_v7(), "Right", "right", 1).await?;
                    let project = insert_project(conn, left.id, "API", "login", None, 1).await?;
                    let other = insert_project(conn, right.id, "API", "login", Some(30), 1).await?;
                    assert_eq!(project.slug, "login");
                    assert_eq!(other.slug, "login");
                    let derived =
                        insert_project_with_derived_slug(conn, left.id, "!!!", None, 1).await?;
                    assert_eq!(derived.slug, "project");
                    update_project(
                        conn,
                        project.id,
                        ProjectPatch {
                            name: Some("Logs".to_owned()),
                            retention_days: Some(Some(7)),
                            trace_completion_timeout_s: None,
                        },
                        2,
                    )
                    .await?;
                    update_project(
                        conn,
                        project.id,
                        ProjectPatch {
                            name: None,
                            retention_days: Some(None),
                            trace_completion_timeout_s: None,
                        },
                        3,
                    )
                    .await?;
                    Ok((left, right, project))
                })
            })
            .await
            .unwrap();

        let loaded = project_by_slugs(db.reader(), "left", "login")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(loaded.id, project.id);
        assert_eq!(loaded.name, "Logs");
        assert_eq!(loaded.retention_days, None);
        assert_eq!(loaded.updated_at, 3);
        let names: Vec<_> = projects_of_org(db.reader(), left.id)
            .await
            .unwrap()
            .into_iter()
            .map(|project| project.name)
            .collect();
        assert_eq!(names, ["!!!", "Logs"]);
        assert!(
            project_by_id(db.reader(), project.id)
                .await
                .unwrap()
                .is_some()
        );
        assert_eq!(
            project_by_slugs(db.reader(), "right", "login")
                .await
                .unwrap()
                .unwrap()
                .org_id,
            right.id
        );

        db.write(move |conn| {
            Box::pin(async move {
                sqlx::query("UPDATE projects SET retention_days = 0 WHERE id = ?")
                    .bind(project.id.to_string())
                    .execute(&mut *conn)
                    .await?;
                Ok(())
            })
        })
        .await
        .unwrap();
        let error = project_by_id(db.reader(), project.id).await.unwrap_err();
        assert!(
            matches!(
                error,
                MetaError::Corrupt {
                    table: "projects",
                    column: "retention_days",
                }
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn update_project_sets_each_field_alone() {
        let (_dir, db) = test_db().await;
        let id = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let project = insert_project(conn, org.id, "API", "api", Some(7), 1).await?;
                    Ok(project.id)
                })
            })
            .await
            .unwrap();
        // (now, patch, name, retention_days, timeout) after each patch.
        let steps = [
            (
                2,
                ProjectPatch {
                    name: None,
                    retention_days: None,
                    trace_completion_timeout_s: Some(120),
                },
                "API",
                Some(7),
                Some(120),
            ),
            (
                3,
                ProjectPatch {
                    name: Some("Logs".to_owned()),
                    retention_days: None,
                    trace_completion_timeout_s: None,
                },
                "Logs",
                Some(7),
                Some(120),
            ),
            (
                4,
                ProjectPatch {
                    name: None,
                    retention_days: Some(Some(30)),
                    trace_completion_timeout_s: None,
                },
                "Logs",
                Some(30),
                Some(120),
            ),
            (
                5,
                ProjectPatch {
                    name: None,
                    retention_days: Some(None),
                    trace_completion_timeout_s: None,
                },
                "Logs",
                None,
                Some(120),
            ),
        ];
        for (now, patch, name, retention, timeout) in steps {
            db.write(move |conn| {
                Box::pin(async move { update_project(conn, id, patch, now).await })
            })
            .await
            .unwrap();
            let row = project_by_id(db.reader(), id).await.unwrap().unwrap();
            assert_eq!(row.name, name);
            assert_eq!(row.retention_days, retention);
            assert_eq!(row.trace_completion_timeout_s, timeout);
            assert_eq!(row.updated_at, now);
        }
    }

    #[tokio::test]
    async fn settings_that_are_not_an_object_read_as_default_and_take_the_timeout() {
        let (_dir, db) = test_db().await;
        let id = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    Ok(insert_project(conn, org.id, "API", "api", None, 1)
                        .await?
                        .id)
                })
            })
            .await
            .unwrap();
        for raw in ["[]", "\"text\"", "not json"] {
            db.write(move |conn| {
                Box::pin(async move {
                    sqlx::query("UPDATE projects SET settings = ? WHERE id = ?")
                        .bind(raw)
                        .bind(id.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok(())
                })
            })
            .await
            .unwrap();
            let row = project_by_id(db.reader(), id).await.unwrap().unwrap();
            assert_eq!(row.trace_completion_timeout_s, None, "settings {raw}");
            assert_eq!(
                row.completion_timeout_s(),
                COMPLETION_TIMEOUT_DEFAULT_S,
                "settings {raw}"
            );
        }
        db.write(move |conn| {
            Box::pin(async move {
                sqlx::query("UPDATE projects SET settings = '[]' WHERE id = ?")
                    .bind(id.to_string())
                    .execute(&mut *conn)
                    .await?;
                update_project(
                    conn,
                    id,
                    ProjectPatch {
                        name: None,
                        retention_days: None,
                        trace_completion_timeout_s: Some(120),
                    },
                    2,
                )
                .await
            })
        })
        .await
        .unwrap();
        let row = project_by_id(db.reader(), id).await.unwrap().unwrap();
        assert_eq!(row.trace_completion_timeout_s, Some(120));
    }

    #[tokio::test]
    async fn mark_project_deleting_changes_an_active_row_once() {
        let (_dir, db) = test_db().await;
        let (project, changed) = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let project = insert_project(conn, org.id, "p", "p", None, 1).await?;
                    let first = mark_project_deleting(conn, project.id, 2).await?;
                    let second = mark_project_deleting(conn, project.id, 3).await?;
                    Ok((project, (first, second)))
                })
            })
            .await
            .unwrap();
        assert_eq!(changed, (true, false));
        let row = project_by_id(db.reader(), project.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, "deleting");
    }

    #[tokio::test]
    async fn projects_for_retention_lists_active_ones() {
        let (_dir, db) = test_db().await;
        let (org, ids, deleting) = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let mut ids = Vec::new();
                    for (slug, days) in [("none", None), ("week", Some(7)), ("month", Some(30))] {
                        let project = insert_project(conn, org.id, slug, slug, days, 1).await?;
                        ids.push((project.id, days));
                    }
                    let deleting = insert_project(conn, org.id, "gone", "gone", Some(1), 1).await?;
                    sqlx::query("UPDATE projects SET state = 'deleting' WHERE id = ?")
                        .bind(deleting.id.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok((org, ids, deleting))
                })
            })
            .await
            .unwrap();

        let mut expected: Vec<(OrgId, ProjectId, Option<u32>)> =
            ids.iter().map(|(id, days)| (org.id, *id, *days)).collect();
        expected.sort_by_key(|(_, id, _)| *id);
        let listed = projects_for_retention(db.reader()).await.unwrap();
        assert_eq!(listed, expected);
        assert!(listed.iter().all(|(_, id, _)| *id != deleting.id));
    }

    /// Inserts a key of `kind` (`"secret"` or `"public"`) for `project`, created by `created_by`.
    async fn mint_key(
        conn: &mut SqliteConnection,
        project: ProjectId,
        created_by: Uuid,
        kind: crate::auth::secret::KeyKind,
        kind_name: &'static str,
    ) -> Result<(), MetaError> {
        let minted = crate::auth::secret::new_key(kind).unwrap();
        crate::meta::api_keys::insert_api_key(
            conn,
            crate::meta::api_keys::NewApiKey {
                project_id: project,
                kind: kind_name,
                scopes: vec![crate::auth::roles::KeyScope::Ingest],
                name: None,
                prefix: minted.prefix,
                hash: minted.hash,
                created_by,
                expires_at: None,
            },
            1,
        )
        .await?;
        Ok(())
    }

    async fn a_user(conn: &mut SqliteConnection) -> Result<Uuid, MetaError> {
        let user = crate::meta::users::insert_user(
            conn,
            crate::meta::users::NewUser {
                email: "owner@example.com".to_owned(),
                name: None,
                password_hash: None,
                email_verified_at: None,
                email_verified_via: None,
                is_instance_admin: false,
            },
            1,
        )
        .await?;
        Ok(user.id)
    }

    #[tokio::test]
    async fn a_project_without_keys_changes_its_slug() {
        let (_dir, db) = test_db().await;
        let id = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let project = insert_project(conn, org.id, "API", "api", None, 1).await?;
                    let outcome = change_project_slug(conn, project.id, "gateway", 5).await?;
                    assert_eq!(outcome, SlugChange::Changed);
                    Ok(project.id)
                })
            })
            .await
            .unwrap();
        let row = project_by_id(db.reader(), id).await.unwrap().unwrap();
        assert_eq!(row.slug, "gateway");
        let updated_at: i64 = sqlx::query_scalar("SELECT updated_at FROM projects WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(db.reader())
            .await
            .unwrap();
        assert_eq!(updated_at, 5);
    }

    #[tokio::test]
    async fn a_key_fixes_the_slug() {
        let (_dir, db) = test_db().await;
        let id = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let project = insert_project(conn, org.id, "API", "api", None, 1).await?;
                    let user = a_user(&mut *conn).await?;
                    mint_key(
                        &mut *conn,
                        project.id,
                        user,
                        crate::auth::secret::KeyKind::Secret,
                        "secret",
                    )
                    .await?;
                    let outcome = change_project_slug(&mut *conn, project.id, "gateway", 5).await?;
                    assert_eq!(outcome, SlugChange::Fixed);
                    assert!(project_had_a_key(&mut *conn, project.id).await?);
                    Ok(project.id)
                })
            })
            .await
            .unwrap();
        let row = project_by_id(db.reader(), id).await.unwrap().unwrap();
        assert_eq!(row.slug, "api");
    }

    #[tokio::test]
    async fn a_revoked_or_public_key_also_fixes_the_slug() {
        let (_dir, db) = test_db().await;
        let (public_project, revoked_project) = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let public_project =
                        insert_project(conn, org.id, "Public", "public", None, 1).await?;
                    let revoked_project =
                        insert_project(conn, org.id, "Revoked", "revoked", None, 1).await?;
                    let user = a_user(&mut *conn).await?;
                    mint_key(
                        &mut *conn,
                        public_project.id,
                        user,
                        crate::auth::secret::KeyKind::Public,
                        "public",
                    )
                    .await?;
                    mint_key(
                        &mut *conn,
                        revoked_project.id,
                        user,
                        crate::auth::secret::KeyKind::Secret,
                        "secret",
                    )
                    .await?;
                    sqlx::query("UPDATE api_keys SET revoked_at = 2 WHERE project_id = ?")
                        .bind(revoked_project.id.to_string())
                        .execute(&mut *conn)
                        .await?;
                    Ok((public_project.id, revoked_project.id))
                })
            })
            .await
            .unwrap();
        let outcomes = db
            .write(|conn| {
                Box::pin(async move {
                    let a = change_project_slug(&mut *conn, public_project, "pub-two", 5).await?;
                    let b = change_project_slug(&mut *conn, revoked_project, "rev-two", 5).await?;
                    Ok((a, b))
                })
            })
            .await
            .unwrap();
        assert_eq!(outcomes, (SlugChange::Fixed, SlugChange::Fixed));
    }

    #[tokio::test]
    async fn a_key_in_the_same_write_fixes_the_slug() {
        let (_dir, db) = test_db().await;
        let outcome = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let project = insert_project(conn, org.id, "API", "api", None, 1).await?;
                    let user = a_user(&mut *conn).await?;
                    mint_key(
                        &mut *conn,
                        project.id,
                        user,
                        crate::auth::secret::KeyKind::Secret,
                        "secret",
                    )
                    .await?;
                    change_project_slug(&mut *conn, project.id, "gateway", 5).await
                })
            })
            .await
            .unwrap();
        assert_eq!(outcome, SlugChange::Fixed);
    }

    #[tokio::test]
    async fn a_taken_slug_is_reported() {
        let (_dir, db) = test_db().await;
        let (first, second) = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    let first = insert_project(conn, org.id, "API", "api", None, 1).await?;
                    let second =
                        insert_project(conn, org.id, "Gateway", "gateway", None, 1).await?;
                    Ok((first.id, second.id))
                })
            })
            .await
            .unwrap();
        let outcome = db
            .write(|conn| {
                Box::pin(async move { change_project_slug(&mut *conn, first, "gateway", 5).await })
            })
            .await
            .unwrap();
        assert_eq!(outcome, SlugChange::Taken);
        let first_row = project_by_id(db.reader(), first).await.unwrap().unwrap();
        let second_row = project_by_id(db.reader(), second).await.unwrap().unwrap();
        assert_eq!(first_row.slug, "api");
        assert_eq!(second_row.slug, "gateway");
    }

    #[tokio::test]
    async fn the_same_slug_in_another_org_is_free() {
        let (_dir, db) = test_db().await;
        let outcome = db
            .write(|conn| {
                Box::pin(async move {
                    let left = insert_org(conn, OrgId::new_v7(), "Left", "left", 1).await?;
                    let right = insert_org(conn, OrgId::new_v7(), "Right", "right", 1).await?;
                    insert_project(conn, left.id, "API", "api", None, 1).await?;
                    let project = insert_project(conn, right.id, "Other", "other", None, 1).await?;
                    change_project_slug(&mut *conn, project.id, "api", 5).await
                })
            })
            .await
            .unwrap();
        assert_eq!(outcome, SlugChange::Changed);
    }

    #[tokio::test]
    async fn project_had_a_key_is_false_without_keys() {
        let (_dir, db) = test_db().await;
        let id = db
            .write(|conn| {
                Box::pin(async move {
                    let org = insert_org(conn, OrgId::new_v7(), "Acme", "acme", 1).await?;
                    Ok(insert_project(conn, org.id, "API", "api", None, 1)
                        .await?
                        .id)
                })
            })
            .await
            .unwrap();
        assert!(!project_had_a_key(db.reader(), id).await.unwrap());
    }
}
