//! What a client reads after a write this node could not apply in time.
//!
//! Against a stand-in for the node rather than a real one, because the whole
//! subject is a capture that does not get there: nothing is captured here, and
//! the test says when the commit is applied.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use terminusdb_reactor::config::{Config, NamespaceConfig, NamespacePolicy};
use terminusdb_reactor::change::ChangeSet;
use terminusdb_reactor::engine::{Engine, WriterMsg};
use terminusdb_reactor::frontend::{self, AppState};
use terminusdb_reactor::ids::Namespace;
use terminusdb_reactor::store::TieredStore;
use terminusdb_reactor::CommitId;

const COMMITS: [&str; 2] = [
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
];

/// Answers a read with the number of the commit it is about, and a write by
/// moving the head.
async fn node(State(head): State<Arc<AtomicUsize>>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let (version, at) = if request.method() == http::Method::GET {
        match COMMITS.iter().position(|c| path.contains(c)) {
            Some(at) => (format!("commit:{}", COMMITS[at]), at),
            None => {
                let at = head.load(Ordering::SeqCst);
                (format!("branch:{}", COMMITS[at]), at)
            }
        }
    } else {
        head.store(1, Ordering::SeqCst);
        (format!("branch:{}", COMMITS[1]), 1)
    };
    (
        [("terminusdb-data-version", version)],
        axum::Json(serde_json::json!({"@id": "Person/alice", "@type": "Person", "at": at})),
    )
        .into_response()
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    url
}

/// The value read, and whether it came from the cache.
async fn read(url: &str) -> (u64, bool) {
    let response = reqwest::Client::new()
        .get(format!("{url}/api/document/admin/db?id=Person/alice"))
        .basic_auth("admin", Some("root"))
        .send()
        .await
        .unwrap();
    let hit = response.headers()["cache-status"]
        .to_str()
        .unwrap()
        .contains("hit");
    let body: serde_json::Value = response.json().await.unwrap();
    (body["at"].as_u64().unwrap(), hit)
}

#[tokio::test]
async fn a_read_after_a_write_that_is_not_applied_yet_is_answered_by_the_node() {
    let head = Arc::new(AtomicUsize::new(0));
    let upstream = serve(axum::Router::new().fallback(node).with_state(head)).await;

    let mut config = Config::default();
    config.upstream.url = upstream;
    config.upstream.user = "admin".to_owned();
    config.upstream.pass = "root".to_owned();
    config.consistency.write_fence_ms = 20;
    config.namespaces = vec![NamespaceConfig {
        org: "admin".to_owned(),
        db: "db".to_owned(),
        branch: "main".to_owned(),
        driver: None,
        policy: NamespacePolicy::Lazy,
    }];
    let config = Arc::new(config);
    let ns: Namespace = config.namespaces()[0].clone();
    let engine = Arc::new(Engine::new(
        config.engine_config(),
        Arc::new(TieredStore::memory_only(1 << 20)),
    ));
    tokio::spawn(engine.take_writer(&ns).unwrap().run());
    // Held, so that hints go somewhere; read by nobody.
    let (hints, _unread) = tokio::sync::mpsc::unbounded_channel();
    let state = AppState::new(
        Arc::clone(&config),
        Arc::clone(&engine),
        Arc::new(frontend::build_proxy(&config).unwrap()),
        Arc::new(frontend::build_gate(&config).unwrap()),
        hints,
        Arc::new(terminusdb_reactor::Registry::new(
            config.namespaces(),
            config.capture.max_tracked_namespaces,
        )),
    )
    .into_shared();
    let url = serve(frontend::router(state)).await;

    let reach = |at: usize| {
        let (engine, ns) = (Arc::clone(&engine), ns.clone());
        async move {
            let commit = CommitId::new(COMMITS[at]);
            let parent = at.checked_sub(1).map(|at| CommitId::new(COMMITS[at]));
            let nothing = ChangeSet::empty(ns.clone(), commit.clone(), parent);
            engine.send(&ns, WriterMsg::Commit(Box::new(nothing))).unwrap();
            while engine.watermark(&ns).map(|w| w.commit) != Some(commit.clone()) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        }
    };

    reach(0).await;
    assert_eq!(read(&url).await.0, 0);
    assert_eq!(read(&url).await, (0, true), "the answer is cached");

    let written = reqwest::Client::new()
        .put(format!(
            "{url}/api/document/admin/db?author=a&message=m&graph_type=instance"
        ))
        .basic_auth("admin", Some("root"))
        .json(&serde_json::json!({"@id": "Person/alice", "@type": "Person"}))
        .send()
        .await
        .unwrap();
    assert!(written.status().is_success());

    // The cache still holds what was true before the write.
    assert_eq!(read(&url).await, (1, false));
    assert_eq!(read(&url).await, (1, false), "for as long as it takes");

    reach(1).await;
    assert_eq!(read(&url).await, (0, true), "the cache answers again; this commit was applied as touching nothing");
}
