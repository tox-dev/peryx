use std::collections::HashMap;
use std::io::Write;
use std::sync::Arc;

use async_trait::async_trait;
use peryx_core::Digest;
use peryx_driver::ServingState;
use peryx_driver::serving::{
    CacheDriver, CacheInspectDriver, CachePage, CachePurgeDriver, FsckDriver, IndexSummary, IndexSummaryDriver,
    IndexSummaryError, PurgeReport, RecentWrite,
};
use peryx_index::serving::flight_gate;
use peryx_storage::meta::{MetaError, MetaStore};

use crate::Npm;
use crate::package::basename;
use crate::store::Record;

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl CacheDriver for Npm {
    fn purge_resource(
        &self,
        meta: &MetaStore,
        index: &str,
        resource: &str,
        apply: bool,
    ) -> Result<PurgeReport, String> {
        let key = format!("npm:cached/{index}/{resource}");
        let found = if apply {
            meta.delete_driver_value(&key).map_err(message)?
        } else {
            meta.get_driver_value(&key).map_err(message)?.is_some()
        };
        Ok(PurgeReport {
            resource: resource.into(),
            categories: vec![("npm packages".into(), u64::from(found))],
        })
    }

    fn cache_pages(&self, meta: &MetaStore, index_names: &[&str]) -> Result<Vec<CachePage>, String> {
        let mut pages = Vec::new();
        for index in index_names {
            meta.scan_driver_prefix(&format!("npm:cached/{index}/"), |key, raw| {
                let record: Record = serde_json::from_slice(raw)?;
                pages.push(CachePage {
                    index: (*index).to_owned(),
                    resource: record.package.name.clone(),
                    fetched_at_unix: record.fetched,
                    fresh_secs: record.fresh_secs,
                    body_bytes: serde_json::to_vec(&record.package)?.len() as u64,
                    record_bytes: raw.len() as u64,
                    key: key.into(),
                });
                Ok::<_, MetaError>(())
            })
            .map_err(message)?;
        }
        Ok(pages)
    }

    fn cache_record_counts(&self, meta: &MetaStore) -> Result<Vec<(String, u64)>, String> {
        let mut count = 0;
        meta.visit_driver_prefix("npm:cached/", |_, _| count += 1)
            .map_err(message)?;
        Ok(vec![("npm packages".into(), count)])
    }
}

impl CacheInspectDriver for Npm {
    fn served_cache_pages(&self, state: &ServingState, index_names: &[&str]) -> Result<Vec<CachePage>, String> {
        self.cache_pages(&state.meta, index_names)
    }
    fn served_cache_record_counts(&self, state: &ServingState) -> Result<Vec<(String, u64)>, String> {
        self.cache_record_counts(&state.meta)
    }
}

#[async_trait]
impl CachePurgeDriver for Npm {
    async fn purge_served_resource(
        &self,
        state: Arc<ServingState>,
        index: &str,
        resource: &str,
        apply: bool,
    ) -> Result<PurgeReport, String> {
        let _guard = flight_gate(&state.cache.inflight, &format!("npm:cached/{index}/{resource}"))
            .lock()
            .await;
        let report = self.purge_resource(&state.meta, index, resource, apply)?;
        if apply {
            crate::search::invalidate(&state, Some((&format!("npm:cached/{index}/{resource}"), resource)));
        }
        Ok(report)
    }
}

impl IndexSummaryDriver for Npm {
    fn summarize_indexes(
        &self,
        meta: &MetaStore,
        index_names: &[String],
        recent_limit: usize,
    ) -> Result<HashMap<String, IndexSummary>, IndexSummaryError> {
        let mut summaries = HashMap::new();
        for index in index_names {
            let mut summary = IndexSummary::default();
            meta.visit_driver_prefix(&format!("npm:cached/{index}/"), |_, _| summary.resource_count += 1)
                .map_err(|_| IndexSummaryError::Storage)?;
            meta.scan_driver_prefix(&format!("npm:hosted/{index}/"), |_, raw| {
                let record: Record = serde_json::from_slice(raw)?;
                let package = record.package;
                summary.resource_count += 1;
                summary.write_count += package.versions.len() as u64;
                for version in package.versions.keys() {
                    let written_at = package
                        .time
                        .get(version)
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    let position = summary
                        .recent_writes
                        .partition_point(|entry| entry.written_at >= written_at);
                    if position < recent_limit {
                        summary.recent_writes.insert(
                            position,
                            RecentWrite {
                                resource: package.name.clone(),
                                artifact: format!("{}-{version}.tgz", basename(&package.name)),
                                group: version.clone(),
                                written_at,
                                size: None,
                            },
                        );
                        summary.recent_writes.truncate(recent_limit);
                    }
                }
                Ok::<_, MetaError>(())
            })
            .map_err(|_| IndexSummaryError::InvalidData)?;
            summaries.insert(index.clone(), summary);
        }
        Ok(summaries)
    }
}

impl FsckDriver for Npm {
    fn fsck_metadata(
        &self,
        meta: &MetaStore,
        _: &peryx_storage::blob::BlobStorage,
        _: &[peryx_index::Index],
        out: &mut dyn Write,
    ) -> Result<u64, String> {
        let mut damaged = 0;
        meta.scan_driver_prefix("npm:", |key, raw| {
            let valid = serde_json::from_slice::<Record>(raw).is_ok_and(|record| {
                key.splitn(3, '/').nth(2).is_some_and(|name| record.package.valid(name))
                    && record
                        .blobs
                        .iter()
                        .all(|(v, d)| record.package.versions.contains_key(v) && Digest::from_hex(d).is_some())
                    && (!key.starts_with("npm:hosted/") || record.package.versions.len() == record.blobs.len())
            });
            if !valid {
                damaged += 1;
                writeln!(out, "invalid npm record {key}")?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .map_err(message)?;
        Ok(damaged)
    }
}
