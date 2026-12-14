use std::collections::{BTreeMap, BTreeSet};

use axum::http::StatusCode;
use peryx_core::Digest;
use peryx_driver::ServingState;
use peryx_driver::serving::BlobReferenceDriver;
use peryx_identity::{ArtifactDigest, DigestDecision};
use peryx_index::{Index, IndexKind};
use peryx_storage::meta::{
    AccountingClass, CheckpointState, MetaError, MetaStore, NewQuotaReservation, QuotaError, QuotaLimits,
};
use serde::{Deserialize, Serialize};

use crate::Npm;
use crate::commit::Change;
use crate::package::Package;

const PREFIX: &str = "npm:";

#[derive(Default, Deserialize, Serialize)]
pub struct Record {
    pub package: Package,
    pub source: String,
    pub fetched: i64,
    #[serde(skip)]
    pub transient: bool,
    pub fresh_secs: Option<i64>,
    #[serde(default)]
    pub must_revalidate: bool,
    pub blobs: BTreeMap<String, String>,
    #[serde(default)]
    pub sizes: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attestations: BTreeMap<String, serde_json::Value>,
}

pub fn key(index: &Index, name: &str) -> String {
    let role = if matches!(index.kind, IndexKind::Hosted { .. }) {
        "hosted"
    } else {
        "cached"
    };
    format!("{PREFIX}{role}/{}/{name}", index.name)
}

impl Record {
    pub fn load(meta: &MetaStore, key: &str) -> Result<Option<Self>, StatusCode> {
        meta.get_driver_value(key)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR))
            .transpose()
    }

    fn encode(&self, invalid: StatusCode) -> Result<Vec<u8>, StatusCode> {
        let data = serde_json::to_vec(self).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        // Wrapping an upstream or publisher document can push it past the JSON depth limit.
        serde_json::from_slice::<Self>(&data).map_err(|_| invalid)?;
        Ok(data)
    }

    pub async fn edit(&mut self, state: &ServingState, key: &str) -> Result<(), StatusCode> {
        self.package.revise();
        let data = serde_json::to_vec(self).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Change::Edit.commit(state, &self.package.name, key, Some(&data)).await
    }

    pub fn save(&self, state: &ServingState, key: &str) -> Result<(), StatusCode> {
        let bytes = self.encode(StatusCode::BAD_GATEWAY)?;
        state
            .meta
            .commit_driver_cache_txn(|txn| txn.put_local(key, &bytes))
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        crate::search::invalidate(state, Some((key, &self.package.name)));
        Ok(())
    }

    pub async fn add(
        &mut self,
        state: &ServingState,
        key: &str,
        version: &str,
        staged: peryx_storage::blob::BlobStaged,
    ) -> Result<(), StatusCode> {
        let digest = staged.digest().clone();
        check_digest(state, &digest)?;
        self.blobs.insert(version.to_owned(), digest.as_str().to_owned());
        self.sizes.insert(version.to_owned(), staged.len());
        let data = self.encode(StatusCode::BAD_GATEWAY)?;
        staged.commit().await.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        state
            .meta
            .commit_driver_cache_txn(|txn| {
                txn.put_local(key, &data)?;
                txn.put_artifact_placement(
                    digest.as_str(),
                    peryx_ha::ArtifactPlacement::record(peryx_ha::ArtifactSource::Proxy, true),
                );
                Ok::<_, MetaError>(())
            })
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        crate::search::placed(state, digest.as_str());
        crate::search::invalidate(state, Some((key, &self.package.name)));
        Ok(())
    }

    pub async fn publish(
        &mut self,
        state: &ServingState,
        index: &Index,
        hosted: &Index,
        version: &str,
        bytes: Vec<u8>,
        operation: &str,
    ) -> Result<(), StatusCode> {
        let policies = [&index.policy, &hosted.policy];
        let limits = QuotaLimits {
            max_artifact_bytes: policies.iter().filter_map(|p| p.max_artifact_size()).min(),
            max_accounted_bytes: policies.iter().filter_map(|p| p.max_accounted_bytes()).min(),
            max_resources: policies.iter().filter_map(|p| p.max_resources()).min(),
            max_groups_per_resource: policies.iter().filter_map(|p| p.max_groups_per_resource()).min(),
            audit: policies
                .iter()
                .filter(|policy| policy.enforces_quota() || policy.has_resource_size_limit())
                .all(|p| p.quota_audit()),
        };
        let digest = Digest::of(&bytes);
        check_digest(state, &digest)?;
        self.blobs.insert(version.to_owned(), digest.as_str().to_owned());
        self.sizes.insert(version.to_owned(), bytes.len() as u64);
        let data = self.encode(StatusCode::BAD_REQUEST)?;
        let reservation = state
            .meta
            .reserve_resource_quota(
                NewQuotaReservation {
                    repository: &hosted.name,
                    resource: Some(&self.package.name),
                    group: Some(version),
                    digest: digest.as_str(),
                    bytes: bytes.len() as u64,
                    class: AccountingClass::Hosted,
                    created_at_unix: (state.clock)(),
                },
                limits,
                // Direct publishes count toward limits on virtual routes that target this index.
                Some(
                    policies
                        .iter()
                        .filter_map(|policy| policy.max_resource_size())
                        .min()
                        .unwrap_or(u64::MAX),
                ),
            )
            .map_err(|err| match err {
                QuotaError::Exceeded { .. } | QuotaError::ResourceExceeded { .. } => StatusCode::INSUFFICIENT_STORAGE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            })?;
        let pending = scopeguard::guard(reservation.id, |id| {
            if let Err(err) = state.meta.release_pending_quota_reservation(id) {
                tracing::error!(%id, %err, "failed to release npm upload quota");
            }
        });
        let receipt = state
            .blobs
            .stage_owned(bytes.into())
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .commit_as(&digest)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        Change::Publish(reservation.id, &receipt, operation)
            .commit(state, &self.package.name, &key(hosted, &self.package.name), Some(&data))
            .await?;
        scopeguard::ScopeGuard::into_inner(pending);
        Ok(())
    }
}

pub fn check_digest(state: &ServingState, digest: &Digest) -> Result<(), StatusCode> {
    let artifact = ArtifactDigest::from_sha256(digest.as_str()).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    match state
        .revocations
        .decision(&artifact)
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
    {
        DigestDecision::Clear => Ok(()),
        DigestDecision::Revoked => Err(StatusCode::FORBIDDEN),
    }
}

fn collect(raw: &[u8], digests: &mut BTreeSet<String>) -> Result<(), MetaError> {
    let record: Record = serde_json::from_slice(raw)?;
    for digest in record.blobs.into_values() {
        if Digest::from_hex(&digest).is_none() {
            return Err(MetaError::DriverPrecondition(format!("invalid npm digest {digest:?}")));
        }
        digests.insert(digest);
    }
    Ok(())
}

impl BlobReferenceDriver for Npm {
    fn referenced_blob_digests(&self, meta: &MetaStore) -> Result<BTreeSet<String>, String> {
        let mut digests = BTreeSet::new();
        meta.scan_driver_prefix(PREFIX, |_, raw| collect(raw, &mut digests))
            .map_err(|err| err.to_string())?;
        Ok(digests)
    }

    fn checkpoint_blob_digests(&self, state: &CheckpointState) -> Result<BTreeSet<String>, String> {
        let mut digests = BTreeSet::new();
        for (key, raw) in state.rows() {
            if key.starts_with(PREFIX) {
                collect(raw, &mut digests).map_err(|err| err.to_string())?;
            }
        }
        Ok(digests)
    }
}

impl Record {
    pub async fn unpublish(
        mut self,
        state: &ServingState,
        hosted: &Index,
        revision: &str,
        update: Option<Package>,
    ) -> Result<(), StatusCode> {
        if self.package.fields.get("_rev").and_then(serde_json::Value::as_str) != Some(revision) {
            return Err(StatusCode::CONFLICT);
        }
        let name = &self.package.name;
        let key = key(hosted, name);
        let mut removed = std::mem::take(&mut self.blobs);
        let data = if let Some(update) = update {
            if update.versions.is_empty()
                || update.name != *name
                || update.versions.len() + 1 != removed.len()
                || !update.versions.keys().all(|v| removed.contains_key(v))
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            self.package.versions.retain(|v, _| update.versions.contains_key(v));
            self.sizes.retain(|version, _| update.versions.contains_key(version));
            self.attestations.retain(|v, _| update.versions.contains_key(v));
            self.package.time.retain(|v, _| update.versions.contains_key(v));
            self.blobs = removed.extract_if(.., |v, _| update.versions.contains_key(v)).collect();
            let tags = &mut self.package.tags;
            let latest_removed = tags.get("latest").is_some_and(|v| removed.contains_key(v));
            tags.retain(|_, v| !removed.contains_key(v));
            if latest_removed
                && let Some(version) = self
                    .package
                    .versions
                    .keys()
                    .max_by_key(|v| semver::Version::parse(v).ok())
            {
                tags.insert("latest".into(), version.clone());
            }
            self.package.revise();
            Some(serde_json::to_vec(&self).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?)
        } else {
            None
        };
        let allocations = removed
            .iter()
            .map(|(version, digest)| peryx_storage::meta::QuotaAllocation {
                repository: &hosted.name,
                resource: Some(&self.package.name),
                group: Some(version),
                digest,
            })
            .collect();
        Change::Delete(allocations)
            .commit(state, &self.package.name, &key, data.as_deref())
            .await
    }
}
