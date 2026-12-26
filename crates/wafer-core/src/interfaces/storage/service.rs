use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use wafer_block::{InputStream, OutputStream, WaferError};
use wafer_block_macro::wafer_async_trait;

/// Default read cap, in bytes, the `LocalStorageService` and
/// `S3StorageService` backends apply to [`StorageService::get`] and
/// [`StorageService::get_streaming`]: 100 MiB. A read past it fails with
/// [`StorageError::TooLarge`] instead of pulling the object into memory.
pub const DEFAULT_MAX_OBJECT_BYTES: u64 = 100 * 1024 * 1024;

/// Errors returned by [`StorageService`] operations.
#[derive(Error, Debug)]
pub enum StorageError {
    /// No object exists at the requested folder/key.
    #[error("object not found")]
    NotFound,
    /// The object is larger than the backend's read limit.
    #[error("object too large: {0}")]
    TooLarge(String),
    /// The request is malformed: a folder or key that escapes the backend's
    /// root, an invalid list cursor, a key the backend has no place for. The
    /// caller's fault, not the backend's.
    #[error("invalid storage request: {0}")]
    InvalidArgument(String),
    /// The object body stream of a [`StorageService::put_streaming`] ended
    /// in an error (see [`InputStream`]), carried as it was received.
    /// Nothing was stored at the key.
    #[error("object body failed: {0}")]
    Body(WaferError),
    /// The backend has no room for what was sent: the disk is full, or a quota
    /// on it is used up. The call failed, and what was stored at the key before
    /// may or may not still be there. The text is the backend's own; the
    /// caller is told only that the storage is full, which somebody has to act
    /// on.
    #[error("the storage is full: {0}")]
    Full(String),
    /// Backend-internal failure.
    #[error("storage error: {0}")]
    Internal(String),
    /// Wrapped foreign error from a backend driver.
    #[error("{0}")]
    Other(#[from] Box<dyn std::error::Error + Send + Sync>),
}

/// Service provides file/object storage operations organized by folders.
///
/// Every `folder` / `name` a service receives is a resolved backend path
/// (`{org}/{block}/…`): the storage handler has already scoped the caller's
/// request into a namespace and authorized exactly that path, so a service
/// stores under it as given.
#[wafer_async_trait]
pub trait StorageService: wafer_block::MaybeSend + wafer_block::MaybeSync {
    /// Put stores an object in a folder.
    async fn put(
        &self,
        folder: &str,
        key: &str,
        data: &[u8],
        content_type: &str,
    ) -> Result<(), StorageError>;

    /// Streaming variant of [`put`](Self::put): store an object whose body
    /// arrives as an [`InputStream`] of byte chunks instead of a single
    /// fully-buffered slice.
    ///
    /// A stream that ends in an error is not a shorter object: an
    /// implementation returns [`StorageError::Body`] with that error and
    /// leaves the key as it was (the previous object, or none), never the
    /// chunks that arrived before the error.
    ///
    /// The default collapses the stream to bytes and forwards to
    /// [`put`](Self::put), so existing backends keep working unchanged.
    /// Backends whose driver accepts an incremental write (a filesystem
    /// append, a multipart upload) SHOULD override this to avoid holding the
    /// whole object in memory — the buffering here is exactly what the
    /// streaming request path exists to avoid.
    async fn put_streaming(
        &self,
        folder: &str,
        key: &str,
        data: InputStream,
        content_type: &str,
    ) -> Result<(), StorageError> {
        let bytes = data.collect_to_bytes().await.map_err(StorageError::Body)?;
        self.put(folder, key, &bytes, content_type).await
    }

    /// Get retrieves an object and its metadata from a folder. A backend
    /// refuses an object over its read cap with [`StorageError::TooLarge`].
    async fn get(&self, folder: &str, key: &str) -> Result<(Vec<u8>, ObjectInfo), StorageError>;

    /// Streaming variant of [`get`](Self::get): retrieve an object as an
    /// [`OutputStream`] of body chunks paired with its [`ObjectInfo`].
    ///
    /// The default calls [`get`](Self::get) and wraps the buffered body as a
    /// single-chunk stream, so existing backends keep working unchanged.
    /// Backends whose driver exposes a chunked or byte-range read (a
    /// filesystem read, an S3 `GetObject` body stream) SHOULD override this to
    /// stream the body without buffering it whole.
    async fn get_streaming(
        &self,
        folder: &str,
        key: &str,
    ) -> Result<(OutputStream, ObjectInfo), StorageError> {
        let (data, info) = self.get(folder, key).await?;
        Ok((OutputStream::respond(data), info))
    }

    /// Delete removes an object from a folder.
    async fn delete(&self, folder: &str, key: &str) -> Result<(), StorageError>;

    /// List returns objects in a folder with optional pagination.
    async fn list(&self, folder: &str, opts: &ListOptions) -> Result<ObjectList, StorageError>;

    /// CreateFolder creates a new storage folder.
    async fn create_folder(&self, name: &str, public: bool) -> Result<(), StorageError>;

    /// DeleteFolder removes a storage folder and all its contents. `Ok`
    /// means every object is gone: a backend that removed only some of them
    /// returns `Err`.
    async fn delete_folder(&self, name: &str) -> Result<(), StorageError>;

    /// ListFolders returns all storage folders.
    async fn list_folders(&self) -> Result<Vec<FolderInfo>, StorageError>;
}

/// ObjectInfo contains metadata about a stored object.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObjectInfo {
    /// Object key (path within its folder).
    pub key: String,
    /// Size of the object body in bytes.
    pub size: i64,
    /// Content-Type recorded at upload time.
    pub content_type: String,
    /// Last-modified timestamp from the backend.
    pub last_modified: DateTime<Utc>,
}

/// ObjectList represents a paginated list of objects.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ObjectList {
    /// Objects in the current page.
    pub objects: Vec<ObjectInfo>,
    /// Total objects matching the query across all pages.
    ///
    /// Backends where an exact total would require walking the entire
    /// keyspace (e.g. S3) may return a lower bound when a `limit` was
    /// given and the listing stopped early. The bound is always strictly
    /// greater than `offset + limit` when more objects exist, so
    /// `total_count > offset + limit` remains a correct has-more-pages
    /// check.
    ///
    /// In cursor mode (see [`ListOptions::cursor`]) this is only the count of
    /// objects on the current page — a lower bound that does not walk the rest
    /// of the keyspace. Cursor-paging callers MUST use `next_cursor.is_some()`
    /// as the has-more signal, not `total_count`.
    pub total_count: i64,
    /// Opaque, backend-defined continuation token for the *next* page, or
    /// `None` when this page is the last (no more objects).
    ///
    /// Callers MUST treat this value as opaque — never parse, compare, or
    /// construct it — and MUST only feed it back to the SAME backend via
    /// [`ListOptions::cursor`]. A token is backend-specific and is never valid
    /// across backends (an S3 continuation token means nothing to
    /// local-storage, and vice versa).
    ///
    /// Backends without native cursor support leave this `None`; such stores
    /// remain offset-only and behave exactly as before.
    pub next_cursor: Option<String>,
}

/// FolderInfo contains metadata about a storage folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FolderInfo {
    /// Folder / bucket name.
    pub name: String,
    /// Whether the folder grants public read access.
    pub public: bool,
    /// Creation timestamp from the backend.
    pub created_at: DateTime<Utc>,
}

/// ListOptions configures a List query for objects.
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// Restrict results to keys starting with this prefix (empty = no filter).
    pub prefix: String,
    /// Maximum number of objects to return (0 = backend default).
    pub limit: i64,
    /// Number of objects to skip for pagination.
    ///
    /// Ignored when `cursor` is `Some` — cursor pagination takes precedence
    /// (see `cursor`).
    pub offset: i64,
    /// Opaque continuation token for cursor-based forward pagination.
    ///
    /// Precedence: when `Some`, the backend returns the page STARTING AFTER
    /// this token and IGNORES `offset` entirely; the backend's native
    /// (opaque) cursor is used, so a deep page costs no prefix re-walk. When
    /// `None`, the query is offset-based and behaves exactly as before.
    ///
    /// To *begin* a cursor walk, pass `Some(String::new())` (an empty token
    /// means "before the first object", so the first page is returned along
    /// with a `next_cursor`). Thereafter pass the [`ObjectList::next_cursor`]
    /// from the previous page, until it comes back `None`.
    ///
    /// The token is OPAQUE and backend-specific: obtain it only from a prior
    /// [`ObjectList::next_cursor`] of the SAME backend, never parse or
    /// construct it, and never carry it across backends. Backends without
    /// native cursor support ignore it and fall back to offset behavior.
    pub cursor: Option<String>,
}
