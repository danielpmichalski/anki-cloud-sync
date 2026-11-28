// Copyright: Ankitects Pty Ltd and contributors
// License: GNU AGPL, version 3 or later; http://www.gnu.org/licenses/agpl.html

mod handlers;
mod logging;
mod media_bridge;
mod media_manager;
mod media_sidecar;
mod routes;
mod user;

use std::collections::HashMap;
use std::future::Future;
use std::future::IntoFuture;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::TryLockError;
use std::time::Duration;
use std::time::Instant;

use anki_io::create_dir_all;
use axum::extract::DefaultBodyLimit;
use axum::routing::get;
use axum::Router;
use axum_client_ip::ClientIpSource;
use snafu::ResultExt;
use snafu::Whatever;
use sync_platform_api::AuthProvider;
use sync_platform_api::BackendResolver;
use tokio::net::TcpListener;
use tracing::Span;

use crate::error;
use crate::media::files::sha1_of_data;
use crate::sync::error::HttpResult;
use crate::sync::error::OrHttpErr;
use crate::sync::http_server::logging::with_logging_layer;
use crate::sync::http_server::media_manager::ServerMediaManager;
use crate::sync::http_server::routes::collection_sync_router;
use crate::sync::http_server::routes::health_check_handler;
use crate::sync::http_server::routes::media_sync_router;
use crate::sync::http_server::user::User;
use crate::sync::login::HostKeyRequest;
use crate::sync::login::HostKeyResponse;
use crate::sync::request::SyncRequest;
use crate::sync::request::MAXIMUM_SYNC_PAYLOAD_BYTES;
use crate::sync::response::SyncResponse;

pub use crate::sync::http_server::media_sidecar::SidecarMediaEntry;
pub use crate::sync::http_server::media_sidecar::SidecarStoredMedia;

/// One user's state behind its own lock. `None` until first use; the first
/// request to take the lock builds the `User` (which may call storage).
type UserSlot = Arc<Mutex<Option<User>>>;

/// How long a request waits for another request of the same user before giving
/// up with 503 (Anki clients retry). Kept under the client's 30 s stall timeout.
const USER_LOCK_TIMEOUT: Duration = Duration::from_secs(25);
const USER_LOCK_POLL: Duration = Duration::from_millis(10);

pub struct SimpleServer {
    /// email->slot. The map lock is held only to look up or insert a slot,
    /// never across storage I/O (anki-cloud-sync#43).
    users: Mutex<HashMap<String, UserSlot>>,
    base_folder: PathBuf,
    auth: Arc<dyn AuthProvider>,
    backend_resolver: Arc<dyn BackendResolver>,
}

#[derive(serde::Deserialize, Debug)]
pub struct SyncServerConfig {
    #[serde(default = "default_host")]
    pub host: IpAddr,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default = "default_base", rename = "base")]
    pub base_folder: PathBuf,
    #[serde(default = "default_ip_header")]
    pub ip_header: ClientIpSource,
    #[serde(default = "default_internal_port")]
    pub internal_port: u16,
    #[serde(default = "default_internal_host")]
    pub internal_host: IpAddr,
    #[serde(default)]
    pub internal_token: Option<String>,
}

fn default_internal_port() -> u16 {
    8081
}

fn default_internal_host() -> IpAddr {
    "127.0.0.1".parse().unwrap()
}

fn default_host() -> IpAddr {
    "0.0.0.0".parse().unwrap()
}

fn default_port() -> u16 {
    8080
}

fn default_base() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| panic!("Unable to determine home folder; please set SYNC_BASE"))
        .join(".syncserver")
}

pub fn default_ip_header() -> ClientIpSource {
    ClientIpSource::ConnectInfo
}

/// Derives a session key from a user+password string (SHA-1 hex).
pub fn derive_hkey(user_and_pass: &str) -> String {
    hex::encode(sha1_of_data(user_and_pass.as_bytes()))
}

/// Build the in-memory `User` for `email`. May call storage (media index fetch).
fn build_user(
    email: &str,
    base_folder: &Path,
    backend_resolver: Arc<dyn BackendResolver>,
) -> HttpResult<User> {
    let folder = base_folder.join(email);
    create_dir_all(&folder).or_internal_err("create user folder")?;
    media_bridge::fetch_media_index_if_missing(&backend_resolver, email, &folder)?;
    let media = ServerMediaManager::new(&folder).or_internal_err("open media")?;
    Ok(User {
        name: email.to_string(),
        col: None,
        sync_state: None,
        media,
        folder,
        backend_resolver,
    })
}

/// Opaque handle exposing collection operations to sidecar (internal API) code.
/// Prevents external crates from holding `&mut User` directly.
pub struct SidecarUserHandle<'a> {
    user: &'a mut User,
}

impl<'a> SidecarUserHandle<'a> {
    pub fn with_col<F, T>(&mut self, op: F) -> HttpResult<T>
    where
        F: FnOnce(&mut crate::collection::Collection) -> HttpResult<T>,
    {
        self.user.with_col(op)
    }

    pub fn with_col_and_commit<F, R>(&mut self, op: F) -> HttpResult<R>
    where
        F: FnOnce(&mut crate::collection::Collection) -> HttpResult<R>,
    {
        self.user.with_col_and_commit(op)
    }

    /// Add a media file (Anki's name rules and dedupe) and push it to storage.
    pub fn add_media(&mut self, name: &str, data: Vec<u8>) -> HttpResult<SidecarStoredMedia> {
        self.user.sidecar_add_media(name, data)
    }

    pub fn list_media(&self) -> HttpResult<Vec<SidecarMediaEntry>> {
        self.user.sidecar_list_media()
    }

    pub fn get_media(&mut self, name: &str) -> HttpResult<Option<Vec<u8>>> {
        self.user.sidecar_get_media(name)
    }

    pub fn delete_media(&mut self, name: &str) -> HttpResult<bool> {
        self.user.sidecar_delete_media(name)
    }
}

impl SimpleServer {
    /// Run `op` for the user identified by `req.sync_key`.
    ///
    /// `op` (and the auth lookup) run on tokio's blocking pool, never on an async
    /// worker: while holding the state lock, `op` may block on storage I/O (see
    /// `StorageBackend`), which needs the runtime workers free to drive the I/O
    /// reactor and timers. Blocking a worker here deadlocks the whole server
    /// (anki-cloud-sync#29).
    pub(in crate::sync) async fn with_authenticated_user<F, I, O>(
        self: &Arc<Self>,
        req: SyncRequest<I>,
        op: F,
    ) -> HttpResult<O>
    where
        F: FnOnce(&mut User, SyncRequest<I>) -> HttpResult<O> + Send + 'static,
        I: Send + 'static,
        O: Send + 'static,
    {
        let server = Arc::clone(self);
        let span = Span::current();
        tokio::task::spawn_blocking(move || {
            let _entered = span.enter();
            server.with_authenticated_user_blocking(req, op)
        })
        .await
        .or_internal_err("sync worker task failed")?
    }

    fn with_authenticated_user_blocking<F, I, O>(
        &self,
        req: SyncRequest<I>,
        op: F,
    ) -> HttpResult<O>
    where
        F: FnOnce(&mut User, SyncRequest<I>) -> HttpResult<O>,
    {
        let email = self.auth.lookup_by_hkey(&req.sync_key).or_forbidden("invalid hkey")?;

        self.with_user_locked(&email, |user| {
            Span::current().record("uid", &user.name);
            Span::current().record("client", &req.client_version);
            Span::current().record("session", &req.session_key);
            op(user, req)
        })
    }

    /// Run `op` with exclusive access to `email`'s user. Other users are not
    /// affected; requests for the same user are serialized, waiting up to
    /// `USER_LOCK_TIMEOUT` before failing with 503.
    fn with_user_locked<R>(
        &self,
        email: &str,
        op: impl FnOnce(&mut User) -> HttpResult<R>,
    ) -> HttpResult<R> {
        let slot = {
            let mut users = self.users.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(users.entry(email.to_string()).or_default())
        };
        let mut guard = lock_with_timeout(&slot)?;
        if guard.is_none() {
            *guard = Some(build_user(
                email,
                &self.base_folder,
                Arc::clone(&self.backend_resolver),
            )?);
        }
        op(guard.as_mut().unwrap())
    }

    pub(in crate::sync) async fn get_host_key(
        self: &Arc<Self>,
        request: HostKeyRequest,
    ) -> HttpResult<SyncResponse<HostKeyResponse>> {
        let server = Arc::clone(self);
        tokio::task::spawn_blocking(move || server.get_host_key_blocking(request))
            .await
            .or_internal_err("sync worker task failed")?
    }

    fn get_host_key_blocking(
        &self,
        request: HostKeyRequest,
    ) -> HttpResult<SyncResponse<HostKeyResponse>> {
        let (hkey, email) = self
            .auth
            .authenticate(&request.username, &request.password)
            .or_forbidden("invalid user/pass")?;

        // Build the user now so storage problems show up at login.
        self.with_user_locked(&email, |_| Ok(()))?;
        SyncResponse::try_from_obj(HostKeyResponse { key: hkey })
    }

    /// Run `op` with a sidecar (internal API) user handle for `email`.
    /// Returns 409 if a sync is in progress for that user.
    /// Runs on the blocking pool for the same reason as `with_authenticated_user`.
    pub async fn with_sidecar_user<F, R>(self: &Arc<Self>, email: &str, op: F) -> HttpResult<R>
    where
        F: FnOnce(&mut SidecarUserHandle<'_>) -> HttpResult<R> + Send + 'static,
        R: Send + 'static,
    {
        let server = Arc::clone(self);
        let email = email.to_string();
        tokio::task::spawn_blocking(move || server.with_sidecar_user_blocking(&email, op))
            .await
            .or_internal_err("sync worker task failed")?
    }

    fn with_sidecar_user_blocking<F, R>(&self, email: &str, op: F) -> HttpResult<R>
    where
        F: FnOnce(&mut SidecarUserHandle<'_>) -> HttpResult<R>,
    {
        self.with_user_locked(email, |user| {
            if user.sync_state.is_some() {
                return None.or_conflict("sync in progress, try again later")?;
            }
            op(&mut SidecarUserHandle { user })
        })
    }

    pub fn base_folder(&self) -> &Path {
        &self.base_folder
    }

    pub fn is_running() -> bool {
        let config = envy::prefixed("SYNC_")
            .from_env::<SyncServerConfig>()
            .unwrap();
        std::net::TcpStream::connect(format!("{}:{}", config.host, config.port)).is_ok()
    }

    pub fn new(
        base_folder: &Path,
        auth: Arc<dyn AuthProvider>,
        backend_resolver: Arc<dyn BackendResolver>,
    ) -> error::Result<Self, Whatever> {
        Ok(SimpleServer {
            users: Default::default(),
            base_folder: base_folder.to_path_buf(),
            auth,
            backend_resolver,
        })
    }

    pub async fn make_server(
        config: SyncServerConfig,
        server: Arc<SimpleServer>,
    ) -> error::Result<(SocketAddr, ServerFuture), Whatever> {
        let address = &format!("{}:{}", config.host, config.port);
        let listener = TcpListener::bind(address)
            .await
            .with_whatever_context(|_| format!("couldn't bind to {address}"))?;
        let addr = listener.local_addr().unwrap();
        let router = with_logging_layer(
            Router::new()
                .nest("/sync", collection_sync_router())
                .nest("/msync", media_sync_router())
                .route("/health", get(health_check_handler))
                .with_state(server)
                .layer(DefaultBodyLimit::max(*MAXIMUM_SYNC_PAYLOAD_BYTES))
                .layer(config.ip_header.into_extension()),
        );
        let future = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .into_future();
        tracing::info!(%addr, "listening");
        Ok((addr, Box::pin(future)))
    }
}

fn lock_with_timeout(slot: &UserSlot) -> HttpResult<MutexGuard<'_, Option<User>>> {
    let deadline = Instant::now() + USER_LOCK_TIMEOUT;
    loop {
        match slot.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => {
                // A request panicked mid-operation: its collection/sync state can't be
                // trusted. Drop it so the next lock rebuilds the user from storage.
                let mut guard = poisoned.into_inner();
                *guard = None;
                slot.clear_poison();
                return Ok(guard);
            }
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return None.or_http_err(
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        "another request for this user is still running",
                    );
                }
                std::thread::sleep(USER_LOCK_POLL);
            }
        }
    }
}

pub type ServerFuture = Pin<Box<dyn Future<Output = error::Result<(), std::io::Error>> + Send>>;

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc::channel;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;
    use std::time::Instant;

    use sync_platform_api::AuthProvider;
    use sync_platform_api::BackendResolver;
    use sync_platform_api::StorageBackend;

    use super::SimpleServer;

    struct NoAuth;
    impl AuthProvider for NoAuth {
        fn authenticate(&self, _: &str, _: &str) -> anyhow::Result<(String, String)> {
            anyhow::bail!("unused")
        }
        fn lookup_by_hkey(&self, _: &str) -> anyhow::Result<String> {
            anyhow::bail!("unused")
        }
    }

    struct NoopBackend;
    impl StorageBackend for NoopBackend {
        fn fetch(&self, _: &str, _: &std::path::Path) -> anyhow::Result<()> {
            Ok(())
        }
        fn commit(&self, _: &str, _: &std::path::Path) -> anyhow::Result<()> {
            Ok(())
        }
    }

    struct NoopResolver;
    impl BackendResolver for NoopResolver {
        fn resolve_for_user(&self, _: &str) -> anyhow::Result<Box<dyn StorageBackend>> {
            Ok(Box::new(NoopBackend))
        }
    }

    fn server(dir: &std::path::Path) -> Arc<SimpleServer> {
        Arc::new(SimpleServer::new(dir, Arc::new(NoAuth), Arc::new(NoopResolver)).unwrap())
    }

    #[test]
    fn a_blocked_request_for_one_user_does_not_delay_another_user() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(dir.path());
        let (entered_tx, entered_rx) = channel();
        let (release_tx, release_rx) = channel::<()>();

        let a = {
            let server = Arc::clone(&server);
            thread::spawn(move || {
                server
                    .with_user_locked("a@example.com", |_| {
                        entered_tx.send(()).unwrap();
                        // A "slow storage call": holds a's lock until released.
                        release_rx.recv().unwrap();
                        Ok(())
                    })
                    .unwrap();
            })
        };
        entered_rx.recv().unwrap();

        let start = Instant::now();
        server
            .with_user_locked("b@example.com", |u| {
                assert_eq!(u.name, "b@example.com");
                Ok(())
            })
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));

        release_tx.send(()).unwrap();
        a.join().unwrap();
    }

    #[test]
    fn requests_for_the_same_user_stay_serialized() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(dir.path());
        let inside = Arc::new(AtomicUsize::new(0));
        let max_inside = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (server, inside, max_inside) = (
                    Arc::clone(&server),
                    Arc::clone(&inside),
                    Arc::clone(&max_inside),
                );
                thread::spawn(move || {
                    server
                        .with_user_locked("a@example.com", |_| {
                            let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                            max_inside.fetch_max(now, Ordering::SeqCst);
                            thread::sleep(Duration::from_millis(20));
                            inside.fetch_sub(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_panicked_request_does_not_break_the_user_for_later_requests() {
        let dir = tempfile::tempdir().unwrap();
        let server = server(dir.path());
        let s = Arc::clone(&server);
        let _ = thread::spawn(move || {
            let _ = s.with_user_locked("a@example.com", |_| -> super::HttpResult<()> {
                panic!("boom")
            });
        })
        .join();
        server
            .with_user_locked("a@example.com", |u| {
                assert!(u.col.is_none() && u.sync_state.is_none());
                Ok(())
            })
            .unwrap();
    }
}
