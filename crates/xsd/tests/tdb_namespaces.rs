//! What TerminusDB itself does with a class named in a namespace, asked of a
//! real server. Everything `names.rs` does rests on these answers, so they are
//! asserted rather than remembered.
//!
//! A `@context` binds prefixes; a class id and an instance's `@type` may be
//! written `prefix:Local`. The findings, against v12.1.0-rc3:
//!
//! - A class **id** is taken compressed or as a full IRI, and is the same
//!   class either way: the server compresses what it can.
//! - An instance's `@type` **compressed** is taken, for two classes that share
//!   a local name under two prefixes, for a property of one ranging over the
//!   other, and for subdocuments nested across the two. It reads back
//!   compressed.
//! - An instance's `@type` as a **full IRI** is taken for a flat document and
//!   refused as soon as it holds a subdocument (`ascribed_type_not_subsumed`),
//!   so it is not a form to write.
//! - A **bare** `@type` names a class of the default `@schema` and nothing
//!   else: where the class is in another namespace it is refused
//!   (`ascribed_type_does_not_exist`), it is not looked for by its local name.
//!
//! So: a class of another namespace than the default is written with its
//! prefix, in the schema and on every instance — which is what an earlier,
//! ignored test in `namespace_tests.rs` did not try before concluding that two
//! namespaces need two databases.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use terminusdb_bin::TerminusDBServer;
use terminusdb_client::{DocumentInsertArgs, GetOpts};
use terminusdb_schema::{json::ToJson, Context};

const A: &str = "http://example.com/a#";
const B: &str = "http://example.com/b#";
const S: &str = "http://example.com/s#";

fn context() -> Context {
    Context {
        schema: S.to_string(),
        base: "http://example.com/data/".to_string(),
        prefixes: BTreeMap::from([
            ("xsd".to_string(), "http://www.w3.org/2001/XMLSchema#".to_string()),
            ("a".to_string(), A.to_string()),
            ("b".to_string(), B.to_string()),
        ]),
        documentation: None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Form {
    Compressed,
    Iri,
    Bare,
}

fn written(form: Form, namespace: &str, prefix: &str, local: &str) -> String {
    match form {
        Form::Compressed => format!("{prefix}:{local}"),
        Form::Iri => format!("{namespace}{local}"),
        Form::Bare => local.to_string(),
    }
}

/// Two classes called `Note`, one per namespace, with different properties;
/// `a:Note` ranges over `b:Note` and holds a list of `b:Child`, a union whose
/// one class variant is back in `a`.
fn schema(form: Form) -> Vec<Value> {
    let a_note = written(form, A, "a", "Note");
    let b_note = written(form, B, "b", "Note");
    let a_part = written(form, A, "a", "Part");
    let b_child = written(form, B, "b", "Child");
    vec![
        json!({"@type":"Class","@id":a_note,"@key":{"@type":"Random"},
               "kind":"xsd:string",
               "other":{"@type":"Optional","@class":b_note},
               "parts":{"@type":"List","@class":b_child}}),
        json!({"@type":"Class","@id":b_note,"@key":{"@type":"Random"},"tone":"xsd:integer"}),
        json!({"@type":"Class","@id":a_part,"@key":{"@type":"Random"},"@subdocument":[],"_text":"xsd:string"}),
        json!({"@type":"TaggedUnion","@id":b_child,"@key":{"@type":"Random"},"@subdocument":[],
               "part":a_part,"text":"xsd:string"}),
    ]
}

#[tokio::test]
async fn a_class_in_a_namespace_is_written_with_its_prefix() -> anyhow::Result<()> {
    let server = TerminusDBServer::test_instance().await?;
    for class_form in [Form::Compressed, Form::Iri] {
        for type_form in [Form::Compressed, Form::Iri, Form::Bare] {
            server
                .with_tmp_db("tdb_namespaces", |client, spec| async move {
                    let said = format!("class ids {class_form:?}, instance types {type_form:?}");
                    let args = DocumentInsertArgs::from(spec.clone());
                    let ctx = context().to_json();
                    client.insert_documents(vec![&ctx], args.clone().as_schema()).await?;

                    // The schema is taken in either form.
                    let schema = schema(class_form);
                    client
                        .insert_documents(schema.iter().collect(), args.clone().as_schema())
                        .await
                        .map_err(|e| anyhow::anyhow!("{said}: the schema is taken: {e:#}"))?;

                    let typed = |namespace: &str, prefix: &str, local: &str| written(type_form, namespace, prefix, local);
                    let flat = json!({"@type": typed(B, "b", "Note"), "tone": 7});
                    let flat_taken = client.post_documents(vec![&flat], args.clone()).await;
                    let nested = json!({"@type": typed(A, "a", "Note"), "kind": "aside", "parts": [
                        {"@type": typed(B, "b", "Child"), "text": "hello"},
                        {"@type": typed(B, "b", "Child"), "part": {"@type": typed(A, "a", "Part"), "_text": "x"}}
                    ]});

                    match type_form {
                        Form::Compressed => {
                            let other = flat_taken
                                .map_err(|e| anyhow::anyhow!("{said}: `b:Note` is taken: {e:#}"))?
                                .values()
                                .next()
                                .expect("an id for what was inserted")
                                .id()
                                .to_string();
                            let mut nested = nested;
                            nested["other"] = json!(other);
                            let id = client
                                .post_documents(vec![&nested], args.clone())
                                .await
                                .map_err(|e| anyhow::anyhow!("{said}: `a:Note`, holding subdocuments of both namespaces, is taken: {e:#}"))?
                                .values()
                                .next()
                                .expect("an id for what was inserted")
                                .id()
                                .to_string();

                            // And it reads back as it was written: each class
                            // under its own prefix, the reference across the
                            // two namespaces intact.
                            let mut opts = GetOpts::default();
                            opts.unfold = true;
                            let read = client.get_document(&id, &spec, opts).await?;
                            assert_eq!(read["@type"], "a:Note", "{said}: {read}");
                            assert_eq!(read["kind"], "aside", "{said}: {read}");
                            assert!(read["other"].as_str().is_some_and(|other| other.starts_with("b:Note/")), "{said}: {read}");
                            assert_eq!(read["parts"][0]["@type"], "b:Child", "{said}: {read}");
                            assert_eq!(read["parts"][1]["part"]["@type"], "a:Part", "{said}: {read}");

                            let mut opts = GetOpts::default();
                            opts.unfold = true;
                            let read = client.get_document(&other, &spec, opts).await?;
                            assert_eq!(read["@type"], "b:Note", "{said}: {read}");
                            assert_eq!(read["tone"], 7, "{said}: {read}");
                        }
                        Form::Iri => {
                            flat_taken.map_err(|e| anyhow::anyhow!("{said}: a flat document typed by IRI is taken: {e:#}"))?;
                            let refused = client
                                .post_documents(vec![&nested], args.clone())
                                .await
                                .expect_err("a document typed by IRI that holds a subdocument is refused");
                            let refused = format!("{refused:#}");
                            assert!(refused.contains("ascribed_type_not_subsumed"), "{said}: {refused}");
                        }
                        Form::Bare => {
                            let refused = flat_taken.expect_err("a bare type is a class of the default namespace, and there is no such class there");
                            let refused = format!("{refused:#}");
                            assert!(refused.contains("ascribed_type_does_not_exist"), "{said}: {refused}");
                            assert!(refused.contains(&format!("{S}Note")), "{said}: it was looked for in the default namespace only: {refused}");
                        }
                    }
                    Ok(())
                })
                .await?;
        }
    }
    Ok(())
}

/// The other forms `names.rs` writes: a class prefix bound to an IRI *under*
/// the database's own `@schema` (so two stores sharing an XML namespace still
/// name their classes apart), beside the XSD's own prefix bound to the
/// namespace itself; a prefixed enum as a range; inheritance across the two;
/// a union keyed by a bare and by a prefixed property; and a property named
/// for the declaration it holds (`semantics~…`), which is how one element
/// name standing in one content model with two types is kept as two.
#[tokio::test]
async fn the_forms_a_generated_schema_is_written_in_are_taken() -> anyhow::Result<()> {
    let server = TerminusDBServer::test_instance().await?;
    for schema_iri in ["https://pubb.in/store/x#", "https://pubb.in/store/x/"] {
        server
            .with_tmp_db("tdb_namespaces_forms", |client, spec| async move {
                let args = DocumentInsertArgs::from(spec.clone());
                let ctx = Context {
                    schema: schema_iri.to_string(),
                    base: "https://pubb.in/store/x/data/".to_string(),
                    prefixes: BTreeMap::from([
                        ("xsd".to_string(), "http://www.w3.org/2001/XMLSchema#".to_string()),
                        ("mml".to_string(), "http://www.w3.org/1998/Math/MathML#".to_string()),
                        ("mml-class".to_string(), "https://pubb.in/store/x/http/www.w3.org/1998/Math/MathML#".to_string()),
                    ]),
                    documentation: None,
                }
                .to_json();
                client.insert_documents(vec![&ctx], args.clone().as_schema()).await?;

                let schema = vec![
                    json!({"@type":"Enum","@id":"mml-class:Kind","@value":["a","b"]}),
                    json!({"@type":"Class","@id":"mml-class:Annotation","@key":{"@type":"Random"},"@subdocument":[],
                           "kind":{"@type":"Optional","@class":"mml-class:Kind"},"mml:href":{"@type":"Optional","@class":"xsd:string"},
                           "_text":"xsd:string"}),
                    json!({"@type":"Class","@id":"mml-class:Rich","@inherits":"mml-class:Annotation","@key":{"@type":"Random"},"@subdocument":[],
                           "more":{"@type":"Optional","@class":"xsd:string"}}),
                    json!({"@type":"Class","@id":"Annotation","@key":{"@type":"Random"},"@subdocument":[],
                           "children":{"@type":"List","@class":"AnnotationChild"}}),
                    json!({"@type":"TaggedUnion","@id":"AnnotationChild","@key":{"@type":"Random"},"@subdocument":[],
                           "annotation":"Annotation",
                           "mml:annotation":"mml-class:Annotation",
                           "mml:annotation~Rich":"mml-class:Rich",
                           "text":"xsd:string"}),
                    json!({"@type":"TaggedUnion","@id":"Chunk","@key":{"@type":"Random"},"doc":"Annotation"}),
                ];
                client
                    .insert_documents(schema.iter().collect(), args.clone().as_schema())
                    .await
                    .map_err(|e| anyhow::anyhow!("under {schema_iri}: the schema is taken: {e:#}"))?;

                let chunk = json!({"@type":"Chunk","@id":"Chunk/one","doc":{"@type":"Annotation","children":[
                    {"@type":"AnnotationChild","text":"said"},
                    {"@type":"AnnotationChild","annotation":{"@type":"Annotation","children":[]}},
                    {"@type":"AnnotationChild","mml:annotation":{"@type":"mml-class:Annotation","kind":"a","mml:href":"x","_text":"E"}},
                    {"@type":"AnnotationChild","mml:annotation~Rich":{"@type":"mml-class:Rich","more":"m","_text":"F"}}
                ]}});
                client
                    .post_documents(vec![&chunk], args.clone())
                    .await
                    .map_err(|e| anyhow::anyhow!("under {schema_iri}: the document is taken: {e:#}"))?;

                let mut opts = GetOpts::default();
                opts.unfold = true;
                let read = client.get_document("Chunk/one", &spec, opts).await?;
                let children = &read["doc"]["children"];
                assert_eq!(children[1]["annotation"]["@type"], "Annotation", "{read}");
                assert_eq!(children[2]["mml:annotation"]["@type"], "mml-class:Annotation", "{read}");
                assert_eq!(children[2]["mml:annotation"]["mml:href"], "x", "{read}");
                assert_eq!(children[2]["mml:annotation"]["kind"], "a", "{read}");
                assert_eq!(children[3]["mml:annotation~Rich"]["@type"], "mml-class:Rich", "{read}");
                Ok(())
            })
            .await?;
    }
    Ok(())
}
