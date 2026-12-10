//! Tests for with_cycles() automatic lifecycle wrapper.

use runcycles::models::*;
use runcycles::{with_cycles, CyclesClient, Error, WithCyclesConfig};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn setup() -> (MockServer, CyclesClient) {
    let server = MockServer::start().await;
    let client = CyclesClient::builder("test-key", server.uri())
        .journal_enabled(false)
        .build();
    (server, client)
}

fn mock_reserve(rsv_id: &str) -> Mock {
    Mock::given(method("POST"))
        .and(path("/v1/reservations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "decision": "ALLOW",
            "reservation_id": rsv_id,
            "affected_scopes": ["tenant:acme"]
        })))
}

fn mock_commit(rsv_id: &str) -> Mock {
    Mock::given(method("POST"))
        .and(path(format!("/v1/reservations/{rsv_id}/commit")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "COMMITTED",
            "charged": {"unit": "TOKENS", "amount": 42}
        })))
}

fn mock_release(rsv_id: &str) -> Mock {
    Mock::given(method("POST"))
        .and(path(format!("/v1/reservations/{rsv_id}/release")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "RELEASED",
            "released": {"unit": "TOKENS", "amount": 1000}
        })))
}

fn mock_extend(rsv_id: &str) -> Mock {
    Mock::given(method("POST"))
        .and(path(format!("/v1/reservations/{rsv_id}/extend")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "ACTIVE",
            "expires_at_ms": 9999999999999_u64
        })))
}

#[tokio::test]
async fn with_cycles_success_commits_automatically() {
    let (server, client) = setup().await;

    mock_reserve("rsv_wc1").mount(&server).await;
    mock_commit("rsv_wc1").expect(1).mount(&server).await;
    mock_extend("rsv_wc1").mount(&server).await;

    let result = with_cycles(
        &client,
        WithCyclesConfig::new(Amount::tokens(1000))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                tenant: Some("acme".into()),
                ..Default::default()
            }),
        |ctx| async move {
            assert_eq!(ctx.decision, Decision::Allow);
            let response = "Hello from LLM".to_string();
            Ok((response, Amount::tokens(42)))
        },
    )
    .await
    .unwrap();

    assert_eq!(result, "Hello from LLM");
}

#[tokio::test]
async fn with_cycles_error_releases_automatically() {
    let (server, client) = setup().await;

    mock_reserve("rsv_wc2").mount(&server).await;
    mock_release("rsv_wc2").expect(1).mount(&server).await;
    mock_extend("rsv_wc2").mount(&server).await;

    let err: Result<String, Error> = with_cycles(
        &client,
        WithCyclesConfig::new(Amount::tokens(1000))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                tenant: Some("acme".into()),
                ..Default::default()
            }),
        |_ctx| async move {
            let e: Box<dyn std::error::Error + Send + Sync> = "LLM call failed".into();
            Err(e)
        },
    )
    .await;

    let err = err.unwrap_err();
    match err {
        Error::Validation(msg) => assert!(msg.contains("guarded function failed")),
        _ => panic!("expected Validation error, got: {err:?}"),
    }
    let requests = server.received_requests().await.unwrap();
    assert!(!requests.iter().any(|request| {
        request.url.path().ends_with("/commit") || request.url.path() == "/v1/events"
    }));
}

#[tokio::test]
async fn with_cycles_budget_exceeded_returns_error() {
    let (server, client) = setup().await;

    Mock::given(method("POST"))
        .and(path("/v1/reservations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "decision": "DENY",
            "affected_scopes": ["tenant:acme"],
            "reason_code": "BUDGET_EXCEEDED"
        })))
        .mount(&server)
        .await;

    let err: Result<String, Error> = with_cycles(
        &client,
        WithCyclesConfig::new(Amount::tokens(999999))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                tenant: Some("acme".into()),
                ..Default::default()
            }),
        |_ctx| async move {
            panic!("should not be called");
        },
    )
    .await;

    assert!(err.unwrap_err().is_budget_exceeded());
}

#[tokio::test]
async fn with_cycles_caps_accessible_in_closure() {
    let (server, client) = setup().await;

    Mock::given(method("POST"))
        .and(path("/v1/reservations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "decision": "ALLOW_WITH_CAPS",
            "reservation_id": "rsv_wc3",
            "affected_scopes": ["tenant:acme"],
            "caps": {"max_tokens": 200}
        })))
        .mount(&server)
        .await;
    mock_commit("rsv_wc3").mount(&server).await;
    mock_extend("rsv_wc3").mount(&server).await;

    let result = with_cycles(
        &client,
        WithCyclesConfig::new(Amount::tokens(1000))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                tenant: Some("acme".into()),
                ..Default::default()
            }),
        |ctx| async move {
            assert_eq!(ctx.decision, Decision::AllowWithCaps);
            let caps = ctx.caps.as_ref().expect("should have caps");
            let max_tokens = caps.max_tokens.unwrap_or(1000);
            assert_eq!(max_tokens, 200);
            Ok(("capped response".to_string(), Amount::tokens(max_tokens)))
        },
    )
    .await
    .unwrap();

    assert_eq!(result, "capped response");
}

#[tokio::test]
async fn with_cycles_config_builder_all_fields() {
    let cfg = WithCyclesConfig::new(Amount::usd_microcents(5000))
        .action("tool.search", "web_search")
        .subject(Subject {
            tenant: Some("acme".into()),
            app: Some("my-app".into()),
            ..Default::default()
        })
        .ttl_ms(30_000)
        .grace_period_ms(5_000)
        .overage_policy(CommitOveragePolicy::AllowWithOverdraft)
        .action_tags(vec!["prod".into()])
        .metrics(CyclesMetrics {
            tokens_input: Some(100),
            tokens_output: Some(200),
            ..Default::default()
        });

    // Just verify it compiles and builds without panic
    let _ = cfg;
}

// ---- Subject defaults from the client config (parity with Python/TypeScript) ----

async fn run_and_capture_subject(
    client: CyclesClient,
    server: &MockServer,
    config: WithCyclesConfig,
) -> serde_json::Value {
    mock_reserve("rsv_def").mount(server).await;
    mock_commit("rsv_def").mount(server).await;
    mock_extend("rsv_def").mount(server).await;
    with_cycles(&client, config, |_ctx| async move {
        Ok(((), Amount::tokens(10)))
    })
    .await
    .unwrap();
    let requests = server.received_requests().await.unwrap();
    let reserve = requests
        .iter()
        .find(|r| r.url.path() == "/v1/reservations")
        .expect("reserve request");
    let body: serde_json::Value = serde_json::from_slice(&reserve.body).unwrap();
    body["subject"].clone()
}

#[tokio::test]
async fn with_cycles_without_subject_uses_all_client_defaults() {
    let server = MockServer::start().await;
    let client = CyclesClient::builder("test-key", server.uri())
        .tenant("t-acme")
        .workspace("w-prod")
        .app("a-chat")
        .workflow("f-flow")
        .agent("g-bot")
        .toolset("s-tools")
        .journal_enabled(false)
        .build();

    let subject = run_and_capture_subject(
        client,
        &server,
        WithCyclesConfig::new(Amount::tokens(1000)).action("llm.completion", "gpt-4o"),
    )
    .await;
    assert_eq!(
        subject,
        json!({"tenant": "t-acme", "workspace": "w-prod", "app": "a-chat",
               "workflow": "f-flow", "agent": "g-bot", "toolset": "s-tools"})
    );
}

#[tokio::test]
async fn with_cycles_explicit_fields_win_and_missing_ones_fall_back() {
    let server = MockServer::start().await;
    let client = CyclesClient::builder("test-key", server.uri())
        .tenant("acme")
        .workspace("prod")
        .agent("default-agent")
        .journal_enabled(false)
        .build();

    let mut dims = std::collections::HashMap::new();
    dims.insert("team".to_string(), "a".to_string());
    let subject = run_and_capture_subject(
        client,
        &server,
        WithCyclesConfig::new(Amount::tokens(1000))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                workspace: Some("dev".into()),
                agent: Some(String::new()),
                dimensions: Some(dims),
                ..Default::default()
            }),
    )
    .await;
    // Explicit workspace wins; empty agent counts as unset and falls back; tenant fills in.
    assert_eq!(
        subject,
        json!({"tenant": "acme", "workspace": "dev", "agent": "default-agent",
               "dimensions": {"team": "a"}})
    );
}

#[tokio::test]
async fn with_cycles_omits_empty_client_defaults() {
    let server = MockServer::start().await;
    let client = CyclesClient::builder("test-key", server.uri())
        .tenant("acme")
        .app("")
        .journal_enabled(false)
        .build();

    let subject = run_and_capture_subject(
        client,
        &server,
        WithCyclesConfig::new(Amount::tokens(1000)).action("llm.completion", "gpt-4o"),
    )
    .await;
    assert_eq!(subject, json!({"tenant": "acme"}));
}

#[tokio::test]
async fn with_cycles_without_subject_or_defaults_fails_validation() {
    let (server, client) = setup().await;
    let result = with_cycles(
        &client,
        WithCyclesConfig::new(Amount::tokens(1000)).action("llm.completion", "gpt-4o"),
        |_ctx| async move { Ok(((), Amount::tokens(10))) },
    )
    .await;
    assert!(
        matches!(result, Err(Error::Validation(_))),
        "got {result:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

// --- Commit failures after the closure ran: Error::SettlementFailed ---

async fn run_committing(client: &CyclesClient) -> Result<String, Error> {
    with_cycles(
        client,
        WithCyclesConfig::new(Amount::tokens(1000))
            .action("llm.completion", "gpt-4o")
            .subject(Subject {
                tenant: Some("acme".into()),
                ..Default::default()
            }),
        |_ctx| async move { Ok(("done".to_string(), Amount::tokens(2000))) },
    )
    .await
}

#[tokio::test]
async fn with_cycles_commit_rejection_is_settlement_failed_not_budget_exceeded() {
    let (server, client) = setup().await;
    mock_reserve("rsv_sf1").mount(&server).await;
    mock_extend("rsv_sf1").mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/reservations/rsv_sf1/commit"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "BUDGET_EXCEEDED",
            "message": "commit exceeds remaining budget",
            "request_id": "req-sf1"
        })))
        .expect(1)
        .mount(&server)
        .await;
    mock_release("rsv_sf1").expect(0).mount(&server).await;

    let err = run_committing(&client).await.unwrap_err();

    assert!(
        !err.is_budget_exceeded(),
        "outer error must not read as a denial"
    );
    assert!(!err.is_retryable());
    assert_eq!(err.error_code(), None);
    let Error::SettlementFailed {
        reservation_id,
        commit_error,
    } = &err
    else {
        panic!("expected SettlementFailed, got {err:?}");
    };
    assert_eq!(reservation_id, "rsv_sf1");
    assert!(matches!(
        **commit_error,
        Error::BudgetExceeded {
            code: ErrorCode::BudgetExceeded,
            status: Some(409),
            ..
        }
    ));
    assert!(err.settlement_error().unwrap().is_budget_exceeded());
    // Shown in Display, so not repeated in the source chain.
    assert!(std::error::Error::source(&err).is_none());
    let shown = err.to_string();
    assert!(shown.contains("guarded work completed"), "{shown}");
    assert!(shown.contains("rsv_sf1"), "{shown}");
}

#[tokio::test]
async fn with_cycles_commit_server_error_is_settlement_failed_and_not_retryable() {
    let server = MockServer::start().await;
    let client = CyclesClient::builder("test-key", server.uri())
        .journal_enabled(false)
        .retry_enabled(false)
        .build();
    mock_reserve("rsv_sf2").mount(&server).await;
    mock_extend("rsv_sf2").mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/reservations/rsv_sf2/commit"))
        .respond_with(
            ResponseTemplate::new(503)
                .insert_header("Retry-After", "7")
                .set_body_json(json!({
                    "error": "INTERNAL_ERROR",
                    "message": "unavailable",
                    "request_id": "req-sf2"
                })),
        )
        .mount(&server)
        .await;

    let err = run_committing(&client).await.unwrap_err();

    let source = err.settlement_error().expect("SettlementFailed");
    assert!(source.is_retryable(), "the commit itself may be retried");
    assert!(
        !err.is_retryable(),
        "re-running with_cycles would redo the work"
    );
    assert_eq!(err.retry_after(), Some(std::time::Duration::from_secs(7)));
}

#[tokio::test]
async fn with_cycles_journaled_commit_is_settlement_failed_wrapping_commit_pending() {
    let server = MockServer::start().await;
    let journal_dir = tempfile::tempdir().unwrap();
    let client = CyclesClient::builder("test-key", server.uri())
        .journal_dir(journal_dir.path())
        .retry_enabled(true)
        .retry_max_attempts(0)
        .retry_initial_delay(std::time::Duration::ZERO)
        .build();
    mock_reserve("rsv_sf3").mount(&server).await;
    mock_extend("rsv_sf3").mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/reservations/rsv_sf3/commit"))
        .respond_with(ResponseTemplate::new(503).set_body_json(json!({
            "error": "INTERNAL_ERROR",
            "message": "unavailable",
            "request_id": "req-sf3"
        })))
        .mount(&server)
        .await;

    let err = run_committing(&client).await.unwrap_err();

    assert!(
        matches!(
            err.settlement_error(),
            Some(Error::CommitPending { reservation_id, .. }) if reservation_id == "rsv_sf3"
        ),
        "got {err:?}"
    );
}

#[tokio::test]
async fn with_cycles_journaled_rejection_is_not_kept_for_replay() {
    let server = MockServer::start().await;
    let journal_dir = tempfile::tempdir().unwrap();
    let client = CyclesClient::builder("test-key", server.uri())
        .journal_dir(journal_dir.path())
        .retry_enabled(true)
        .retry_max_attempts(0)
        .retry_initial_delay(std::time::Duration::ZERO)
        .build();
    mock_reserve("rsv_sf4").mount(&server).await;
    mock_extend("rsv_sf4").mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/v1/reservations/rsv_sf4/commit"))
        .respond_with(ResponseTemplate::new(409).set_body_json(json!({
            "error": "BUDGET_EXCEEDED",
            "message": "commit exceeds remaining budget",
            "request_id": "req-sf4"
        })))
        .mount(&server)
        .await;

    let err = run_committing(&client).await.unwrap_err();

    assert!(
        matches!(err.settlement_error(), Some(Error::BudgetExceeded { .. })),
        "got {err:?}"
    );
    let leftover: Vec<_> = walk(journal_dir.path());
    assert!(leftover.is_empty(), "journal should be empty: {leftover:?}");
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}
