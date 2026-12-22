use std::net::SocketAddr;
use std::process::{Command, Stdio};
use std::time::Duration;

use another::dashboard::{router_with_shutdown, DashboardMode};
use another::serve::{http_router, HttpOptions, HTTP_BODY_LIMIT_BYTES};
use another_core::Store;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[test]
fn broken_pipe_on_stdout_exits_cleanly_without_panic() {
    let dir = tempfile::tempdir().unwrap();
    Store::open(dir.path()).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "status", "--all"])
        .env("ANOTHER_HOME", dir.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Close the reader side of stdout immediately to trigger EPIPE on write.
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at") && !stderr.contains("Broken pipe"),
        "CLI must not panic on broken pipe; stderr={stderr:?}"
    );
    assert!(
        output.status.success(),
        "broken pipe should exit 0, got {:?}; stderr={stderr:?}",
        output.status
    );
}

#[tokio::test]
async fn mcp_rejects_oversized_post_body_with_413() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ct = CancellationToken::new();
    let opts = HttpOptions {
        bound_port: addr.port(),
        ..Default::default()
    };
    let app = http_router(store, ct.clone(), &opts);
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();
    let big = vec![b'a'; HTTP_BODY_LIMIT_BYTES + 1];
    let resp = client
        .post(format!("http://{addr}/mcp"))
        .header("content-type", "application/json")
        .body(big)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    ct.cancel();
    server.abort();
}

#[tokio::test]
async fn fed_pair_is_rate_limited_per_ip() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ct = CancellationToken::new();
    let opts = HttpOptions {
        bound_port: addr.port(),
        federation: true,
        ..Default::default()
    };
    let app = http_router(store, ct.clone(), &opts);
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/fed/pair");
    for _ in 0..another::oauth_http::PAIR_BURST {
        let resp = client
            .post(&url)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_ne!(resp.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    }

    let over = client
        .post(&url)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(over.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert!(over.headers().contains_key("retry-after"));

    ct.cancel();
    server.abort();
}

#[tokio::test]
async fn dashboard_sse_closes_on_shutdown_and_caps_clients() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let ct = CancellationToken::new();
    let app = router_with_shutdown(store, DashboardMode::Local, Some(addr), ct.clone());
    let stop = ct.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service())
            .with_graceful_shutdown(async move { stop.cancelled().await })
            .await;
    });

    let client = reqwest::Client::new();
    let url = format!("http://{addr}/api/dash/stream");

    // Open 16 SSE streams (the cap) and keep their responses alive.
    let mut responses = Vec::new();
    for _ in 0..16 {
        let resp = client.get(&url).send().await.unwrap();
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        responses.push(resp);
    }

    // The 17th concurrent client must get 503 Service Unavailable.
    let resp17 = client.get(&url).send().await.unwrap();
    assert_eq!(resp17.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);

    // Cancelling the shutdown token terminates open SSE streams and lets the server exit.
    ct.cancel();
    let first = responses.remove(0);
    let drain = tokio::time::timeout(Duration::from_secs(3), first.bytes()).await;
    assert!(
        drain.is_ok_and(|res| res.is_ok()),
        "SSE stream must terminate cleanly without error when shutdown token is cancelled"
    );
    drop(responses);
    let exited = tokio::time::timeout(Duration::from_secs(3), server).await;
    assert!(
        exited.is_ok(),
        "graceful shutdown must not hang waiting on SSE clients"
    );
}
