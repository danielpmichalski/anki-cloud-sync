use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Result};
use bytes::Bytes;
use futures::stream::{self, StreamExt};
use reqwest::header::{HeaderMap, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{json, Value};
use sync_platform_api::{FileId, StorageBackend, StoredFile, VersionToken};
use tokio::fs;
use tokio::io::AsyncWriteExt;

const COLLECTION_FILE_NAME: &str = "collection.anki2";
const MEDIA_INDEX_FILE_NAME: &str = "media.db";
const MEDIA_FOLDER_NAME: &str = "collection.media";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
/// What an upload response reports: the file id and the content checksum of what was stored.
const UPLOAD_FIELDS: &str = "id,md5Checksum";
const DRIVE_FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const DRIVE_UPLOAD_URL: &str = "https://www.googleapis.com/upload/drive/v3/files";

/// Chunk size for resumable uploads. Drive requires a multiple of 256 KiB.
const CHUNK_SIZE: usize = 8 * 1024 * 1024;
/// Files up to this size are sent in a single multipart request instead of a resumable session.
const MULTIPART_MAX: usize = 5 * 1024 * 1024;
const MAX_ATTEMPTS: u32 = 5;
/// Concurrent Drive requests per media batch.
const MEDIA_CONCURRENCY: usize = 8;
/// Names per `name = 'a' or name = 'b'` lookup query.
const LOOKUP_BATCH: usize = 10;

/// Folder ids resolved earlier in this process, keyed by `user|path`. Backends are created per
/// request, so without this every media request would repeat the folder lookups.
fn folder_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The content token of a Drive file resource (`md5:<md5Checksum>`), if Drive gave one.
fn md5_token(file: &Value) -> Option<VersionToken> {
    file.get("md5Checksum")
        .and_then(|v| v.as_str())
        .map(|md5| VersionToken(format!("md5:{md5}")))
}

/// Token of a Drive file resource: its content token, or an unknown token without it.
fn token_of(file: &Value) -> VersionToken {
    md5_token(file).unwrap_or_else(unknown_token)
}

/// What an upload response says was stored. No md5 in it means unknown: the next ENTER refetches.
fn stored_file(response: &Value) -> StoredFile {
    StoredFile {
        id: response
            .get("id")
            .and_then(|v| v.as_str())
            .map(|id| FileId(id.to_string())),
        token: md5_token(response),
    }
}

/// A token that never equals a recorded one, for a file whose content token Drive did not give.
fn unknown_token() -> VersionToken {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    VersionToken(format!(
        "unknown:{nanos}:{}",
        N.fetch_add(1, Ordering::Relaxed)
    ))
}

fn build_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .pool_idle_timeout(Duration::from_secs(60))
        .build()
        .expect("build http client")
}

/// One client for the whole process, so connections are reused between Drive calls. Tests build
/// their own, because each `#[tokio::test]` runs on a separate runtime.
fn shared_client() -> Client {
    if cfg!(test) {
        return build_client();
    }
    static CLIENT: OnceLock<Client> = OnceLock::new();
    CLIENT.get_or_init(build_client).clone()
}

/// Escape a value for use inside a single-quoted Drive query string.
fn q_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

pub struct GoogleDriveBackend {
    oauth_token: String,
    folder_name: String,
    files_base_url: String,
    upload_base_url: String,
    client: Client,
}

impl GoogleDriveBackend {
    pub fn new(oauth_token: impl Into<String>, folder_path: impl AsRef<str>) -> Self {
        Self {
            oauth_token: oauth_token.into(),
            folder_name: folder_path.as_ref().trim_start_matches('/').to_string(),
            files_base_url: DRIVE_FILES_URL.to_string(),
            upload_base_url: DRIVE_UPLOAD_URL.to_string(),
            client: shared_client(),
        }
    }

    #[cfg(test)]
    pub fn with_base_urls(
        oauth_token: impl Into<String>,
        folder_path: impl AsRef<str>,
        files_url: String,
        upload_url: String,
    ) -> Self {
        Self {
            oauth_token: oauth_token.into(),
            folder_name: folder_path.as_ref().trim_start_matches('/').to_string(),
            files_base_url: files_url,
            upload_base_url: upload_url,
            client: build_client(),
        }
    }

    fn auth_header(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            AUTHORIZATION,
            format!("Bearer {}", self.oauth_token)
                .parse()
                .expect("valid auth header"),
        );
        headers
    }

    fn backoff_duration(attempt: u32) -> Duration {
        let base_ms = (500u64 << attempt.min(6)).min(16_000);
        let jitter_ms = rand::random::<u64>() % 500;
        Duration::from_millis(base_ms + jitter_ms)
    }

    /// Send a request, retrying on rate limits, server errors and transient network failures.
    /// `build` is called once per attempt. The final response is returned as is; callers check
    /// the status with [`Self::check`].
    async fn send(&self, build: impl Fn() -> RequestBuilder) -> Result<Response> {
        let mut attempt = 0;
        loop {
            let result = build().send().await;
            let retry = match &result {
                Ok(r) => matches!(r.status().as_u16(), 403 | 429 | 500 | 502 | 503 | 504),
                Err(e) => e.is_timeout() || e.is_connect() || e.is_request(),
            };
            if !retry || attempt >= MAX_ATTEMPTS {
                return result.map_err(Into::into);
            }
            tokio::time::sleep(Self::backoff_duration(attempt)).await;
            attempt += 1;
        }
    }

    async fn check(response: Response, what: &str) -> Result<Response> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body = response.text().await.unwrap_or_default();
        Err(anyhow!("Drive {what} failed: HTTP {status}: {body}"))
    }

    async fn list(&self, query: &str, fields: &str) -> Result<Vec<Value>> {
        let response = self
            .send(|| {
                self.client
                    .get(&self.files_base_url)
                    .headers(self.auth_header())
                    .query(&[
                        ("q", query),
                        ("spaces", "drive"),
                        ("fields", fields),
                        // newest first: with same-name duplicates the newest wins (see `newest`)
                        ("orderBy", "modifiedTime desc"),
                        ("pageSize", "1000"),
                    ])
            })
            .await?;
        let body: Value = Self::check(response, "list").await?.json().await?;
        body.get("files")
            .and_then(|f| f.as_array())
            .cloned()
            .ok_or_else(|| anyhow!("failed to parse file list"))
    }

    async fn create_folder(&self, name: &str, parent: Option<&str>) -> Result<String> {
        let mut metadata = json!({ "name": name, "mimeType": FOLDER_MIME });
        if let Some(parent) = parent {
            metadata["parents"] = json!([parent]);
        }
        let response = self
            .send(|| {
                self.client
                    .post(&self.files_base_url)
                    .headers(self.auth_header())
                    .json(&metadata)
            })
            .await?;
        let body: Value = Self::check(response, "create folder").await?.json().await?;
        body.get("id")
            .and_then(|id| id.as_str())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("failed to create folder '{name}'"))
    }

    /// Id of the first (newest) entry of an ordered listing; warns when there is more than one,
    /// because Drive allows several files with the same name in one folder.
    fn newest(files: &[Value], what: &str) -> Option<String> {
        if files.len() > 1 {
            tracing::warn!(
                "Drive has {} entries named {what}; using the newest",
                files.len()
            );
        }
        files
            .first()
            .and_then(|f| f.get("id"))
            .and_then(|id| id.as_str())
            .map(str::to_string)
    }

    /// Find a folder without creating it.
    async fn find_folder(&self, parent_id: Option<&str>, name: &str) -> Result<Option<String>> {
        let parent = parent_id
            .map(|p| format!("'{p}' in parents and "))
            .unwrap_or_default();
        let query = format!(
            "{parent}name='{}' and mimeType='{FOLDER_MIME}' and trashed=false",
            q_escape(name)
        );
        let files = self.list(&query, "files(id)").await?;
        Ok(Self::newest(&files, name))
    }

    async fn get_or_create_anki_folder(&self) -> Result<String> {
        if let Some(id) = self.find_folder(None, &self.folder_name).await? {
            return Ok(id);
        }
        self.create_folder(&self.folder_name, None).await
    }

    async fn get_or_create_subfolder(&self, parent_id: &str, name: &str) -> Result<String> {
        if let Some(id) = self.find_folder(Some(parent_id), name).await? {
            return Ok(id);
        }
        self.create_folder(name, Some(parent_id)).await
    }

    /// The user's root folder id if it exists. Side-effect free: never creates the folder (version
    /// lookups must not write). A missing folder means "no file".
    async fn find_root_folder_id(&self, user: &str) -> Result<Option<String>> {
        let key = format!("{user}|{}", self.folder_name);
        if let Some(id) = folder_cache().lock().unwrap().get(&key) {
            return Ok(Some(id.clone()));
        }
        let found = self.find_folder(None, &self.folder_name).await?;
        if let Some(id) = &found {
            folder_cache().lock().unwrap().insert(key, id.clone());
        }
        Ok(found)
    }

    /// The user's root folder id, cached for the life of the process.
    async fn root_folder_id(&self, user: &str) -> Result<String> {
        let key = format!("{user}|{}", self.folder_name);
        if let Some(id) = folder_cache().lock().unwrap().get(&key) {
            return Ok(id.clone());
        }
        let id = self.get_or_create_anki_folder().await?;
        folder_cache().lock().unwrap().insert(key, id.clone());
        Ok(id)
    }

    /// The `collection.media` folder id, cached for the life of the process.
    async fn media_folder_id(&self, user: &str) -> Result<String> {
        let key = format!("{user}|{}|{MEDIA_FOLDER_NAME}", self.folder_name);
        if let Some(id) = folder_cache().lock().unwrap().get(&key) {
            return Ok(id.clone());
        }
        let root = self.root_folder_id(user).await?;
        let id = self
            .get_or_create_subfolder(&root, MEDIA_FOLDER_NAME)
            .await?;
        folder_cache().lock().unwrap().insert(key, id.clone());
        Ok(id)
    }

    /// Forget cached folder ids for `user`, e.g. after the user deleted a folder in Drive.
    fn forget_folders(&self, user: &str) {
        let prefix = format!("{user}|");
        folder_cache()
            .lock()
            .unwrap()
            .retain(|key, _| !key.starts_with(&prefix));
    }

    async fn find_child(&self, folder_id: &str, name: &str) -> Result<Option<String>> {
        let query = format!(
            "'{folder_id}' in parents and name='{}' and trashed=false",
            q_escape(name)
        );
        let files = self.list(&query, "files(id)").await?;
        Ok(Self::newest(&files, name))
    }

    /// Version token of the file `name` in `folder_id`, or `None` if it does not exist (a trashed
    /// file counts as missing, like everywhere else here). With same-name duplicates the newest
    /// is used. The token is the content `md5Checksum` Drive keeps for binary files. If it is ever
    /// absent the token is unknown: a fresh value that never equals a recorded one, so the cache
    /// refetches (the safe direction). A time or size guess could look "same" after a change.
    async fn find_child_version(
        &self,
        folder_id: &str,
        name: &str,
    ) -> Result<Option<VersionToken>> {
        let query = format!(
            "'{folder_id}' in parents and name='{}' and trashed=false",
            q_escape(name)
        );
        let files = self.list(&query, "files(id,md5Checksum)").await?;
        if files.len() > 1 {
            tracing::warn!(
                "Drive has {} files named {name}; using the newest",
                files.len()
            );
        }
        Ok(files.first().map(token_of))
    }

    /// Metadata of one file by id (reliable, unlike `files.list`, which can lag behind writes).
    /// `None` if it does not exist or is in the trash.
    async fn file_meta(&self, id: &str) -> Result<Option<VersionToken>> {
        let url = format!("{}/{}", self.files_base_url, id);
        let response = self
            .send(|| {
                self.client
                    .get(&url)
                    .headers(self.auth_header())
                    .query(&[("fields", "id,md5Checksum,trashed")])
            })
            .await?;
        if response.status().as_u16() == 404 {
            return Ok(None);
        }
        let body: Value = Self::check(response, "get file").await?.json().await?;
        if body.get("trashed").and_then(|t| t.as_bool()) == Some(true) {
            return Ok(None);
        }
        Ok(Some(token_of(&body)))
    }

    /// The file `name` in `folder_id` with its token: by the recorded id when it still exists,
    /// otherwise by name (newest wins).
    async fn resolve(
        &self,
        folder_id: &str,
        name: &str,
        known: Option<&FileId>,
    ) -> Result<Option<(String, VersionToken)>> {
        if let Some(id) = known {
            if let Some(token) = self.file_meta(&id.0).await? {
                return Ok(Some((id.0.clone(), token)));
            }
        }
        let query = format!(
            "'{folder_id}' in parents and name='{}' and trashed=false",
            q_escape(name)
        );
        let files = self.list(&query, "files(id,md5Checksum)").await?;
        if files.len() > 1 {
            tracing::warn!(
                "Drive has {} files named {name}; using the newest",
                files.len()
            );
        }
        Ok(files.first().and_then(|f| {
            let id = f.get("id")?.as_str()?.to_string();
            Some((id, token_of(f)))
        }))
    }

    async fn collection_version_async(&self, user: &str) -> Result<Option<VersionToken>> {
        match self.find_root_folder_id(user).await? {
            Some(folder_id) => {
                self.find_child_version(&folder_id, COLLECTION_FILE_NAME)
                    .await
            }
            None => Ok(None),
        }
    }

    async fn media_index_version_async(&self, user: &str) -> Result<Option<VersionToken>> {
        match self.find_root_folder_id(user).await? {
            Some(folder_id) => {
                self.find_child_version(&folder_id, MEDIA_INDEX_FILE_NAME)
                    .await
            }
            None => Ok(None),
        }
    }

    async fn find_collection_file(&self, folder_id: &str) -> Result<Option<String>> {
        self.find_child(folder_id, COLLECTION_FILE_NAME).await
    }

    /// Resolve file ids for `names` inside `folder_id`, a few names per query. Names that do not
    /// exist are absent from the result.
    async fn lookup_ids(
        &self,
        folder_id: &str,
        names: &[String],
    ) -> Result<HashMap<String, String>> {
        let mut found = HashMap::new();
        for batch in names.chunks(LOOKUP_BATCH) {
            let clauses: Vec<String> = batch
                .iter()
                .map(|n| format!("name='{}'", q_escape(n)))
                .collect();
            let query = format!(
                "'{folder_id}' in parents and trashed=false and ({})",
                clauses.join(" or ")
            );
            for file in self.list(&query, "files(id,name)").await? {
                if let (Some(id), Some(name)) = (
                    file.get("id").and_then(|v| v.as_str()),
                    file.get("name").and_then(|v| v.as_str()),
                ) {
                    found
                        .entry(name.to_string())
                        .or_insert_with(|| id.to_string());
                }
            }
        }
        Ok(found)
    }

    async fn download_file(&self, file_id: &str, dest: &Path) -> Result<()> {
        let url = format!("{}/{}?alt=media", self.files_base_url, file_id);
        let response = self
            .send(|| self.client.get(&url).headers(self.auth_header()))
            .await?;
        let mut response = Self::check(response, "download").await?;

        // Stream to a temp file and rename, so a failure never leaves a truncated file behind.
        let mut part = dest.as_os_str().to_owned();
        part.push(".part");
        let part = PathBuf::from(part);
        let result: Result<()> = async {
            let mut file = fs::File::create(&part).await?;
            while let Some(chunk) = response.chunk().await? {
                file.write_all(&chunk).await?;
            }
            file.flush().await?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => Ok(fs::rename(&part, dest).await?),
            Err(e) => {
                let _ = fs::remove_file(&part).await;
                Err(e)
            }
        }
    }

    /// Create or replace a file. Small files go in one multipart request, large ones in a
    /// resumable session.
    async fn upload_file(
        &self,
        name: &str,
        file_id: Option<&str>,
        folder_id: &str,
        src: &Path,
    ) -> Result<StoredFile> {
        let data = Bytes::from(fs::read(src).await?);
        let metadata = if file_id.is_some() {
            json!({ "name": name })
        } else {
            json!({ "name": name, "parents": [folder_id] })
        };
        let response = if data.len() <= MULTIPART_MAX {
            self.upload_multipart(file_id, &metadata, data).await?
        } else {
            self.upload_resumable(file_id, &metadata, data).await?
        };
        Ok(stored_file(&response))
    }

    /// Upload the collection or the media index: like `upload_file`, plus protection against
    /// duplicate same-name files. If a create fails (maybe after Drive made the file), look by
    /// name and update that file instead of creating another. After a create, trash older
    /// same-name files (best effort).
    async fn upload_single(
        &self,
        name: &str,
        known: Option<&str>,
        folder_id: &str,
        src: &Path,
    ) -> Result<StoredFile> {
        if known.is_some() {
            return self.upload_file(name, known, folder_id, src).await;
        }
        match self.upload_file(name, None, folder_id, src).await {
            Ok(stored) => {
                self.trash_duplicates(folder_id, name, stored.id.as_ref())
                    .await;
                Ok(stored)
            }
            Err(first) => match self.find_child(folder_id, name).await {
                Ok(Some(id)) => self.upload_file(name, Some(&id), folder_id, src).await,
                _ => Err(first),
            },
        }
    }

    /// Trash same-name files other than `keep`. Best effort: failures are only logged, and the
    /// read side picks the newest anyway.
    async fn trash_duplicates(&self, folder_id: &str, name: &str, keep: Option<&FileId>) {
        let query = format!(
            "'{folder_id}' in parents and name='{}' and trashed=false",
            q_escape(name)
        );
        let Ok(files) = self.list(&query, "files(id)").await else {
            return;
        };
        let ids = files
            .iter()
            .filter_map(|f| f.get("id").and_then(|v| v.as_str()))
            .filter(|id| keep.is_none_or(|k| k.0 != *id));
        for id in ids {
            tracing::warn!("trashing duplicate Drive file {id} named {name}");
            let url = format!("{}/{}", self.files_base_url, id);
            let result = self
                .send(|| {
                    self.client
                        .patch(&url)
                        .headers(self.auth_header())
                        .json(&json!({ "trashed": true }))
                })
                .await;
            if let Err(e) = result {
                tracing::warn!("could not trash duplicate {id}: {e}");
            }
        }
    }

    async fn upload_multipart(
        &self,
        file_id: Option<&str>,
        metadata: &Value,
        data: Bytes,
    ) -> Result<Value> {
        let boundary = format!("ankicloud{:016x}", rand::random::<u64>());
        let mut body = Vec::with_capacity(data.len() + 512);
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Type: application/json; charset=UTF-8\r\n\r\n{metadata}\r\n\
                 --{boundary}\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&data);
        body.extend_from_slice(format!("\r\n--{boundary}--").as_bytes());
        let body = Bytes::from(body);
        let content_type = format!("multipart/related; boundary={boundary}");

        let url = match file_id {
            Some(id) => format!("{}/{}", self.upload_base_url, id),
            None => self.upload_base_url.clone(),
        };
        let response = self
            .send(|| {
                let request = if file_id.is_some() {
                    self.client.patch(&url)
                } else {
                    self.client.post(&url)
                };
                request
                    .headers(self.auth_header())
                    .query(&[("uploadType", "multipart"), ("fields", UPLOAD_FIELDS)])
                    .header(CONTENT_TYPE, content_type.as_str())
                    .body(body.clone())
            })
            .await?;
        let response = Self::check(response, "multipart upload").await?;
        Ok(response.json().await.unwrap_or(Value::Null))
    }

    async fn upload_resumable(
        &self,
        file_id: Option<&str>,
        metadata: &Value,
        data: Bytes,
    ) -> Result<Value> {
        let total = data.len();
        let url = match file_id {
            Some(id) => format!("{}/{}", self.upload_base_url, id),
            None => self.upload_base_url.clone(),
        };

        // Initiate the session.
        let session = self
            .send(|| {
                let request = if file_id.is_some() {
                    self.client.patch(&url)
                } else {
                    self.client.post(&url)
                };
                request
                    .headers(self.auth_header())
                    .header("X-Upload-Content-Type", "application/octet-stream")
                    .header("X-Upload-Content-Length", total.to_string())
                    .query(&[("uploadType", "resumable"), ("fields", UPLOAD_FIELDS)])
                    .json(metadata)
            })
            .await?;
        let session = Self::check(session, "upload initiation").await?;
        let session_uri = session
            .headers()
            .get("location")
            .and_then(|h| h.to_str().ok())
            .map(str::to_string)
            .ok_or_else(|| anyhow!("no session URI returned"))?;

        // Send the data in chunks.
        for start in (0..total).step_by(CHUNK_SIZE) {
            let end = (start + CHUNK_SIZE).min(total);
            let chunk = data.slice(start..end);
            let range = format!("bytes {}-{}/{}", start, end - 1, total);
            let response = self
                .send(|| {
                    self.client
                        .put(session_uri.as_str())
                        .header("Content-Range", range.as_str())
                        .header(CONTENT_TYPE, "application/octet-stream")
                        .body(chunk.clone())
                })
                .await?;
            match response.status().as_u16() {
                200 | 201 => return Ok(response.json().await.unwrap_or(Value::Null)),
                308 => continue,
                code => {
                    let body = response.text().await.unwrap_or_default();
                    return Err(anyhow!("upload failed: HTTP {code}: {body}"));
                }
            }
        }
        Err(anyhow!("upload ended without a completion response"))
    }

    /// Download a SQLite database (the collection or the media index) over `dest`.
    ///
    /// SQLite pairs a database with its `-wal`/`-shm`/`-journal` files, and a WAL written for an
    /// older copy of the database is replayed on top of a newer one without any check, which
    /// corrupts it ("database disk image is malformed").
    ///
    /// Drive is the source of truth and every reopen re-fetches, so leftovers from an earlier
    /// or killed process hold nothing worth keeping. They are removed first, so a crash never leaves
    /// a new database next to an old WAL.
    ///
    /// `clean_sidecars` is false when a live database may sit at `dest`.
    async fn download_database(
        &self,
        file_id: &str,
        dest: &Path,
        clean_sidecars: bool,
    ) -> Result<()> {
        if clean_sidecars {
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = dest.as_os_str().to_owned();
                sidecar.push(suffix);
                match fs::remove_file(PathBuf::from(sidecar)).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        self.download_file(file_id, dest).await
    }

    async fn fetch_async(&self, user: &str, dest: &Path) -> Result<()> {
        let folder_id = self.root_folder_id(user).await?;
        match self.find_collection_file(&folder_id).await? {
            Some(file_id) => self.download_database(&file_id, dest, true).await?,
            // Storage is the source of truth: a local copy must not resurrect a collection
            // that is not there (and would be uploaded again on the next commit).
            None => self.remove_local_database(dest).await?,
        }
        Ok(())
    }

    /// Delete a local database and its WAL/SHM/journal sidecars.
    async fn remove_local_database(&self, dest: &Path) -> Result<()> {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut stale = dest.as_os_str().to_owned();
            stale.push(suffix);
            match fs::remove_file(PathBuf::from(stale)).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    async fn commit_async(&self, user: &str, src: &Path) -> Result<()> {
        let folder_id = self.root_folder_id(user).await?;
        let file_id = self.find_collection_file(&folder_id).await?;
        self.upload_file(COLLECTION_FILE_NAME, file_id.as_deref(), &folder_id, src)
            .await
            .map(|_| ())
    }

    async fn media_index_fetch_async(&self, user: &str, dest: &Path) -> Result<bool> {
        let folder_id = self.root_folder_id(user).await?;
        match self.find_child(&folder_id, MEDIA_INDEX_FILE_NAME).await? {
            Some(file_id) => {
                // The index is only fetched when there is no local copy; never touch a live one.
                let absent = !dest.exists();
                self.download_database(&file_id, dest, absent).await?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn media_index_commit_async(&self, user: &str, src: &Path) -> Result<()> {
        let folder_id = self.root_folder_id(user).await?;
        let file_id = self.find_child(&folder_id, MEDIA_INDEX_FILE_NAME).await?;
        self.upload_file(MEDIA_INDEX_FILE_NAME, file_id.as_deref(), &folder_id, src)
            .await
            .map(|_| ())
    }

    /// Fetch a database by recorded id or name. Returns what was fetched, `None` if storage has
    /// none. The token is the one read *before* the download: if the file changed during it,
    /// the recorded token is older than the bytes and the next ENTER refetches.
    async fn fetch_db_versioned(
        &self,
        user: &str,
        name: &str,
        dest: &Path,
        known: Option<&FileId>,
        clean_sidecars: bool,
    ) -> Result<Option<StoredFile>> {
        let Some(folder_id) = self.find_root_folder_id(user).await? else {
            return Ok(None);
        };
        let Some((id, before)) = self.resolve(&folder_id, name, known).await? else {
            return Ok(None);
        };
        self.download_database(&id, dest, clean_sidecars).await?;
        let after = self.file_meta(&id).await?;
        if after.as_ref() != Some(&before) {
            tracing::warn!(
                "{name} changed in Drive during the download; the next request refetches"
            );
        }
        Ok(Some(StoredFile {
            id: Some(FileId(id)),
            token: Some(before),
        }))
    }

    async fn fetch_versioned_async(
        &self,
        user: &str,
        dest: &Path,
        known: Option<&FileId>,
    ) -> Result<Option<StoredFile>> {
        let fetched = self
            .fetch_db_versioned(user, COLLECTION_FILE_NAME, dest, known, true)
            .await?;
        if fetched.is_none() {
            // Storage is the source of truth: a local copy must not resurrect a collection
            // that is not there (and would be uploaded again on the next commit).
            self.remove_local_database(dest).await?;
        }
        Ok(fetched)
    }

    async fn commit_versioned_async(
        &self,
        user: &str,
        src: &Path,
        name: &str,
        known: Option<&FileId>,
    ) -> Result<StoredFile> {
        let folder_id = self.root_folder_id(user).await?;
        let id = match known {
            Some(id) if self.file_meta(&id.0).await?.is_some() => Some(id.0.clone()),
            _ => self.find_child(&folder_id, name).await?,
        };
        self.upload_single(name, id.as_deref(), &folder_id, src)
            .await
    }

    async fn media_put_many_async(&self, user: &str, files: &[(String, PathBuf)]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let folder_id = self.media_folder_id(user).await?;
        let names: Vec<String> = files.iter().map(|(n, _)| n.clone()).collect();
        let existing = self.lookup_ids(&folder_id, &names).await?;

        let results: Vec<Result<()>> = stream::iter(files.iter())
            .map(|(name, path)| {
                let id = existing.get(name).map(String::as_str);
                let folder_id = &folder_id;
                async move {
                    self.upload_file(name, id, folder_id, path)
                        .await
                        .map(|_| ())
                }
            })
            .buffer_unordered(MEDIA_CONCURRENCY)
            .collect()
            .await;
        results.into_iter().collect()
    }

    async fn media_get_many_async(
        &self,
        user: &str,
        names: &[String],
        dest_dir: &Path,
    ) -> Result<Vec<String>> {
        if names.is_empty() {
            return Ok(vec![]);
        }
        let folder_id = self.media_folder_id(user).await?;
        let ids = self.lookup_ids(&folder_id, names).await?;
        let missing: Vec<String> = names
            .iter()
            .filter(|n| !ids.contains_key(*n))
            .cloned()
            .collect();

        let results: Vec<Result<()>> =
            stream::iter(names.iter().filter_map(|n| ids.get(n).map(|id| (n, id))))
                .map(|(name, id)| async move {
                    let dest = dest_dir.join(name);
                    self.download_file(id, &dest).await
                })
                .buffer_unordered(MEDIA_CONCURRENCY)
                .collect()
                .await;
        results.into_iter().collect::<Result<Vec<()>>>()?;
        Ok(missing)
    }

    async fn media_delete_many_async(&self, user: &str, names: &[String]) -> Result<()> {
        if names.is_empty() {
            return Ok(());
        }
        let folder_id = self.media_folder_id(user).await?;
        let ids = self.lookup_ids(&folder_id, names).await?;

        let results: Vec<Result<()>> = stream::iter(ids.values())
            .map(|id| async move {
                let url = format!("{}/{}", self.files_base_url, id);
                let response = self
                    .send(|| {
                        self.client
                            .patch(&url)
                            .headers(self.auth_header())
                            .json(&json!({ "trashed": true }))
                    })
                    .await?;
                if response.status().as_u16() == 404 {
                    return Ok(());
                }
                Self::check(response, "trash").await?;
                Ok(())
            })
            .buffer_unordered(MEDIA_CONCURRENCY)
            .collect()
            .await;
        results.into_iter().collect()
    }

    /// Run a media operation; on failure drop the cached folder ids so the next call
    /// re-resolves them (the user may have moved or deleted a folder in Drive).
    fn run<T>(&self, user: &str, fut: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let result =
            tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(fut));
        if result.is_err() {
            self.forget_folders(user);
        }
        result
    }
}

impl StorageBackend for GoogleDriveBackend {
    fn fetch(&self, user: &str, dest: &Path) -> Result<()> {
        self.run(user, self.fetch_async(user, dest))
    }

    fn commit(&self, user: &str, src: &Path) -> Result<()> {
        self.run(user, self.commit_async(user, src))
    }

    fn supports_versions(&self) -> bool {
        true
    }

    fn collection_version(&self, user: &str) -> Result<Option<VersionToken>> {
        self.run(user, self.collection_version_async(user))
    }

    fn media_index_version(&self, user: &str) -> Result<Option<VersionToken>> {
        self.run(user, self.media_index_version_async(user))
    }

    fn fetch_versioned(
        &self,
        user: &str,
        dest: &Path,
        known: Option<&FileId>,
    ) -> Result<Option<StoredFile>> {
        self.run(user, self.fetch_versioned_async(user, dest, known))
    }

    fn commit_versioned(
        &self,
        user: &str,
        src: &Path,
        known: Option<&FileId>,
    ) -> Result<StoredFile> {
        self.run(
            user,
            self.commit_versioned_async(user, src, COLLECTION_FILE_NAME, known),
        )
    }

    fn media_index_fetch_versioned(
        &self,
        user: &str,
        dest: &Path,
        known: Option<&FileId>,
    ) -> Result<Option<StoredFile>> {
        // The index is only fetched when there is no live copy; never touch one.
        let clean = !dest.exists();
        self.run(
            user,
            self.fetch_db_versioned(user, MEDIA_INDEX_FILE_NAME, dest, known, clean),
        )
    }

    fn media_index_commit_versioned(
        &self,
        user: &str,
        src: &Path,
        known: Option<&FileId>,
    ) -> Result<StoredFile> {
        self.run(
            user,
            self.commit_versioned_async(user, src, MEDIA_INDEX_FILE_NAME, known),
        )
    }

    fn supports_media(&self) -> bool {
        true
    }

    fn media_index_fetch(&self, user: &str, dest: &Path) -> Result<bool> {
        self.run(user, self.media_index_fetch_async(user, dest))
    }

    fn media_index_commit(&self, user: &str, src: &Path) -> Result<()> {
        self.run(user, self.media_index_commit_async(user, src))
    }

    fn media_put_many(&self, user: &str, files: &[(String, PathBuf)]) -> Result<()> {
        self.run(user, self.media_put_many_async(user, files))
    }

    fn media_get_many(&self, user: &str, names: &[String], dest_dir: &Path) -> Result<Vec<String>> {
        self.run(user, self.media_get_many_async(user, names, dest_dir))
    }

    fn media_delete_many(&self, user: &str, names: &[String]) -> Result<()> {
        self.run(user, self.media_delete_many_async(user, names))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn backend(server: &MockServer) -> GoogleDriveBackend {
        GoogleDriveBackend::with_base_urls(
            "test-token",
            "/AnkiCloudSync",
            format!("{}/drive/v3/files", server.uri()),
            format!("{}/upload/drive/v3/files", server.uri()),
        )
    }

    #[tokio::test]
    async fn test_get_or_create_anki_folder_exists() {
        let mock_server = MockServer::start().await;
        let folder_response = json!({
            "files": [{
                "id": "folder-123",
                "name": "AnkiCloudSync"
            }]
        });

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(folder_response))
            .mount(&mock_server)
            .await;

        let folder_id = backend(&mock_server)
            .get_or_create_anki_folder()
            .await
            .unwrap();
        assert_eq!(folder_id, "folder-123");
    }

    #[tokio::test]
    async fn test_find_collection_file_exists() {
        let mock_server = MockServer::start().await;
        let file_response = json!({
            "files": [{
                "id": "file-456",
                "name": COLLECTION_FILE_NAME
            }]
        });

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(file_response))
            .mount(&mock_server)
            .await;

        let file_id = backend(&mock_server)
            .find_collection_file("folder-123")
            .await
            .unwrap();
        assert_eq!(file_id, Some("file-456".to_string()));
    }

    #[tokio::test]
    async fn test_version_is_the_md5_checksum() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("fields", "files(id,md5Checksum)"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{ "id": "f1", "md5Checksum": "abc123", "modifiedTime": "2026-11-29T10:00:00Z", "size": "10" }]
            })))
            .mount(&server)
            .await;
        let version = backend(&server)
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        assert_eq!(version, Some(VersionToken("md5:abc123".into())));
    }

    #[tokio::test]
    async fn test_missing_md5_gives_an_unknown_token_that_never_matches() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{ "id": "f1" }]
            })))
            .mount(&server)
            .await;
        let b = backend(&server);
        let one = b
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        let two = b
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        assert!(one.is_some() && two.is_some());
        assert_ne!(one, two, "an unknown token must force a refetch every time");
    }

    #[tokio::test]
    async fn test_duplicates_use_the_newest_first_entry() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(query_param("orderBy", "modifiedTime desc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{ "id": "new", "md5Checksum": "n" }, { "id": "old", "md5Checksum": "o" }]
            })))
            .mount(&server)
            .await;
        let b = backend(&server);
        let v = b
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        assert_eq!(v, Some(VersionToken("md5:n".into())));
        let id = b
            .find_child("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        assert_eq!(id.as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn test_version_lookup_with_no_folder_creates_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .mount(&server)
            .await;
        // any POST (folder creation) would be unmatched and answer 404, failing the call
        let v = backend(&server)
            .collection_version_async("nobody-no-folder")
            .await
            .unwrap();
        assert_eq!(v, None);
        let posts = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 0);
    }

    #[tokio::test]
    async fn test_version_lookup_excludes_trashed_files_and_gives_none_when_empty() {
        let server = MockServer::start().await;
        // the query excludes trashed files, so Drive returns nothing for them
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .and(wiremock::matchers::query_param_contains(
                "q",
                "trashed=false",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .mount(&server)
            .await;
        let version = backend(&server)
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await
            .unwrap();
        assert_eq!(version, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_the_public_version_methods_work_and_are_advertised() {
        let server = MockServer::start().await;
        // folder lookup, then the file lookup: both are `files.list`; one body answers both
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{ "id": "x", "md5Checksum": "abc" }]
            })))
            .mount(&server)
            .await;
        let b = backend(&server);
        assert!(StorageBackend::supports_versions(&b));
        assert_eq!(
            StorageBackend::collection_version(&b, "u").unwrap(),
            Some(VersionToken("md5:abc".into()))
        );
        assert_eq!(
            StorageBackend::media_index_version(&b, "u").unwrap(),
            Some(VersionToken("md5:abc".into()))
        );
    }

    #[tokio::test]
    async fn test_a_failed_version_lookup_is_an_error_not_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        // `None` would mean "storage has no file" and delete the local copy
        let r = backend(&server)
            .find_child_version("folder-1", COLLECTION_FILE_NAME)
            .await;
        assert!(r.is_err());
        let r = backend(&server).collection_version_async("u").await;
        assert!(r.is_err());
    }

    #[tokio::test]
    async fn test_find_collection_file_not_found() {
        let mock_server = MockServer::start().await;
        let empty_response = json!({ "files": [] });

        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(empty_response))
            .mount(&mock_server)
            .await;

        let file_id = backend(&mock_server)
            .find_collection_file("folder-123")
            .await
            .unwrap();
        assert_eq!(file_id, None);
    }

    #[test]
    fn test_q_escape() {
        assert_eq!(q_escape("it's a\\b.png"), "it\\'s a\\\\b.png");
    }

    #[tokio::test]
    async fn test_small_file_uses_single_multipart_request() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "new"})))
            .expect(1)
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cat.jpg");
        std::fs::write(&src, b"jpeg-bytes").unwrap();

        backend(&mock_server)
            .upload_file("cat.jpg", None, "folder-1", &src)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_existing_file_is_replaced_with_patch() {
        let mock_server = MockServer::start().await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/file-9"))
            .and(query_param("uploadType", "multipart"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "file-9"})))
            .expect(1)
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("cat.jpg");
        std::fs::write(&src, b"v2").unwrap();

        backend(&mock_server)
            .upload_file("cat.jpg", Some("file-9"), "folder-1", &src)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_upload_reports_the_stored_id_and_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .and(query_param("fields", "id,md5Checksum"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "new", "md5Checksum": "abc"})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c");
        std::fs::write(&src, b"x").unwrap();
        let stored = backend(&server)
            .upload_file(COLLECTION_FILE_NAME, None, "folder-1", &src)
            .await
            .unwrap();
        assert_eq!(stored.id, Some(FileId("new".into())));
        assert_eq!(stored.token, Some(VersionToken("md5:abc".into())));
    }

    #[tokio::test]
    async fn test_upload_without_md5_in_the_response_has_no_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "new"})))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c");
        std::fs::write(&src, b"x").unwrap();
        let stored = backend(&server)
            .upload_file(COLLECTION_FILE_NAME, None, "folder-1", &src)
            .await
            .unwrap();
        assert_eq!(
            stored.token, None,
            "unknown token: the next ENTER refetches"
        );
    }

    #[tokio::test]
    async fn test_a_failed_create_updates_the_file_that_may_exist_instead_of_creating_another() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(ResponseTemplate::new(400))
            .expect(1)
            .mount(&server)
            .await;
        // the file exists after all (the create went through before the connection broke)
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"files": [{"id": "made"}]})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/upload/drive/v3/files/made"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "made", "md5Checksum": "m"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c");
        std::fs::write(&src, b"x").unwrap();
        let stored = backend(&server)
            .upload_single(COLLECTION_FILE_NAME, None, "folder-1", &src)
            .await
            .unwrap();
        assert_eq!(stored.id, Some(FileId("made".into())));
    }

    #[tokio::test]
    async fn test_after_a_create_older_same_name_files_are_trashed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/upload/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"id": "new", "md5Checksum": "n"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    json!({"files": [{"id": "new"}, {"id": "dup1"}, {"id": "dup2"}]}),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(wiremock::matchers::body_json(json!({"trashed": true})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("c");
        std::fs::write(&src, b"x").unwrap();
        backend(&server)
            .upload_single(COLLECTION_FILE_NAME, None, "folder-1", &src)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_fetch_by_recorded_id_returns_the_token_read_before_the_download() {
        let server = MockServer::start().await;
        // first read: md5 "before"; second read (after the download): md5 "after"
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .and(query_param("fields", "id,md5Checksum,trashed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "f1", "md5Checksum": "before"})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .and(query_param("fields", "id,md5Checksum,trashed"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "f1", "md5Checksum": "after"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"db".to_vec()))
            .mount(&server)
            .await;
        // the root folder exists
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"files": [{"id": "root"}]})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("collection.anki2");
        let got = backend(&server)
            .fetch_versioned_async("by-id-user", &dest, Some(&FileId("f1".into())))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got.id, Some(FileId("f1".into())));
        assert_eq!(got.token, Some(VersionToken("md5:before".into())));
        assert_eq!(std::fs::read(&dest).unwrap(), b"db");
    }

    #[tokio::test]
    async fn test_a_recorded_id_that_is_gone_falls_back_to_the_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/gone"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"files": [{"id": "other", "md5Checksum": "o"}]})),
            )
            .mount(&server)
            .await;
        let got = backend(&server)
            .resolve(
                "folder-1",
                COLLECTION_FILE_NAME,
                Some(&FileId("gone".into())),
            )
            .await
            .unwrap();
        assert_eq!(
            got,
            Some(("other".to_string(), VersionToken("md5:o".into())))
        );
    }

    #[tokio::test]
    async fn test_a_trashed_recorded_id_counts_as_missing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/t1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "t1", "md5Checksum": "x", "trashed": true})),
            )
            .mount(&server)
            .await;
        assert_eq!(backend(&server).file_meta("t1").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_media_get_many_reports_missing_and_downloads_found() {
        let mock_server = MockServer::start().await;
        // Folder lookups (root + media folder) and the name lookup all hit the list endpoint.
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{"id": "f1", "name": "a.png"}]
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"PNGDATA".to_vec()))
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let names = vec!["a.png".to_string(), "b.png".to_string()];
        let missing = backend(&mock_server)
            .media_get_many_async("test-user-get", &names, dir.path())
            .await
            .unwrap();

        assert_eq!(missing, vec!["b.png".to_string()]);
        assert_eq!(std::fs::read(dir.path().join("a.png")).unwrap(), b"PNGDATA");
        assert!(!dir.path().join("a.png.part").exists());
    }

    #[tokio::test]
    async fn test_fetch_removes_stale_wal_and_shm_before_replacing_database() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{"id": "f1", "name": COLLECTION_FILE_NAME}]
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files/f1"))
            .and(query_param("alt", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(b"NEWDB".to_vec()))
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("collection.anki2");
        std::fs::write(&dest, b"OLDDB").unwrap();
        for suffix in ["-wal", "-shm", "-journal"] {
            std::fs::write(
                dir.path().join(format!("collection.anki2{suffix}")),
                b"stale",
            )
            .unwrap();
        }

        backend(&mock_server)
            .fetch_async("test-user-wal", &dest)
            .await
            .unwrap();

        assert_eq!(std::fs::read(&dest).unwrap(), b"NEWDB");
        for suffix in ["-wal", "-shm", "-journal"] {
            assert!(!dir
                .path()
                .join(format!("collection.anki2{suffix}"))
                .exists());
        }
    }

    #[tokio::test]
    async fn test_fetch_without_remote_collection_removes_local_files() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "files": [] })))
            .mount(&mock_server)
            .await;
        // An empty Drive makes the backend create the sync folder first.
        Mock::given(method("POST"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "new-folder"})))
            .mount(&mock_server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("collection.anki2");
        for suffix in ["", "-wal", "-shm"] {
            std::fs::write(
                dir.path().join(format!("collection.anki2{suffix}")),
                b"stale",
            )
            .unwrap();
        }

        // Drive is the source of truth: a stale local collection must not resurrect.
        backend(&mock_server)
            .fetch_async("test-user-empty", &dest)
            .await
            .unwrap();

        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn test_media_delete_many_trashes_found_files() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/drive/v3/files"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "files": [{"id": "f1", "name": "a.png"}]
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("PATCH"))
            .and(path("/drive/v3/files/f1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "f1"})))
            .expect(1)
            .mount(&mock_server)
            .await;

        backend(&mock_server)
            .media_delete_many_async(
                "test-user-del",
                &["a.png".to_string(), "zzz.png".to_string()],
            )
            .await
            .unwrap();
    }
}
