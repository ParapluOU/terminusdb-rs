use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub struct Info {
    #[serde(rename = "@type")]
    pub response_type: String,

    #[serde(rename = "api:info")]
    pub info: ApiInfo,

    #[serde(rename = "api:status")]
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Database {
    #[serde(rename = "@id")]
    pub id: Option<String>,

    #[serde(rename = "@type")]
    pub database_type: Option<String>,

    pub comment: Option<String>,

    pub creation_date: Option<String>,

    pub label: Option<String>,

    pub name: Option<String>,

    pub state: Option<String>,

    // The actual response seems to use "path" as the main identifier
    pub path: Option<String>,

    // When branches=true, we get a branches array
    pub branches: Option<Vec<String>>,
}

impl Database {
    /// Extracts the database name from the path.
    /// For example, "admin/mydb" returns "mydb"
    pub fn database_name(&self) -> Option<String> {
        self.path
            .as_ref()
            .and_then(|p| p.split('/').last().map(|s| s.to_string()))
    }

    /// Extracts the organization from the path.
    /// For example, "admin/mydb" returns "admin"
    pub fn organization(&self) -> Option<String> {
        self.path.as_ref().and_then(|p| {
            let parts: Vec<&str> = p.split('/').collect();
            if parts.len() >= 2 {
                Some(parts[0].to_string())
            } else {
                None
            }
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiInfo {
    pub authority: String,

    pub storage: StorageInfo,

    /// Absent when the request was made anonymously: the server redacts the
    /// version and the revision for an unauthenticated caller, so `None` here
    /// says "we were not told", never "there is no version".
    pub terminusdb: Option<TerminusDbInfo>,

    #[serde(rename = "terminusdb_store")]
    pub terminusdb_store: Option<StoreInfo>,

    /// `community` or `enterprise`. Absent on a build that predates the field.
    pub edition: Option<String>,

    /// Which build of TerminusDB answered — `paraplu` for our fork. Absent on
    /// upstream, which does not report one.
    ///
    /// Deliberately a string and deliberately not something to branch on: the
    /// server's own `distribution/1` says it "says who built the server, not
    /// what it can do", and an older build of one distribution answers the same
    /// name while lacking a surface. Ask [`ApiInfo::has`] instead.
    pub distribution: Option<String>,

    /// The non-upstream surfaces this server actually carries, derived
    /// server-side from what registered rather than from a literal. Absent on a
    /// build that does not report the field at all, which is a different fact
    /// from reporting none.
    pub extensions: Option<Vec<Extension>>,

    /// Which HTTP engine is serving — the Rust webserver or SWI-Prolog's own.
    pub http_engine: Option<HttpEngine>,

    pub indexer: Option<IndexerInfo>,
}

impl ApiInfo {
    /// Whether the server reported carrying `extension`.
    ///
    /// `false` where the field is absent as well as where it is present and
    /// does not list it: a build too old to report its extensions is a build
    /// too old to have them.
    pub fn has(&self, extension: &Extension) -> bool {
        self.extensions
            .as_ref()
            .is_some_and(|carried| carried.contains(extension))
    }
}

/// A non-upstream surface a server reports carrying.
///
/// An unrecognised name is **kept** as [`Extension::Other`] rather than
/// dropped, so a client built before a surface existed still reports what the
/// server said it had.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extension {
    /// The pollable per-commit diff log at `/api/graphql/_difflog/<org>/<db>`.
    DiffLog,
    /// After-commit fan-out for derived structures.
    CommitHooks,
    Other(String),
}

impl Extension {
    pub fn as_str(&self) -> &str {
        match self {
            Extension::DiffLog => "difflog",
            Extension::CommitHooks => "commit_hooks",
            Extension::Other(name) => name,
        }
    }
}

impl From<String> for Extension {
    fn from(name: String) -> Self {
        match name.as_str() {
            "difflog" => Extension::DiffLog,
            "commit_hooks" => Extension::CommitHooks,
            _ => Extension::Other(name),
        }
    }
}

impl Serialize for Extension {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Extension {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Extension::from(String::deserialize(deserializer)?))
    }
}

/// Which HTTP engine is serving requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpEngine {
    /// The Rust webserver, which is the default.
    Metal,
    /// SWI-Prolog's own HTTP server, selected with
    /// `TERMINUSDB_SERVER_BACKEND=swipl`.
    Swipl,
    Other(String),
}

impl HttpEngine {
    pub fn as_str(&self) -> &str {
        match self {
            HttpEngine::Metal => "metal",
            HttpEngine::Swipl => "swipl",
            HttpEngine::Other(name) => name,
        }
    }
}

impl From<String> for HttpEngine {
    fn from(name: String) -> Self {
        match name.as_str() {
            "metal" => HttpEngine::Metal,
            "swipl" => HttpEngine::Swipl,
            _ => HttpEngine::Other(name),
        }
    }
}

impl Serialize for HttpEngine {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HttpEngine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(HttpEngine::from(String::deserialize(deserializer)?))
    }
}

/// The vector indexer's configuration and whether it is actually usable.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerInfo {
    /// `none`, `http_vectorlink`, `http_legacy_vectorlink`.
    pub backend: String,
    /// The backend is not `none`.
    pub configured: bool,
    /// The indexer FFI predicates are registered.
    pub available: bool,
    /// An OpenAI-compatible endpoint answered the last probe.
    pub endpoint_available: bool,
    /// A tokenizer the embedded engine can load is present.
    pub tokenizer_available: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageInfo {
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct TerminusDbInfo {
    pub git_hash: String,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoreInfo {
    pub version: String,
}
