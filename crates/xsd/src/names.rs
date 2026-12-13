//! What a declaration of an XSD is called in TerminusDB, and what an element
//! of a document is called in XML — the one place the two are worked out.
//!
//! **A class is named in the namespace it was declared in.** A bundle spans
//! several XML namespaces, and MathML's `<annotation>` and NISO-STS's
//! `<annotation>` are different elements that share a spelling. TerminusDB has
//! namespaces for exactly this — a `@context` declares prefixes, and a class
//! id or an instance's `@type` may be written `prefix:Local` — so a class of
//! the bundle's **own** namespace is written bare, resolving against the
//! database's `@schema`, and a class of any other namespace is written with a
//! prefix declared for that namespace.
//!
//! Three things were being conflated where there was one name per local name,
//! and each is answered here or in
//! [`XsdSchema`](crate::schema_model::XsdSchema):
//!
//! 1. **The element's namespace** — the prefix, above.
//! 2. **XSD's two symbol spaces.** A type `foo` and an element `foo` are
//!    unrelated, so an element's anonymous type that would share a named
//!    type's name is called `Foo_element`.
//! 3. **An anonymous type's own namespace**, which is its declaring schema
//!    document's `targetNamespace` and was dropped: it was named after its
//!    element's local name alone.
//!
//! And one that looked like the second and is not: **two local declarations of
//! one name** in one namespace (MathML's three `<semantics>`) are two types,
//! named apart by where each is declared — `Semantics_in_SemanticsCi`.
//!
//! **A class name and an element name are different facts.** Two global
//! elements may share one named type, and an unqualified local element has no
//! namespace while its type is declared in one. So nothing reads an element's
//! name off a class: [`ElementIndex`] records, for every place an element may
//! stand, which element it is and which class an instance of it is — and both
//! directions of the XML round trip go through it.

use crate::schema_model::{XsdSchema, DECLARATION};
use crate::{Result, XsdError};
use heck::ToPascalCase;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use terminusdb_schema::Schema;

/// The namespace of XML Schema itself.
pub const XSD_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema";
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
const XSI_NAMESPACE: &str = "http://www.w3.org/2001/XMLSchema-instance";

/// What a class prefix is called after the prefix of the namespace's names.
///
/// **Two prefixes per namespace, and they must not be one.** The XSD's own
/// prefix (`mml`) is bound to the namespace itself and is what a prefixed
/// *property* — `mml:annotation`, `xlink:href` — resolves against. A *class*
/// has to be named apart per schema as well as per namespace, since two
/// versions of one standard share every namespace they use, so its prefix is
/// bound to an IRI under the schema's own. Binding both to one name would make
/// one of them resolve against the other's IRI.
const CLASS_PREFIX_SUFFIX: &str = "-class";

/// The prefix for the classes of declarations that are in **no** namespace
/// while the bundle has one of its own.
const NO_NAMESPACE: &str = "unqualified";

/// A name in Clark notation, taken apart.
pub fn split_clark(name: &str) -> (Option<&str>, &str) {
    match name.strip_prefix('{').and_then(|rest| rest.split_once('}')) {
        Some((namespace, local)) => (Some(namespace), local),
        None => (None, name),
    }
}

/// The prefixes one namespace has: for its names, and for its classes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Space {
    /// What a property named in this namespace is prefixed with. `None` for no
    /// namespace, whose names are written bare.
    names: Option<String>,
    /// What a class declared in this namespace is prefixed with. `None` for
    /// the bundle's own namespace, whose classes are written bare.
    classes: Option<String>,
}

/// The names of one XSD bundle: a prefix per namespace, and a class id per
/// declaration.
#[derive(Clone, Debug)]
pub struct Names {
    /// The bundle's own namespace: the entry schema's `targetNamespace`.
    own: Option<String>,
    spaces: BTreeMap<Option<String>, Space>,
    /// A type's name as the model writes it → its class id.
    classes: HashMap<String, String>,
    /// The types whose class keeps the type's own spelling: see
    /// [`Names::of`].
    spelled: BTreeSet<String>,
}

impl Names {
    /// Work out every name of `xsd`.
    ///
    /// A name is folded to PascalCase, and a fold is not injective: HL7 v3
    /// declares a complex type `REAL` and a simple type `real` in one
    /// namespace, and both fold to `Real`. Two declarations that fold to one
    /// name each keep their **own spelling** instead — `REAL` and `real` are
    /// two class ids, an id being case-sensitive — which is decided by the
    /// names alone and so does not depend on the order anything was read in.
    /// A spelling that cannot be written as an id as it stands — one with a
    /// hyphen or a full stop in it — keeps the fold, so `part-of-speech`
    /// beside `partOfSpeech` is `PartOfSpeech` beside `partOfSpeech`. Refused
    /// where that still leaves two declarations one name (`part-of-speech`
    /// beside `part.of.speech`), because a class that silently stood for both
    /// would store one as the other. Across namespaces they are two classes
    /// anyway, which is the point.
    pub fn of(xsd: &XsdSchema) -> Result<Self> {
        let own = xsd.target_namespace.clone();

        // Every namespace anything is declared or named in.
        let mut used: BTreeSet<Option<String>> = BTreeSet::new();
        let space = |name: &str| split_clark(name).0.map(str::to_string);
        for complex in &xsd.complex_types {
            used.insert(space(&complex.name));
            for child in complex.child_elements.iter().flatten() {
                used.insert(space(&child.name));
            }
            // An unprefixed attribute is in no namespace and needs no prefix,
            // so only a namespaced one brings a namespace in.
            for namespace in complex.attributes.iter().flatten().filter_map(|attribute| attribute.namespace.as_ref()) {
                used.insert(Some(namespace.clone()));
            }
        }
        for simple in &xsd.simple_types {
            used.insert(space(&simple.name));
        }
        for element in &xsd.root_elements {
            used.insert(space(&element.name));
        }
        used.insert(own.clone());

        // The prefix of a namespace's names: the one every XML document binds,
        // else the one the XSD declares (the first in order, a namespace often
        // having several), else one made here.
        let mut name_prefixes: BTreeMap<String, String> = BTreeMap::from([
            (XSD_NAMESPACE.to_string(), "xsd".to_string()),
            (XML_NAMESPACE.to_string(), "xml".to_string()),
            (XSI_NAMESPACE.to_string(), "xsi".to_string()),
        ]);
        let mut taken: BTreeSet<String> = ["xsd", "xml", "xsi", "xs", "sys", "rdf", "rdfs", "owl", "xdd", "api", "woql"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut declared: Vec<(&String, &String)> = xsd.namespace_prefixes.iter().collect();
        declared.sort();
        for (prefix, uri) in declared {
            if prefix.is_empty() || name_prefixes.contains_key(uri) || taken.contains(prefix) {
                continue;
            }
            name_prefixes.insert(uri.clone(), prefix.clone());
            taken.insert(prefix.clone());
        }
        let fresh = |wanted: String, taken: &mut BTreeSet<String>| -> String {
            let mut name = wanted.clone();
            let mut n = 1;
            while !taken.insert(name.clone()) {
                n += 1;
                name = format!("{wanted}{n}");
            }
            name
        };
        for namespace in used.iter().flatten() {
            if !name_prefixes.contains_key(namespace) {
                let made = fresh("ns".to_string(), &mut taken);
                name_prefixes.insert(namespace.clone(), made);
            }
        }

        let mut spaces = BTreeMap::new();
        for namespace in &used {
            let names = namespace.as_ref().map(|ns| name_prefixes[ns].clone());
            let classes = if *namespace == own {
                None
            } else {
                let wanted = match &names {
                    Some(names) => format!("{names}{CLASS_PREFIX_SUFFIX}"),
                    None => format!("{NO_NAMESPACE}{CLASS_PREFIX_SUFFIX}"),
                };
                Some(fresh(wanted, &mut taken))
            };
            spaces.insert(namespace.clone(), Space { names, classes });
        }

        let mut names = Self { own, spaces, classes: HashMap::new(), spelled: BTreeSet::new() };
        let mut held: BTreeMap<String, String> = BTreeMap::new();
        let generated: Vec<&str> = xsd
            .complex_types
            .iter()
            .map(|complex| complex.name.as_str())
            .chain(xsd.simple_types.iter().filter(|simple| simple.is_generated()).map(|simple| simple.name.as_str()))
            .collect();
        let mut folds: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for name in &generated {
            folds.entry(names.derived(name)).or_default().insert(name);
        }
        for folded in folds.values().filter(|folded| folded.len() > 1) {
            for name in folded {
                let (_, local) = split_clark(name);
                let writable = local.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    && local.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
                if writable {
                    names.spelled.insert(name.to_string());
                }
            }
        }
        for name in generated {
            let id = names.derived(name);
            match held.get(&id) {
                Some(other) if other != name => {
                    return Err(XsdError::ConflictingSchema {
                        name: id,
                        reason: "two declarations of one namespace fold to this one class name, and a class that stood for both would store one as the other".to_string(),
                        first: other.clone(),
                        second: name.to_string(),
                    });
                }
                // The same declaration again: a type reached through two
                // imports is collected twice and is one type.
                Some(_) => {}
                None => {
                    held.insert(id.clone(), name.to_string());
                }
            }
            names.classes.insert(name.to_string(), id);
        }
        Ok(names)
    }

    /// The bundle's own namespace.
    pub fn own(&self) -> Option<&str> {
        self.own.as_deref()
    }

    /// The class id a name would be given, whether or not anything of that
    /// name is declared.
    fn derived(&self, name: &str) -> String {
        let (namespace, local) = split_clark(name);
        let local = match local.split_once(DECLARATION) {
            None if self.spelled.contains(name) => local.to_string(),
            None => local.to_pascal_case(),
            Some((element, "")) => format!("{}_element", element.to_pascal_case()),
            Some((element, place)) => format!("{}_in_{}", element.to_pascal_case(), place.to_pascal_case()),
        };
        match self.spaces.get(&namespace.map(str::to_string)).and_then(|space| space.classes.as_ref()) {
            Some(prefix) => format!("{prefix}:{local}"),
            None => local,
        }
    }

    /// The class of a declared type, by the name the model gives it.
    pub fn class(&self, name: &str) -> Option<&str> {
        self.classes.get(name).map(String::as_str)
    }

    /// The class a reference names: the declared type's, or — for a name
    /// nothing declares — the class it would have. A reference to nothing
    /// then names a class that does not exist, which the server refuses by
    /// name; it does not quietly become some other class.
    pub fn class_of(&self, name: &str) -> String {
        match self.class(name) {
            Some(class) => class.to_string(),
            None => self.derived(name),
        }
    }

    /// The property an **element** is held under: bare in the bundle's own
    /// namespace and in none, prefixed in any other.
    pub fn element_key(&self, element: &str) -> String {
        let (namespace, local) = split_clark(element);
        match namespace {
            Some(ns) if Some(ns) != self.own.as_deref() => self.prefixed(ns, local),
            _ => local.to_string(),
        }
    }

    /// The property an **attribute** is held under: bare in no namespace —
    /// which is what an unprefixed attribute is in — and prefixed in any.
    pub fn attribute_key(&self, namespace: Option<&str>, local: &str) -> String {
        match namespace {
            Some(ns) => self.prefixed(ns, local),
            None => local.to_string(),
        }
    }

    fn prefixed(&self, namespace: &str, local: &str) -> String {
        match self.spaces.get(&Some(namespace.to_string())).and_then(|space| space.names.as_ref()) {
            Some(prefix) => format!("{prefix}:{local}"),
            // A namespace nothing of the bundle is declared in. Its name can
            // only be written bare, and the server then says the class has no
            // such property rather than storing it under a made-up one.
            None => local.to_string(),
        }
    }

    /// Every namespace's name prefix: prefix → the XML namespace it stands for.
    pub fn name_prefixes(&self) -> BTreeMap<String, String> {
        self.spaces
            .iter()
            .filter_map(|(namespace, space)| Some((space.names.clone()?, namespace.clone()?)))
            .collect()
    }

    /// The prefixes a `@context` has to declare for these names to resolve:
    /// each namespace's name prefix, bound to the namespace, and each
    /// namespace's class prefix, bound to an IRI under `root` — the IRI the
    /// database's `@schema` is.
    ///
    /// `as_iri` turns an XML namespace into the IRI a prefix is bound to
    /// (TerminusDB wants an HTTP IRI ending in `#` or `/`).
    pub fn context_prefixes(&self, root: &str, as_iri: impl Fn(&str) -> String) -> Result<BTreeMap<String, String>> {
        let root = root.trim_end_matches(['#', '/']);
        let mut prefixes = BTreeMap::new();
        let mut class_iris: BTreeMap<String, Option<String>> = BTreeMap::new();
        for (namespace, space) in &self.spaces {
            if let (Some(prefix), Some(namespace)) = (&space.names, namespace) {
                prefixes.insert(prefix.clone(), as_iri(namespace));
            }
            if let Some(prefix) = &space.classes {
                let slug = match namespace {
                    Some(namespace) => namespace
                        .replace("://", "/")
                        .replace(':', "/")
                        .trim_end_matches(['#', '/'])
                        .to_string(),
                    None => NO_NAMESPACE.to_string(),
                };
                let iri = format!("{root}/{slug}#");
                if let Some(other) = class_iris.insert(iri.clone(), namespace.clone()) {
                    return Err(XsdError::Parsing(format!(
                        "the namespaces {other:?} and {namespace:?} would name their classes under one IRI ({iri}), so their classes could not be told apart"
                    )));
                }
                prefixes.insert(prefix.clone(), iri);
            }
        }
        Ok(prefixes)
    }
}

/// One element a parent may hold: what it is called in a document, the
/// property its parent holds it under, and the class an instance of it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Variant {
    /// The property of the parent's children union.
    pub key: String,
    /// The element's namespace, as a document writes it.
    pub namespace: Option<String>,
    /// The element's local name.
    pub local: String,
    /// The class an instance of this element is, where it is one. `None` for
    /// an element stored as its text alone.
    pub class: Option<String>,
}

/// Which element stands where: the two facts a class name cannot carry.
///
/// Built from the XSD and never from a class's name, so a document read back
/// out of storage has each element under the name and in the namespace the
/// schema declares for that place.
#[derive(Clone, Debug, Default)]
pub struct ElementIndex {
    own: Option<String>,
    /// prefix → XML namespace, for the names of a document.
    prefixes: BTreeMap<String, String>,
    /// A global element → the class an instance of it is. `None` where two
    /// declarations claim one name and no one of them is *the* element.
    roots: BTreeMap<(Option<String>, String), Option<String>>,
    /// A children union → what it may hold.
    variants: HashMap<String, Vec<Variant>>,
}

impl ElementIndex {
    /// The index of one XSD, against the classes that were generated from it.
    pub fn of(xsd: &XsdSchema, names: &Names, schemas: &[Schema]) -> Self {
        let generated: BTreeSet<&str> = schemas
            .iter()
            .filter_map(|schema| match schema {
                Schema::Class { id, .. } => Some(id.as_str()),
                // An instance of an element is a class. A union, an enum and a
                // one-of are what a property holds, not what an element is.
                Schema::TaggedUnion { .. } | Schema::Enum { .. } | Schema::OneOfClass { .. } => None,
            })
            .collect();
        let class_of = |name: &str| -> Option<String> {
            let class = names.class(name)?;
            generated.contains(class).then(|| class.to_string())
        };

        let mut roots: BTreeMap<(Option<String>, String), Option<String>> = BTreeMap::new();
        for element in &xsd.root_elements {
            let (namespace, local) = split_clark(&element.name);
            let Some(class) = element.type_info.as_ref().and_then(|info| info.name.as_deref()).and_then(class_of) else {
                continue;
            };
            roots
                .entry((namespace.map(str::to_string), local.to_string()))
                .and_modify(|held| {
                    if held.as_deref() != Some(class.as_str()) {
                        *held = None;
                    }
                })
                .or_insert(Some(class));
        }

        let mut variants: HashMap<String, Vec<Variant>> = HashMap::new();
        for complex in &xsd.complex_types {
            let Some(class) = names.class(&complex.name) else { continue };
            let union = format!("{class}Child");
            let held = variants.entry(union).or_default();
            for (key, child) in keyed_children(names, complex.child_elements.as_deref().unwrap_or_default()) {
                let (namespace, local) = split_clark(&child.name);
                // Whether the element is a class at all is its **range's** to
                // say: the server checks an instance against what its parent
                // holds it as, so an element held as a datatype is its text
                // however its own type is declared. Where the range is a
                // class, the instance is the element's own type — a `<title>`
                // held as a `title.class` is a `Title` — or the range itself.
                let class = class_of(&child.element_type)
                    .map(|range| child.own_type.as_deref().and_then(class_of).unwrap_or(range));
                let variant = Variant { key, namespace: namespace.map(str::to_string), local: local.to_string(), class };
                if !held.contains(&variant) {
                    held.push(variant);
                }
            }
        }

        Self { own: names.own.clone(), prefixes: names.name_prefixes(), roots, variants }
    }

    /// Take in the index of another entry point of the same model.
    pub fn merge(&mut self, other: Self) {
        if self.roots.is_empty() && self.variants.is_empty() {
            *self = other;
            return;
        }
        for (prefix, namespace) in other.prefixes {
            self.prefixes.entry(prefix).or_insert(namespace);
        }
        for (name, class) in other.roots {
            self.roots
                .entry(name)
                .and_modify(|held| {
                    if *held != class {
                        *held = None;
                    }
                })
                .or_insert(class);
        }
        for (union, variants) in other.variants {
            let held = self.variants.entry(union).or_default();
            for variant in variants {
                if !held.contains(&variant) {
                    held.push(variant);
                }
            }
        }
    }

    /// The bundle's own namespace.
    pub fn own(&self) -> Option<&str> {
        self.own.as_deref()
    }

    /// The XML namespace a name prefix stands for.
    pub fn namespace_of(&self, prefix: &str) -> Option<&str> {
        self.prefixes.get(prefix).map(String::as_str)
    }

    /// The prefix an attribute in `namespace` is stored under.
    pub fn prefix_of(&self, namespace: &str) -> Option<&str> {
        self.prefixes.iter().find(|(_, held)| held.as_str() == namespace).map(|(prefix, _)| prefix.as_str())
    }

    /// The global element of this name, and the class an instance of it is.
    ///
    /// Asked with the namespace a document gave. A document that gave **none**
    /// is read as naming the one global element of that local name — the
    /// bundle's own first — because a chunk's root is recorded by its local
    /// name; it is refused where that could be more than one.
    pub fn root(&self, namespace: Option<&str>, local: &str) -> std::result::Result<(Option<&str>, &str), String> {
        let exact = self.roots.get_key_value(&(namespace.map(str::to_string), local.to_string()));
        let found = match (exact, namespace) {
            (Some(found), _) => vec![found],
            (None, Some(_)) => Vec::new(),
            (None, None) => {
                let all: Vec<_> = self.roots.iter().filter(|((_, held), _)| held == local).collect();
                match all.iter().find(|((ns, _), _)| *ns == self.own) {
                    Some(own) => vec![*own],
                    None => all,
                }
            }
        };
        match found.as_slice() {
            [((ns, _), Some(class))] => Ok((ns.as_deref(), class.as_str())),
            [(_, None)] => Err(format!("`{local}` is declared more than once with different types, so it is no one element a document could start at")),
            [] => Err(format!("the schema declares no global element `{local}`{}", namespace.map(|ns| format!(" in the namespace `{ns}`")).unwrap_or_default())),
            several => Err(format!(
                "`{local}` is an element of {} namespaces ({}) and the document does not say which",
                several.len(),
                several.iter().map(|((ns, _), _)| format!("{ns:?}")).collect::<Vec<_>>().join(", ")
            )),
        }
    }

    /// The global elements an instance of `class` may be, for a caller that
    /// holds a document and not the name of its root.
    pub fn root_of_class(&self, class: &str) -> Option<(Option<&str>, &str)> {
        self.roots
            .iter()
            .find(|(_, held)| held.as_deref() == Some(class))
            .map(|((namespace, local), _)| (namespace.as_deref(), local.as_str()))
    }

    /// Whether `class` is a children union this index knows.
    pub fn is_union(&self, class: &str) -> bool {
        self.variants.contains_key(class)
    }

    /// What the union `union` holds under `key`.
    pub fn variant(&self, union: &str, key: &str) -> Option<&Variant> {
        self.variants.get(union)?.iter().find(|variant| variant.key == key)
    }

    /// The places of `union` an element of this name may stand in.
    ///
    /// By its exact name first. Failing that, by its local name alone where
    /// that names elements of **one** name only: a document that leaves a
    /// namespace out, or writes one on an unqualified local element, is read
    /// as the element the schema has there, and what is read back carries the
    /// schema's namespace. Several places may answer — the same element
    /// declared twice with two types — and the caller tries each.
    pub fn places(&self, union: &str, namespace: Option<&str>, local: &str) -> Vec<&Variant> {
        let Some(variants) = self.variants.get(union) else { return Vec::new() };
        let exact: Vec<&Variant> = variants
            .iter()
            .filter(|variant| variant.local == local && variant.namespace.as_deref() == namespace)
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        let by_local: Vec<&Variant> = variants.iter().filter(|variant| variant.local == local).collect();
        let names: BTreeSet<Option<&str>> = by_local.iter().map(|variant| variant.namespace.as_deref()).collect();
        if names.len() == 1 { by_local } else { Vec::new() }
    }
}

/// The children of one content model, each with the property it is held
/// under.
///
/// **One property per (element, type)**, which is where the generator and the
/// index must agree and why both call this. An element standing twice in a
/// content model is one property. An element name standing there with **two
/// types** — MathML's `<semantics>` reaches one content model through two
/// groups — is two properties, the second named by its type as well, because
/// one property has one range and keeping either would store one declaration's
/// content as the other's.
/// What stands between an element's property and the class of its second
/// declaration (`mml:semantics~SemanticsInCi`).
///
/// No XML name can contain it, so such a property cannot be mistaken for an
/// element's own, and TerminusDB takes it in a property name. `@` — which is
/// what [`DECLARATION`] marks a declaration with inside this crate — is
/// refused there in the server's own words, `not_a_valid_keyword`: a name
/// holding one is read as a keyword (measured, `tests/tdb_namespaces.rs`).
pub(crate) const SECOND_TYPE: char = '~';

pub(crate) fn keyed_children<'a>(
    names: &Names,
    children: &'a [crate::schema_model::ChildElement],
) -> Vec<(String, &'a crate::schema_model::ChildElement)> {
    let mut keyed: Vec<(String, &crate::schema_model::ChildElement)> = Vec::new();
    for child in children {
        let plain = names.element_key(&child.name);
        let same_type = |held: &crate::schema_model::ChildElement| held.element_type == child.element_type && held.own_type == child.own_type;
        if keyed.iter().any(|(_, held)| held.name == child.name && same_type(held)) {
            continue;
        }
        let key = if keyed.iter().any(|(key, _)| *key == plain) {
            let class = names.class_of(child.own_type.as_deref().unwrap_or(&child.element_type));
            format!("{plain}{SECOND_TYPE}{}", class.rsplit(':').next().unwrap_or(&class))
        } else {
            plain
        };
        keyed.push((key, child));
    }
    keyed
}
