use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

use xmlschema::validators::{
    ComplexContent, FormDefault, GlobalType, GroupParticle, Occurs,
    XsdComplexType as RustComplexType, XsdGroup, XsdSchema as RustXsdSchema,
};

/// Deserialize max_occurs where null means Unbounded
mod cardinality_option_de {
    use super::Cardinality;
    use serde::{Deserialize, Deserializer};

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<Cardinality>, D::Error>
    where
        D: Deserializer<'de>,
    {
        // Use Option to handle both null and non-null values
        let opt: Option<Option<u32>> = Option::deserialize(deserializer)?;
        match opt {
            Some(Some(n)) => Ok(Some(Cardinality::Number(n))),
            Some(None) | None => Ok(Some(Cardinality::Unbounded)), // null means unbounded
        }
    }
}

/// Top-level XSD schema representation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdSchema {
    pub target_namespace: Option<String>,
    pub schema_location: Option<String>,
    pub element_form_default: Option<String>,
    pub root_elements: Vec<XsdElement>,
    pub complex_types: Vec<XsdComplexType>,
    pub simple_types: Vec<XsdSimpleType>,
    /// The actual document root element name(s) inferred from the entry point file.
    /// Only these elements should be non-subdocuments when their anonymous types are generated.
    /// Other global elements are just reusable building blocks.
    #[serde(default)]
    pub entry_point_elements: Vec<String>,
    /// Namespace prefix → URI mappings from the XSD file's xmlns: declarations.
    /// Used to construct prefixed TDB property names for namespaced attributes.
    #[serde(default)]
    pub namespace_prefixes: std::collections::HashMap<String, String>,
}

/// XSD element declaration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdElement {
    pub name: String,
    pub qualified_name: String,
    #[serde(rename = "type")]
    pub type_info: Option<XsdTypeInfo>,
    pub min_occurs: Option<u32>,
    #[serde(default, deserialize_with = "cardinality_option_de::deserialize")]
    pub max_occurs: Option<Cardinality>,
    pub nillable: bool,
    pub default: Option<String>,
}

/// Cardinality for max_occurs
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum Cardinality {
    Number(u32),
    Unbounded, // null in JSON means unbounded
}

// Manual Deserialize: `#[serde(untagged)]` with a bare numeric variant cannot
// round-trip serde_json's `arbitrary_precision` number token through serde's
// `Content` buffer. Dispatch on the JSON value shape (null -> Unbounded).
impl<'de> Deserialize<'de> for Cardinality {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error as _;
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Null => Ok(Cardinality::Unbounded),
            serde_json::Value::Number(n) => n
                .as_u64()
                .and_then(|x| u32::try_from(x).ok())
                .map(Cardinality::Number)
                .ok_or_else(|| D::Error::custom("cardinality is not a u32")),
            other => Err(D::Error::custom(format!(
                "cardinality must be a number or null, got {other}"
            ))),
        }
    }
}

/// Type information (inline or reference)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdTypeInfo {
    pub name: Option<String>,
    pub qualified_name: Option<String>,
    pub category: String,
    pub is_complex: bool,
    pub is_simple: bool,
    pub content_model: Option<String>,
    pub attributes: Option<Vec<XsdAttribute>>,
    pub child_elements: Option<Vec<ChildElement>>,
}

/// XSD complex type
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdComplexType {
    pub name: String,
    pub qualified_name: String,
    pub category: String,
    pub is_complex: bool,
    pub is_simple: bool,
    pub content_model: Option<String>,
    pub attributes: Option<Vec<XsdAttribute>>,
    pub child_elements: Option<Vec<ChildElement>>,
    /// True if this is an anonymous inline type definition
    #[serde(default)]
    pub is_anonymous: bool,
    /// For anonymous types, the element this type is declared on, in Clark
    /// notation: the name a **document** uses, so an unqualified local element
    /// has no namespace here even where its declaring schema has one.
    pub element_name: Option<String>,
    /// For the anonymous type of a **local** element, what the element is
    /// declared in — the named group, complex type or element around it. It is
    /// what tells two local declarations of one name apart (MathML declares
    /// `<semantics>` in three groups, with three content models).
    #[serde(default)]
    pub declared_in: Option<String>,
    /// Base type for extension/restriction (XSD inheritance)
    pub base_type: Option<String>,
    /// True if this type has mixed content (text + elements)
    #[serde(default)]
    pub mixed: bool,
    /// True if this type has simple content (text only, possibly with attributes)
    #[serde(default)]
    pub has_simple_content: bool,
}

/// XSD simple type variety - distinguishes atomic, list, and union types
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SimpleTypeVariety {
    /// Atomic type (single value based on primitive)
    Atomic,
    /// List type (space-separated values)
    List,
    /// Union type (choice of member types)
    Union,
}

/// XSD simple type
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdSimpleType {
    pub name: String,
    pub qualified_name: String,
    pub category: String,
    pub base_type: Option<String>,
    pub restrictions: Option<Vec<Restriction>>,
    /// The variety of this simple type (Atomic, List, or Union)
    pub variety: Option<SimpleTypeVariety>,
    /// For List types: the item type name (qualified name)
    pub item_type: Option<String>,
    /// For Union types: the member type names (qualified names)
    pub member_types: Option<Vec<String>>,
}

/// XSD attribute
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XsdAttribute {
    pub name: String,
    /// Namespace URI for namespaced attributes (e.g., "http://www.w3.org/1999/xlink" for xlink:href)
    #[serde(default)]
    pub namespace: Option<String>,
    #[serde(rename = "type")]
    pub attr_type: String,
    #[serde(rename = "use")]
    pub use_type: String, // "required" | "optional" | "prohibited"
    pub default: Option<String>,
}

/// Child element reference
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildElement {
    pub name: String,
    #[serde(rename = "type")]
    pub element_type: String,
    /// The complex type this element is declared with **itself**, where it
    /// has one — as distinct from [`element_type`](Self::element_type), which
    /// is the range its parent holds it in and may be a base of this.
    /// `<title>` declared as an anonymous extension of `title.class` is held
    /// as a `title.class` and *is* a `title`: an instance has to be typed as
    /// the second.
    #[serde(default)]
    pub own_type: Option<String>,
    pub min_occurs: Option<u32>,
    #[serde(default, deserialize_with = "cardinality_option_de::deserialize")]
    pub max_occurs: Option<Cardinality>,
}

/// XSD restriction (for simple types)
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum Restriction {
    Length { value: u32 },
    MinLength { value: u32 },
    MaxLength { value: u32 },
    Pattern { value: String },
    Enumeration { values: Vec<String> },
    MinInclusive { value: String },
    MaxInclusive { value: String },
    MinExclusive { value: String },
    MaxExclusive { value: String },
}


/// Marks a reference to an anonymous complex type that has no name yet.
///
/// An anonymous type's identity is its **declaration**, and a name cannot
/// stand for that: two local elements called `semantics` with two content
/// models are two types. So until every declaration has been seen, a type is
/// referred to by the address of the declaration itself, and
/// [`XsdSchema::name_anonymous_types`] gives each a name once it can tell
/// which of them share one. The marker is a control character, which no XML
/// name can contain.
const ANONYMOUS: char = '\u{1}';

/// Separates an anonymous type's element name from what says which declaration
/// of that name it is (`semantics@semantics-ci`). No NCName contains it, so a
/// name carrying one can never be a name the XSD wrote.
pub const DECLARATION: char = '@';

/// What `@` is followed by where an element's anonymous type would otherwise
/// share its name with a named type: XSD keeps types and elements in two
/// symbol spaces, and a class name has only one. Nothing — `{ns}foo@` — because
/// anything else could be the name of a place a declaration stands in.
pub const ELEMENT_SPACE: &str = "";

fn clark(namespace: Option<&str>, local: &str) -> String {
    match namespace {
        Some(ns) => format!("{{{ns}}}{local}"),
        None => local.to_string(),
    }
}

/// The not-yet-named reference to `ct`, with the name to fall back on.
fn anonymous(ct: &Arc<RustComplexType>, fallback: &str) -> String {
    format!("{ANONYMOUS}{:x}{ANONYMOUS}{fallback}", Arc::as_ptr(ct) as usize)
}

/// Whether an element with this anonymous type is held as a class of the type's own:
/// where it extends nothing, and where it holds text and carries attributes (see
/// `extract_type_from_element`). Every other is held as what it extends.
fn is_a_class_of_its_own(ct: &RustComplexType) -> bool {
    ct.base_type.is_none() || (ct.has_simple_content() && ct.attributes.iter_attributes().next().is_some())
}

/// The two halves of [`anonymous`], if `name` is one.
fn as_anonymous(name: &str) -> Option<(&str, &str)> {
    name.strip_prefix(ANONYMOUS)?.split_once(ANONYMOUS)
}

/// A schema document of a bundle being read, and the bundle's entry schema.
///
/// Reads as the document itself. The entry is there for what a module may
/// take from the schema that imports it: see the group lookup in
/// `extract_group_children_with_full_context`.
#[derive(Clone, Copy)]
struct In<'s> {
    schema: &'s RustXsdSchema,
    entry: &'s RustXsdSchema,
}

impl std::ops::Deref for In<'_> {
    type Target = RustXsdSchema;
    fn deref(&self) -> &RustXsdSchema {
        self.schema
    }
}

impl XsdSchema {
    /// The anonymous type of `element`, declared in `schema`, as a complex
    /// type that is yet to be named.
    ///
    /// **The namespace is the declaring schema document's**, and that is the
    /// whole of conflation 3: an anonymous type was named after its element's
    /// *local* name and so carried no namespace at all, though the element is
    /// declared in a document with a `targetNamespace`. An unqualified local
    /// element has no namespace as an element and is still declared *in* one.
    fn anonymous_type(
        element: &xmlschema::namespaces::QName,
        ct: &Arc<RustComplexType>,
        schema: In<'_>,
        declared_in: Option<&str>,
    ) -> XsdComplexType {
        let declaring = element.namespace.as_deref().or(schema.target_namespace.as_deref());
        let name = anonymous(ct, &clark(declaring, &element.local_name));
        let mut complex = Self::extract_complex_type(&name, ct, schema);
        complex.is_anonymous = true;
        complex.element_name = Some(element.to_string());
        complex.declared_in = declared_in.map(str::to_string);
        complex
    }

    /// Give every anonymous type its name, and write that name wherever the
    /// type was referred to.
    ///
    /// One declaration of a name is called by it (`{ns}table`). Several
    /// declarations of one name that say **the same thing** share it — which
    /// is the legitimate collapse, made here where "the same" can still be
    /// read off the declaration. Several that say different things are named
    /// apart by where each is declared (`{ns}semantics@semantics-ci`), and two
    /// that cannot be told apart even so are refused. A name a **named type**
    /// already has is not taken either: the element's type becomes
    /// `{ns}foo@`, because a type `foo` and an element `foo` are
    /// unrelated in XSD.
    fn name_anonymous_types(
        root_elements: &mut [XsdElement],
        complex_types: &mut Vec<XsdComplexType>,
        simple_types: &[XsdSimpleType],
    ) -> crate::Result<()> {
        use std::collections::{BTreeMap, HashMap, HashSet};

        // One complex type per declaration. A group reached through several
        // references gives the same declaration several times; the one kept
        // is the one that says most exactly where it is declared.
        let mut kept: HashMap<String, usize> = HashMap::new();
        let mut unique: Vec<XsdComplexType> = Vec::new();
        for complex in complex_types.drain(..) {
            if as_anonymous(&complex.name).is_none() {
                unique.push(complex);
                continue;
            }
            match kept.get(&complex.name) {
                None => {
                    kept.insert(complex.name.clone(), unique.len());
                    unique.push(complex);
                }
                Some(&at) => {
                    let held = &mut unique[at];
                    let better = match (&held.declared_in, &complex.declared_in) {
                        (Some(held), Some(new)) => new < held,
                        // Reached as a global declaration: that is what it is.
                        (Some(_), None) => true,
                        (None, _) => false,
                    };
                    if better {
                        held.declared_in = complex.declared_in;
                    }
                }
            }
        }
        *complex_types = unique;

        let named: HashSet<String> = complex_types
            .iter()
            .filter(|ct| as_anonymous(&ct.name).is_none())
            .map(|ct| ct.name.clone())
            .chain(simple_types.iter().map(|st| st.name.clone()))
            .collect();

        // What a declaration says, with its own name left out: two that are
        // equal here are one type under two addresses.
        let says = |ct: &XsdComplexType| -> String {
            serde_json::json!([
                ct.content_model, ct.attributes, ct.child_elements, ct.base_type, ct.mixed, ct.has_simple_content
            ])
            .to_string()
        };

        let mut by_name: BTreeMap<String, Vec<&XsdComplexType>> = BTreeMap::new();
        for ct in complex_types.iter() {
            if let Some((_, wanted)) = as_anonymous(&ct.name) {
                by_name.entry(wanted.to_string()).or_default().push(ct);
            }
        }

        let mut names: HashMap<String, String> = HashMap::new();
        for (wanted, declarations) in &by_name {
            let mut readings: BTreeMap<String, Vec<&XsdComplexType>> = BTreeMap::new();
            for ct in declarations {
                readings.entry(says(ct)).or_default().push(ct);
            }
            let plain = if named.contains(wanted.as_str()) {
                format!("{wanted}{DECLARATION}{ELEMENT_SPACE}")
            } else {
                wanted.clone()
            };
            if readings.len() == 1 {
                for ct in declarations {
                    names.insert(ct.name.clone(), plain.clone());
                }
                continue;
            }
            let mut taken: BTreeMap<String, &str> = BTreeMap::new();
            for (reading, same) in &readings {
                // The global declaration is the element's own; a local one is
                // named after the smallest place it is declared in, so the
                // name does not depend on the order anything was visited in.
                let name = if same.iter().any(|ct| ct.declared_in.is_none()) {
                    plain.clone()
                } else {
                    let place = same.iter().filter_map(|ct| ct.declared_in.as_deref()).min().expect("no declaration here is global");
                    format!("{wanted}{DECLARATION}{place}")
                };
                if let Some(other) = taken.insert(name.clone(), reading) {
                    return Err(crate::XsdError::ConflictingSchema {
                        name: name.clone(),
                        reason: "two declarations of this element have different anonymous types and nothing tells them apart: they are declared in the same place".to_string(),
                        first: other.to_string(),
                        second: reading.clone(),
                    });
                }
                for ct in same {
                    names.insert(ct.name.clone(), name.clone());
                }
            }
        }

        // A reference to a declaration nothing collected falls back on the
        // name it would have had: it then names a class that does not exist,
        // which the server says, rather than somebody else's class.
        let resolve = |name: &mut String| {
            if let Some((_, fallback)) = as_anonymous(name) {
                *name = match names.get(name.as_str()) {
                    Some(given) => given.clone(),
                    None if named.contains(fallback) => format!("{fallback}{DECLARATION}{ELEMENT_SPACE}"),
                    None => fallback.to_string(),
                };
            }
        };
        let resolve_children = |children: &mut Option<Vec<ChildElement>>| {
            for child in children.iter_mut().flatten() {
                resolve(&mut child.element_type);
                if let Some(own) = child.own_type.as_mut() {
                    resolve(own);
                }
            }
        };
        let mut renamed: Vec<(String, String)> = Vec::new();
        for ct in complex_types.iter() {
            if as_anonymous(&ct.name).is_some() {
                let mut name = ct.name.clone();
                resolve(&mut name);
                renamed.push((ct.name.clone(), name));
            }
        }
        drop(by_name);
        for ct in complex_types.iter_mut() {
            resolve_children(&mut ct.child_elements);
        }
        for element in root_elements.iter_mut() {
            if let Some(info) = element.type_info.as_mut() {
                for name in [info.name.as_mut(), info.qualified_name.as_mut()].into_iter().flatten() {
                    resolve(name);
                }
                resolve_children(&mut info.child_elements);
            }
        }
        let renamed: HashMap<String, String> = renamed.into_iter().collect();
        for ct in complex_types.iter_mut() {
            if let Some(name) = renamed.get(&ct.name) {
                ct.name = name.clone();
                ct.qualified_name = name.clone();
            }
        }
        // Declarations that say the same thing now carry one name: one of
        // them is the type.
        let mut seen: HashSet<String> = HashSet::new();
        complex_types.retain(|ct| !ct.is_anonymous || seen.insert(ct.name.clone()));
        Ok(())
    }
}

impl XsdSchema {
    /// Parse an XSD schema from a file path using the pure Rust xmlschema library
    ///
    /// # Arguments
    ///
    /// * `path` - Path to the XSD schema file
    /// * `catalog_path` - Optional path to XML catalog file for URN resolution.
    ///   The catalog maps URN-based schemaLocation values (like those used in DITA 1.3)
    ///   to actual file paths.
    pub fn from_xsd_file(
        path: impl AsRef<Path>,
        catalog_path: Option<impl AsRef<Path>>,
    ) -> crate::Result<Self> {
        let path = path.as_ref();

        // Parse the schema using xmlschema-rs with optional catalog support
        let rust_schema =
            RustXsdSchema::from_file_with_catalog(path, catalog_path.as_ref().map(|p| p.as_ref()))?;

        // Extract data from the parsed schema, including imports
        Self::from_rust_schema_with_imports(&rust_schema, path)
    }

    /// Convert a parsed Rust schema to our representation, including imported schemas
    fn from_rust_schema_with_imports(entry: &RustXsdSchema, path: &Path) -> crate::Result<Self> {
        let schema = In { schema: entry, entry };
        let target_namespace = schema.target_namespace.clone();
        let schema_location = Some(path.to_string_lossy().to_string());
        let element_form_default = Some(match schema.element_form_default {
            FormDefault::Qualified => "qualified".to_string(),
            FormDefault::Unqualified => "unqualified".to_string(),
        });

        // Extract root elements from main schema
        let mut root_elements = Vec::new();
        for (qname, elem) in schema.elements() {
            let element = Self::extract_element(&qname.to_string(), elem, schema);
            root_elements.push(element);
        }

        // Extract complex and simple types from main schema
        let mut complex_types = Vec::new();
        let mut simple_types = Vec::new();

        for (qname, global_type) in schema.types() {
            match global_type {
                GlobalType::Complex(ct) => {
                    let complex = Self::extract_complex_type(&qname.to_string(), ct, schema);
                    complex_types.push(complex);
                }
                GlobalType::Simple(st) => {
                    let simple = Self::extract_simple_type(&qname.to_string(), st);
                    simple_types.push(simple);
                }
            }
        }

        // Extract anonymous complex types from main schema's element declarations
        for (qname, elem) in schema.elements() {
            if let xmlschema::validators::ElementType::Complex(ct) = &elem.element_type {
                if ct.name.is_none() {
                    complex_types.push(Self::anonymous_type(qname, ct, schema, None));
                }
            }
        }

        Self::collect_local_anonymous_types(schema, &mut complex_types);

        // Process imported schemas to extract their elements and types
        // This ensures elements from external namespaces (MathML, XInclude, TBX, etc.) are available
        //
        // We use the already-loaded import.schema from the XsdSchema parsing, rather than
        // re-parsing (which would cause stack overflow on deeply nested schemas like SPL).
        for (_ns, import) in &schema.imports {
            // Use the already-loaded schema if available
            if let Some(imported_schema) = &import.schema {
                let imported_schema = In { schema: imported_schema, entry };
                // Extract elements from imported schema
                for (qname, elem) in imported_schema.elements() {
                    let element = Self::extract_element(&qname.to_string(), elem, imported_schema);
                    root_elements.push(element);
                }

                // Extract types from imported schema
                for (qname, global_type) in imported_schema.types() {
                    match global_type {
                        GlobalType::Complex(ct) => {
                            let complex =
                                Self::extract_complex_type(&qname.to_string(), ct, imported_schema);
                            complex_types.push(complex);
                        }
                        GlobalType::Simple(st) => {
                            let simple = Self::extract_simple_type(&qname.to_string(), st);
                            simple_types.push(simple);
                        }
                    }
                }

                // Extract anonymous complex types from imported elements
                for (qname, elem) in imported_schema.elements() {
                    if let xmlschema::validators::ElementType::Complex(ct) = &elem.element_type {
                        if ct.name.is_none() {
                            complex_types.push(Self::anonymous_type(qname, ct, imported_schema, None));
                        }
                    }
                }

                // Extract LOCAL elements from groups
                // Some schemas (like MathML) define elements inside groups, not as global elements
                // e.g., the `semantics` element is defined inside the `semantics` group
                //
                // Before the text types below, which reach the same local
                // declarations through whatever refers to their group: a
                // declaration is named by where it is declared.
                Self::extract_local_elements_from_groups(
                    imported_schema,
                    &mut root_elements,
                    &mut complex_types,
                );

                Self::collect_local_anonymous_types(imported_schema, &mut complex_types);
            }
        }

        // Infer entry point elements from main schema only
        let mut entry_point_elements: Vec<String> = schema
            .elements()
            .filter_map(|(qname, elem)| {
                if let xmlschema::validators::ElementType::Complex(ct) = &elem.element_type {
                    if ct.name.is_none() {
                        return Some(qname.local_name.to_lowercase());
                    }
                }
                None
            })
            .collect();

        if entry_point_elements.is_empty() {
            entry_point_elements = Self::infer_entry_point_elements(path);
        }

        // Collect namespace prefix→URI mappings from the XSD's xmlns: declarations
        let namespace_prefixes = schema.source.namespaces.clone();

        Self::name_anonymous_types(&mut root_elements, &mut complex_types, &simple_types)?;

        Ok(Self {
            target_namespace,
            schema_location,
            element_form_default,
            root_elements,
            complex_types,
            simple_types,
            entry_point_elements,
            namespace_prefixes,
        })
    }

    /// Infer entry point element names from the XSD file path.
    ///
    /// DITA and similar XSD bundles often use naming conventions:
    /// - `basetopic.xsd` → `topic` is the document root
    /// - `map.xsd` → `map` is the document root
    /// - `concept.xsd` → `concept` is the document root
    ///
    /// This helps distinguish true document roots from globally-declared reusable elements.
    fn infer_entry_point_elements(path: &Path) -> Vec<String> {
        let mut elements = Vec::new();

        if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
            // Strip common prefixes like "base" (e.g., "basetopic" → "topic")
            let name = stem.strip_prefix("base").unwrap_or(stem).to_lowercase();

            // The element name is the file name without prefix
            if !name.is_empty() {
                elements.push(name);
            }
        }

        elements
    }

    /// Extract element information
    fn extract_element(
        qname: &str,
        elem: &Arc<xmlschema::validators::XsdElement>,
        schema: In<'_>,
    ) -> XsdElement {
        let type_info = Self::extract_element_type(qname, &elem.element_type, schema);

        XsdElement {
            name: qname.to_string(),
            qualified_name: qname.to_string(),
            type_info: Some(type_info),
            min_occurs: Some(elem.occurs.min),
            max_occurs: Some(occurs_to_cardinality(&elem.occurs)),
            nillable: elem.nillable,
            default: elem.default.clone(),
        }
    }

    /// Extract local elements defined inside groups
    ///
    /// Some schemas (like MathML) define elements as local declarations inside groups
    /// rather than as global elements. For example, the `semantics` element in MathML
    /// is defined inside the `semantics` group.
    ///
    /// This function walks through all groups in a schema and extracts local element
    /// declarations as if they were global elements.
    /// Collect the anonymous types of **local** elements that a class is made of, so
    /// that what [`Self::extract_type_from_element`] refers to is there.
    ///
    /// The anonymous types of *global* elements are collected above, and those inside
    /// named groups of an import by [`Self::extract_local_elements_from_groups`]; an
    /// element declared in the content model of a complex type is in neither. Of those
    /// only the types that hold text and carry attributes were collected here, and only
    /// one level down. The rest was referred to and was not there, and a server refuses
    /// the whole of a schema for one such reference: no publication could be stored of
    /// one whose elements hold elements declared in place.
    ///
    /// A type inside another anonymous one is named by the way to it, so that two
    /// `Position`s in two elements of one type are told apart.
    fn collect_local_anonymous_types(schema: In<'_>, complex_types: &mut Vec<XsdComplexType>) {
        use xmlschema::validators::complex_types::ComplexContent;
        use xmlschema::validators::groups::GroupParticle;

        struct Walk<'s> {
            schema: In<'s>,
            /// And whether it is a text type of the first level.
            found: Vec<(XsdComplexType, bool)>,
            /// What was looked into, by declaration: a type can hold itself.
            entered: std::collections::HashSet<*const RustComplexType>,
        }

        impl Walk<'_> {
            fn particles(&mut self, particles: &[GroupParticle], owner: &str, first: bool, depth: usize) {
                // A content model can reach itself through a group; the depth is the
                // guard, as it is elsewhere in this file.
                if depth > 24 {
                    return;
                }
                for particle in particles {
                    match particle {
                        GroupParticle::Element(ep) => {
                            let Some(elem) = &ep.element_decl else { continue };
                            let xmlschema::validators::ElementType::Complex(ct) = &elem.element_type else { continue };
                            if ct.name.is_some() || !is_a_class_of_its_own(ct) {
                                continue;
                            }
                            let always = first && ct.has_simple_content();
                            self.found.push((XsdSchema::anonymous_type(&ep.name, ct, self.schema, Some(owner)), always));
                            if !self.entered.insert(Arc::as_ptr(ct)) {
                                continue;
                            }
                            if let ComplexContent::Group(group) = &ct.content {
                                self.particles(&group.particles, &format!("{owner}-{}", ep.name.local_name), false, depth + 1);
                            }
                        }
                        GroupParticle::Group(nested) => self.particles(&nested.particles, owner, first, depth + 1),
                        // A wildcard declares no element, so it holds no such type.
                        GroupParticle::Any(_) => {}
                    }
                }
            }
        }

        let mut models: Vec<_> = schema
            .types()
            .filter_map(|(name, global)| match global {
                xmlschema::validators::GlobalType::Complex(ct) => Some((name.local_name.clone(), ct.clone())),
                xmlschema::validators::GlobalType::Simple(_) => None,
            })
            .chain(schema.elements().filter_map(|(name, elem)| match &elem.element_type {
                xmlschema::validators::ElementType::Complex(ct) => Some((name.local_name.clone(), ct.clone())),
                _ => None,
            }))
            .collect();
        // The schema's own map has no order, and a name must not depend on one.
        models.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut walk = Walk { schema, found: Vec::new(), entered: Default::default() };
        for (owner, ct) in models {
            if let ComplexContent::Group(group) = &ct.content {
                walk.particles(&group.particles, &owner, true, 0);
            }
        }
        // Each is the declaration it is; `name_anonymous_types` keeps one per
        // declaration and names it by the smallest place it was reached from. One
        // that its group has named already keeps that name, or what is stored under
        // it is lost; a text type of the first level has always taken part.
        let named: std::collections::HashSet<String> = complex_types.iter().map(|ct| ct.name.clone()).collect();
        complex_types.extend(
            walk.found
                .into_iter()
                .filter(|(ct, always)| *always || !named.contains(&ct.name))
                .map(|(ct, _)| ct),
        );
    }

    fn extract_local_elements_from_groups(
        schema: In<'_>,
        root_elements: &mut Vec<XsdElement>,
        complex_types: &mut Vec<XsdComplexType>,
    ) {
        use xmlschema::validators::groups::GroupParticle;

        // Helper to recursively extract local elements from group particles.
        //
        // A local element is declared in exactly one named group, and that is
        // the place it is named by (`group`); reaching it again through a
        // reference from another group is the same declaration.
        fn extract_from_particles(
            particles: &[GroupParticle],
            schema: In<'_>,
            group: &str,
            root_elements: &mut Vec<XsdElement>,
            complex_types: &mut Vec<XsdComplexType>,
        ) {
            for particle in particles {
                match particle {
                    GroupParticle::Element(ep) => {
                        // If this element particle has element_decl, it's a local element
                        if let Some(elem) = &ep.element_decl {
                            // Extract as a root element
                            let element =
                                XsdSchema::extract_element(&ep.name.to_string(), elem, schema);
                            root_elements.push(element);

                            // Also extract anonymous complex type if present
                            if let xmlschema::validators::ElementType::Complex(ct) =
                                &elem.element_type
                            {
                                if ct.name.is_none() {
                                    complex_types.push(XsdSchema::anonymous_type(&ep.name, ct, schema, Some(group)));
                                }
                            }
                        }
                    }
                    GroupParticle::Group(nested_group) => {
                        // A reference to another named group is that group's
                        // declarations, not this one's: it is visited under
                        // its own name. An inline compositor is this group's.
                        if nested_group.group_ref.is_some() {
                            continue;
                        }
                        extract_from_particles(
                            &nested_group.particles,
                            schema,
                            group,
                            root_elements,
                            complex_types,
                        );
                    }
                    GroupParticle::Any(_) => {
                        // Wildcards don't have local elements
                    }
                }
            }
        }

        // Iterate over all groups in the schema, in the order of their names:
        // the schema's own map has no order, and what is generated from this
        // must not depend on one.
        let mut groups: Vec<_> = schema.groups().collect();
        groups.sort_by(|(a, _), (b, _)| a.to_string().cmp(&b.to_string()));
        for (qname, group) in groups {
            extract_from_particles(&group.particles, schema, &qname.local_name, root_elements, complex_types);
        }
    }

    /// Extract type information from an element type
    fn extract_element_type(
        element: &str,
        elem_type: &xmlschema::validators::ElementType,
        schema: In<'_>,
    ) -> XsdTypeInfo {
        match elem_type {
            xmlschema::validators::ElementType::Complex(ct) => {
                let (child_elements, content_model) =
                    Self::extract_content_model(&ct.content, schema);
                let attributes = Self::extract_attributes(&ct.attributes);

                // An anonymous type is named by its declaration, resolved in
                // `name_anonymous_types`; it is usually the element's own name
                // and not always, which is why it is said here and not left
                // for a reader to assume.
                let name = match &ct.name {
                    Some(name) => name.to_string(),
                    None => anonymous(ct, element),
                };
                XsdTypeInfo {
                    name: Some(name.clone()),
                    qualified_name: Some(name),
                    category: "XsdComplexType".to_string(),
                    is_complex: true,
                    is_simple: false,
                    content_model,
                    attributes: Some(attributes),
                    child_elements: Some(child_elements),
                }
            }
            xmlschema::validators::ElementType::Simple(st) => XsdTypeInfo {
                name: st.name().map(|q| q.to_string()),
                qualified_name: st.name().map(|q| q.to_string()),
                category: "XsdSimpleType".to_string(),
                is_complex: false,
                is_simple: true,
                content_model: None,
                attributes: None,
                child_elements: None,
            },
            xmlschema::validators::ElementType::Any => XsdTypeInfo {
                name: Some("xs:anyType".to_string()),
                qualified_name: Some("{http://www.w3.org/2001/XMLSchema}anyType".to_string()),
                category: "XsdAnyType".to_string(),
                is_complex: false,
                is_simple: false,
                content_model: None,
                attributes: None,
                child_elements: None,
            },
        }
    }

    /// Extract complex type information
    fn extract_complex_type(
        qname: &str,
        ct: &Arc<RustComplexType>,
        schema: In<'_>,
    ) -> XsdComplexType {
        let (child_elements, content_model) = Self::extract_content_model(&ct.content, schema);
        let attributes = Self::extract_attributes(&ct.attributes);

        // Extract base type for inheritance (XSD extension/restriction)
        let base_type = ct.base_type.as_ref().map(|q| q.to_string());

        // Check for mixed content and simple content
        let mixed = ct.mixed;
        let has_simple_content = ct.has_simple_content();

        XsdComplexType {
            name: qname.to_string(),
            qualified_name: qname.to_string(),
            category: "XsdComplexType".to_string(),
            is_complex: true,
            is_simple: false,
            content_model,
            attributes: Some(attributes),
            child_elements: Some(child_elements),
            is_anonymous: false,
            element_name: None,
            declared_in: None,
            base_type,
            mixed,
            has_simple_content,
        }
    }

    /// Extract content model (child elements and model type)
    fn extract_content_model(
        content: &ComplexContent,
        schema: In<'_>,
    ) -> (Vec<ChildElement>, Option<String>) {
        match content {
            ComplexContent::Group(group) => {
                // Check if group is empty (no particles)
                if group.is_empty() {
                    (vec![], Some("EmptyContent".to_string()))
                } else {
                    // Start with parent_optional=false (root level is not optional)
                    let children = Self::extract_group_children_with_context(group, false, schema);
                    let model = Some(format!("{:?}", group.model));
                    (children, model)
                }
            }
            ComplexContent::Simple(_) => (vec![], Some("SimpleContent".to_string())),
        }
    }

    /// Extract children from a model group with parent optionality and cardinality context
    ///
    /// When a parent compositor (choice/sequence) has minOccurs=0, all children
    /// are effectively optional, regardless of their own minOccurs setting.
    ///
    /// When a parent group has maxOccurs="unbounded", all children inside can
    /// appear multiple times, so they inherit the unbounded cardinality.
    fn extract_group_children_with_context(
        group: &Arc<XsdGroup>,
        parent_optional: bool,
        schema: In<'_>,
    ) -> Vec<ChildElement> {
        Self::extract_group_children_with_full_context(group, parent_optional, None, schema)
    }

    /// Internal helper that also propagates parent maxOccurs
    fn extract_group_children_with_full_context(
        group: &Arc<XsdGroup>,
        parent_optional: bool,
        parent_max_occurs: Option<&Cardinality>,
        schema: In<'_>,
    ) -> Vec<ChildElement> {
        let mut children = Vec::new();

        // If this group itself is optional (minOccurs=0), children are effectively optional
        let is_optional = parent_optional || group.occurs.min == 0;

        // If this group has maxOccurs > 1 or unbounded, propagate to children
        let this_group_max = occurs_to_cardinality(&group.occurs);
        let effective_parent_max = match (parent_max_occurs, &this_group_max) {
            // Parent is unbounded -> all descendants are unbounded
            (Some(Cardinality::Unbounded), _) => Some(Cardinality::Unbounded),
            // This group is unbounded -> descendants inherit it
            (_, Cardinality::Unbounded) => Some(Cardinality::Unbounded),
            // This group has max > 1 -> descendants can repeat
            (_, Cardinality::Number(n)) if *n > 1 => Some(this_group_max.clone()),
            // Use parent's max if available
            (Some(pm), _) => Some(pm.clone()),
            // No repetition from parents
            (None, _) => None,
        };

        // If this group is a reference to another group (xs:group ref="..."),
        // resolve it and use the referenced group's particles
        //
        // The group is looked for in the schema document being read and then
        // in the **bundle's entry schema**. A module of another namespace may
        // refer to a group of the schema that imports it — NISO-STS's CALS
        // module takes the whole content model of `oasis:table`, `tgroup`,
        // `row` and `entry` from groups the main schema declares in no
        // namespace — and read against the module alone such a reference
        // found nothing, so every CALS element was extracted as holding
        // nothing at all. What the group holds is then the entry schema's to
        // resolve, since that is where it is declared.
        let (particles, schema): (&Vec<GroupParticle>, In<'_>) = if let Some(ref group_ref) = group.group_ref {
            fn named<'s>(schema: &'s RustXsdSchema, local: &str) -> Option<&'s Arc<XsdGroup>> {
                // Match by local name (group_ref may or may not have namespace)
                schema.groups().find(|(qname, _)| qname.local_name == local).map(|(_, group)| group)
            }
            match (named(schema.schema, &group_ref.local_name), named(schema.entry, &group_ref.local_name)) {
                (Some(referenced), _) => (&referenced.particles, schema),
                (None, Some(referenced)) => (&referenced.particles, In { schema: schema.entry, entry: schema.entry }),
                // Group reference not found, use this group's particles (likely empty)
                (None, None) => (&group.particles, schema),
            }
        } else {
            (&group.particles, schema)
        };

        for particle in particles {
            match particle {
                GroupParticle::Element(ep) => {
                    let name = ep.name.to_string();

                    // Try to get the type name from the element declaration
                    // Priority order:
                    // 1. Local element declaration (element_decl)
                    // 2. Global element lookup via element_ref or name
                    // 3. Error if not found (only xs:any should map to anyType)
                    let element_type = Self::resolve_element_type(ep, schema);
                    let own_type = Self::own_type(ep, schema);

                    // Effective minOccurs: if parent is optional, this is optional
                    let effective_min = if is_optional { 0 } else { ep.occurs.min };

                    // Effective maxOccurs: if parent allows repetition, element can repeat
                    let element_max = occurs_to_cardinality(&ep.occurs);
                    let effective_max = match (&effective_parent_max, &element_max) {
                        // Parent is unbounded -> element can repeat
                        (Some(Cardinality::Unbounded), _) => Cardinality::Unbounded,
                        // Element itself is unbounded
                        (_, Cardinality::Unbounded) => Cardinality::Unbounded,
                        // Parent has max > 1, use parent's max (group can repeat)
                        (Some(Cardinality::Number(pm)), _) if *pm > 1 => Cardinality::Unbounded,
                        // No parent repetition, use element's own max
                        (_, em) => em.clone(),
                    };

                    children.push(ChildElement {
                        name,
                        element_type,
                        own_type,
                        min_occurs: Some(effective_min),
                        max_occurs: Some(effective_max),
                    });
                }
                GroupParticle::Group(nested) => {
                    // Recursively extract children, propagating both optionality and max occurs
                    children.extend(Self::extract_group_children_with_full_context(
                        nested,
                        is_optional,
                        effective_parent_max.as_ref(),
                        schema,
                    ));
                }
                GroupParticle::Any(_) => {
                    // Wildcard elements (xs:any) - these are the ONLY case for xs:anyType
                    children.push(ChildElement {
                        name: "##any".to_string(),
                        element_type: "xs:anyType".to_string(),
                        own_type: None,
                        min_occurs: Some(0),
                        max_occurs: Some(Cardinality::Unbounded),
                    });
                }
            }
        }

        children
    }

    /// Resolve element type from an ElementParticle
    ///
    /// Tries in order:
    /// 1. Local element declaration (element_decl)
    /// 2. Global element lookup via element_ref
    /// 3. Global element lookup via element name
    ///
    /// Returns an error marker if element cannot be resolved.
    fn resolve_element_type(
        ep: &xmlschema::validators::groups::ElementParticle,
        schema: In<'_>,
    ) -> String {
        // Try local element declaration first
        if let Some(elem) = ep.element() {
            return Self::extract_type_from_element(elem);
        }

        // Try to look up by element_ref
        if let Some(ref_qname) = &ep.element_ref {
            if let Some(elem) = schema.lookup_element(ref_qname) {
                return Self::extract_type_from_element(elem);
            }
        }

        // Try to look up by element name (common case for group references)
        if let Some(elem) = schema.lookup_element(&ep.name) {
            return Self::extract_type_from_element(elem);
        }

        // Element not found - this is an error condition
        // Mark with special prefix so we can detect unresolved elements
        format!("UNRESOLVED:{}", ep.name.to_string())
    }

    /// The complex type the element of a particle is declared with itself.
    /// See [`ChildElement::own_type`].
    fn own_type(
        ep: &xmlschema::validators::groups::ElementParticle,
        schema: In<'_>,
    ) -> Option<String> {
        let elem = ep
            .element()
            .or_else(|| ep.element_ref.as_ref().and_then(|name| schema.lookup_element(name)))
            .or_else(|| schema.lookup_element(&ep.name))?;
        match &elem.element_type {
            xmlschema::validators::ElementType::Complex(ct) => Some(match &ct.name {
                Some(name) => name.to_string(),
                None => anonymous(ct, &elem.name.to_string()),
            }),
            // A simple type is a value and `xs:anyType` is anything: neither
            // is a class an instance could be typed as.
            xmlschema::validators::ElementType::Simple(_) | xmlschema::validators::ElementType::Any => None,
        }
    }

    /// Extract type information from an XsdElement
    ///
    /// For elements with anonymous complex types, we use the element name as the type.
    /// This corresponds to how we generate TerminusDB schemas: elements with inline
    /// complex types get their own schema class named after the element (PascalCase).
    fn extract_type_from_element(elem: &Arc<xmlschema::validators::XsdElement>) -> String {
        // First try the type_name reference
        if let Some(type_name) = &elem.type_name {
            return type_name.to_string();
        }

        // Otherwise extract from the resolved element_type
        match &elem.element_type {
            xmlschema::validators::ElementType::Simple(st) => st
                .qualified_name_string()
                .unwrap_or_else(|| "xs:anySimpleType".to_string()),
            xmlschema::validators::ElementType::Complex(ct) => {
                // Try named complex type first
                if let Some(name) = &ct.name {
                    return name.to_string();
                }
                // An anonymous type that **holds text and carries attributes** is a
                // type of its own and must not be flattened to its base.
                //
                // The rule, in one sentence: an element is stored as a class exactly
                // when its type declares attributes; otherwise it is stored as its
                // text alone. A *named* simpleContent type with attributes has always
                // been stored as a class (`_text` for the text, a property per
                // attribute) — this makes an anonymous one agree with it. Flattening
                // returned the base simple type, so the element became a bare string
                // in its parent's children and `<step minutes="10">Mix.</step>` came
                // back as `<step>Mix.</step>`: silent loss of the attribute on every
                // save. An anonymous simpleContent type with no attributes keeps being
                // stored as its text, because there is nothing else in it to lose.
                if is_a_class_of_its_own(ct) {
                    return anonymous(ct, &elem.name.to_string());
                }
                // Any other is what it extends, where it extends something.
                // This is common in DITA where <xs:element name="title"> has an inline
                // complex type that extends "title.class"
                if let Some(base_type) = &ct.base_type {
                    return base_type.to_string();
                }
                // Referred to by the declaration and not by the name, which
                // `name_anonymous_types` resolves: two local elements of one
                // name are two types.
                anonymous(ct, &elem.name.to_string())
            }
            xmlschema::validators::ElementType::Any => "xs:anyType".to_string(),
        }
    }

    /// Extract attributes from an attribute group
    fn extract_attributes(attrs: &xmlschema::validators::XsdAttributeGroup) -> Vec<XsdAttribute> {
        use xmlschema::validators::AttributeUse;

        let mut result = Vec::new();

        for attr in attrs.iter_attributes() {
            let use_type = match attr.use_mode() {
                AttributeUse::Required => "required",
                AttributeUse::Optional => "optional",
                AttributeUse::Prohibited => "prohibited",
            };

            // Get the type - try type_name first, then resolved simple_type
            let attr_type = attr
                .type_name
                .as_ref()
                .map(|q| q.to_string())
                .or_else(|| {
                    // Get the resolved simple type and its qualified name
                    attr.simple_type().and_then(|st| st.qualified_name_string())
                })
                .unwrap_or_else(|| "xs:string".to_string());

            result.push(XsdAttribute {
                name: attr.name().local_name.clone(),
                namespace: attr.name().namespace.clone(),
                attr_type,
                use_type: use_type.to_string(),
                default: attr.default().map(|s| s.to_string()),
            });
        }

        result
    }

    /// Extract simple type information
    fn extract_simple_type(
        qname: &str,
        st: &Arc<dyn xmlschema::validators::SimpleType + Send + Sync>,
    ) -> XsdSimpleType {
        use xmlschema::validators::SimpleType as SimpleTypeTrait;
        use xmlschema::validators::SimpleTypeVariety as XmlSchemaVariety;

        // Extract facets from the simple type
        let facets = st.facets();
        let mut restrictions = Vec::new();

        // Extract enumeration values if present
        if let Some(ref enum_facet) = facets.enumeration {
            restrictions.push(Restriction::Enumeration {
                values: enum_facet.values.clone(),
            });
        }

        // Extract other facets
        if let Some(ref len_facet) = facets.length {
            restrictions.push(Restriction::Length {
                value: len_facet.value as u32,
            });
        }
        if let Some(ref min_len) = facets.min_length {
            restrictions.push(Restriction::MinLength {
                value: min_len.value as u32,
            });
        }
        if let Some(ref max_len) = facets.max_length {
            restrictions.push(Restriction::MaxLength {
                value: max_len.value as u32,
            });
        }
        for pattern in &facets.patterns {
            restrictions.push(Restriction::Pattern {
                value: pattern.pattern.clone(),
            });
        }

        // Get base type if this is a restricted type
        // Use SimpleTypeTrait::base_type to disambiguate from TypeValidator::base_type
        let base_type =
            SimpleTypeTrait::base_type(st.as_ref()).and_then(|base| base.qualified_name_string());

        // Extract variety (Atomic, List, Union)
        let variety = Some(match st.variety() {
            XmlSchemaVariety::Atomic => SimpleTypeVariety::Atomic,
            XmlSchemaVariety::List => SimpleTypeVariety::List,
            XmlSchemaVariety::Union => SimpleTypeVariety::Union,
        });

        // Extract item_type for List types
        let item_type = st.item_type().and_then(|item| item.qualified_name_string());

        // Extract member_types for Union types
        let member_types = {
            let members = st.member_types();
            if members.is_empty() {
                None
            } else {
                Some(
                    members
                        .iter()
                        .filter_map(|m| m.qualified_name_string())
                        .collect(),
                )
            }
        };

        XsdSimpleType {
            name: qname.to_string(),
            qualified_name: qname.to_string(),
            category: "XsdSimpleType".to_string(),
            base_type,
            restrictions: if restrictions.is_empty() {
                None
            } else {
                Some(restrictions)
            },
            variety,
            item_type,
            member_types,
        }
    }

    /// Get all element names (useful for quick inspection)
    pub fn element_names(&self) -> Vec<&str> {
        self.root_elements.iter().map(|e| e.name.as_str()).collect()
    }

    /// Get all complex type names
    pub fn complex_type_names(&self) -> Vec<&str> {
        self.complex_types.iter().map(|t| t.name.as_str()).collect()
    }
}

/// Convert Occurs to our Cardinality type
fn occurs_to_cardinality(occurs: &Occurs) -> Cardinality {
    match occurs.max {
        Some(n) => Cardinality::Number(n),
        None => Cardinality::Unbounded,
    }
}

impl Cardinality {
    pub fn is_unbounded(&self) -> bool {
        matches!(self, Cardinality::Unbounded)
    }

    pub fn is_optional(&self) -> bool {
        matches!(self, Cardinality::Number(0))
    }

    pub fn is_single(&self) -> bool {
        matches!(self, Cardinality::Number(1))
    }
}

impl XsdSimpleType {
    /// Whether a schema is generated for this type: an enumeration is an
    /// `Enum` and a union a `TaggedUnion`, and every other simple type is the
    /// datatype it restricts.
    pub fn is_generated(&self) -> bool {
        (self.variety == Some(SimpleTypeVariety::Union) && self.member_types.is_some())
            || self
                .restrictions
                .iter()
                .flatten()
                .any(|restriction| matches!(restriction, Restriction::Enumeration { .. }))
    }
}

impl XsdAttribute {
    pub fn is_required(&self) -> bool {
        self.use_type == "required"
    }

    pub fn is_optional(&self) -> bool {
        self.use_type == "optional"
    }
}

impl ChildElement {
    pub fn is_required(&self) -> bool {
        self.min_occurs.unwrap_or(1) > 0
    }

    pub fn is_multiple(&self) -> bool {
        match &self.max_occurs {
            Some(Cardinality::Unbounded) => true,
            Some(Cardinality::Number(n)) => *n > 1,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deserialize_schema() {
        let json = r#"{
            "target_namespace": "http://example.com/test",
            "schema_location": "file:///test.xsd",
            "element_form_default": "qualified",
            "root_elements": [],
            "complex_types": [],
            "simple_types": []
        }"#;

        let schema: XsdSchema = serde_json::from_str(json).unwrap();
        assert_eq!(
            schema.target_namespace,
            Some("http://example.com/test".to_string())
        );
    }

    #[test]
    fn test_cardinality() {
        let unbounded = Cardinality::Unbounded;
        assert!(unbounded.is_unbounded());

        let single = Cardinality::Number(1);
        assert!(single.is_single());

        let optional = Cardinality::Number(0);
        assert!(optional.is_optional());
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;

    #[test]
    fn test_parse_complete_schema() {
        // Sample JSON output from xmlschema
        let json = r#"{
            "target_namespace": "http://example.com/book",
            "schema_location": "file:///tmp/test.xsd",
            "element_form_default": "qualified",
            "root_elements": [
                {
                    "name": "{http://example.com/book}book",
                    "qualified_name": "{http://example.com/book}book",
                    "type": {
                        "name": null,
                        "qualified_name": null,
                        "category": "XsdComplexType",
                        "is_complex": true,
                        "is_simple": false,
                        "content_model": "XsdGroup",
                        "attributes": [
                            {
                                "name": "isbn",
                                "type": "{http://www.w3.org/2001/XMLSchema}string",
                                "use": "required",
                                "default": null
                            }
                        ],
                        "child_elements": [
                            {
                                "name": "{http://example.com/book}title",
                                "type": "{http://www.w3.org/2001/XMLSchema}string",
                                "min_occurs": 1,
                                "max_occurs": 1
                            },
                            {
                                "name": "{http://example.com/book}author",
                                "type": "{http://example.com/book}personType",
                                "min_occurs": 1,
                                "max_occurs": null
                            }
                        ]
                    },
                    "min_occurs": 1,
                    "max_occurs": 1,
                    "nillable": false,
                    "default": null
                }
            ],
            "complex_types": [
                {
                    "name": "{http://example.com/book}personType",
                    "qualified_name": "{http://example.com/book}personType",
                    "category": "XsdComplexType",
                    "is_complex": true,
                    "is_simple": false,
                    "content_model": "XsdGroup",
                    "child_elements": [
                        {
                            "name": "{http://example.com/book}firstName",
                            "type": "{http://www.w3.org/2001/XMLSchema}string",
                            "min_occurs": 1,
                            "max_occurs": 1
                        }
                    ]
                }
            ],
            "simple_types": []
        }"#;

        let schema: XsdSchema = serde_json::from_str(json).unwrap();

        // Verify schema
        assert_eq!(
            schema.target_namespace,
            Some("http://example.com/book".to_string())
        );
        assert_eq!(schema.root_elements.len(), 1);
        assert_eq!(schema.complex_types.len(), 1);

        // Verify root element
        let book_elem = &schema.root_elements[0];
        assert!(book_elem.name.contains("book"));

        let type_info = book_elem.type_info.as_ref().unwrap();
        assert!(type_info.is_complex);

        // Verify attributes
        let attrs = type_info.attributes.as_ref().unwrap();
        assert_eq!(attrs.len(), 1);
        assert!(attrs[0].is_required());

        // Verify child elements
        let children = type_info.child_elements.as_ref().unwrap();
        assert_eq!(children.len(), 2);

        // Check unbounded author
        let author = &children[1];
        assert!(author.is_multiple());
    }

    #[test]
    fn test_cardinality_unbounded() {
        // Test null as unbounded
        let json = r#"null"#;
        let card: Cardinality = serde_json::from_str(json).unwrap();
        assert!(card.is_unbounded());
    }
}
