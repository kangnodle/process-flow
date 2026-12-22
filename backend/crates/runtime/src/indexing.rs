use process_flow_application::RepositoryError;
use process_flow_application::ports::{Clock, Embedder, RepoResult};
use process_flow_application::search::{
    EmbeddedDocument, SearchDocument, SearchJob, SearchJobs, SearchKey, SearchSource, VectorIndex,
};
use std::collections::VecDeque;

const PAGE_SIZE: usize = 32;

#[derive(Debug, Default)]
pub struct SyncReport {
    pub completed: usize,
    pub backlog_likely: bool,
    pub failures: Vec<(SearchKey, String)>,
}

#[derive(Debug, Default)]
pub struct RepairReport {
    pub scanned: usize,
    pub enqueued: usize,
    pub failures: Vec<(SearchKey, String)>,
}

enum IndexChange {
    Upsert(EmbeddedDocument),
    Remove(SearchKey),
    Superseded,
}

pub async fn sync_search_jobs(
    jobs: &dyn SearchJobs,
    source: &dyn SearchSource,
    index: &dyn VectorIndex,
    embedder: &dyn Embedder,
    clock: &dyn Clock,
) -> RepoResult<SyncReport> {
    let due = jobs.pending(clock.now_ms(), PAGE_SIZE).await?;
    let page_was_full = due.len() == PAGE_SIZE;
    let mut outcomes = Vec::with_capacity(due.len());
    let (mut upsert_jobs, mut documents) = (Vec::new(), Vec::new());
    let (mut removal_jobs, mut keys) = (Vec::new(), Vec::new());
    for job in due {
        match plan_change(&job, source, embedder).await {
            Ok(IndexChange::Upsert(document)) => {
                upsert_jobs.push(job);
                documents.push(document);
            }
            Ok(IndexChange::Remove(key)) => {
                removal_jobs.push(job);
                keys.push(key);
            }
            Ok(IndexChange::Superseded) => outcomes.push((job, Ok(()))),
            Err(error) => outcomes.push((job, Err(error))),
        }
    }
    outcomes.extend(upsert_jobs.into_iter().zip(upsert_documents(index, &documents).await));
    outcomes.extend(removal_jobs.into_iter().zip(remove_documents(index, &keys).await));

    let mut report = SyncReport::default();
    for (job, outcome) in outcomes {
        let result = match outcome {
            Ok(()) => jobs.acknowledge(&job).await,
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => report.completed += 1,
            Err(error) => {
                let delay = 1_000_i64 * (1_i64 << job.attempts.min(8));
                let retry = jobs.retry(&job, clock.now_ms().saturating_add(delay)).await;
                let message = match retry {
                    Ok(()) => error.to_string(),
                    Err(retry_error) => format!("{error}; retry registration failed: {retry_error}"),
                };
                report.failures.push((job.document.key, message));
            }
        }
    }
    report.backlog_likely = page_was_full && report.failures.is_empty();
    Ok(report)
}

async fn plan_change(job: &SearchJob, source: &dyn SearchSource, embedder: &dyn Embedder) -> RepoResult<IndexChange> {
    match source.current(&job.document.key).await? {
        Some(current) if current == job.document && !current.text.is_empty() => {
            let embedding = embedder.embed(&current.text).await.map_err(RepositoryError::Backend)?;
            Ok(IndexChange::Upsert(EmbeddedDocument { document: current, embedding }))
        }
        None => Ok(IndexChange::Remove(job.document.key.clone())),
        Some(_) => Ok(IndexChange::Superseded),
    }
}

async fn upsert_documents(index: &dyn VectorIndex, documents: &[EmbeddedDocument]) -> Vec<RepoResult<()>> {
    if documents.len() > 1 && index.upsert(documents).await.is_ok() {
        return documents.iter().map(|_| Ok(())).collect();
    }
    let mut results = Vec::with_capacity(documents.len());
    for document in documents {
        results.push(index.upsert(std::slice::from_ref(document)).await);
    }
    results
}

async fn remove_documents(index: &dyn VectorIndex, keys: &[SearchKey]) -> Vec<RepoResult<()>> {
    if keys.len() > 1 && index.remove(keys).await.is_ok() {
        return keys.iter().map(|_| Ok(())).collect();
    }
    let mut results = Vec::with_capacity(keys.len());
    for key in keys {
        results.push(index.remove(std::slice::from_ref(key)).await);
    }
    results
}

pub async fn repair_search_index(source: &dyn SearchSource, index: &dyn VectorIndex) -> RepoResult<RepairReport> {
    let mut report = RepairReport::default();
    let mut originals = VecDeque::new();
    let mut indexed = VecDeque::new();
    let mut source_after = None;
    let mut index_after = None;
    let mut source_done = false;
    let mut index_done = false;
    loop {
        if originals.is_empty() && !source_done {
            let page = source.page(source_after.as_ref(), PAGE_SIZE).await?;
            source_done = page.len() < PAGE_SIZE;
            source_after = page.last().map(|d| d.key.clone());
            originals.extend(page);
        }
        if indexed.is_empty() && !index_done {
            let page = index.documents(index_after.as_ref(), PAGE_SIZE).await?;
            index_done = page.len() < PAGE_SIZE;
            index_after = page.last().map(|d| d.key.clone());
            indexed.extend(page);
        }
        let candidate = match (originals.front(), indexed.front()) {
            (None, None) => break,
            (Some(original), Some(projection)) if original.key == projection.key => {
                let original = originals.pop_front().expect("source front exists");
                let projection = indexed.pop_front().expect("index front exists");
                (original != projection).then_some(original)
            }
            (Some(original), Some(projection)) if original.key < projection.key => originals.pop_front(),
            (Some(_), None) => originals.pop_front(),
            _ => indexed.pop_front().map(|document| SearchDocument { text: String::new(), ..document }),
        };
        report.scanned += 1;
        if let Some(document) = candidate {
            match source.enqueue(&document).await {
                Ok(true) => report.enqueued += 1,
                Ok(false) => {}
                Err(error) => report.failures.push((document.key, error.to_string())),
            }
        }
    }
    Ok(report)
}
