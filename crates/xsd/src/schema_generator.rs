//! Runtime TerminusDB Schema Generator from XSD

use crate::schema_model::{
    Cardinality, ChildElement, Restriction, SimpleTypeVariety, XsdAttribute, XsdComplexType,
    XsdSchema, XsdSimpleType,
};
use crate::Result;
use heck::ToPascalCase;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use terminusdb_schema::{Context, Key, Property, Schema, SetCardinality, TypeFamily};

/// MathML's namespace. The generator knows MathML's simple types by name
/// ([`XsdToSchemaGenerator::mathml_simple_type`]) because MathML is embedded in
/// JATS, BITS and DITA; it must know them **only** in this namespace, or it
/// renames everyone else's `number`.
const MATHML_NAMESPACE: &str = "http://www.w3.org/1998/Math/MathML";

/// Entry point candidate with scoring information.
#[derive(Debug, Clone)]
pub struct EntryPointCandidate {
    pub path: PathBuf,
    pub score: EntryPointScore,
}

/// Scoring breakdown for entry point detection.
#[derive(Debug, Clone)]
pub struct EntryPointScore {
    pub depth_score: i32,
    pub include_count_score: i32,
    pub naming_score: i32,
    pub total_score: i32,
    pub include_count: usize,
    pub depth: usize,
    pub reasons: Vec<String>,
}

pub struct XsdToSchemaGenerator {
    pub namespace: String,
    /// Additional element names (case-insensitive) that should be treated as document roots
    /// (non-subdocuments) in the generated TDB schema, beyond the XSD entry-point elements.
    /// For collaborative editing, these define chunk boundaries — elements that become
    /// independently addressable, versionable TDB entities.
    pub additional_document_roots: Vec<String>,
    /// Explicit entry point element names. When set, overrides the XSD schema's
    /// auto-detected entry_point_elements. Only these elements (and additional_document_roots)
    /// will be non-subdocuments. Everything else becomes a subdocument.
    pub entry_points: Option<Vec<String>>,
    /// When set, **no** element of the XSD becomes a document root: every
    /// generated class is a subdocument.
    ///
    /// This is for a caller that supplies a document class of its own and hangs
    /// the XSD's element tree off it as subdocuments. Pubbin does exactly that
    /// — a chunk is one document of a generic chunk class and the root
    /// element's tree is inside it — because `@subdocument` is a property of a
    /// **class** and not of a use: making `Scene` a document so that a scene can
    /// be a chunk would make every nested `<scene>` a document too, and a
    /// `<play>` with inline scenes would shatter into several documents.
    ///
    /// Distinct from `with_entry_points(std::iter::empty())`: an explicitly
    /// empty entry-point list falls through to the auto-detection fallback
    /// below, which treats *every* root element as a document. Saying "none"
    /// has to be its own statement, or it cannot be said at all.
    pub suppress_document_roots: bool,
    /// The namespace the generated **classes** are named in, overriding the
    /// namespace derived from the XSD's `targetNamespace`.
    ///
    /// The two are different facts and the distinction is load-bearing. A
    /// `targetNamespace` is what **documents** use: it is the customer's
    /// serialization contract and it says what their XML's elements are called.
    /// It is **not unique per schema** — two versions of one standard share it,
    /// and a schema may declare none at all — so it cannot name the classes of
    /// a store that is to hold more than one schema's chunks without them
    /// colliding. A caller that owns such a store names the classes itself,
    /// from something that *is* unique (Pubbin uses the schema's id).
    ///
    /// Only the class namespace moves. The prefixes the XSD declares, which are
    /// what prefixed attribute names resolve against, are untouched.
    pub storage_namespace: Option<String>,
    /// Maps restricted simple type names to their base XSD types.
    /// Built during generate() so map_xsd_type_to_tdb_class can resolve
    /// type aliases like HeadingLevelType → xs:positiveInteger → xsd:integer.
    simple_type_bases: std::collections::HashMap<String, String>,
}

/// How a schema form reads its properties, which is what decides whether a
/// property only one of two definitions has can be added to the other.
///
/// Named rather than a boolean argument: at the call site `Holds::OneOfThem`
/// says which form is being merged, where `false` would say nothing.
#[derive(Clone, Copy, Debug)]
enum Holds {
    /// A class: every property it declares is a property of every instance.
    AllOfThem,
    /// A tagged union: exactly one of its properties is ever set.
    OneOfThem,
}

impl XsdToSchemaGenerator {
    pub fn new() -> Self {
        Self {
            namespace: "terminusdb://schema#".to_string(),
            additional_document_roots: Vec::new(),
            entry_points: None,
            suppress_document_roots: false,
            storage_namespace: None,
            simple_type_bases: std::collections::HashMap::new(),
        }
    }

    pub fn with_namespace(namespace: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            additional_document_roots: Vec::new(),
            entry_points: None,
            suppress_document_roots: false,
            storage_namespace: None,
            simple_type_bases: std::collections::HashMap::new(),
        }
    }

    /// Configure additional document roots (chunk boundaries).
    ///
    /// These element names (case-insensitive) will be treated as TDB document roots
    /// in addition to the XSD entry-point elements. Their types become non-subdocuments
    /// with `Key::ValueHash`, allowing them to be independently referenced.
    pub fn with_additional_document_roots(
        mut self,
        roots: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.additional_document_roots = roots.into_iter().map(|s| s.into()).collect();
        self
    }

    /// Set explicit entry point element names, overriding auto-detection.
    ///
    /// When set, ONLY these elements (plus `additional_document_roots`) become
    /// non-subdocuments. This prevents the auto-detection heuristic from
    /// treating too many elements as document roots in large schemas.
    pub fn with_entry_points(
        mut self,
        entry_points: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.entry_points = Some(entry_points.into_iter().map(|s| s.into()).collect());
        self
    }

    /// Generate every class as a subdocument: nothing of the XSD is a document
    /// root. See [`suppress_document_roots`](Self::suppress_document_roots).
    pub fn with_no_document_roots(mut self) -> Self {
        self.suppress_document_roots = true;
        self
    }

    /// Name the generated classes in `namespace` whatever the XSD's
    /// `targetNamespace` says. See
    /// [`storage_namespace`](Self::storage_namespace).
    pub fn with_storage_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.storage_namespace = Some(namespace.into());
        self
    }

    pub fn generate(&mut self, xsd_schema: &XsdSchema) -> Result<Vec<Schema>> {
        // Build a map of restricted simple type names → base XSD types.
        // Types with non-enum restrictions (min/max, pattern) can't be expressed
        // in TDB's schema language, so properties referencing them need to resolve
        // to the base XSD type instead.
        self.simple_type_bases.clear();
        for st in &xsd_schema.simple_types {
            // A list or union simple type usually has no base_type at all — it
            // has an item type, or member types. Without an entry here the name
            // falls through to the "genuine user-defined class" fallback and is
            // PascalCased into a class that nothing ever emits, which the server
            // rejects as not_a_class_or_base_type (HL7's set_EntityNamePartQualifier
            // was the case that surfaced this). Resolve them to a datatype:
            // the item type for a list, and a string for a union, whose members
            // cannot collapse into one TDB range.
            let is_enum_st = st.restrictions.as_ref().is_some_and(|rs| {
                rs.iter()
                    .any(|r| matches!(r, crate::schema_model::Restriction::Enumeration { .. }))
            });
            if st.base_type.is_none() && !is_enum_st {
                let resolved = match st.variety {
                    Some(SimpleTypeVariety::List) => st
                        .item_type
                        .clone()
                        .unwrap_or_else(|| "xs:string".to_string()),
                    _ => "xs:string".to_string(),
                };
                use heck::ToPascalCase;
                let local = st.name.split('}').last().unwrap_or(&st.name);
                for key in [st.name.clone(), local.to_string(), local.to_pascal_case()] {
                    self.simple_type_bases.insert(key, resolved.clone());
                }
            }
            if let Some(base) = &st.base_type {
                // Only map types that have restrictions but are NOT enums
                // (enums get their own Schema::Enum and the PascalCase reference works)
                let is_enum = st.restrictions.as_ref().is_some_and(|rs| {
                    rs.iter()
                        .any(|r| matches!(r, crate::schema_model::Restriction::Enumeration { .. }))
                });
                if !is_enum {
                    // Insert under multiple key forms since type references
                    // may use qualified names, local names, or PascalCase.
                    self.simple_type_bases.insert(st.name.clone(), base.clone());
                    // Local name (strip namespace)
                    let local = st.name.split('}').last().unwrap_or(&st.name);
                    if local != st.name {
                        self.simple_type_bases
                            .insert(local.to_string(), base.clone());
                    }
                    // PascalCase variant
                    use heck::ToPascalCase;
                    let pascal = local.to_pascal_case();
                    if pascal != local {
                        self.simple_type_bases.insert(pascal, base.clone());
                    }
                }
            }
        }

        let mut schemas = Vec::new();

        // Determine which types are document roots (non-subdocuments).
        //
        // If explicit entry_points are configured, use ONLY those.
        // Otherwise, use the XSD schema's auto-detected entry_point_elements.
        //
        // IMPORTANT: We need the TYPE name of the element, not the element name.
        // For example: <xs:element name="payment" type="ch:paymentType"/>
        // - Element name: "payment" -> would give "Payment"
        // - Type name: "paymentType" -> gives "PaymentType" (correct!)
        let effective_entry_points = self
            .entry_points
            .as_ref()
            .unwrap_or(&xsd_schema.entry_point_elements);

        let mut document_root_types: std::collections::HashSet<String> = if self
            .suppress_document_roots
        {
            // The caller supplies the document class and hangs this schema's
            // elements off it as subdocuments. Said here as an early, total
            // answer rather than as an empty entry-point list, because the
            // fallback below would read an empty list as "auto-detection found
            // nothing" and make every root element a document.
            std::collections::HashSet::new()
        } else {
            use heck::ToPascalCase;

            // First, try to find matches from entry_point_elements
            let matched_types: std::collections::HashSet<String> = effective_entry_points
                .iter()
                .filter_map(|elem_name| {
                    // Find the root element by name (case-insensitive match)
                    let elem_name_lower = elem_name.to_lowercase();
                    xsd_schema
                        .root_elements
                        .iter()
                        .find(|e| {
                            // Match on local name part (after } if Clark notation)
                            let local = e.name.split('}').last().unwrap_or(&e.name);
                            local.to_lowercase() == elem_name_lower
                        })
                        .map(|elem| {
                            // Get the type name from the element's type_info.
                            // For named types, use the type name; for anonymous types,
                            // use the element name (same as how schemas are generated).
                            elem.type_info
                                .as_ref()
                                .and_then(|ti| {
                                    ti.qualified_name.as_ref().or(ti.name.as_ref()).map(
                                        |type_name| {
                                            let local =
                                                type_name.split('}').last().unwrap_or(type_name);
                                            local.to_pascal_case()
                                        },
                                    )
                                })
                                .unwrap_or_else(|| {
                                    // Anonymous type — use element name as class name
                                    let local = elem.name.split('}').last().unwrap_or(&elem.name);
                                    local.to_pascal_case()
                                })
                        })
                })
                .collect();

            // If no entry_point_elements matched any root elements, fall back to treating
            // ALL root element types as document roots. This handles custom schemas where
            // the file name doesn't match any element name (e.g., choice_types.xsd with
            // elements like "document", "payment", etc.)
            if matched_types.is_empty() && !xsd_schema.root_elements.is_empty() {
                xsd_schema
                    .root_elements
                    .iter()
                    .filter_map(|elem| {
                        elem.type_info
                            .as_ref()
                            .and_then(|ti| {
                                ti.qualified_name
                                    .as_ref()
                                    .or(ti.name.as_ref())
                                    .map(|type_name| {
                                        let local =
                                            type_name.split('}').last().unwrap_or(type_name);
                                        local.to_pascal_case()
                                    })
                            })
                            .or_else(|| {
                                // For anonymous types, use element name as type name
                                let local = elem.name.split('}').last().unwrap_or(&elem.name);
                                Some(local.to_pascal_case())
                            })
                    })
                    .collect()
            } else {
                matched_types
            }
        };

        // Merge additional document roots (chunk boundaries) configured by the caller.
        // Look up each element name in root_elements to resolve its type name.
        //
        // Skipped where the caller asked for no document roots at all: the two
        // configurations contradict each other, and the total answer wins
        // because it is the stronger statement.
        for elem_name in self
            .additional_document_roots
            .iter()
            .filter(|_| !self.suppress_document_roots)
        {
            let elem_name_lower = elem_name.to_lowercase();
            let type_name = xsd_schema
                .root_elements
                .iter()
                .find(|e| {
                    let local = e.name.split('}').last().unwrap_or(&e.name);
                    local.to_lowercase() == elem_name_lower
                })
                .and_then(|elem| {
                    elem.type_info.as_ref().and_then(|ti| {
                        ti.qualified_name
                            .as_ref()
                            .or(ti.name.as_ref())
                            .map(|type_name| {
                                let local = type_name.split('}').last().unwrap_or(type_name);
                                local.to_pascal_case()
                            })
                    })
                })
                // Fallback: PascalCase of the element name itself (for anonymous types)
                .unwrap_or_else(|| elem_name_lower.to_pascal_case());
            document_root_types.insert(type_name);
        }

        // Build a map of base type -> derived types for inheritance tracking.
        // In TerminusDB, @subdocument status is inherited, so if a child is a document root,
        // its parent cannot be a subdocument.
        let mut base_to_derived: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for complex_type in &xsd_schema.complex_types {
            if let Some(ref base_type) = complex_type.base_type {
                let (_, base_local_name) = self.parse_clark_notation(base_type);
                let base_class = base_local_name.to_pascal_case();

                let (_, derived_local_name) =
                    self.parse_clark_notation(if complex_type.is_anonymous {
                        complex_type
                            .element_name
                            .as_ref()
                            .unwrap_or(&complex_type.name)
                    } else {
                        &complex_type.name
                    });
                let derived_class = derived_local_name.to_pascal_case();

                // Skip self-inheritance (element with same name as its base type)
                if base_class != derived_class {
                    base_to_derived
                        .entry(base_class)
                        .or_default()
                        .push(derived_class);
                }
            }
        }

        // Find all types that have document roots in their inheritance tree (direct or transitive).
        // These types cannot be subdocuments because @subdocument is inherited.
        let mut non_subdocument_types: std::collections::HashSet<String> =
            document_root_types.clone();
        let mut changed = true;
        while changed {
            changed = false;
            for (base, derived_list) in &base_to_derived {
                // If any derived type is non-subdocument, the base must also be non-subdocument
                if derived_list
                    .iter()
                    .any(|d| non_subdocument_types.contains(d))
                {
                    if non_subdocument_types.insert(base.clone()) {
                        changed = true;
                    }
                }
            }
        }

        // Build URI→prefix reverse map for namespaced attribute property names
        let uri_to_prefix: std::collections::HashMap<String, String> = xsd_schema
            .namespace_prefixes
            .iter()
            .map(|(prefix, uri)| (uri.clone(), prefix.clone()))
            .collect();

        // Generate schemas for complex types
        for complex_type in &xsd_schema.complex_types {
            let type_schemas = self.generate_class_from_complex_type_with_context(
                complex_type,
                &non_subdocument_types,
                &xsd_schema.simple_types,
                &xsd_schema.complex_types,
                &uri_to_prefix,
            )?;
            schemas.extend(type_schemas);
        }

        // Generate schemas for simple types (enums, type aliases)
        for simple_type in &xsd_schema.simple_types {
            if let Some(schema) = self.generate_from_simple_type(simple_type)? {
                schemas.push(schema);
            }
        }

        Ok(schemas)
    }

    /// Generate TerminusDB Context and Schemas from XSD.
    ///
    /// This captures the XSD target namespace in the TerminusDB Context,
    /// allowing proper namespace resolution. Class names remain unprefixed;
    /// TerminusDB resolves them using the `@schema` namespace.
    ///
    /// # Returns
    ///
    /// A tuple of (Context, Vec<Schema>) where:
    /// - Context has `@schema` derived from XSD target namespace
    /// - Schemas have unprefixed class names (e.g., "TopicClass")
    pub fn generate_with_context(
        &mut self,
        xsd_schema: &XsdSchema,
    ) -> Result<(Context, Vec<Schema>)> {
        let schemas = self.generate(xsd_schema)?;

        // Derive TerminusDB schema namespace from XSD target namespace — unless
        // the caller named a storage namespace, which overrides it. See
        // [`storage_namespace`](Self::storage_namespace) for why a
        // `targetNamespace` cannot serve as a per-schema class namespace.
        let raw_ns = match &self.storage_namespace {
            Some(ns) if ns.ends_with('#') || ns.ends_with('/') => ns.clone(),
            Some(ns) => format!("{}#", ns),
            None => match &xsd_schema.target_namespace {
            Some(ns) => {
                // Ensure namespace ends with # or / for proper IRI formation
                if ns.ends_with('#') || ns.ends_with('/') {
                    ns.clone()
                } else {
                    format!("{}#", ns)
                }
            }
                None => self.namespace.clone(),
            },
        };

        // Transform non-HTTP(S) namespaces (like URN) to valid HTTP URIs
        // TerminusDB requires HTTP(S) URIs for @base and @schema prefixes
        let schema_ns = Self::normalize_namespace_to_uri(&raw_ns);

        // Derive base namespace for instance data
        let base_ns = schema_ns
            .replace("#", "/data/")
            .replace("/schema/", "/data/");

        // Populate context prefixes from the XSD's namespace declarations.
        // TDB uses these to resolve prefixed property names (e.g., "xlink:href").
        let mut prefixes = std::collections::BTreeMap::from([
            (
                "xsd".to_string(),
                "http://www.w3.org/2001/XMLSchema#".to_string(),
            ),
            // `xml` is bound implicitly in every XML document, so no schema
            // declares it with an xmlns — yet attributes like `xml:lang` and
            // `xml:space` use it freely and become prefixed property keys.
            // Without it in the context the server rejects those keys with
            // api:UnknownPrefixError.
            (
                "xml".to_string(),
                "http://www.w3.org/XML/1998/namespace#".to_string(),
            ),
            // Likewise `xsi` (xsi:type, xsi:nil), conventionally bound but
            // often left undeclared in the schema document itself.
            (
                "xsi".to_string(),
                "http://www.w3.org/2001/XMLSchema-instance#".to_string(),
            ),
        ]);
        for (prefix, uri) in &xsd_schema.namespace_prefixes {
            // Skip the default/target namespace and XSD itself
            if prefix.is_empty() || prefix == "xs" || prefix == "xsd" {
                continue;
            }
            // TDB requires HTTP(S) URIs for prefix resolution.
            // Non-HTTP URIs (urn:, etc.) are normalized to HTTP form.
            let normalized = Self::normalize_namespace_to_uri(uri);
            // TDB expects URIs to end with # or / for proper prefix expansion
            let tdb_uri = if normalized.ends_with('#') || normalized.ends_with('/') {
                normalized
            } else {
                format!("{}#", normalized)
            };
            prefixes.insert(prefix.clone(), tdb_uri);
        }

        let context = Context {
            schema: schema_ns.clone(),
            base: base_ns,
            prefixes,
            documentation: None,
        };

        // Update schemas to use the normalized namespace in their base field.
        // This is necessary because to_namespaced_json() checks for :// in base
        // to determine if namespace qualification is needed.
        let schemas = schemas
            .into_iter()
            .map(|schema| Self::update_schema_namespace(schema, &schema_ns))
            .collect();

        Ok((context, schemas))
    }

    /// Update a schema's namespace (base) field to use the normalized namespace.
    fn update_schema_namespace(schema: Schema, normalized_ns: &str) -> Schema {
        match schema {
            Schema::Class {
                id,
                base: _,
                key,
                documentation,
                subdocument,
                r#abstract,
                inherits,
                unfoldable,
                shared,
                properties,
            } => Schema::Class {
                id,
                base: Some(normalized_ns.to_string()),
                key,
                documentation,
                subdocument,
                r#abstract,
                inherits,
                unfoldable,
                shared,
                properties,
            },
            Schema::TaggedUnion {
                id,
                base: _,
                key,
                r#abstract,
                documentation,
                subdocument,
                properties,
                unfoldable,
                shared,
            } => Schema::TaggedUnion {
                id,
                base: Some(normalized_ns.to_string()),
                key,
                r#abstract,
                documentation,
                subdocument,
                properties,
                unfoldable,
                shared,
            },
            Schema::Enum {
                id,
                base: _,
                values,
                documentation,
            } => Schema::Enum {
                id,
                base: Some(normalized_ns.to_string()),
                values,
                documentation,
            },
            // OneOfClass doesn't have a base field that needs updating
            other => other,
        }
    }

    /// Normalize a namespace URI to a valid HTTP(S) URI for TerminusDB.
    ///
    /// TerminusDB requires HTTP(S) URIs for `@base` and `@schema` context prefixes.
    /// Non-HTTP namespaces (URN, custom schemes) are transformed to:
    /// `https://paraplu.cloud/xsd/{scheme}/{path}#`
    ///
    /// # Examples
    ///
    /// - `http://example.com/ns#` → unchanged
    /// - `https://example.com/ns/` → unchanged
    /// - `urn:hl7-org:v3#` → `https://paraplu.cloud/xsd/urn/hl7-org/v3#`
    /// - `urn:oasis:names:tc:dita:xsd:topic.xsd:1.3#` → `https://paraplu.cloud/xsd/urn/oasis/names/tc/dita/xsd/topic.xsd/1.3#`
    fn normalize_namespace_to_uri(ns: &str) -> String {
        // HTTP(S) URIs are valid as-is
        if ns.starts_with("http://") || ns.starts_with("https://") {
            return ns.to_string();
        }

        // Extract the suffix (# or /) to preserve it
        let (suffix, ns_without_suffix) = if ns.ends_with('#') {
            ("#", &ns[..ns.len() - 1])
        } else if ns.ends_with('/') {
            ("/", &ns[..ns.len() - 1])
        } else {
            ("#", ns)
        };

        // Parse the namespace to extract scheme and path
        // URN format: urn:namespace:path -> scheme=urn, path=namespace/path
        // Other: scheme:path -> scheme=scheme, path=path
        let (scheme, path) = if let Some(colon_pos) = ns_without_suffix.find(':') {
            let scheme = &ns_without_suffix[..colon_pos];
            let rest = &ns_without_suffix[colon_pos + 1..];
            (scheme, rest)
        } else {
            // No scheme found, treat entire thing as path
            ("unknown", ns_without_suffix)
        };

        // Convert colons in path to slashes for URL compatibility
        let url_path = path.replace(':', "/");

        format!(
            "https://paraplu.cloud/xsd/{}/{}{}",
            scheme, url_path, suffix
        )
    }

    /// Generate TerminusDB schemas from explicit entry-point XSD files.
    ///
    /// Use this when you know which schemas are entry points (complete schemas
    /// with all dependencies). xmlschema will automatically resolve includes/imports.
    ///
    /// # Arguments
    ///
    /// * `entry_points` - List of entry-point XSD file paths
    /// * `catalog_path` - Optional path to XML catalog for URN resolution
    ///
    /// # Returns
    ///
    /// Consolidated list of all TerminusDB schemas from the type trees,
    /// with automatic deduplication.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use terminusdb_xsd::schema_generator::XsdToSchemaGenerator;
    ///
    /// let generator = XsdToSchemaGenerator::new();
    /// let entry_points = vec![
    ///     "schemas/NISO-STS-extended-1-mathml3.xsd",
    ///     "schemas/NISO-STS-interchange-1-mathml3.xsd",
    /// ];
    /// let schemas = generator.generate_from_entry_points(&entry_points, None::<&str>)?;
    /// # Ok::<(), terminusdb_xsd::XsdError>(())
    /// ```
    pub fn generate_from_entry_points(
        &mut self,
        entry_points: &[impl AsRef<Path>],
        catalog_path: Option<impl AsRef<Path>>,
    ) -> Result<Vec<Schema>> {
        let entry_paths: Vec<PathBuf> = entry_points
            .iter()
            .map(|p| p.as_ref().to_path_buf())
            .collect();

        println!(
            "🎯 Processing {} explicit entry point(s):",
            entry_paths.len()
        );
        for entry in &entry_paths {
            println!("   • {:?}", entry.file_name().unwrap_or_default());
        }
        println!("\n   xmlschema will automatically resolve includes/imports");

        let mut all_schemas = Vec::new();
        let mut errors = Vec::new();

        for xsd_file in &entry_paths {
            print!(
                "\n📖 Parsing {:?}...\n",
                xsd_file.file_name().unwrap_or_default()
            );

            match XsdSchema::from_xsd_file(xsd_file, catalog_path.as_ref()) {
                Ok(xsd_schema) => {
                    println!("   ✓ Loaded (includes all dependencies)");
                    println!(
                        "   Found {} complex types in type tree",
                        xsd_schema.complex_types.len()
                    );

                    match self.generate(&xsd_schema) {
                        Ok(schemas) => {
                            println!("   ✓ Generated {} schemas", schemas.len());
                            all_schemas.extend(schemas);
                        }
                        Err(e) => {
                            println!("   ✗ Generation error");
                            errors.push((xsd_file.clone(), format!("Generation error: {}", e)));
                        }
                    }
                }
                Err(e) => {
                    println!("   ✗ Parse error: {}", e);
                    errors.push((xsd_file.clone(), format!("Parse error: {}", e)));
                }
            }
        }

        if !errors.is_empty() {
            println!("\n⚠️  {} entry point(s) had errors:", errors.len());
            for (file, error) in &errors {
                println!("   {:?}: {}", file.file_name().unwrap_or_default(), error);
            }
        }

        let deduplicated = self.deduplicate_schemas(all_schemas)?;

        println!(
            "\n✅ Generated {} unique schemas from {} entry point(s)",
            deduplicated.len(),
            entry_paths.len()
        );

        Ok(deduplicated)
    }

    /// Generate TerminusDB schemas from all XSD files in a directory.
    ///
    /// Discovers XSD files and intelligently parses them. By default, only parses
    /// entry-point schemas (files likely to be complete schemas, not modules),
    /// letting xmlschema follow includes/imports to get the full type tree.
    ///
    /// # Arguments
    ///
    /// * `schema_dir` - Directory containing XSD schema files
    /// * `catalog_path` - Optional path to XML catalog for URN resolution
    ///
    /// # Returns
    ///
    /// Consolidated list of all TerminusDB schemas from the XSD type tree,
    /// with automatic deduplication.
    pub fn generate_from_directory(
        &mut self,
        schema_dir: impl AsRef<Path>,
        catalog_path: Option<impl AsRef<Path>>,
    ) -> Result<Vec<Schema>> {
        let schema_dir = schema_dir.as_ref();

        // Discover all XSD files
        let xsd_files = self.discover_xsd_files(schema_dir)?;

        if xsd_files.is_empty() {
            return Ok(Vec::new());
        }

        println!(
            "📂 Discovered {} XSD files in {:?}",
            xsd_files.len(),
            schema_dir
        );

        // Identify entry points (complete schemas, not modules)
        let entry_points = self.identify_entry_points(&xsd_files);

        if entry_points.is_empty() {
            // Check if this is a flat architecture (all files score similarly)
            if let Ok(candidates) = self.analyze_entry_point_candidates(schema_dir) {
                let scores: Vec<_> = candidates.iter().map(|c| c.score.total_score).collect();

                if !scores.is_empty() {
                    let min_score = scores.iter().min().unwrap_or(&0);
                    let max_score = scores.iter().max().unwrap_or(&0);
                    let score_range = max_score - min_score;

                    // Flat architecture: all scores within 20 points and in "GOOD" range (60-80)
                    if score_range <= 20 && *min_score >= 50 && *max_score <= 90 {
                        println!(
                            "📋 Flat architecture detected (all {} files score {}-{} pts)",
                            xsd_files.len(),
                            min_score,
                            max_score
                        );
                        println!("   Each schema is independent - parsing all and deduplicating");
                        return self.parse_all_files(&xsd_files, catalog_path.as_ref());
                    }
                }
            }

            println!("⚠️  No entry points found, falling back to parsing all files");
            return self.parse_all_files(&xsd_files, catalog_path.as_ref());
        }

        println!("🎯 Identified {} entry point(s):", entry_points.len());
        for entry in &entry_points {
            println!("   • {:?}", entry.file_name().unwrap_or_default());
        }
        println!("\n   xmlschema will automatically resolve includes/imports");

        // Parse only entry points - xmlschema handles dependencies automatically
        let mut all_schemas = Vec::new();
        let mut errors = Vec::new();

        for xsd_file in &entry_points {
            print!(
                "\n📖 Parsing {:?}...\n",
                xsd_file.file_name().unwrap_or_default()
            );

            match XsdSchema::from_xsd_file(xsd_file, catalog_path.as_ref()) {
                Ok(xsd_schema) => {
                    println!("   ✓ Loaded (includes all dependencies)");
                    println!(
                        "   Found {} complex types in type tree",
                        xsd_schema.complex_types.len()
                    );

                    match self.generate(&xsd_schema) {
                        Ok(schemas) => {
                            println!("   ✓ Generated {} schemas", schemas.len());
                            all_schemas.extend(schemas);
                        }
                        Err(e) => {
                            println!("   ✗ Generation error");
                            errors.push((xsd_file.clone(), format!("Generation error: {}", e)));
                        }
                    }
                }
                Err(e) => {
                    println!("   ✗ Parse error: {}", e);
                    errors.push((xsd_file.clone(), format!("Parse error: {}", e)));
                }
            }
        }

        // Report errors
        if !errors.is_empty() {
            println!("\n⚠️  {} entry point(s) had errors:", errors.len());
            for (file, error) in &errors {
                println!("   {:?}: {}", file.file_name().unwrap_or_default(), error);
            }
        }

        // Deduplicate schemas by class ID
        let deduplicated = self.deduplicate_schemas(all_schemas)?;

        println!(
            "\n✅ Generated {} unique schemas from {} entry point(s)",
            deduplicated.len(),
            entry_points.len()
        );

        Ok(deduplicated)
    }

    /// Analyze XSD files to find likely entry points.
    ///
    /// Returns a ranked list of entry point candidates based on:
    /// - Directory depth (root files more likely than nested modules)
    /// - Number of include/import directives (entry points include many modules)
    /// - File size (complete schemas tend to be larger or coordinate many includes)
    /// - Naming patterns (avoiding "*Mod", "*elements", etc.)
    ///
    /// This allows presenting customers with a dropdown of possibilities.
    pub fn analyze_entry_point_candidates(
        &self,
        schema_dir: impl AsRef<Path>,
    ) -> Result<Vec<EntryPointCandidate>> {
        let schema_dir = schema_dir.as_ref();
        let xsd_files = self.discover_xsd_files(schema_dir)?;

        if xsd_files.is_empty() {
            return Ok(Vec::new());
        }

        let mut candidates = Vec::new();

        for file in &xsd_files {
            let score = self.score_entry_point_candidate(file, schema_dir)?;

            if score.total_score > 0 {
                candidates.push(EntryPointCandidate {
                    path: file.clone(),
                    score,
                });
            }
        }

        // Sort by total score (descending)
        candidates.sort_by(|a, b| b.score.total_score.cmp(&a.score.total_score));

        Ok(candidates)
    }

    /// Score a file as a potential entry point.
    fn score_entry_point_candidate(
        &self,
        file: &Path,
        schema_dir: &Path,
    ) -> Result<EntryPointScore> {
        let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");

        let path_str = file.to_str().unwrap_or("");

        let mut score = EntryPointScore {
            depth_score: 0,
            include_count_score: 0,
            naming_score: 0,
            total_score: 0,
            include_count: 0,
            depth: 0,
            reasons: Vec::new(),
        };

        // Calculate directory depth (shallower = more likely entry point)
        let relative = file.strip_prefix(schema_dir).unwrap_or(file);
        score.depth = relative.components().count().saturating_sub(1);
        score.depth_score = match score.depth {
            0 => 50, // Root directory - very likely
            1 => 20, // One level down - possible
            _ => 0,  // Deep nesting - unlikely
        };

        if score.depth == 0 {
            score.reasons.push("Top-level file".to_string());
        }

        // Parse file to count includes/imports
        if let Ok(content) = std::fs::read_to_string(file) {
            let includes = content.matches("<xs:include").count();
            let imports = content.matches("<xs:import").count();
            score.include_count = includes + imports;

            score.include_count_score = match score.include_count {
                5.. => 40,   // Many includes - likely entry point
                2..=4 => 20, // Some includes - possible
                _ => 0,
            };

            if score.include_count >= 5 {
                score
                    .reasons
                    .push(format!("{} include/import directives", score.include_count));
            }

            // Check for entry point indicators in comments
            if content.contains("entry point")
                || content.contains("main schema")
                || content.contains("complete schema")
            {
                score.naming_score += 30;
                score
                    .reasons
                    .push("Contains entry point annotation".to_string());
            }
        }

        // Naming patterns
        // Positive indicators
        if file_name.starts_with("base") {
            score.naming_score += 20;
            score.reasons.push("Starts with 'base'".to_string());
        } else if file_name.starts_with("NISO-STS") && !file_name.contains("-elements") {
            score.naming_score += 25;
            score.reasons.push("NISO-STS main schema".to_string());
        } else if (file_name.contains("topic") || file_name.contains("map"))
            && !file_name.contains("Mod")
        {
            score.naming_score += 15;
            score.reasons.push("Document type schema".to_string());
        }

        // Negative indicators
        if file_name.contains("Mod") || file_name.contains("Grp") || file_name.contains("Domain") {
            score.naming_score -= 50;
            score.reasons.push("Module naming pattern".to_string());
        }

        if file_name.contains("-elements")
            || file_name.starts_with("module-")
            || file_name == "xml.xsd"
            || file_name.starts_with("mathml")
        {
            score.naming_score -= 50;
            score.reasons.push("Support module".to_string());
        }

        if path_str.contains("standard-modules/") || path_str.contains("/modules/") {
            score.naming_score -= 40;
            score.reasons.push("In modules directory".to_string());
        }

        // Calculate total score
        score.total_score = score.depth_score + score.include_count_score + score.naming_score;

        Ok(score)
    }

    /// Identify entry-point schemas (complete schemas, not modules).
    ///
    /// Entry points are typically schemas that:
    /// - DITA: Don't have "Mod", "Grp", or "Domain" in their names
    /// - NISO-STS: Top-level schema files (not in subdirectories like standard-modules/)
    /// - Start with "base", "NISO-STS", or are named after document types
    pub fn identify_entry_points(&self, xsd_files: &[PathBuf]) -> Vec<PathBuf> {
        let mut entry_points = Vec::new();

        for file in xsd_files {
            let file_name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");

            let path_str = file.to_str().unwrap_or("");

            // Skip common module/library files
            if file_name == "xml.xsd"
                || file_name == "ditaarch.xsd"
                || file_name.starts_with("mathml")
                || file_name.starts_with("module-")
                || file_name == "xlink.xsd"
            {
                continue;
            }

            // Skip files in subdirectories that are typically modules
            if path_str.contains("standard-modules/") || path_str.contains("/modules/") {
                continue;
            }

            // Skip DITA module files
            if file_name.contains("Mod")
                || file_name.contains("Grp")
                || file_name.contains("Domain")
            {
                continue;
            }

            // Include files that look like complete schemas
            // DITA: base*, topic, map
            if file_name.starts_with("base")
                || (file_name.contains("topic") && !file_name.contains("Mod"))
                || (file_name.contains("map") && !file_name.contains("Mod"))
            {
                entry_points.push(file.clone());
                continue;
            }

            // NISO-STS: Top-level NISO-STS files (not -elements.xsd which are modules)
            if file_name.starts_with("NISO-STS") && !file_name.contains("-elements") {
                entry_points.push(file.clone());
                continue;
            }
        }

        entry_points
    }

    /// Fallback: Parse all files individually (less efficient).
    fn parse_all_files(
        &mut self,
        xsd_files: &[PathBuf],
        catalog_path: Option<&impl AsRef<Path>>,
    ) -> Result<Vec<Schema>> {
        let mut all_schemas = Vec::new();
        let mut errors = Vec::new();

        for xsd_file in xsd_files {
            print!(
                "   Parsing {:?}... ",
                xsd_file.file_name().unwrap_or_default()
            );

            match XsdSchema::from_xsd_file(xsd_file, catalog_path) {
                Ok(xsd_schema) => match self.generate(&xsd_schema) {
                    Ok(schemas) => {
                        println!("✓ ({} types)", schemas.len());
                        all_schemas.extend(schemas);
                    }
                    Err(e) => {
                        println!("✗ (generation error)");
                        errors.push((xsd_file.clone(), format!("Generation error: {}", e)));
                    }
                },
                Err(e) => {
                    println!("✗ (parse error)");
                    errors.push((xsd_file.clone(), format!("Parse error: {}", e)));
                }
            }
        }

        if !errors.is_empty() {
            println!("\n⚠️  {} file(s) had errors:", errors.len());
            for (file, error) in &errors {
                println!("   {:?}: {}", file.file_name().unwrap_or_default(), error);
            }
        }

        let deduplicated = self.deduplicate_schemas(all_schemas)?;
        println!(
            "\n✅ Generated {} unique schemas from {} files",
            deduplicated.len(),
            xsd_files.len()
        );

        Ok(deduplicated)
    }

    /// Recursively discover all XSD files in a directory.
    pub fn discover_xsd_files(&self, dir: &Path) -> Result<Vec<PathBuf>> {
        let mut xsd_files = Vec::new();

        if !dir.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("Not a directory: {:?}", dir),
            )
            .into());
        }

        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // Recurse into subdirectories
                xsd_files.extend(self.discover_xsd_files(&path)?);
            } else if path.extension().and_then(|s| s.to_str()) == Some("xsd") {
                xsd_files.push(path);
            }
        }

        Ok(xsd_files)
    }

    /// Reduce the schemas generated for a bundle to **one definition per
    /// name**, losing nothing and refusing where nothing can be lost silently.
    ///
    /// Three things happen and the distinction between them is the whole point.
    ///
    /// 1. **The same schema reached twice** — a bundle reaching one file
    ///    through two `xs:include`s — is collapsed. This is what the function
    ///    was written for.
    /// 2. **Two definitions that can be made into one** are made into one, and
    ///    that one says everything both said. It arises because the generator
    ///    names a class after an element's local name, and an element declared
    ///    in several places (or in two of a bundle's namespaces) is generated
    ///    once per declaration with whatever children and attributes stood
    ///    there. Since the two share a name they are, to TerminusDB, one class,
    ///    and the only definition consistent with that which **drops nothing**
    ///    is the one admitting both. Measured on the corpus, this is what every
    ///    real repeat is: NISO-STS generates `Table` twice (the HTML model with
    ///    `border`/`cellpadding`, and the CALS model with `colsep`/`rowsep`)
    ///    and `Annotation` twice (its own, and MathML's `<annotation>`), and
    ///    `kits/gdocs/` generates the tagged union `SemanticsChild` three
    ///    times, MathML declaring `<semantics>` in three places with three
    ///    child sets.
    /// 3. **Two definitions that cannot** are refused, naming the key, what
    ///    stands in the way, and both definitions.
    ///
    /// **Keeping the first and saying nothing — what this did until
    /// 2026-12-13 — is none of those.** It is a class dropped, and silently:
    /// nothing downstream can tell that the definition it was handed is not
    /// what the XSD says. NISO-STS has been stored with the CALS table's
    /// attributes missing that way, and with MathML's `<annotation>` storable
    /// as nothing.
    ///
    /// **What the one definition is.** The weakest definition that can hold
    /// everything either of them could hold. Anything but the properties — the
    /// key, `@subdocument`, `@abstract`, `@unfoldable`, `@shared`, what it
    /// inherits, its documentation — must be equal, because none of those is a
    /// thing one reading can weaken into another. The properties are the union
    /// of both, and a property only **one** of them has is taken as
    /// `Optional` where it was mandatory: it is required in one declaration's
    /// context and not in the other's, so in the one class it is required in
    /// neither — NISO-STS's `PartOfSpeech` is `<part-of-speech>` holding text
    /// in one place and carrying a required `@value` in another. Nothing is
    /// lost by that: a constraint is loosened in **storage**, where what a
    /// document must say is decided by validation against the XSD and not by
    /// which properties a class makes mandatory. For a tagged union a variant
    /// is added as it stands, exactly one ever being set, so there is nothing
    /// to loosen.
    ///
    /// **What is refused** is a property both definitions have and describe
    /// differently: two ranges for one name have no common reading, so there is
    /// no definition that holds both and keeping either would silently store
    /// one kind of content as another. An `Enum` and a `OneOfClass` are
    /// reconciled only by being identical — an enum's values are what a
    /// document may *say*, and widening them changes what the schema means
    /// rather than reading it.
    ///
    /// The comparison is of what would be **stored** — each schema's own
    /// namespaced JSON, with every object's keys ordered, so the order
    /// properties were generated in is not read as a difference. `Schema`'s own
    /// `PartialEq` compares class names alone and would call every repeat
    /// identical, which is the fault this is written against.
    ///
    /// **Every form is keyed, not only `Class`.** Enums and tagged unions used
    /// to fall into an unconditional `else` and be emitted once per generation,
    /// so gdocs shipped three conflicting `SemanticsChild` unions to the server
    /// and which one it kept was its business — the same silent choice, one
    /// layer down.
    pub fn deduplicate_schemas(&self, schemas: Vec<Schema>) -> Result<Vec<Schema>> {
        // The order schemas were generated in is kept: it is what every
        // existing caller and test reads, and a map's order is nobody's.
        let mut order: Vec<String> = Vec::new();
        let mut held: HashMap<String, Schema> = HashMap::new();

        for schema in schemas {
            let key = Self::schema_key(&schema);
            match held.remove(&key) {
                None => {
                    order.push(key.clone());
                    held.insert(key, schema);
                }
                Some(first) => {
                    let one = Self::one_definition(&key, first, schema)?;
                    held.insert(key, one);
                }
            }
        }

        Ok(order
            .into_iter()
            .map(|key| {
                held.remove(&key)
                    .expect("a key was put in `order` only with its schema")
            })
            .collect())
    }

    /// One definition saying what both say, or a refusal saying why it cannot
    /// be had. See [`deduplicate_schemas`](Self::deduplicate_schemas).
    fn one_definition(key: &str, first: Schema, second: Schema) -> Result<Schema> {
        let refuse = |reason: String, first: &Schema, second: &Schema| {
            crate::XsdError::ConflictingSchema {
                name: key.to_string(),
                reason,
                first: Self::canonical_json(&first.to_namespaced_json()),
                second: Self::canonical_json(&second.to_namespaced_json()),
            }
        };

        // The same schema reached twice. Nothing to reconcile.
        if Self::canonical_json(&first.to_namespaced_json())
            == Self::canonical_json(&second.to_namespaced_json())
        {
            return Ok(first);
        }

        // Everything that is not a property has to agree, and it is compared
        // as the server would see it rather than field by field, so a field
        // added to `Schema` is covered without a change here.
        if Self::canonical_json(&Self::without_properties(&first).to_namespaced_json())
            != Self::canonical_json(&Self::without_properties(&second).to_namespaced_json())
        {
            return Err(refuse(
                "they differ in something other than their properties — the key, \
                 whether they are a subdocument, what they inherit or how they are \
                 documented — and that is not a reading of one class but two"
                    .to_string(),
                &first,
                &second,
            ));
        }

        match (&first, &second) {
            (
                Schema::Class { properties: ours, .. },
                Schema::Class { properties: theirs, .. },
            ) => {
                let merged = Self::merged_properties(key, ours, theirs, Holds::AllOfThem)
                    .map_err(|reason| refuse(reason, &first, &second))?;
                Ok(Self::with_properties(first, merged))
            }
            (
                Schema::TaggedUnion { properties: ours, .. },
                Schema::TaggedUnion { properties: theirs, .. },
            ) => {
                let merged = Self::merged_properties(key, ours, theirs, Holds::OneOfThem)
                    .map_err(|reason| refuse(reason, &first, &second))?;
                Ok(Self::with_properties(first, merged))
            }
            // An enum's values are what a document may *say*; widening them
            // changes what the schema means rather than reading it, so two
            // enums of one name are reconciled only by being identical — and
            // they are not, or the comparison above would have returned.
            (Schema::Enum { .. }, Schema::Enum { .. }) => Err(refuse(
                "two enumerations of one name list different values, and admitting \
                 both would let a document say something neither says"
                    .to_string(),
                &first,
                &second,
            )),
            // A `OneOfClass` is a set of alternative property groups and has no
            // single property list to merge.
            (Schema::OneOfClass { .. }, Schema::OneOfClass { .. }) => Err(refuse(
                "two `OneOfClass` definitions of one name cannot be read as one"
                    .to_string(),
                &first,
                &second,
            )),
            // The key carries the form, so two schemas under one key are of one
            // form. Said rather than passed over, so that a form added to
            // `Schema` is a compile error here.
            (Schema::Class { .. }, _)
            | (Schema::TaggedUnion { .. }, _)
            | (Schema::Enum { .. }, _)
            | (Schema::OneOfClass { .. }, _) => Err(refuse(
                "they are not even of the same form".to_string(),
                &first,
                &second,
            )),
        }
    }

    /// The properties of both definitions as one list, or why they cannot be
    /// one.
    ///
    /// `holds` says how the form reads its properties, which decides what
    /// happens to one that only one definition has: a class holds all of them,
    /// so a mandatory one is taken as `Optional`; a tagged union holds exactly
    /// one of them, so an added variant binds nothing and is taken as it
    /// stands.
    fn merged_properties(
        key: &str,
        ours: &[Property],
        theirs: &[Property],
        holds: Holds,
    ) -> std::result::Result<Vec<Property>, String> {
        let mut merged = ours.to_vec();
        let mut added: Vec<Property> = Vec::new();
        for theirs in theirs {
            match ours.iter().find(|ours| ours.name == theirs.name) {
                Some(ours) if ours == theirs => {}
                Some(ours) => {
                    return Err(format!(
                        "both say what `{}` of `{key}` holds and they do not agree: \
                         `{}` against `{}`",
                        theirs.name, ours.class, theirs.class
                    ));
                }
                None => {
                    let mut theirs = theirs.clone();
                    // Required in one declaration's context and not in the
                    // other's, so required in neither of the one class.
                    if matches!(holds, Holds::AllOfThem) && theirs.r#type.is_none() {
                        theirs.r#type = Some(TypeFamily::Optional);
                    }
                    added.push(theirs);
                }
            }
        }
        // Whatever each was generated in order of, what is added is added in
        // one order, so the merged definition does not depend on which
        // declaration the generator reached first.
        added.sort_by(|a, b| a.name.cmp(&b.name));
        merged.extend(added);
        Ok(merged)
    }

    /// The same schema with no properties, for comparing everything else about
    /// it.
    fn without_properties(schema: &Schema) -> Schema {
        Self::with_properties(schema.clone(), Vec::new())
    }

    /// The same schema carrying `properties`.
    fn with_properties(schema: Schema, properties: Vec<Property>) -> Schema {
        match schema {
            Schema::Class {
                id,
                base,
                key,
                documentation,
                subdocument,
                r#abstract,
                inherits,
                unfoldable,
                shared,
                properties: _,
            } => Schema::Class {
                id,
                base,
                key,
                documentation,
                subdocument,
                r#abstract,
                inherits,
                unfoldable,
                shared,
                properties,
            },
            Schema::TaggedUnion {
                id,
                base,
                key,
                r#abstract,
                documentation,
                subdocument,
                properties: _,
                unfoldable,
                shared,
            } => Schema::TaggedUnion {
                id,
                base,
                key,
                r#abstract,
                documentation,
                subdocument,
                properties,
                unfoldable,
                shared,
            },
            // Neither an enum nor a `OneOfClass` carries a property list of
            // this shape; both are only ever compared whole.
            other @ (Schema::Enum { .. } | Schema::OneOfClass { .. }) => other,
        }
    }

    /// The name a schema is reduced under: its form, its namespace and its id.
    ///
    /// The **form** is part of it because a class and an enum of one name are
    /// two different things to TerminusDB and neither reads as the other. Every
    /// variant is named explicitly, so a form added to `Schema` is a compile
    /// error here rather than a schema that quietly stops being checked.
    fn schema_key(schema: &Schema) -> String {
        let (form, id, base) = match schema {
            Schema::Class { id, base, .. } => ("Class", id, base.clone()),
            Schema::TaggedUnion { id, base, .. } => ("TaggedUnion", id, base.clone()),
            Schema::Enum { id, base, .. } => ("Enum", id, base.clone()),
            // A `OneOfClass` carries no namespace of its own; its id is the
            // whole of its identity.
            Schema::OneOfClass { id, .. } => ("OneOfClass", id, None),
        };
        match base {
            Some(ns) => format!("{form} {ns}{id}"),
            None => format!("{form} {id}"),
        }
    }

    /// A schema's stored JSON with every object's keys in order, so two
    /// renderings of one definition compare equal whatever order their
    /// properties were generated in.
    ///
    /// `serde_json`'s map is a `BTreeMap` by default but an insertion-ordered
    /// map wherever any crate in the build asks for `preserve_order`, which one
    /// in this workspace does — so the ordering cannot be left to it.
    fn canonical_json(value: &serde_json::Value) -> String {
        fn ordered(value: &serde_json::Value) -> serde_json::Value {
            match value {
                serde_json::Value::Object(map) => {
                    let sorted: std::collections::BTreeMap<&String, serde_json::Value> =
                        map.iter().map(|(k, v)| (k, ordered(v))).collect();
                    serde_json::Value::Array(
                        sorted
                            .into_iter()
                            .map(|(k, v)| {
                                serde_json::Value::Array(vec![
                                    serde_json::Value::String(k.clone()),
                                    v,
                                ])
                            })
                            .collect(),
                    )
                }
                serde_json::Value::Array(items) => {
                    serde_json::Value::Array(items.iter().map(ordered).collect())
                }
                other => other.clone(),
            }
        }
        ordered(value).to_string()
    }

    /// Generate TerminusDB schema(s) from an XSD complex type.
    ///
    /// For mixed content types (text + elements interleaved), this generates:
    /// - The main class with a `content` property pointing to MixedContent
    /// - A `{TypeName}Inline` TaggedUnion for allowed inline element types
    /// - A `MixedContent{TypeName}` class with `text` and `subs: List` properties
    ///
    /// For non-mixed types, returns a single schema with individual child properties.
    fn generate_class_from_complex_type_with_context(
        &self,
        complex_type: &XsdComplexType,
        root_element_types: &std::collections::HashSet<String>,
        simple_types: &[XsdSimpleType],
        complex_types: &[XsdComplexType],
        uri_to_prefix: &std::collections::HashMap<String, String>,
    ) -> Result<Vec<Schema>> {
        // Extract namespace and local name from Clark notation: {namespace}localName
        let (namespace, local_name) = self.parse_clark_notation(if complex_type.is_anonymous {
            complex_type
                .element_name
                .as_ref()
                .unwrap_or(&complex_type.name)
        } else {
            &complex_type.name
        });

        // Convert to PascalCase for TerminusDB class naming convention
        let class_id = local_name.to_pascal_case();

        let mut schemas = Vec::new();
        let mut properties = Vec::new();

        // Add attribute properties (common to both mixed and non-mixed)
        if let Some(ref attributes) = complex_type.attributes {
            for attr in attributes {
                properties.push(self.attribute_to_property(attr, uri_to_prefix)?);
            }
        }

        // Generate children: List<{Type}Child> for elements with child elements.
        // This preserves XML element ordering via TDB's ordered List type.
        // The TaggedUnion allows heterogeneous children in the same list.
        let has_child_elements = complex_type
            .child_elements
            .as_ref()
            .is_some_and(|c| !c.is_empty());

        // Check if base type defines children (inherited — don't redefine to avoid
        // diamond property violation in TerminusDB)
        let base_has_children = if let Some(ref base_type) = complex_type.base_type {
            let (_, base_local_name) = self.parse_clark_notation(base_type);
            complex_types.iter().any(|ct| {
                let (_, ct_local) = self.parse_clark_notation(&ct.name);
                (ct_local == base_local_name || ct.name == *base_type)
                    && ct.child_elements.as_ref().is_some_and(|c| !c.is_empty())
            })
        } else {
            false
        };

        if has_child_elements && !base_has_children {
            let child_elements = complex_type.child_elements.as_ref().unwrap();
            let include_text = complex_type.mixed;

            let (child_union, child_union_name) = self.generate_children_union(
                &class_id,
                namespace.clone(),
                child_elements,
                include_text,
                simple_types,
            )?;

            schemas.push(child_union);
            properties.push(Property {
                name: "children".to_string(),
                r#type: Some(TypeFamily::List),
                class: child_union_name,
                unfold: false,
            });
        } else if !has_child_elements {
            // No child elements — check for text content
            let needs_text_property = complex_type.has_simple_content
                || (complex_type.mixed
                    && complex_type
                        .child_elements
                        .as_ref()
                        .map_or(true, |c| c.is_empty()));

            if needs_text_property {
                let text_type = if let Some(ref base_type) = complex_type.base_type {
                    let (_, base_local_name) = self.parse_clark_notation(base_type);
                    let base_class = base_local_name.to_pascal_case();
                    simple_types
                        .iter()
                        .find(|st| {
                            let st_local = self.parse_clark_notation(&st.qualified_name).1;
                            st_local.to_pascal_case() == base_class
                        })
                        .and_then(|st| st.base_type.clone())
                        .and_then(|bt| self.map_xsd_type_to_tdb_class(&bt).ok())
                        .unwrap_or_else(|| "xsd:string".to_string())
                } else {
                    "xsd:string".to_string()
                };

                properties.push(Property {
                    name: "_text".to_string(),
                    r#type: Some(TypeFamily::Optional),
                    class: text_type,
                    unfold: false,
                });
            }
        }
        // else: has_child_elements && base_has_children → inherited, don't redefine

        // Determine subdocument status:
        // - Document roots (entry points like "Topic") are NOT subdocuments - they're top-level documents
        // - All other types ARE subdocuments - they're embedded within their parent documents
        //
        // This is critical for TerminusDB property typing:
        // - If a property type is a non-subdocument, TerminusDB expects a REFERENCE (ID string)
        // - If a property type is a subdocument, TerminusDB expects an EMBEDDED object
        //
        // In XSD, named types (like title.class) define structure but are never instantiated directly.
        // Their anonymous extensions (like the title element type) are what actually get used.
        // Since properties are typed as the base types (TitleClass), those base types must also
        // be subdocuments to allow embedding instances of derived types (Title).
        let subdocument = !root_element_types.contains(&class_id);

        // Key strategy: `Random` throughout, which here means "the id is the
        // caller's to supply".
        //
        // A document root used to be `ValueHash` — content-based addressing — and
        // that made a chunk root's entity id two things it must not be. It
        // changed with every edit, so no revision of a chunk shared the root
        // identity of the last; and it could not be *set*, because the id would
        // be derived from content that was about to carry it. A chunk root is
        // exactly the element that needs a settable, stable id: it carries the
        // `xs:ID` a link names, and that value and the stored entity's id are
        // meant to be one thing. `Random` only decides who mints when nobody
        // says — supply `@id` and TerminusDB keeps it.
        //
        // A subdocument must not be `ValueHash` for a different reason: it makes
        // TerminusDB fail instance insertion outright ("Unexpected failure in
        // request handler").
        let key = Key::Random;

        // Extract inheritance from XSD base_type (for extension/restriction)
        // IMPORTANT: When a complex type has simpleContent extending a simple type,
        // we should NOT create class inheritance because simple types don't become
        // TerminusDB classes. Instead, the _text property captures the value.
        let inherits = if let Some(ref base_type) = complex_type.base_type {
            let (base_ns, base_local_name) = self.parse_clark_notation(base_type);
            let base_class = base_local_name.to_pascal_case();

            // Check if base is an XSD built-in primitive type (xs:string, xs:integer, etc.)
            // Note: parse_clark_notation adds a # suffix, so check for both variants
            let base_is_xsd_primitive = base_ns
                .as_ref()
                .map(|ns| {
                    ns == "http://www.w3.org/2001/XMLSchema"
                        || ns == "http://www.w3.org/2001/XMLSchema#"
                })
                .unwrap_or(false);

            // Check if this is simpleContent extending a simple type
            let base_is_simple_type = complex_type.has_simple_content
                && (base_is_xsd_primitive
                    || simple_types.iter().any(|st| {
                        let st_local = self.parse_clark_notation(&st.qualified_name).1;
                        st_local.to_pascal_case() == base_class
                    }));

            if base_is_simple_type {
                // Simple type bases don't become class inheritance
                vec![]
            } else if base_class == class_id {
                // Self-inheritance: This can happen when an element has an anonymous
                // complexType that extends a named complexType with the same name.
                // For example: <element name="inline"> with anonymous type extending
                // <complexType name="inline">. Both get class name "Inline", but we
                // can't have Inline inherit from itself. Skip this inheritance.
                vec![]
            } else {
                vec![base_class]
            }
        } else {
            vec![]
        };

        // Add the main class schema
        // Note: We set `base` from XSD namespace to enable multi-namespace support.
        // When the namespace is set, Instance serialization produces fully-qualified
        // @type: "http://xsd-namespace#ClassName" which matches the expanded schema URI
        // when the schema is inserted with Context { schema: "http://xsd-namespace#" }.
        // This allows multiple XSD schemas with the same class names to coexist.
        // Non-subdocument classes (chunk boundaries) are marked @unfoldable
        // so they get inlined when fetching the root document with unfold=true.
        // This enables loading a full publication tree in a single TDB query.
        let unfoldable = !subdocument;

        schemas.push(Schema::Class {
            id: class_id,
            base: namespace.clone(),
            key,
            documentation: None,
            subdocument,
            r#abstract: false,
            inherits,
            unfoldable,
            shared: false,
            properties,
        });

        Ok(schemas)
    }

    /// Generate a TerminusDB schema from an XSD simple type.
    ///
    /// - Simple types with enumeration restrictions become Schema::Enum.
    /// - Union types (xs:union) become Schema::TaggedUnion.
    /// - Other simple types (type aliases, pattern restrictions) are skipped
    ///   because they map to primitive xsd: types or string patterns.
    ///
    /// Returns None if the simple type doesn't need a schema definition.
    fn generate_from_simple_type(&self, simple_type: &XsdSimpleType) -> Result<Option<Schema>> {
        // Extract namespace and local name from Clark notation
        let (namespace, local_name) = self.parse_clark_notation(&simple_type.name);

        // Convert to PascalCase for TerminusDB naming
        let type_id = local_name.to_pascal_case();

        // Check for union types (xs:union memberTypes="...")
        if simple_type.variety == Some(SimpleTypeVariety::Union) {
            if let Some(ref member_types) = simple_type.member_types {
                let properties: Vec<Property> = member_types
                    .iter()
                    .map(|member_type| {
                        // Map the member type to a TerminusDB class
                        let class = self
                            .map_xsd_type_to_tdb_class(member_type)
                            .unwrap_or_else(|_| "xsd:anySimpleType".to_string());

                        // Create tag name from the class (lowercase, strip xsd: prefix)
                        let tag_name = if class.starts_with("xsd:") {
                            class.strip_prefix("xsd:").unwrap().to_string()
                        } else {
                            class.chars().next().unwrap().to_lowercase().to_string() + &class[1..]
                        };

                        Property {
                            name: tag_name,
                            r#type: None, // TaggedUnion variants are mutually exclusive, not optional
                            class,
                            unfold: false,
                        }
                    })
                    .collect();

                // TaggedUnion for XSD union - subdocument with Random key
                return Ok(Some(Schema::TaggedUnion {
                    id: type_id,
                    base: namespace.clone(), // Use XSD namespace for multi-namespace support
                    key: Key::Random,
                    r#abstract: false,
                    documentation: None,
                    subdocument: true, // Union values are embedded
                    properties,
                    unfoldable: false,
                    shared: false,
                }));
            }
        }

        // Check if this simple type has enumeration restrictions
        if let Some(ref restrictions) = simple_type.restrictions {
            for restriction in restrictions {
                if let Restriction::Enumeration { values } = restriction {
                    // Generate Schema::Enum for enumeration types
                    return Ok(Some(Schema::Enum {
                        id: type_id,
                        base: namespace.clone(), // Use XSD namespace for multi-namespace support
                        documentation: None,
                        values: values.clone(),
                    }));
                }
            }
        }

        // Simple types without enumeration or union don't need separate schema definitions
        // They map to xsd: primitives (string, integer, etc.) or are just restricted
        // string types that TerminusDB represents as xsd:string
        Ok(None)
    }

    /// Parse Clark notation to extract namespace and local name.
    ///
    /// Clark notation format: `{http://example.com/ns}localName`
    /// Returns: (Some(namespace_with_hash), localName) or (None, fullName)
    ///
    /// The namespace is returned with a `#` suffix for TerminusDB URI compatibility.
    /// For example: `{http://example.com/book}Doc` returns `Some("http://example.com/book#")`.
    fn parse_clark_notation(&self, name: &str) -> (Option<String>, String) {
        if let Some(start) = name.find('{') {
            if let Some(end) = name.find('}') {
                let mut namespace = name[start + 1..end].to_string();
                // Add # suffix for TerminusDB URI format if not already present
                if !namespace.ends_with('#') && !namespace.ends_with('/') {
                    namespace.push('#');
                }
                let local_name = name[end + 1..].to_string();
                return (Some(namespace), local_name);
            }
        }
        // No Clark notation found, return name as-is
        (None, name.to_string())
    }

    /// Convert an XSD attribute to a TDB property.
    ///
    /// For namespaced attributes (like xlink:href), the property name includes
    /// the namespace prefix so TDB can resolve it via the context.
    fn attribute_to_property(
        &self,
        attr: &XsdAttribute,
        uri_to_prefix: &std::collections::HashMap<String, String>,
    ) -> Result<Property> {
        let class = self.map_xsd_type_to_tdb_class(&attr.attr_type)?;

        let r#type = match attr.use_type.as_str() {
            "required" => None,
            _ => Some(TypeFamily::Optional),
        };

        // Use namespace-prefixed name for namespaced attributes
        let name = if let Some(ref ns) = attr.namespace {
            if let Some(prefix) = uri_to_prefix.get(ns.as_str()) {
                format!("{}:{}", prefix, attr.name)
            } else {
                attr.name.clone()
            }
        } else {
            let (_, local_name) = self.parse_clark_notation(&attr.name);
            local_name
        };

        Ok(Property {
            name,
            r#type,
            class,
            unfold: false,
        })
    }

    fn child_element_to_property(
        &self,
        element: &ChildElement,
        simple_types: &[XsdSimpleType],
    ) -> Result<Property> {
        // Check if the element's type is a list simple type
        let is_list_type = self.is_list_simple_type(&element.element_type, simple_types);

        // For list types, use TypeFamily::List regardless of cardinality
        // xs:list types represent space-separated values in a single element,
        // not multiple XML elements (which would use Set based on maxOccurs)
        let r#type = if is_list_type {
            Some(TypeFamily::List)
        } else {
            let min = element.min_occurs.unwrap_or(1);
            let max = element.max_occurs.clone();

            match (min, &max) {
                // minOccurs=0, maxOccurs=unbounded -> Set (can have 0 or more)
                (0, Some(Cardinality::Unbounded)) => Some(TypeFamily::Set(SetCardinality::None)),
                // minOccurs=0, maxOccurs=1 -> Optional (can have 0 or 1)
                (0, Some(Cardinality::Number(1))) | (0, None) => Some(TypeFamily::Optional),
                // minOccurs=1, maxOccurs=unbounded -> Set (must have at least 1)
                (1, Some(Cardinality::Unbounded)) => Some(TypeFamily::Set(SetCardinality::None)),
                // minOccurs=1, maxOccurs=1 -> Treat as Optional
                // This is a pragmatic choice because XSD content models often have complex
                // optionality from choice/sequence combinations that we don't fully analyze.
                // For example, an element in a choice branch is effectively optional even
                // if it has minOccurs=1, because another branch can be taken instead.
                (1, Some(Cardinality::Number(1))) | (1, None) => Some(TypeFamily::Optional),
                // Other cases with max > 1 -> Set
                _ => match max {
                    Some(Cardinality::Unbounded) => Some(TypeFamily::Set(SetCardinality::None)),
                    Some(Cardinality::Number(n)) if n > 1 => {
                        Some(TypeFamily::Set(SetCardinality::None))
                    }
                    _ => Some(TypeFamily::Optional),
                },
            }
        };

        // For list types, we need the item type as the class
        // TODO: Once item_type is extracted from xmlschema-rs, use that here
        // For now, if it's a list type without item_type, we fall back to the type name
        let class = if is_list_type {
            // Try to get item_type from the simple type
            if let Some(st) = simple_types.iter().find(|st| {
                st.name == element.element_type || st.qualified_name == element.element_type
            }) {
                st.item_type.clone().unwrap_or_else(|| {
                    // Fallback: use base_type if available, otherwise xsd:anySimpleType
                    st.base_type
                        .clone()
                        .map(|bt| {
                            self.map_xsd_type_to_tdb_class(&bt)
                                .unwrap_or_else(|_| "xsd:anySimpleType".to_string())
                        })
                        .unwrap_or_else(|| "xsd:anySimpleType".to_string())
                })
            } else {
                self.map_xsd_type_to_tdb_class(&element.element_type)?
            }
        } else {
            // For non-list types, first check if it's a simple type and map to its primitive base
            let (_, type_name) = self.parse_clark_notation(&element.element_type);
            if let Some(st) = simple_types.iter().find(|st| {
                st.name == type_name
                    || st.qualified_name == element.element_type
                    || st.name == element.element_type
            }) {
                // This is a simple type - map to its base XSD type
                st.base_type
                    .clone()
                    .map(|bt| {
                        self.map_xsd_type_to_tdb_class(&bt)
                            .unwrap_or_else(|_| "xsd:string".to_string())
                    })
                    .unwrap_or_else(|| "xsd:string".to_string())
            } else {
                self.map_xsd_type_to_tdb_class(&element.element_type)?
            }
        };

        // Extract local name from Clark notation for property name
        let (_, local_name) = self.parse_clark_notation(&element.name);

        Ok(Property {
            name: local_name,
            r#type,
            class,
            unfold: false,
        })
    }

    /// Check if a type name refers to a list simple type
    fn is_list_simple_type(&self, type_name: &str, simple_types: &[XsdSimpleType]) -> bool {
        simple_types.iter().any(|st| {
            (st.name == type_name || st.qualified_name == type_name)
                && st.variety == Some(SimpleTypeVariety::List)
        })
    }

    /// One of MathML's own simple types, mapped to the closest XSD primitive —
    /// asked **only** of a type in MathML's namespace.
    ///
    /// The table is here because MathML is embedded in JATS, BITS and DITA, and
    /// those schemas are not ours to change. It was matched against the local
    /// name alone, so a `number`, `length`, `color` or `character` in *any*
    /// namespace got MathML's mapping; `mathml_type_names_tests` holds that
    /// fixed in both directions.
    ///
    /// Every one of these is a plain restriction of an XSD built-in
    /// (`mathml3-presentation.xsd`), so `simple_type_bases` would resolve them
    /// correctly on its own wherever the MathML schema is actually in scope.
    /// The table is kept, and scoped, because it also answers where it is not —
    /// a schema that refers to MathML without importing it.
    ///
    /// `number` is `xsd:decimal` and not `xsd:integer`: MathML declares it
    /// `<xs:restriction base="xs:decimal"/>`, and `@scriptsizemultiplier`
    /// defaults to 0.71, so an integer lost it. That was wrong for MathML
    /// itself, not only for everyone who happened to share the name.
    fn mathml_simple_type(local_name: &str) -> Option<&'static str> {
        Some(match local_name {
            "character" | "Character" | "color" | "Color" | "length" | "Length"
            | "mpadded-length" | "MpaddedLength" | "group-alignment-list" | "GroupAlignmentList"
            | "group-alignment-list-list" | "GroupAlignmentListList" => "xsd:string",
            "number" | "Number" => "xsd:decimal",
            "positive-integer" | "PositiveInteger" | "unsigned-integer" | "UnsignedInteger" => {
                "xsd:integer"
            }
            _ => return None,
        })
    }

    fn map_xsd_type_to_tdb_class(&self, xsd_type: &str) -> Result<String> {
        // Check for unresolved elements - these are errors, not xs:anyType
        if xsd_type.starts_with("UNRESOLVED:") {
            let element_name = xsd_type.strip_prefix("UNRESOLVED:").unwrap_or(xsd_type);
            return Err(crate::XsdError::Parsing(format!(
                "Element '{}' has unresolved type - element declaration not found in schema",
                element_name
            )));
        }

        // Extract the namespace *and* the local name from Clark notation. The
        // namespace used to be split off here and dropped, which is what made
        // the MathML table below namespace-blind: see
        // [`Self::mathml_simple_type`].
        let (namespace, type_name) = match xsd_type.split_once('}') {
            Some((namespace, local)) => (Some(namespace.trim_start_matches('{')), local),
            None => (None, xsd_type),
        };

        // MathML's own simple types, and only in MathML's own namespace.
        if namespace == Some(MATHML_NAMESPACE) {
            if let Some(mapped) = Self::mathml_simple_type(type_name) {
                return Ok(mapped.to_string());
            }
        }

        // Map XSD built-in types to TerminusDB types
        let mapped = match type_name {
            "string" | "xs:string" | "xsd:string" => "xsd:string",
            "normalizedString" | "xs:normalizedString" | "xsd:normalizedString" => "xsd:string",
            "token" | "xs:token" | "xsd:token" => "xsd:string",
            "NMTOKEN" | "xs:NMTOKEN" | "xsd:NMTOKEN" => "xsd:string",
            "NCName" | "xs:NCName" | "xsd:NCName" => "xsd:string",
            "ID" | "xs:ID" | "xsd:ID" => "xsd:string",
            "IDREF" | "xs:IDREF" | "xsd:IDREF" => "xsd:string",
            "IDREFS" | "xs:IDREFS" | "xsd:IDREFS" | "Idrefs" => "xsd:string",
            "NMTOKENS" | "xs:NMTOKENS" | "xsd:NMTOKENS" | "Nmtokens" => "xsd:string",
            "anyURI" | "xs:anyURI" | "xsd:anyURI" => "xsd:string",
            "integer" | "xs:integer" | "xsd:integer" => "xsd:integer",
            "int" | "xs:int" | "xsd:int" => "xsd:integer",
            "long" | "xs:long" | "xsd:long" => "xsd:integer",
            "short" | "xs:short" | "xsd:short" => "xsd:integer",
            "byte" | "xs:byte" | "xsd:byte" => "xsd:integer",
            "nonNegativeInteger" | "xs:nonNegativeInteger" | "xsd:nonNegativeInteger" => {
                "xsd:integer"
            }
            "positiveInteger" | "xs:positiveInteger" | "xsd:positiveInteger" => "xsd:integer",
            "unsignedInt" | "xs:unsignedInt" | "xsd:unsignedInt" => "xsd:integer",
            "decimal" | "xs:decimal" | "xsd:decimal" => "xsd:decimal",
            "float" | "xs:float" | "xsd:float" => "xsd:decimal",
            "double" | "xs:double" | "xsd:double" => "xsd:decimal",
            "boolean" | "xs:boolean" | "xsd:boolean" => "xsd:boolean",
            "dateTime" | "xs:dateTime" | "xsd:dateTime" => "xsd:dateTime",
            "date" | "xs:date" | "xsd:date" => "xsd:date",
            "time" | "xs:time" | "xsd:time" => "xsd:dateTime",
            "gYear" | "xs:gYear" | "xsd:gYear" => "xsd:gYear",
            "gYearMonth" | "xs:gYearMonth" | "xsd:gYearMonth" => "xsd:gYearMonth",
            "base64Binary" | "xs:base64Binary" | "xsd:base64Binary" => "xsd:string",
            "hexBinary" | "xs:hexBinary" | "xsd:hexBinary" => "xsd:string",
            "unsignedLong" | "xs:unsignedLong" | "xsd:unsignedLong" => "xsd:integer",
            "unsignedShort" | "xs:unsignedShort" | "xsd:unsignedShort" => "xsd:integer",
            "unsignedByte" | "xs:unsignedByte" | "xsd:unsignedByte" => "xsd:integer",
            "negativeInteger" | "xs:negativeInteger" | "xsd:negativeInteger" => "xsd:integer",
            "nonPositiveInteger" | "xs:nonPositiveInteger" | "xsd:nonPositiveInteger" => {
                "xsd:integer"
            }
            // xs:anyType allows arbitrary content - map to sys:JSON (unconstrained JSON subdocument)
            "anyType" | "xs:anyType" | "xsd:anyType" => "sys:JSON",
            // Check if this is a restricted simple type with a base type.
            // Types like HeadingLevelType (restriction of xs:positiveInteger)
            // don't get their own TDB schema — resolve to the base type instead.
            other => {
                if let Some(base) = self.simple_type_bases.get(other).cloned() {
                    return self.map_xsd_type_to_tdb_class(&base);
                }
                // Also try Clark notation stripped name
                let stripped = other.split('}').last().unwrap_or(other);
                if stripped != other {
                    if let Some(base) = self.simple_type_bases.get(stripped).cloned() {
                        return self.map_xsd_type_to_tdb_class(&base);
                    }
                }
                // Genuine user-defined class - convert to PascalCase
                return Ok(other.to_pascal_case());
            }
        };

        Ok(mapped.to_string())
    }

    // ========================================================================
    // Mixed Content Support
    // ========================================================================

    /// Generate a `{TypeName}Child` TaggedUnion for an element's allowed children.
    ///
    /// Each variant corresponds to an allowed child element type.
    /// If `include_text_variant` is true (mixed content), a `text: xsd:string` variant is added
    /// to represent text nodes interspersed with child elements.
    ///
    /// Returns: (union_schema, union_type_name)
    fn generate_children_union(
        &self,
        type_name: &str,
        namespace: Option<String>,
        child_elements: &[ChildElement],
        include_text_variant: bool,
        simple_types: &[XsdSimpleType],
    ) -> Result<(Schema, String)> {
        let union_name = format!("{}Child", type_name);

        let mut union_properties: Vec<Property> = child_elements
            .iter()
            .filter_map(|element| {
                // How often an element may repeat is already carried by the
                // enclosing `children: List<…>`, so a variant needs no type
                // family for that — with one exception. An `xs:list`-typed
                // element holds space-separated values *within a single
                // element*, which the container cannot express, so that
                // variant keeps its List family and item class.
                // `child_element_to_property` resolves both.
                let prop = self.child_element_to_property(element, simple_types).ok()?;
                let is_list_value =
                    self.is_list_simple_type(&element.element_type, simple_types);
                Some(Property {
                    name: prop.name,
                    r#type: if is_list_value {
                        Some(TypeFamily::List)
                    } else {
                        None
                    },
                    class: prop.class,
                    unfold: false,
                })
            })
            .collect();

        if include_text_variant {
            union_properties.push(Property {
                name: "text".to_string(),
                r#type: None,
                class: "xsd:string".to_string(),
                unfold: false,
            });
        }

        let union_schema = Schema::TaggedUnion {
            id: union_name.clone(),
            base: namespace,
            key: Key::Random,
            r#abstract: false,
            documentation: None,
            subdocument: true,
            properties: union_properties,
            unfoldable: false,
            shared: false,
        };

        Ok((union_schema, union_name))
    }

    /// Check if a complex type should use mixed content handling.
    ///
    /// Mixed content is used when:
    /// 1. The type is marked as mixed (complex_type.mixed == true)
    /// 2. The type has child elements
    fn should_use_mixed_content(&self, complex_type: &XsdComplexType) -> bool {
        complex_type.mixed
            && complex_type
                .child_elements
                .as_ref()
                .map_or(false, |children| !children.is_empty())
    }
}

impl Default for XsdToSchemaGenerator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_namespace_http_unchanged() {
        // HTTP URIs should pass through unchanged
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("http://example.com/ns#"),
            "http://example.com/ns#"
        );
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("https://example.com/ns/"),
            "https://example.com/ns/"
        );
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("http://www.w3.org/2001/XMLSchema#"),
            "http://www.w3.org/2001/XMLSchema#"
        );
    }

    #[test]
    fn test_normalize_namespace_urn_transformed() {
        // URN namespaces should be transformed to HTTPS URIs
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("urn:hl7-org:v3#"),
            "https://paraplu.cloud/xsd/urn/hl7-org/v3#"
        );
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri(
                "urn:oasis:names:tc:dita:xsd:topic.xsd:1.3#"
            ),
            "https://paraplu.cloud/xsd/urn/oasis/names/tc/dita/xsd/topic.xsd/1.3#"
        );
    }

    #[test]
    fn test_normalize_namespace_preserves_suffix() {
        // Should preserve # suffix
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("urn:test:ns#"),
            "https://paraplu.cloud/xsd/urn/test/ns#"
        );
        // Should preserve / suffix
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("urn:test:ns/"),
            "https://paraplu.cloud/xsd/urn/test/ns/"
        );
        // Should add # if no suffix
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("urn:test:ns"),
            "https://paraplu.cloud/xsd/urn/test/ns#"
        );
    }

    #[test]
    fn test_normalize_namespace_custom_scheme() {
        // Other custom schemes should also be transformed
        assert_eq!(
            XsdToSchemaGenerator::normalize_namespace_to_uri("custom:my:namespace#"),
            "https://paraplu.cloud/xsd/custom/my/namespace#"
        );
    }
}
