use process_flow_application::ports::{EvidenceFile, RepoResult};
use process_flow_domain::WorkflowId;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use crate::schema::{backend, decode, encode};
use crate::workflow_files::preserve_file;

pub(crate) async fn extract_inline_files(pool: &SqlitePool) -> RepoResult<()> {
    let records = sqlx::query_as::<_, (String, String)>(
        "SELECT workflow_id, task_id FROM task_records WHERE instr(evidence, '\"base64\":') > 0",
    )
    .fetch_all(pool)
    .await
    .map_err(backend)?;
    for (workflow_id, task_id) in records {
        extract_from_record(pool, &workflow_id.into(), &task_id).await?;
    }
    Ok(())
}

async fn extract_from_record(pool: &SqlitePool, workflow_id: &WorkflowId, task_id: &str) -> RepoResult<()> {
    let mut transaction = pool.begin_with("BEGIN IMMEDIATE").await.map_err(backend)?;
    let stored = sqlx::query_scalar::<_, String>(
        "SELECT evidence FROM task_records WHERE workflow_id = ? AND task_id = ? AND evidence IS NOT NULL",
    )
    .bind(workflow_id.as_str())
    .bind(task_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(backend)?;
    let Some(stored) = stored else { return Ok(()) };
    let mut items: Vec<Value> = decode(&stored)?;
    for file in items.iter_mut().filter_map(take_inline_file) {
        preserve_file(&mut transaction, workflow_id, &file).await?;
    }
    sqlx::query("UPDATE task_records SET evidence = ? WHERE workflow_id = ? AND task_id = ?")
        .bind(encode(&items)?)
        .bind(workflow_id.as_str())
        .bind(task_id)
        .execute(&mut *transaction)
        .await
        .map_err(backend)?;
    transaction.commit().await.map_err(backend)
}

fn take_inline_file(item: &mut Value) -> Option<EvidenceFile> {
    let size = item.get("size")?.as_u64()?;
    let base64 = item.get("base64")?.as_str()?.to_owned();
    let digest = format!("{:x}", Sha256::digest(base64.as_bytes()));
    let fields = item.as_object_mut()?;
    fields.remove("base64");
    fields.insert("digest".into(), json!(digest));
    Some(EvidenceFile { digest, size, base64 })
}
