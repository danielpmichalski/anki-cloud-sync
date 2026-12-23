use std::path::{Path, PathBuf};

use anyhow::Result;

pub mod storage_cache;

pub use storage_cache::FileId;
pub use storage_cache::StoredFile;
pub use storage_cache::VersionToken;

pub trait StorageBackend: Send + Sync {
    /// Download the user's collection to `dest` before sync begins.
    fn fetch(&self, user: &str, dest: &Path) -> Result<()>;

    /// Upload the user's collection from `src` after sync completes.
    fn commit(&self, user: &str, src: &Path) -> Result<()>;

    // ---- Versions (optional) ------------------------------------------------------------
    //
    // Backends that return `true` from `supports_versions` let the server validate its local
    // working copy against storage (ADR-0015). A backend without versions is never validated
    // against storage: the cache trusts its local copy (legacy behaviour), which is correct for
    // local disk, where working copy and storage are the same files. Callers MUST check
    // `supports_versions()` before calling the two lookups below. Both are read-only metadata
    // lookups.

    /// Whether `collection_version` and `media_index_version` are implemented.
    fn supports_versions(&self) -> bool {
        false
    }

    /// Version token of the stored collection, or `None` if storage has no collection.
    /// The default errors: `None` would mean "storage has no file", which the cache acts on
    /// (deletes the local copy), so an unversioned backend must never answer it.
    fn collection_version(&self, _user: &str) -> Result<Option<VersionToken>> {
        Err(anyhow::anyhow!("this backend does not support versions"))
    }

    /// Version token of the stored media index, or `None` if storage has none.
    /// The default errors, for the same reason as `collection_version`.
    fn media_index_version(&self, _user: &str) -> Result<Option<VersionToken>> {
        Err(anyhow::anyhow!("this backend does not support versions"))
    }

    // ---- Versioned transfers (optional) ---------------------------------------------------
    //
    // Same as `fetch`/`commit`/`media_index_fetch`/`media_index_commit`, but they report what
    // storage holds afterwards, so the cache records a token that belongs to the bytes that
    // actually moved (ADR-0015). `known` is the `FileId` recorded last time: backends use it
    // to address the file directly instead of searching by name. The defaults call the plain
    // methods and report an unknown token, which makes the next ENTER refetch (safe).

    /// `fetch`, returning what was fetched, or `None` if storage has no collection.
    fn fetch_versioned(
        &self,
        user: &str,
        dest: &Path,
        _known: Option<&FileId>,
    ) -> Result<Option<StoredFile>> {
        self.fetch(user, dest)?;
        Ok(Some(StoredFile::unknown()))
    }

    /// `commit`, returning the stored file and the token of the bytes just uploaded.
    fn commit_versioned(
        &self,
        user: &str,
        src: &Path,
        _known: Option<&FileId>,
    ) -> Result<StoredFile> {
        self.commit(user, src)?;
        Ok(StoredFile::unknown())
    }

    /// `media_index_fetch`, returning what was fetched, or `None` if storage has no index.
    fn media_index_fetch_versioned(
        &self,
        user: &str,
        dest: &Path,
        _known: Option<&FileId>,
    ) -> Result<Option<StoredFile>> {
        Ok(self
            .media_index_fetch(user, dest)?
            .then(StoredFile::unknown))
    }

    /// `media_index_commit`, returning the stored file and the token of the bytes uploaded.
    fn media_index_commit_versioned(
        &self,
        user: &str,
        src: &Path,
        _known: Option<&FileId>,
    ) -> Result<StoredFile> {
        self.media_index_commit(user, src)?;
        Ok(StoredFile::unknown())
    }

    // ---- Media (optional) ---------------------------------------------------------------
    //
    // Backends that return `true` from `supports_media` keep the user's media files and
    // media index (`media.db`) in cloud storage. Every other backend leaves media on the
    // sync server's local disk, which is the upstream behaviour. The defaults below make
    // adding media support non-breaking for existing implementations.

    /// Whether this backend stores media files in cloud storage.
    fn supports_media(&self) -> bool {
        false
    }

    /// Download the media index to `dest`. Returns `false` if none exists in storage yet.
    fn media_index_fetch(&self, _user: &str, _dest: &Path) -> Result<bool> {
        Ok(false)
    }

    /// Upload the media index from `src`.
    fn media_index_commit(&self, _user: &str, _src: &Path) -> Result<()> {
        Ok(())
    }

    /// Upload media files, given as `(media filename, local path)` pairs. An existing file
    /// with the same name is replaced.
    fn media_put_many(&self, _user: &str, _files: &[(String, PathBuf)]) -> Result<()> {
        Ok(())
    }

    /// Download media files into `dest_dir`, one file per name. Returns the names that do
    /// not exist in storage.
    fn media_get_many(
        &self,
        _user: &str,
        names: &[String],
        _dest_dir: &Path,
    ) -> Result<Vec<String>> {
        Ok(names.to_vec())
    }

    /// Delete media files by name. Names that do not exist are ignored.
    fn media_delete_many(&self, _user: &str, _names: &[String]) -> Result<()> {
        Ok(())
    }
}

/// Resolves a ready-to-use [`StorageBackend`] for a given username.
/// Implementations handle provider lookup, token exchange, and factory selection.
pub trait BackendResolver: Send + Sync {
    fn resolve_for_user(&self, username: &str) -> Result<Box<dyn StorageBackend>>;
}

/// Authenticates sync users and maps session keys to identities.
/// Implementations handle both credential verification and hkey persistence.
pub trait AuthProvider: Send + Sync {
    /// Validate credentials. Returns `(hkey, email)` on success.
    fn authenticate(&self, username: &str, password: &str) -> Result<(String, String)>;

    /// Reverse-lookup: `hkey` → `email`. Called once per authenticated request.
    fn lookup_by_hkey(&self, hkey: &str) -> Result<String>;
}
