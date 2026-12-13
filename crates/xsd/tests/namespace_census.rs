//! Measurement: which class names a bundle's declarations would share.
use heck::ToPascalCase;
use std::collections::BTreeMap;
use terminusdb_xsd::schema_model::XsdSchema;

fn split(name: &str) -> (Option<&str>, &str) {
    match name.strip_prefix('{').and_then(|rest| rest.split_once('}')) {
        Some((ns, local)) => (Some(ns), local),
        None => (None, name),
    }
}

fn census(label: &str, entry: &std::path::Path) {
    let schema = match XsdSchema::from_xsd_file(entry, None::<&str>) {
        Ok(schema) => schema,
        Err(e) => { eprintln!("== {label}: COULD NOT LOAD: {e}"); return; }
    };
    let mut spaces: BTreeMap<Option<String>, usize> = BTreeMap::new();
    let mut wanted: BTreeMap<(Option<String>, String), Vec<String>> = BTreeMap::new();
    let mut blind: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for ct in &schema.complex_types {
        let (ns, local) = split(&ct.name);
        *spaces.entry(ns.map(str::to_string)).or_default() += 1;
        let base = local.split('@').next().unwrap();
        let said = format!("{}{}{}", ct.name, if ct.is_anonymous { " (element)" } else { " (type)" }, ct.declared_in.as_ref().map(|d| format!(" in {d}")).unwrap_or_default());
        wanted.entry((ns.map(str::to_string), local.split('@').map(|p| p.to_pascal_case()).collect::<Vec<_>>().join("@"))).or_default().push(said.clone());
        blind.entry(base.to_pascal_case()).or_default().push(said);
    }
    eprintln!("== {label}: target {:?}, {} complex types in {} namespaces {:?}", schema.target_namespace, schema.complex_types.len(), spaces.len(), spaces);
    for ct in schema.complex_types.iter().filter(|ct| ct.name.contains('@')) {
        eprintln!("   named apart: {} (in {:?})", ct.name, ct.declared_in);
    }
    for ((ns, id), names) in wanted.iter().filter(|(_, names)| names.len() > 1) {
        eprintln!("   STILL ONE NAME {ns:?} {id}: {names:?}");
    }
    for (id, names) in blind.iter().filter(|(_, names)| names.len() > 1) {
        eprintln!("   was one name `{id}`: {names:?}");
    }
}

#[test]
#[ignore = "a measurement, not an assertion"]
fn what_shares_a_name() {
    let kits = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../../kits");
    for (label, entry) in [("gdocs", "gdocs/gdocs.xsd"), ("spl", "spl/SPL.xsd"), ("ffg", "ffg-basisprogramm/ffg-basisprogramm.xsd"), ("theatre", "theatre/theatre.xsd"), ("spec", "application-spec/spec.xsd")] {
        census(label, &kits.join(entry));
    }
    use schemas_niso_sts::{NisoSts, SchemaBundle};
    let dir = tempfile::TempDir::new().unwrap();
    NisoSts::write_to_directory(dir.path()).unwrap();
    census("niso-sts", &dir.path().join("NISO-STS-extended-1-MathML3-XSD/NISO-STS-extended-1-mathml3.xsd"));
    let fixtures = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    for entry in std::fs::read_dir(&fixtures).unwrap().flatten() {
        if entry.path().extension().is_some_and(|e| e == "xsd") {
            census(&entry.file_name().to_string_lossy(), &entry.path());
        }
    }
}
