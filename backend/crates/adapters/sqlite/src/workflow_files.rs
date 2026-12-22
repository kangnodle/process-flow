use std::collections::BTreeMap;

use process_flow_application::ports::{EvidenceFile, RepoResult};
use process_flow_domain::WorkflowId;
use sqlx::{SqliteConnection, SqlitePool};

use crate::schema::{backend, encode, integer, stored_integer};

pub(crate) async fn preserve_file(
    connection: &mut SqliteConnection,
    workflow_id: &WorkflowId,
    file: &EvidenceFile,
) -> RepoResult<()> {
    sqlx::query(
        "INSERT INTO workflow_files (workflow_id, digest, size, base64) VALUES (?, ?, ?, ?)
         ON CONFLICT (workflow_id, digest) DO NOTHING",
    )
    .bind(workflow_id.as_str())
    .bind(&file.digest)
    .bind(integer(file.size, "file size")?)
    .bind(&file.base64)
    .execute(connection)
    .await
    .map_err(backend)?;
    Ok(())
}

pub(crate) async fn find_file(
    pool: &SqlitePool,
    workflow_id: &WorkflowId,
    digest: &str,
) -> RepoResult<Option<EvidenceFile>> {
    sqlx::query_as::<_, (i64, String)>("SELECT size, base64 FROM workflow_files WHERE workflow_id = ? AND digest = ?")
        .bind(workflow_id.as_str())
        .bind(digest)
        .fetch_optional(pool)
        .await
        .map_err(backend)?
        .map(|(size, base64)| {
            Ok(EvidenceFile { digest: digest.to_owned(), size: stored_integer(size, "file size")?, base64 })
        })
        .transpose()
}

pub(crate) async fn find_file_sizes(
    pool: &SqlitePool,
    workflow_id: &WorkflowId,
    digests: &[&str],
) -> RepoResult<BTreeMap<String, u64>> {
    sqlx::query_as::<_, (String, i64)>(
        "SELECT digest, size FROM workflow_files
         WHERE workflow_id = ? AND digest IN (SELECT value FROM json_each(?))",
    )
    .bind(workflow_id.as_str())
    .bind(encode(&digests)?)
    .fetch_all(pool)
    .await
    .map_err(backend)?
    .into_iter()
    .map(|(digest, size)| Ok((digest, stored_integer(size, "file size")?)))
    .collect()
}

pub(crate) async fn sum_file_sizes(pool: &SqlitePool, workflow_id: &WorkflowId) -> RepoResult<u64> {
    let total = sqlx::query_scalar::<_, i64>("SELECT COALESCE(SUM(size), 0) FROM workflow_files WHERE workflow_id = ?")
        .bind(workflow_id.as_str())
        .fetch_one(pool)
        .await
        .map_err(backend)?;
    stored_integer(total, "stored file bytes")
}
