use std::collections::BTreeSet;

use axum::http::StatusCode;
use peryx_core::TopologyMode;
use peryx_driver::ServingState;
use peryx_driver::serving::{ReplicaCache, ReplicatedApplyDriver};
use peryx_driver::state::ViewBlock;
use peryx_ha::{AuthorityEpoch, CommittedBlob, CommittedMetadata, OperationKind, WriteDurability};
use peryx_storage::blob::PlacementReceipt;
use peryx_storage::meta::{DriverTxn, JournalCommit, OperationResult, OperationState, QuotaAllocation};

use crate::Npm;

pub enum Change<'a> {
    Publish(uuid::Uuid, &'a PlacementReceipt, &'a str),
    Edit,
    Delete(Vec<QuotaAllocation<'a>>),
}

impl Change<'_> {
    pub async fn commit(
        self,
        state: &ServingState,
        name: &str,
        key: &str,
        data: Option<&[u8]>,
    ) -> Result<(), StatusCode> {
        let authority = format!("npm:{name}");
        let epoch = match state.claim_first_publish_home(&authority).await {
            Ok(None) if state.availability_topology().mode != TopologyMode::Ha => 0,
            Ok(Some(claim)) if state.availability_topology().local_datacenter() == Some(&claim.home) => claim.epoch,
            _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
        };
        if let Self::Publish(_, _, operation) = self
            && state.availability_topology().mode != TopologyMode::None
        {
            state
                .begin_retryable_write(operation)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        }
        let lease = state
            .begin_authority_epoch_write(&authority, epoch)
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let kind = if matches!(self, Self::Delete(_)) {
            OperationKind::Delete
        } else {
            OperationKind::Publish
        };
        let admitted = lease.as_ref().map_or_else(
            || state.ownership_authority().is_none(),
            |lease| lease.admits((state.clock)()),
        );
        let result = if admitted {
            self.apply(state, key, data, kind, epoch)
        } else {
            Err(StatusCode::SERVICE_UNAVAILABLE)
        };
        if result.is_ok() {
            if let Self::Publish(_, receipt, _) = self {
                state.record_home_placement(receipt.digest.as_str(), receipt.size, epoch);
                crate::search::placed(state, receipt.digest.as_str());
            }
            crate::search::invalidate(state, Some((key, name)));
        }
        state.release_authority_epoch_write(lease).await;
        let Some(commit) = result? else {
            return Ok(());
        };
        let epoch = AuthorityEpoch(epoch);
        let verdict = if let Self::Publish(_, receipt, operation) = self {
            return acknowledge(state, &authority, operation, epoch, commit, receipt).await;
        } else {
            state
                .confirm_metadata_write(CommittedMetadata::new(&authority, epoch, commit, kind))
                .await
        };
        match verdict {
            WriteDurability::Confirmed { .. } => Ok(()),
            WriteDurability::Pending | WriteDurability::Unavailable => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    fn apply(
        &self,
        state: &ServingState,
        key: &str,
        data: Option<&[u8]>,
        kind: OperationKind,
        epoch: u64,
    ) -> Result<Option<JournalCommit>, StatusCode> {
        let body = |txn: &mut DriverTxn<'_>| -> anyhow::Result<_> {
            if let Some(data) = data {
                txn.put(key, data)?;
            } else {
                txn.remove(key)?;
            }
            if let Self::Publish(_, receipt, _) = self {
                txn.reference_blob(receipt.digest.as_str(), receipt.size);
            }
            let entries = if state.availability_topology().mode == TopologyMode::None {
                Vec::new()
            } else {
                vec![
                    serde_json::json!({"npm-op":kind.as_str(),"key":key})
                        .to_string()
                        .into_bytes(),
                ]
            };
            let serial = txn.journal_commit_after(entries.len())?;
            if let (Self::Publish(_, _, operation), Some(commit)) = (self, serial) {
                let checkpoint = [epoch.to_be_bytes(), commit.serial().to_be_bytes()].concat();
                txn.checkpoint_operation(operation, &checkpoint, (state.clock)())?;
            }
            Ok((serial, entries))
        };
        match self {
            Self::Publish(id, _, _) => state.meta.commit_driver_txn_with_quota(*id, body),
            Self::Edit => state.meta.commit_driver_txn(body),
            Self::Delete(allocations) => {
                state
                    .meta
                    .commit_driver_txn_release_allocations(allocations.iter().copied(), |_| true, body)
            }
        }
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    }
}

impl ReplicaCache for Npm {
    fn blobs_placed(&self, state: &ServingState, committed: &[peryx_ha::BlobCommit]) {
        for commit in committed {
            crate::search::placed(state, &commit.digest);
        }
    }

    fn invalidate_checkpoint(&self, state: &ServingState) {
        crate::search::invalidate(state, None);
    }
}

impl ReplicatedApplyDriver for Npm {
    fn replica_cache(&self) -> Option<&dyn ReplicaCache> {
        Some(self)
    }

    fn apply_replicated_changes<'key>(
        &self,
        state: &ServingState,
        changed_keys: &'key [String],
    ) -> Result<BTreeSet<&'key str>, ViewBlock> {
        let mut applied = BTreeSet::new();
        for key in changed_keys {
            if let Some((_, name)) = key.strip_prefix("npm:hosted/").and_then(|rest| rest.split_once('/')) {
                crate::search::invalidate(state, Some((key, name)));
                applied.insert(key.as_str());
            }
        }
        Ok(applied)
    }
}

async fn acknowledge(
    state: &ServingState,
    authority: &str,
    operation: &str,
    epoch: AuthorityEpoch,
    commit: JournalCommit,
    receipt: &PlacementReceipt,
) -> Result<(), StatusCode> {
    let verdict = state
        .confirm_blob_write(CommittedBlob::new(
            &receipt.digest,
            receipt.size,
            authority,
            epoch,
            Some(commit),
            receipt.evidence,
            OperationKind::Publish,
        ))
        .await;
    if !matches!(verdict, WriteDurability::Confirmed { .. }) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    state.finalize_admitted_write(operation, OperationResult::Published, &[]);
    Ok(())
}

pub async fn retry(
    state: &ServingState,
    name: &str,
    operation: &str,
    bytes: Vec<u8>,
    digest: &str,
) -> Result<(), StatusCode> {
    let pending = state
        .meta
        .operation_outcome(operation)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .filter(|record| record.state == OperationState::Pending && record.response.len() == 16)
        .ok_or(StatusCode::CONFLICT)?;
    let (epoch, serial) = pending.response.split_at(8);
    let epoch = AuthorityEpoch(u64::from_be_bytes(epoch.try_into().expect("eight byte epoch")));
    let commit = JournalCommit::new(u64::from_be_bytes(serial.try_into().expect("eight byte serial")));
    let expected = peryx_core::Digest::from_hex(digest).ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    crate::store::check_digest(state, &expected)?;
    let receipt = state
        .blobs
        .stage_owned(bytes.into())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .commit_as(&expected)
        .await
        .map_err(|_| StatusCode::CONFLICT)?;
    acknowledge(state, &format!("npm:{name}"), operation, epoch, commit, &receipt).await
}
