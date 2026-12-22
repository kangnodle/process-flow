use std::sync::Arc;

use arrow_array::types::Float32Type;
use arrow_array::{Array, BooleanArray, FixedSizeListArray, Float32Array, RecordBatch, StringArray, UInt64Array};
use process_flow_application::{
    RepositoryError,
    ports::RepoResult,
    search::{EmbeddedDocument, SearchDocument, SearchKey},
};

use crate::{backend, schema::document_schema, vectors};

pub(crate) const DOCUMENT_COLUMNS: [&str; 4] = ["workflow_id", "task_id", "revision", "text"];

pub(crate) fn document_batch(documents: &[EmbeddedDocument], dimension: usize) -> RepoResult<RecordBatch> {
    let schema = document_schema(dimension)?;
    let vectors =
        documents.iter().map(|item| vectors::normalize(&item.embedding, dimension)).collect::<RepoResult<Vec<_>>>()?;
    let searchable: BooleanArray = vectors.iter().map(|vector| Some(!vectors::is_zero(vector))).collect();
    let vectors = FixedSizeListArray::from_iter_primitive::<Float32Type, _, _>(
        vectors.into_iter().map(|vector| Some(vector.into_iter().map(Some))),
        dimension as i32,
    );
    let rows = || documents.iter().map(|item| &item.document);
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from_iter_values(rows().map(|row| row.key.workflow_id.as_str()))),
            Arc::new(StringArray::from_iter_values(rows().map(|row| row.key.task_id.as_str()))),
            Arc::new(UInt64Array::from_iter_values(rows().map(|row| row.revision))),
            Arc::new(StringArray::from_iter_values(rows().map(|row| row.text.as_str()))),
            Arc::new(vectors),
            Arc::new(searchable),
        ],
    )
    .map_err(backend)
}

fn column<'a, T: Array + 'static>(batch: &'a RecordBatch, name: &str, row: usize) -> RepoResult<&'a T> {
    batch
        .column_by_name(name)
        .filter(|column| !column.is_null(row))
        .and_then(|column| column.as_any().downcast_ref::<T>())
        .ok_or_else(|| RepositoryError::Corrupted(format!("Invalid LanceDB column: {name}")))
}

pub(crate) fn document_at(batch: &RecordBatch, row: usize) -> RepoResult<SearchDocument> {
    Ok(SearchDocument {
        key: SearchKey {
            workflow_id: column::<StringArray>(batch, "workflow_id", row)?.value(row).into(),
            task_id: column::<StringArray>(batch, "task_id", row)?.value(row).into(),
        },
        revision: column::<UInt64Array>(batch, "revision", row)?.value(row),
        text: column::<StringArray>(batch, "text", row)?.value(row).into(),
    })
}

pub(crate) fn distance_at(batch: &RecordBatch, row: usize) -> RepoResult<f32> {
    Ok(column::<Float32Array>(batch, "_distance", row)?.value(row))
}
