//! What the embedded server *is*, asked of the server itself.
//!
//! `build.rs` writes a stamp naming the source it compiled, and until
//! 2026-12-15 that stamp lied: a sibling checkout at any revision outranked
//! `TERMINUSDB_VERSION` and the artifact was still recorded as `tag:<version>`.
//! The result was a `12.0.3-dev` server under a stamp claiming
//! `v12.1.0-rc3-paraplu.3`, with none of the fork's surfaces, and every claim
//! resting on the pin unverified.
//!
//! A stamp can say the wrong thing; what cannot is asking the running server.
//! `/api/info` reports its distribution and — derived from what actually
//! registered, not from a literal — the extensions it carries, so this is the
//! one check a mis-resolved source cannot pass.

use terminusdb_bin::TerminusDBServer;
use terminusdb_client::info::{Extension, HttpEngine};

#[tokio::test]
async fn the_embedded_server_is_our_fork_and_carries_its_surfaces() -> anyhow::Result<()> {
    let server = TerminusDBServer::test().await?;
    let info = server.client().await?.info().await?.info;

    // Our fork, not upstream. Diagnostic rather than a capability check — the
    // server's own `distribution/1` says as much — but an absent one is how a
    // build from an unrelated revision announces itself.
    assert_eq!(
        info.distribution.as_deref(),
        Some("paraplu"),
        "the embedded server should be our fork's build; it answered {:?} at {:?}",
        info.distribution,
        info.terminusdb,
    );

    // The surface Reactor's per-commit feed polls. Without it the feed is
    // refused 403 and silently demotes to head polling, which is exactly what
    // we spent a day not understanding.
    assert!(
        info.has(&Extension::DiffLog),
        "the pinned tag carries the diff log; this server reports {:?}",
        info.extensions,
    );
    assert!(
        info.has(&Extension::CommitHooks),
        "and the commit hooks; this server reports {:?}",
        info.extensions,
    );

    // The Rust webserver is the default, so anything else means something
    // selected `TERMINUSDB_SERVER_BACKEND` behind our back.
    assert_eq!(
        info.http_engine,
        Some(HttpEngine::Metal),
        "the Rust webserver should be serving",
    );

    Ok(())
}
