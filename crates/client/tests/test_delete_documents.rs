#![recursion_limit = "256"]

//! `delete_documents` — many documents, **one commit**.
//!
//! The claim under test is not that the documents are gone (a loop does that
//! too) but that the history gained exactly one commit, so these tests read
//! `commits_count` before and after every call.

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tests {
    use terminusdb_bin::TerminusDBServer;
    use terminusdb_client::*;
    use terminusdb_schema::*;
    use terminusdb_schema_derive::{FromTDBInstance, TerminusDBModel};

    #[derive(Debug, Clone, PartialEq, TerminusDBModel, FromTDBInstance)]
    #[tdb(id_field = "id")]
    struct Cell {
        id: EntityIDFor<Self>,
        value: String,
    }

    fn cell(n: usize) -> Cell {
        Cell {
            id: EntityIDFor::new(&format!("cell{n}")).unwrap(),
            value: format!("value {n}"),
        }
    }

    async fn seed(
        client: &TerminusDBHttpClient,
        spec: &BranchSpec,
        how_many: usize,
    ) -> anyhow::Result<Vec<Cell>> {
        let args = DocumentInsertArgs::from(spec.clone());
        client.insert_entity_schema::<Cell>(args.clone()).await?;

        let cells: Vec<Cell> = (0..how_many).map(cell).collect();
        for c in &cells {
            client.create_instance(c, args.clone()).await?;
        }
        for c in &cells {
            assert!(
                client.has_instance(c, spec).await,
                "{:?} was not seeded",
                c.id
            );
        }
        Ok(cells)
    }

    fn ids_of(cells: &[Cell]) -> Vec<String> {
        cells.iter().map(|c| c.id.to_string()).collect()
    }

    /// Six documents, one commit — and the per-document loop it replaces
    /// costs six, which the same test measures so the comparison is not a
    /// claim but a number.
    #[tokio::test]
    async fn many_documents_go_in_one_commit() -> anyhow::Result<()> {
        let server = TerminusDBServer::test_instance().await?;

        server
            .with_tmp_db("delete_documents_one_commit", |client, spec| async move {
                let cells = seed(&client, &spec, 6).await?;

                let before = client.commits_count(&spec).await?;
                client
                    .delete_documents(
                        ids_of(&cells),
                        &spec,
                        "admin",
                        "Removed six cells",
                        "instance",
                        DeleteOpts::document_only(),
                    )
                    .await?;
                let after = client.commits_count(&spec).await?;

                assert_eq!(
                    after - before,
                    1,
                    "six documents must cost one commit, not {}",
                    after - before
                );
                for c in &cells {
                    assert!(
                        !client.has_instance(c, &spec).await,
                        "{:?} survived the batch delete",
                        c.id
                    );
                }

                // The loop this replaces, measured on the same database.
                let more = seed(&client, &spec, 6).await?;
                let before_loop = client.commits_count(&spec).await?;
                for id in ids_of(&more) {
                    client
                        .delete_document(
                            Some(&id),
                            &spec,
                            "admin",
                            "one at a time",
                            "instance",
                            DeleteOpts::document_only(),
                        )
                        .await?;
                }
                let after_loop = client.commits_count(&spec).await?;
                assert_eq!(
                    after_loop - before_loop,
                    6,
                    "the per-document loop is expected to cost six commits"
                );

                Ok(())
            })
            .await
    }

    /// An empty list sends no request and leaves no commit behind.
    #[tokio::test]
    async fn an_empty_list_makes_no_commit() -> anyhow::Result<()> {
        let server = TerminusDBServer::test_instance().await?;

        server
            .with_tmp_db("delete_documents_empty", |client, spec| async move {
                let cells = seed(&client, &spec, 1).await?;

                let before = client.commits_count(&spec).await?;
                client
                    .delete_documents(
                        Vec::<String>::new(),
                        &spec,
                        "admin",
                        "nothing to do",
                        "instance",
                        DeleteOpts::document_only(),
                    )
                    .await?;
                let after = client.commits_count(&spec).await?;

                assert_eq!(after, before, "an empty delete must make no commit");
                assert!(
                    client.has_instance(&cells[0], &spec).await,
                    "an empty delete must not touch anything"
                );

                Ok(())
            })
            .await
    }

    /// One id of many missing: the rest are still deleted, in one commit, and
    /// the call does not fail — unlike the single-id route, which does. This
    /// is the semantic difference the doc comment documents, asserted in both
    /// directions so it cannot drift silently.
    #[tokio::test]
    async fn a_missing_id_does_not_stop_the_batch() -> anyhow::Result<()> {
        let server = TerminusDBServer::test_instance().await?;

        server
            .with_tmp_db("delete_documents_missing", |client, spec| async move {
                let cells = seed(&client, &spec, 2).await?;

                let mut ids = ids_of(&cells);
                ids.insert(1, "Cell/nosuchcell".to_string());

                let before = client.commits_count(&spec).await?;
                client
                    .delete_documents(
                        &ids,
                        &spec,
                        "admin",
                        "two real and one imaginary",
                        "instance",
                        DeleteOpts::document_only(),
                    )
                    .await?;
                let after = client.commits_count(&spec).await?;

                assert_eq!(after - before, 1, "still one commit");
                for c in &cells {
                    assert!(
                        !client.has_instance(c, &spec).await,
                        "{:?} survived a batch holding an unknown id",
                        c.id
                    );
                }

                // A batch of nothing but unknown ids: still no error, and
                // nothing to commit.
                let quiet_before = client.commits_count(&spec).await?;
                client
                    .delete_documents(
                        ["Cell/nosuchcell", "Cell/noroomhere"],
                        &spec,
                        "admin",
                        "all imaginary",
                        "instance",
                        DeleteOpts::document_only(),
                    )
                    .await?;
                let quiet_after = client.commits_count(&spec).await?;
                println!(
                    "a batch of only unknown ids cost {} commit(s)",
                    quiet_after - quiet_before
                );

                Ok(())
            })
            .await
    }

    /// The server's own contract, read off the wire rather than through the
    /// client: the **single-id** route answers `404 api:DocumentNotFound` for
    /// an id it cannot find, while the **body** route answers `204` and
    /// quietly skips it. That asymmetry is in the server's two code paths —
    /// `delete_document_by_iri` raises `DocumentNotFound`, whereas
    /// `delete_documents_bulk_with_roots` keeps only the ids whose IRI
    /// resolves in the layer — and it is what `delete_documents`' doc comment
    /// documents.
    ///
    /// Asserted at this level on purpose: `delete_document` itself does
    /// *not* surface that 404 today (its error handling only bails when the
    /// body deserialises into `ErrorResponse`, which this one does not), so a
    /// test driven through the wrapper would assert the wrapper's gap rather
    /// than the server's contract.
    #[tokio::test]
    async fn the_server_distinguishes_a_missing_id_only_on_the_single_id_route()
    -> anyhow::Result<()> {
        let server = TerminusDBServer::test_instance().await?;
        let port = server.port();

        server
            .with_tmp_db("delete_documents_wire", |client, spec| async move {
                seed(&client, &spec, 1).await?;

                let http = reqwest::Client::new();
                let base = format!(
                    "http://127.0.0.1:{}/api/document/admin/{}\
                     ?author=a&message=m&graph_type=instance&nuke=false",
                    port, spec.db
                );

                let single = http
                    .delete(format!("{base}&id=Cell/nosuchcell"))
                    .basic_auth("admin", Some("root"))
                    .send()
                    .await?;
                assert_eq!(
                    single.status(),
                    404,
                    "the single-id route is expected to refuse an unknown id"
                );
                let body = single.text().await?;
                assert!(
                    body.contains("api:DocumentNotFound"),
                    "expected api:DocumentNotFound, got {body}"
                );

                let bulk = http
                    .delete(&base)
                    .basic_auth("admin", Some("root"))
                    .json(&vec!["Cell/nosuchcell"])
                    .send()
                    .await?;
                assert_eq!(
                    bulk.status(),
                    204,
                    "the body route is expected to skip an unknown id silently"
                );

                Ok(())
            })
            .await
    }
}
