//! Journal replay logs every record it discards after a terminal rejection.
//!
//! Each test runs on a current-thread runtime with a thread-local subscriber,
//! so the replay tasks the client spawns log into the captured buffer.

mod common;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{make_reserve_request, mount_extend, mount_reserve_allow};
use runcycles::models::*;
use runcycles::{CyclesClient, Error};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DISCARD_MESSAGE: &str = "journaled settlement got a terminal rejection during replay";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_logs() -> (Captured, tracing::subscriber::DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let guard = tracing::subscriber::set_default(subscriber);
    (captured, guard)
}

fn durable_client(server: &MockServer, journal_dir: &Path) -> CyclesClient {
    CyclesClient::builder("key", server.uri())
        .tenant("acme")
        .journal_dir(journal_dir)
        .retry_enabled(true)
        .retry_max_attempts(0)
        .retry_initial_delay(Duration::ZERO)
        .build()
}

fn journal_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let Ok(identities) = fs::read_dir(root) else {
        return files;
    };
    for identity in identities.flatten() {
        let Ok(entries) = fs::read_dir(identity.path()) else {
            continue;
        };
        files.extend(
            entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "json")),
        );
    }
    files
}

async fn wait_until_journal_empty(root: &Path) {
    for _ in 0..200 {
        if journal_files(root).is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("journal did not drain before timeout");
}

async fn wait_until_requests(server: &MockServer, route: &str, expected: usize) {
    for _ in 0..200 {
        let count = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.url.path() == route)
            .count();
        if count >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{route} did not receive {expected} requests before timeout");
}

/// Waits until replay has re-journaled the single record with a `not_before_ms`.
async fn wait_until_retained_with_deadline(root: &Path) {
    for _ in 0..200 {
        let retained = journal_files(root).iter().any(|file| {
            fs::read_to_string(file)
                .ok()
                .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
                .is_some_and(|record| record["not_before_ms"].is_u64())
        });
        if retained {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("replay did not retain the record with a not_before_ms before timeout");
}

fn commit_request() -> CommitRequest {
    CommitRequest::builder()
        .idempotency_key(IdempotencyKey::new("replay-log-key"))
        .actual(Amount::usd_microcents(4200))
        .build()
}

/// Commits once against a transient failure so the settlement is journaled.
async fn journal_pending_commit(server: &MockServer, journal_dir: &Path) {
    let client = durable_client(server, journal_dir);
    let guard = client.reserve(make_reserve_request()).await.unwrap();
    assert!(matches!(
        guard.commit(commit_request()).await.unwrap_err(),
        Error::CommitPending { .. }
    ));
    assert_eq!(journal_files(journal_dir).len(), 1);
}

async fn mount_once(server: &MockServer, route: &str, status: u16, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .up_to_n_times(1)
        .mount(server)
        .await;
}

async fn mount_always(server: &MockServer, route: &str, status: u16, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_event_fallback_replay_is_logged_before_discard() {
    let (logs, _guard) = capture_logs();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_reserve_allow(&server, "rsv_log_event").await;
    mount_extend(&server, "rsv_log_event").await;
    mount_always(
        &server,
        "/v1/reservations/rsv_log_event/commit",
        410,
        json!({"error": "RESERVATION_EXPIRED", "message": "expired", "request_id": "req-exp"}),
    )
    .await;
    mount_once(
        &server,
        "/v1/events",
        503,
        json!({"error": "INTERNAL_ERROR", "message": "temporary", "request_id": "req-e1"}),
    )
    .await;
    mount_always(
        &server,
        "/v1/events",
        404,
        json!({"error": "NOT_FOUND", "message": "budget not found", "request_id": "req-e2"}),
    )
    .await;

    journal_pending_commit(&server, dir.path()).await;
    let _replayer = durable_client(&server, dir.path());
    wait_until_journal_empty(dir.path()).await;

    let text = logs.text();
    let line = text
        .lines()
        .find(|line| line.contains(DISCARD_MESSAGE))
        .unwrap_or_else(|| panic!("no discard log in:\n{text}"));
    assert!(line.contains("ERROR"), "{line}");
    assert!(line.contains("reservation_id=\"rsv_log_event\""), "{line}");
    assert!(line.contains("settlement=\"event fallback\""), "{line}");
    assert!(
        line.contains("error=API error (HTTP 404): budget not found"),
        "{line}"
    );
    assert!(line.contains("status=404"), "{line}");
    assert!(line.contains("error_code=\"NOT_FOUND\""), "{line}");
    assert!(line.contains("request_id=\"req-e2\""), "{line}");
    assert_eq!(text.matches(DISCARD_MESSAGE).count(), 1, "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_commit_replay_is_logged_before_discard() {
    let (logs, _guard) = capture_logs();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_reserve_allow(&server, "rsv_log_commit").await;
    mount_extend(&server, "rsv_log_commit").await;
    mount_once(
        &server,
        "/v1/reservations/rsv_log_commit/commit",
        503,
        json!({"error": "INTERNAL_ERROR", "message": "temporary", "request_id": "req-c1"}),
    )
    .await;
    mount_always(
        &server,
        "/v1/reservations/rsv_log_commit/commit",
        400,
        json!({"error": "INVALID_REQUEST", "message": "terminal", "request_id": "req-c2"}),
    )
    .await;

    journal_pending_commit(&server, dir.path()).await;
    let _replayer = durable_client(&server, dir.path());
    wait_until_journal_empty(dir.path()).await;

    let text = logs.text();
    let line = text
        .lines()
        .find(|line| line.contains(DISCARD_MESSAGE))
        .unwrap_or_else(|| panic!("no discard log in:\n{text}"));
    assert!(line.contains("ERROR"), "{line}");
    assert!(line.contains("reservation_id=\"rsv_log_commit\""), "{line}");
    assert!(
        line.contains("error=API error (HTTP 400): terminal"),
        "{line}"
    );
    assert!(line.contains("settlement=\"commit\""), "{line}");
    assert!(line.contains("status=400"), "{line}");
    assert!(line.contains("error_code=\"INVALID_REQUEST\""), "{line}");
    assert!(line.contains("request_id=\"req-c2\""), "{line}");
    assert_eq!(text.matches(DISCARD_MESSAGE).count(), 1, "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn retained_replay_logs_no_discard() {
    let (logs, _guard) = capture_logs();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_reserve_allow(&server, "rsv_log_retained").await;
    mount_extend(&server, "rsv_log_retained").await;
    mount_once(
        &server,
        "/v1/reservations/rsv_log_retained/commit",
        503,
        json!({"error": "INTERNAL_ERROR", "message": "temporary", "request_id": "req-r1"}),
    )
    .await;
    // A Retry-After on the 401 gives replay an observable completion point:
    // it persists `not_before_ms` when it retains the record.
    Mock::given(method("POST"))
        .and(path("/v1/reservations/rsv_log_retained/commit"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("Retry-After", "60")
                .set_body_json(
                    json!({"error": "UNAUTHORIZED", "message": "rotate", "request_id": "req-r2"}),
                ),
        )
        .mount(&server)
        .await;

    journal_pending_commit(&server, dir.path()).await;
    let _replayer = durable_client(&server, dir.path());
    wait_until_requests(&server, "/v1/reservations/rsv_log_retained/commit", 2).await;
    wait_until_retained_with_deadline(dir.path()).await;

    assert_eq!(journal_files(dir.path()).len(), 1);
    assert!(!logs.text().contains(DISCARD_MESSAGE), "{}", logs.text());
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_commit_replay_logs_the_budget_error_code() {
    let (logs, _guard) = capture_logs();
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    mount_reserve_allow(&server, "rsv_log_overdraft").await;
    mount_extend(&server, "rsv_log_overdraft").await;
    mount_once(
        &server,
        "/v1/reservations/rsv_log_overdraft/commit",
        503,
        json!({"error": "INTERNAL_ERROR", "message": "temporary", "request_id": "req-o1"}),
    )
    .await;
    mount_always(
        &server,
        "/v1/reservations/rsv_log_overdraft/commit",
        409,
        json!({"error": "OVERDRAFT_LIMIT_EXCEEDED", "message": "overdraft limit", "request_id": "req-o2"}),
    )
    .await;

    journal_pending_commit(&server, dir.path()).await;
    let _replayer = durable_client(&server, dir.path());
    wait_until_journal_empty(dir.path()).await;

    let text = logs.text();
    let line = text
        .lines()
        .find(|line| line.contains(DISCARD_MESSAGE))
        .unwrap_or_else(|| panic!("no discard log in:\n{text}"));
    assert!(line.contains("status=409"), "{line}");
    assert!(
        line.contains("error_code=\"OVERDRAFT_LIMIT_EXCEEDED\""),
        "{line}"
    );
    assert!(line.contains("request_id=\"req-o2\""), "{line}");
}
