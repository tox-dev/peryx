use std::collections::HashSet;
use std::ops::Range;

use futures_util::{StreamExt as _, TryStreamExt as _};

use super::backend::filesystem_worker;
use super::s3::S3Backend;
use super::{
    BlobBackend, BlobCapabilities, BlobDigestPage, BlobEntry, BlobError, BlobLease, BlobMetadata, BlobOperation,
    BlobRead, BlobScanError, BlobStaged, BlobStore, BlobWrite, Digest, DurabilityCapabilities, PlacementReceipt,
    Publication, S3Config, StageUsage, WriteEvidence,
};

/// Object-store metadata requests a bulk presence check may hold in flight. S3 serves a batch far
/// faster when the requests overlap, while an unbounded fan-out would open one connection per digest.
const S3_PRESENCE_CONCURRENCY: usize = 32;

#[derive(Debug, Clone)]
pub struct BlobStorage {
    backend: Backend,
}

#[derive(Debug, Clone)]
enum Backend {
    Filesystem(BlobStore),
    S3(Box<S3Backend>),
}

fn unsupported_blocking(operation: BlobOperation) -> BlobError {
    BlobError::unsupported("blocking blob access on the s3 backend").with_context("s3", operation, None)
}

fn filesystem_context<T>(
    result: Result<T, BlobError>,
    operation: BlobOperation,
    digest: Option<&Digest>,
) -> Result<T, BlobError> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => Err(error.with_context("filesystem", operation, digest)),
    }
}

impl BlobStorage {
    #[must_use]
    pub fn filesystem(root: impl Into<std::path::PathBuf>) -> Self {
        Self::from(BlobStore::new(root))
    }

    #[must_use]
    pub fn s3(config: S3Config, staging_dir: std::path::PathBuf) -> Self {
        Self {
            backend: Backend::S3(Box::new(S3Backend::new(config, staging_dir))),
        }
    }

    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self.backend {
            Backend::Filesystem(_) => "filesystem",
            Backend::S3(_) => "s3",
        }
    }

    pub(crate) fn repair_cursor_identity(&self) -> String {
        match &self.backend {
            Backend::Filesystem(store) => store.repair_cursor_identity(),
            Backend::S3(backend) => backend.repair_cursor_identity(),
        }
    }

    /// Derives placement identity from the configured backend instead of a caller-provided label.
    #[must_use]
    pub fn backend_id(&self) -> crate::meta::BackendId {
        crate::meta::BackendId::from_static(self.name())
    }

    /// Returns `None` for S3, which replicates through the object store instead of a local store.
    #[must_use]
    pub const fn filesystem_store(&self) -> Option<&BlobStore> {
        match &self.backend {
            Backend::Filesystem(store) => Some(store),
            Backend::S3(_) => None,
        }
    }

    /// The store a resumable session stages into. The object store has no session protocol of its own,
    /// so an S3 deployment fills the same durable local stage and publishes it once the digest is proven.
    const fn upload_store(&self) -> &BlobStore {
        match &self.backend {
            Backend::Filesystem(store) => store,
            Backend::S3(backend) => backend.staging(),
        }
    }

    async fn upload_worker<T: Send + 'static>(
        &self,
        operation: BlobOperation,
        action: impl FnOnce(&BlobStore) -> Result<T, BlobError> + Send + 'static,
    ) -> Result<T, BlobError> {
        let backend = self.name();
        let store = self.upload_store().clone();
        filesystem_worker(tokio::task::spawn_blocking(move || action(&store)), operation, None)
            .await
            .map_err(|error| error.with_context(backend, operation, None))
    }

    #[must_use]
    pub fn capabilities(&self) -> BlobCapabilities {
        match &self.backend {
            Backend::Filesystem(store) => store.capabilities(),
            Backend::S3(backend) => backend.capabilities(),
        }
    }

    /// Reports only guarantees that the configured endpoint claims.
    #[must_use]
    pub fn durability(&self) -> DurabilityCapabilities {
        match &self.backend {
            Backend::Filesystem(_) => DurabilityCapabilities::FILESYSTEM,
            Backend::S3(backend) => backend.durability(),
        }
    }

    /// The evidence a blob already resident at its content address presents.
    ///
    /// A write that adds no bytes - a cross-repository mount, say - still has to acknowledge under the
    /// configured policy, and the copy it publishes is the one already here. A filesystem holds that
    /// copy on this node alone, so a second copy has to come from another node's receipt. An object
    /// store's resident object was measured at its address, which is exactly what
    /// [`Publication::VerifiedResident`] describes.
    #[must_use]
    pub fn resident_evidence(&self) -> WriteEvidence {
        match &self.backend {
            Backend::Filesystem(_) => WriteEvidence::NodeLocal,
            Backend::S3(backend) => backend
                .durability()
                .object_store_evidence(Publication::VerifiedResident),
        }
    }

    /// Reserved for offline import and maintenance paths.
    #[must_use]
    pub const fn blocking(&self) -> BlobBlocking<'_> {
        BlobBlocking { backend: &self.backend }
    }

    /// # Errors
    /// Returns a contextual backend error when the check fails.
    pub async fn health(&self) -> Result<(), BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => store.health().await,
            Backend::S3(backend) => Box::pin(backend.health()).await,
        }
    }

    /// Streams a whole blob or one end-exclusive byte range.
    ///
    /// # Errors
    /// Returns a contextual not-found, range, or backend error.
    pub async fn open(&self, digest: &Digest, range: Option<Range<u64>>) -> Result<BlobRead, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => store.open(digest.clone(), range).await,
            Backend::S3(backend) => Box::pin(backend.open(digest.clone(), range)).await,
        }
    }

    /// Rejects a declared size above `max_bytes` before collecting the blob.
    ///
    /// # Errors
    /// Returns a contextual size, read, or backend error.
    pub async fn read_bytes(&self, digest: &Digest, max_bytes: u64) -> Result<Vec<u8>, BlobError> {
        self.open(digest, None)
            .await?
            .collect(max_bytes)
            .await
            .map_err(|error| error.with_context(self.name(), BlobOperation::Open, Some(digest)))
    }

    /// # Errors
    /// Returns a contextual backend error.
    pub async fn head(&self, digest: &Digest) -> Result<Option<BlobMetadata>, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => BlobBackend::head(store, digest.clone()).await,
            Backend::S3(backend) => Box::pin(backend.head(digest.clone())).await,
        }
    }

    /// Looks each distinct digest up once. The filesystem keeps its metadata calls off the async
    /// executor; S3 overlaps up to 32 `HEAD` requests and abandons the rest of the batch as soon as one
    /// fails.
    ///
    /// # Errors
    /// Returns a contextual metadata error.
    pub async fn present(&self, digests: Vec<Digest>) -> Result<HashSet<Digest>, BlobError> {
        let digests: HashSet<Digest> = digests.into_iter().collect();
        match &self.backend {
            Backend::Filesystem(store) => {
                let store = store.clone();
                filesystem_worker(
                    tokio::task::spawn_blocking(move || {
                        let mut present = HashSet::with_capacity(digests.len());
                        for digest in digests {
                            if filesystem_context(store.head(&digest), BlobOperation::Head, Some(&digest))?.is_some() {
                                present.insert(digest);
                            }
                        }
                        Ok::<_, BlobError>(present)
                    }),
                    BlobOperation::Head,
                    None,
                )
                .await
            }
            Backend::S3(backend) => Box::pin(
                futures_util::stream::iter(digests)
                    .map(
                        |digest| async move { Ok::<_, BlobError>(backend.head(digest.clone()).await?.map(|_| digest)) },
                    )
                    .buffer_unordered(S3_PRESENCE_CONCURRENCY)
                    .try_filter_map(|found| std::future::ready(Ok(found)))
                    .try_collect(),
            )
            .await,
        }
    }

    /// Reads one bounded digest page. Filesystem enumeration stays off the async executor; object stores
    /// use their opaque continuation cursor unchanged.
    ///
    /// # Errors
    /// Returns a contextual listing error.
    pub async fn digest_page(
        &self,
        cursor: Option<&str>,
        limit: std::num::NonZeroUsize,
    ) -> Result<BlobDigestPage, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => {
                let store = store.clone();
                let cursor = cursor.map(str::to_owned);
                filesystem_worker(
                    tokio::task::spawn_blocking(move || store.scan_page(cursor.as_deref(), limit)),
                    BlobOperation::List,
                    None,
                )
                .await
            }
            Backend::S3(backend) => backend.digest_page(cursor, limit.get()).await,
        }
    }

    /// Reclaims what a previous process abandoned, reporting how many items it recovered: the
    /// object-store uploads it journaled and never finished, and the stage files it never published.
    /// A stage a live write owns is kept. The filesystem backend publishes through an atomic rename
    /// and journals no remote upload, so it only sweeps stages.
    ///
    /// # Errors
    /// Returns a contextual backend error when the journals or the store cannot be listed.
    pub async fn recover_incomplete_uploads(&self) -> Result<usize, BlobError> {
        let (store, aborted) = match &self.backend {
            Backend::Filesystem(store) => (store.clone(), 0),
            Backend::S3(backend) => (
                backend.staging().clone(),
                Box::pin(backend.recover_multipart_uploads()).await?,
            ),
        };
        let swept = filesystem_worker(
            tokio::task::spawn_blocking(move || store.sweep_stages()),
            BlobOperation::Delete,
            None,
        )
        .await?;
        if swept > 0 {
            tracing::info!(swept, "swept abandoned blob stages");
        }
        Ok(aborted + swept)
    }

    /// # Errors
    /// Returns a contextual backend error when staging cannot start.
    pub async fn begin(&self) -> Result<BlobWrite, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => BlobBackend::begin(store).await,
            Backend::S3(backend) => Box::pin(backend.begin()).await,
        }
    }

    /// # Errors
    /// Returns a contextual write error.
    pub async fn stage_bytes(&self, bytes: &[u8]) -> Result<BlobStaged, BlobError> {
        self.stage_owned(bytes::Bytes::copy_from_slice(bytes)).await
    }

    /// # Errors
    /// Returns a contextual write error.
    pub async fn stage_owned(&self, bytes: bytes::Bytes) -> Result<BlobStaged, BlobError> {
        let mut write = self.begin().await?;
        write.write_chunk(bytes).await?;
        write.finish().await
    }

    /// # Errors
    /// Returns a contextual write or commit error.
    pub async fn put_bytes(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        let staged = self.stage_bytes(bytes).await?;
        let digest = staged.digest().clone();
        staged.commit().await?;
        Ok(digest)
    }

    /// Commits only when `bytes` hash to `expected`.
    ///
    /// # Errors
    /// Returns a contextual digest mismatch, write, or commit error.
    pub async fn put_bytes_as(&self, bytes: &[u8], expected: &Digest) -> Result<(), BlobError> {
        self.stage_bytes(bytes).await?.commit_as(expected).await.map(drop)
    }

    /// Returns the committed offset, durable on every backend: the chunk and the directory entry that
    /// names its stage are both flushed before the offset is reported, so a restart resumes into the
    /// same bytes rather than a lost prefix.
    ///
    /// # Errors
    /// Returns a contextual write error.
    ///
    pub async fn stage_upload_chunk(&self, session: &str, offset: u64, chunk: &[u8]) -> Result<u64, BlobError> {
        let session = session.to_owned();
        let chunk = chunk.to_vec();
        self.upload_worker(BlobOperation::Write, move |store| {
            store.stage_upload_chunk(&session, offset, &chunk)
        })
        .await
    }

    /// Returns `None` when `session` has no stage.
    ///
    /// # Errors
    /// Returns a contextual read error.
    ///
    pub async fn staged_upload_len(&self, session: &str) -> Result<Option<u64>, BlobError> {
        let session = session.to_owned();
        self.upload_worker(BlobOperation::Head, move |store| store.staged_upload_len(&session))
            .await
    }

    /// Publishes only staged bytes that hash to `expected`, and keeps the stage when they do not, so a
    /// client that sent a wrong digest retries against the bytes it already uploaded.
    ///
    /// The receipt reports what the commit proved, so a caller acknowledging the write weighs the
    /// earned evidence rather than the backend's advertised guarantees.
    ///
    /// # Errors
    /// Returns a contextual digest mismatch, not-found, or commit error.
    ///
    pub async fn finish_upload(&self, session: &str, expected: &Digest) -> Result<PlacementReceipt, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => {
                let store = store.clone();
                let session = session.to_owned();
                let expected = expected.clone();
                let context_digest = expected.clone();
                filesystem_worker(
                    tokio::task::spawn_blocking(move || {
                        filesystem_context(
                            store.finish_upload(&session, &expected),
                            BlobOperation::Commit,
                            Some(&expected),
                        )
                    }),
                    BlobOperation::Commit,
                    Some(&context_digest),
                )
                .await
            }
            Backend::S3(backend) => Box::pin(backend.finish_upload(session, expected)).await,
        }
    }

    /// Treats an absent stage as success.
    ///
    /// # Errors
    /// Returns a contextual delete error.
    ///
    pub async fn discard_upload(&self, session: &str) -> Result<(), BlobError> {
        let session = session.to_owned();
        self.upload_worker(BlobOperation::Delete, move |store| store.discard_upload(&session))
            .await
    }

    /// # Errors
    /// Returns a contextual not-found or backend error.
    pub async fn verify(&self, digest: &Digest) -> Result<bool, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => BlobBackend::verify(store, digest.clone()).await,
            Backend::S3(backend) => Box::pin(backend.verify(digest.clone())).await,
        }
    }

    /// # Errors
    /// Returns a contextual backend error.
    pub async fn delete(&self, digest: &Digest) -> Result<bool, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => store.delete(digest.clone()).await,
            Backend::S3(backend) => Box::pin(backend.delete(digest.clone())).await,
        }
    }

    /// Keeps the local representation alive for the returned lease's lifetime.
    ///
    /// # Errors
    /// Returns a contextual not-found or materialization error.
    pub async fn materialize(&self, digest: &Digest) -> Result<BlobLease, BlobError> {
        match &self.backend {
            Backend::Filesystem(store) => store.materialize(digest.clone()).await,
            Backend::S3(backend) => Box::pin(backend.materialize(digest.clone())).await,
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/blob/storage/tests.rs"]
mod tests;

/// Blocking access for offline import and maintenance paths.
pub struct BlobBlocking<'storage> {
    backend: &'storage Backend,
}

impl BlobBlocking<'_> {
    /// # Errors
    /// Returns a contextual read or staging error.
    pub fn stage_reader(&self, reader: &mut dyn std::io::Read) -> Result<BlobStaged, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => {
                let mut pending = filesystem_context(store.begin(), BlobOperation::Write, None)?;
                let mut buffer = vec![0; 1024 * 1024];
                loop {
                    let read = reader.read(&mut buffer).map_err(BlobError::from)?;
                    if read == 0 {
                        break;
                    }
                    filesystem_context(pending.write(&buffer[..read]), BlobOperation::Write, None)?;
                }
                let staged = filesystem_context(pending.finish(), BlobOperation::Write, None)?;
                Ok(BlobStaged::filesystem(store.clone(), staged))
            }
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Write)),
        }
    }

    /// # Errors
    /// Returns a contextual staging error.
    pub fn stage_bytes(&self, bytes: &[u8]) -> Result<BlobStaged, BlobError> {
        self.stage_reader(&mut std::io::Cursor::new(bytes))
    }

    /// # Errors
    /// Returns a contextual commit error.
    pub fn commit(&self, staged: BlobStaged) -> Result<(), BlobError> {
        staged.commit_blocking().map(drop)
    }

    /// Publishes only when the stage has `expected` as its digest.
    ///
    /// # Errors
    /// Returns a contextual mismatch or commit error.
    pub fn commit_as(&self, staged: BlobStaged, expected: &Digest) -> Result<(), BlobError> {
        staged.commit_as_blocking(expected).map(drop)
    }

    /// # Errors
    /// Returns a contextual backend error.
    pub fn head(&self, digest: &Digest) -> Result<Option<BlobMetadata>, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => filesystem_context(store.head(digest), BlobOperation::Head, Some(digest)),
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Head)),
        }
    }

    /// Rejects a declared size above `max_bytes` before collecting the blob.
    ///
    /// # Errors
    /// Returns a contextual size or read error.
    pub fn read_bytes(&self, digest: &Digest, max_bytes: u64) -> Result<Vec<u8>, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => {
                let mut file = std::fs::File::open(store.path_for(digest)).map_err(|error| {
                    let error = if error.kind() == std::io::ErrorKind::NotFound {
                        BlobError::not_found(digest)
                    } else {
                        error.into()
                    };
                    error.with_context("filesystem", BlobOperation::Open, Some(digest))
                })?;
                let metadata = file.metadata().map_err(BlobError::from);
                let bytes = filesystem_context(metadata, BlobOperation::Open, Some(digest))?.len();
                if bytes > max_bytes {
                    return Err(BlobError::limit_exceeded(max_bytes, bytes).with_context(
                        "filesystem",
                        BlobOperation::Open,
                        Some(digest),
                    ));
                }
                #[cfg(target_pointer_width = "64")]
                let length = usize::try_from(bytes).unwrap_or(usize::MAX);
                #[cfg(not(target_pointer_width = "64"))]
                let length = bytes.try_into().map_err(|_| {
                    BlobError::limit_exceeded(usize::MAX as u64, bytes).with_context(
                        "filesystem",
                        BlobOperation::Open,
                        Some(digest),
                    )
                })?;
                let mut result = vec![0; length];
                let read = std::io::Read::read_exact(&mut file, &mut result).map_err(BlobError::from);
                filesystem_context(read, BlobOperation::Open, Some(digest))?;
                Ok(result)
            }
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Open)),
        }
    }

    /// # Errors
    /// Returns a contextual write or commit error.
    pub fn put_bytes(&self, bytes: &[u8]) -> Result<Digest, BlobError> {
        let staged = self.stage_bytes(bytes)?;
        let digest = staged.digest().clone();
        self.commit(staged)?;
        Ok(digest)
    }

    /// Commits only when `bytes` hash to `expected`.
    ///
    /// # Errors
    /// Returns a contextual digest mismatch, write, or commit error.
    pub fn put_bytes_as(&self, bytes: &[u8], expected: &Digest) -> Result<(), BlobError> {
        self.commit_as(self.stage_bytes(bytes)?, expected)
    }

    /// Keeps the local representation alive for the returned lease's lifetime.
    ///
    /// # Errors
    /// Returns a contextual materialization error.
    pub fn materialize(&self, digest: &Digest) -> Result<BlobLease, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => {
                let path = store.path_for(digest);
                BlobLease::pinned(&path, &store.lease_dir()).map_err(|error| {
                    let error = if error.kind() == std::io::ErrorKind::NotFound {
                        BlobError::not_found(digest)
                    } else {
                        error.into()
                    };
                    error.with_context("filesystem", BlobOperation::Materialize, Some(digest))
                })
            }
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Materialize)),
        }
    }

    /// # Errors
    /// Returns a contextual read error.
    pub fn verify(&self, digest: &Digest) -> Result<bool, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => store
                .verify(digest)
                .map_err(|error| error.with_context("filesystem", BlobOperation::Verify, Some(digest))),
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Verify)),
        }
    }

    /// # Errors
    /// Returns a contextual delete error.
    pub fn delete(&self, digest: &Digest) -> Result<bool, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => filesystem_context(store.remove(digest), BlobOperation::Delete, Some(digest)),
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::Delete)),
        }
    }

    /// Counts the stage files no write published, which [`Self::visit`] leaves out because they hold
    /// no content-addressed blob.
    ///
    /// # Errors
    /// Returns a contextual listing error.
    pub fn stage_usage(&self) -> Result<StageUsage, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => filesystem_context(store.stage_usage(), BlobOperation::List, None),
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::List)),
        }
    }

    /// Reads one bounded, ordered page of stored digests above `cursor` so a maintenance pass resumes
    /// where the previous one stopped instead of rewalking the whole store.
    ///
    /// # Errors
    /// Returns a contextual listing error.
    pub fn digest_page(
        &self,
        cursor: Option<&str>,
        limit: std::num::NonZeroUsize,
    ) -> Result<BlobDigestPage, BlobError> {
        match self.backend {
            Backend::Filesystem(store) => filesystem_context(store.scan_page(cursor, limit), BlobOperation::List, None),
            Backend::S3(_) => Err(unsupported_blocking(BlobOperation::List)),
        }
    }

    /// Invokes `visit` as entries are discovered instead of collecting them.
    ///
    /// # Errors
    /// Returns a contextual listing or visitor error.
    pub fn visit<E>(&self, visit: impl FnMut(BlobEntry) -> Result<(), E>) -> Result<(), BlobScanError<E>> {
        match self.backend {
            Backend::Filesystem(store) => store.scan(visit).map_err(|error| match error {
                BlobScanError::Store(error) => {
                    BlobScanError::Store(error.with_context("filesystem", BlobOperation::List, None))
                }
                BlobScanError::Visit(error) => BlobScanError::Visit(error),
            }),
            Backend::S3(_) => Err(BlobScanError::Store(unsupported_blocking(BlobOperation::List))),
        }
    }
}

impl From<BlobStore> for BlobStorage {
    fn from(store: BlobStore) -> Self {
        Self {
            backend: Backend::Filesystem(store),
        }
    }
}

impl BlobBackend for BlobStorage {
    fn capabilities(&self) -> BlobCapabilities {
        Self::capabilities(self)
    }

    async fn health(&self) -> Result<(), BlobError> {
        Self::health(self).await
    }

    async fn open(&self, digest: Digest, range: Option<Range<u64>>) -> Result<BlobRead, BlobError> {
        Self::open(self, &digest, range).await
    }

    async fn head(&self, digest: Digest) -> Result<Option<BlobMetadata>, BlobError> {
        Self::head(self, &digest).await
    }

    async fn begin(&self) -> Result<BlobWrite, BlobError> {
        Self::begin(self).await
    }

    async fn verify(&self, digest: Digest) -> Result<bool, BlobError> {
        Self::verify(self, &digest).await
    }

    async fn delete(&self, digest: Digest) -> Result<bool, BlobError> {
        Self::delete(self, &digest).await
    }

    async fn materialize(&self, digest: Digest) -> Result<BlobLease, BlobError> {
        Self::materialize(self, &digest).await
    }
}
