#![recursion_limit = "512"]
//! `ModelQuery::count()` — a number, without the bodies.
//!
//! The shape of the request is asserted without a server in
//! `query::count_query_tests` (it selects no field at all); what these tests
//! assert is that the number the server answers is the right one, for an
//! unfiltered count, a filtered one, one that matches nothing, and an
//! id-based one — and that `limit`/`offset` are refused rather than quietly
//! counted past.

use serde::{Deserialize, Serialize};
use terminusdb_client::DocumentInsertArgs;
use terminusdb_orm::prelude::*;
use terminusdb_schema::{ToGql, ToTDBInstance};
use terminusdb_schema_derive::TerminusDBModel;
use terminusdb_test::test as db_test;

// Required for the derive macro.
use terminusdb_schema;

#[derive(Debug, Clone, TerminusDBModel)]
#[tdb(key = "Lexical")]
pub struct CountWidget {
    pub name: String,
    pub colour: String,
}

// Hand-written filter: the derive only emits `{Model}Filter` when the
// consuming crate sets TERMINUSDB_DERIVE_FILTERS, as filter_query_test.rs
// does it too.
#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct StringEq {
    pub eq: Option<String>,
}

#[derive(Default, Clone, Debug, Serialize, Deserialize)]
pub struct CountWidgetFilter {
    pub colour: Option<StringEq>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NoOrdering;

impl TdbGQLFilter<CountWidget> for CountWidgetFilter {}
impl TdbGQLOrdering<CountWidget> for NoOrdering {}

impl ToGql for NoOrdering {
    fn to_gql(&self) -> String {
        "{}".to_string()
    }
}
impl ToGql for StringEq {
    fn to_gql(&self) -> String {
        match &self.eq {
            Some(v) => format!("{{eq: {}}}", v.to_gql()),
            None => "{}".to_string(),
        }
    }
}
impl ToGql for CountWidgetFilter {
    fn to_gql(&self) -> String {
        match &self.colour {
            Some(v) => format!("{{colour: {}}}", v.to_gql()),
            None => "{}".to_string(),
        }
    }
}

fn red(colour: &str) -> CountWidgetFilter {
    CountWidgetFilter {
        colour: Some(StringEq {
            eq: Some(colour.to_string()),
        }),
    }
}

#[db_test(db = "orm_count")]
async fn count_answers_without_the_bodies(client: _, spec: _) -> anyhow::Result<()> {
    let args = DocumentInsertArgs::from(spec.clone());
    client.insert_entity_schema::<CountWidget>(args).await?;

    let widgets = [
        ("a", "red"),
        ("b", "red"),
        ("c", "red"),
        ("d", "blue"),
        ("e", "blue"),
    ];
    let args = DocumentInsertArgs::from(spec.clone());
    let mut ids = Vec::new();
    for (name, colour) in widgets {
        let w = CountWidget {
            name: name.to_string(),
            colour: colour.to_string(),
        };
        ids.push(
            client
                .insert_instance(&w, args.clone())
                .await?
                .root_id
                .clone(),
        );
    }

    // Everything of the class, through the server's index path (empty filter).
    let total = CountWidget::query_all()
        .with_client(&client)
        .count(&spec)
        .await?;
    assert_eq!(total, 5, "five widgets were inserted");

    // Filtered — and the same number the two-phase fetch would give, so the
    // count cannot be right-shaped and wrong.
    let reds = CountWidget::query(red("red"))
        .with_client(&client)
        .count(&spec)
        .await?;
    assert_eq!(reds, 3, "three red widgets");
    let fetched = CountWidget::query(red("red"))
        .with_client(&client)
        .execute(&spec)
        .await?;
    assert_eq!(
        fetched.len() as u64,
        reds,
        "count and fetch must agree about the same filter"
    );

    // A filter nothing matches is 0, not an error and not everything.
    let none = CountWidget::query(red("chartreuse"))
        .with_client(&client)
        .count(&spec)
        .await?;
    assert_eq!(none, 0);

    // An id-based query counts how many of the named ids are really there.
    let two_real_one_not: Vec<String> = vec![
        ids[0].clone(),
        ids[1].clone(),
        "CountWidget/nosuchwidget".to_string(),
    ];
    let present = CountWidget::find_all_by_strings(two_real_one_not)
        .with_client(&client)
        .count(&spec)
        .await?;
    assert_eq!(present, 2, "two of the three named ids exist");

    // limit/offset are refused, loudly.
    let refused = CountWidget::query_all()
        .limit(2)
        .with_client(&client)
        .count(&spec)
        .await;
    let err = refused
        .expect_err("count() must refuse a limit")
        .to_string();
    assert!(
        err.contains("limit/offset"),
        "the refusal should name limit/offset, got: {err}"
    );

    Ok(())
}
