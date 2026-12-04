//! Live Google Drive checks for the version-token assumptions of the storage cache (ADR-0015).
//!
//! MANUAL ONLY: every test is `#[ignore]`d, so `cargo test` never touches Drive. Run with
//!
//! ```text
//! DRIVE_LIVE_TOKEN=<oauth access token> \
//!   cargo test -p sync-storage-backends --test drive_live -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The token needs access to files this app creates (`drive.file` is enough). Everything happens
//! in a throw-away folder named `AnkiCloudLiveTest-<random>`; the test trashes it afterwards on a
//! best-effort basis. Drive is a real external service: run it against a test account.
//!
//! To get a token, you can use Google Developers OAuth 2.0 Playground: https://developers.google.com/oauthplayground
//! Step 1: Select & authorize API
//! - "Drive API v3" > https://www.googleapi.com/auth/drive.file
//! Step 2: Exchange authorization code for tokens
//! - Click on "Exchange authorization code for tokens"
//! - Copy the "Access token" and use it in DRIVE_LIVE_TOKEN
//!
//! What it answers:
//! 1. Is `md5Checksum` present straight after an upload, or does the token fall back to `mt:`?
//! 2. Is the token stable while nothing changes (no drift between reads)?
//! 3. Does the token change when, and only when, the content changes?
//! 4. Does a token read right after a write reflect that write (read-after-write)?

use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use sync_platform_api::{StorageBackend, VersionToken};
use sync_storage_backends::GoogleDriveBackend;

const USER: &str = "live-test-user";
const POLL_LIMIT: Duration = Duration::from_secs(20);

fn token_from_env() -> Result<String> {
    std::env::var("DRIVE_LIVE_TOKEN")
        .map_err(|_| anyhow!("set DRIVE_LIVE_TOKEN to a Drive OAuth access token"))
}

fn fresh_folder() -> String {
    format!("/AnkiCloudLiveTest-{:08x}", rand::random::<u32>())
}

fn describe(token: &Option<VersionToken>) -> String {
    match token {
        Some(t) => format!("{t:?}"),
        None => "None".to_string(),
    }
}

/// Best-effort cleanup: trash the test folder by name. Failures are only printed.
async fn trash_folder(oauth: &str, folder: &str) {
    let name = folder.trim_start_matches('/');
    let client = reqwest::Client::new();
    let q = format!(
        "name='{name}' and mimeType='application/vnd.google-apps.folder' and trashed=false"
    );
    let Ok(resp) = client
        .get("https://www.googleapis.com/drive/v3/files")
        .bearer_auth(oauth)
        .query(&[("q", q.as_str()), ("fields", "files(id)")])
        .send()
        .await
    else {
        println!("cleanup: list failed, trash {name} manually");
        return;
    };
    let body: serde_json::Value = resp.json().await.unwrap_or_default();
    for f in body["files"].as_array().into_iter().flatten() {
        if let Some(id) = f["id"].as_str() {
            let r = client
                .patch(format!("https://www.googleapis.com/drive/v3/files/{id}"))
                .bearer_auth(oauth)
                .json(&serde_json::json!({ "trashed": true }))
                .send()
                .await;
            println!(
                "cleanup: trash {name} ({id}) -> {:?}",
                r.map(|r| r.status())
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "manual: needs DRIVE_LIVE_TOKEN and talks to real Google Drive"]
async fn version_tokens_behave_as_the_cache_assumes() -> Result<()> {
    let oauth = token_from_env()?;
    let folder = fresh_folder();
    let backend = GoogleDriveBackend::new(oauth.clone(), &folder);
    let dir = tempfile::tempdir()?;
    let src = dir.path().join("collection.anki2");

    let result = run_checks(&backend, &src).await;
    trash_folder(&oauth, &folder).await;
    result
}

async fn run_checks(backend: &GoogleDriveBackend, src: &std::path::Path) -> Result<()> {
    // The lookup must not create anything and must report "no file".
    let before = backend.collection_version(USER)?;
    println!("[0] before any upload: {}", describe(&before));
    assert!(before.is_none(), "no file yet, expected None");

    // Upload A and poll the token immediately; see how long md5 takes to show up.
    std::fs::write(src, b"content A".repeat(1000))?;
    backend.commit(USER, src)?;
    let started = Instant::now();
    let mut first_seen: Option<(Duration, String)> = None;
    let mut forms = Vec::new();
    while started.elapsed() < POLL_LIMIT {
        let t = backend.collection_version(USER)?;
        let form = describe(&t);
        let kind = if form.contains("md5:") {
            "md5"
        } else if form.contains("mt:") {
            "mt"
        } else {
            "none"
        };
        if forms.last().map(|(k, _)| *k) != Some(kind) {
            println!(
                "[1] +{:>5} ms: token kind {kind}",
                started.elapsed().as_millis()
            );
            forms.push((kind, started.elapsed()));
        }
        if kind == "md5" {
            first_seen = Some((started.elapsed(), form));
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let (after_a_at, token_a) =
        first_seen.ok_or_else(|| anyhow!("md5 token never appeared within {POLL_LIMIT:?}"))?;
    println!(
        "[1] md5 token visible {} ms after upload: {token_a}",
        after_a_at.as_millis()
    );
    let saw_fallback_first = forms.first().map(|(k, _)| *k) != Some("md5");
    if saw_fallback_first {
        println!("[1] WARNING: first read after upload was NOT md5; fallback/None observed. Read-after-write needs a retry.");
    }

    // Stability: no change -> no drift.
    for i in 0..5 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let t = describe(&backend.collection_version(USER)?);
        assert_eq!(
            t, token_a,
            "token drifted without a content change (read {i})"
        );
    }
    println!("[2] token stable over 5 reads / 5 s");

    // Same bytes again: md5 should not change (modifiedTime will; the token must ignore it).
    backend.commit(USER, src)?;
    let same = describe(&backend.collection_version(USER)?);
    println!(
        "[3] re-upload of identical bytes: {same} (equal to A: {})",
        same == token_a
    );

    // Different bytes: token must change, and the very next read must already show it.
    std::fs::write(src, b"content B".repeat(1000))?;
    backend.commit(USER, src)?;
    let b = describe(&backend.collection_version(USER)?);
    println!("[4] after upload of different bytes: {b}");
    assert_ne!(
        b, token_a,
        "token did not change right after a content change (read-after-write failed)"
    );
    println!("[4] read-after-write OK: the first read after commit saw the new content");

    // Round trip: fetched bytes match what was uploaded.
    let out = src.with_file_name("fetched.anki2");
    backend.fetch(USER, &out)?;
    assert_eq!(
        std::fs::read(&out)?,
        std::fs::read(src)?,
        "fetched bytes differ from uploaded bytes"
    );
    println!("[5] fetch round-trip OK");
    Ok(())
}
