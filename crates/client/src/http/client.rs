//! Core HTTP client struct and constructors

use super::auth::AuthApply;
#[cfg(not(target_arch = "wasm32"))]
use reqwest::Client;

use {
    crate::{
        debug::{DebugConfig, OperationFilter, OperationLog, QueryLogEntry, QueryLogger},
        Info,
    },
    ::tracing::{debug, instrument},
    anyhow::Context,
    std::{
        collections::HashSet,
        env,
        sync::{Arc, Mutex, RwLock},
        time::Duration,
    },
    url::Url,
};

use super::auth::AuthMethod;
use super::url_builder::UrlBuilder;

/// Check if SSE (Server-Sent Events) is enabled via environment variable.
///
/// SSE is disabled by default and must be explicitly enabled by setting
/// the TERMINUSDB_SSE environment variable to "true", "1", "yes", or "on".
#[cfg(not(target_arch = "wasm32"))]
fn is_sse_enabled() -> bool {
    env::var("TERMINUSDB_SSE")
        .ok()
        .and_then(|v| {
            let v = v.to_lowercase();
            match v.as_str() {
                "true" | "1" | "yes" | "on" => Some(true),
                _ => None,
            }
        })
        .unwrap_or(false)
}

#[derive(Clone)]
pub struct TerminusDBHttpClient {
    pub endpoint: Url,
    // Use conditional compilation for the http client
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) http: Client,
    /// user auth for this user
    pub(crate) user: String,
    /// this user's password
    pub(crate) pass: String,
    /// organization that we are logging in for
    pub(crate) org: String,
    /// optional advanced-auth override (Bearer/API-key); defaults to Basic
    pub(crate) auth_override: Option<AuthMethod>,
    /// Operation log for debugging
    pub(crate) operation_log: OperationLog,
    /// Query logger for persistent logging
    pub(crate) query_logger: Arc<RwLock<Option<QueryLogger>>>,
    /// Debug configuration
    pub(crate) debug_config: Arc<RwLock<DebugConfig>>,
    /// Cache of ensured databases to avoid repeated ensure_database calls
    pub(crate) ensured_databases: Arc<Mutex<HashSet<String>>>,
    /// Centralized SSE manager for change listeners (lazily initialized)
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) sse_manager: Arc<RwLock<Option<Arc<super::sse_manager::SseManager>>>>,
    /// Semaphore for limiting concurrent read operations (GET requests)
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) read_semaphore: Option<Arc<tokio::sync::Semaphore>>,
    /// Semaphore for limiting concurrent write operations (POST/PUT/DELETE requests)
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) write_semaphore: Option<Arc<tokio::sync::Semaphore>>,
}

// Wrap the entire impl block with a conditional compilation attribute
#[cfg(not(target_arch = "wasm32"))]
impl TerminusDBHttpClient {
    /// Creates a client connected to a local TerminusDB instance.
    ///
    /// This is a convenience constructor that connects to `http://localhost:6363`
    /// using default admin credentials. Ideal for development and testing.
    ///
    /// The password is determined by checking environment variables in order:
    /// 1. `TERMINUSDB_ADMIN_PASS` - for Docker image compatibility
    /// 2. `TERMINUSDB_PASS` - existing convention
    /// 3. Falls back to "root" if neither is set
    ///
    /// # Returns
    /// A client instance connected to the local TerminusDB server
    ///
    /// # Example
    /// ```rust
    /// let client = TerminusDBHttpClient::local_node().await;
    /// ```
    ///
    /// # Equivalent to
    /// ```rust
    /// TerminusDBHttpClient::new(
    ///     Url::parse("http://localhost:6363").unwrap(),
    ///     "admin", "root", "admin"
    /// ).await.unwrap()
    /// ```
    #[instrument(name = "terminus.client.local_node")]
    pub async fn local_node() -> Self {
        // Check for password in environment variables
        let password = env::var("TERMINUSDB_ADMIN_PASS")
            .or_else(|_| env::var("TERMINUSDB_PASS"))
            .unwrap_or_else(|_| "root".to_string());

        Self::new(
            Url::parse("http://localhost:6363").unwrap(),
            "admin",
            &password,
            "admin",
        )
        .await
        .unwrap()
    }

    #[instrument(name = "terminus.client.local_node_with_database", fields(db = %db))]
    pub async fn local_node_with_database(db: &str) -> anyhow::Result<Self> {
        let client = Self::local_node().await;
        client.ensure_database(db).await
    }

    /// Creates a client connected to a local TerminusDB instance with a test database.
    ///
    /// This is a convenience constructor that connects to a local TerminusDB server
    /// and ensures a "test" database exists. Ideal for integration tests and development.
    ///
    /// # Returns
    /// A client instance connected to the local TerminusDB server with "test" database
    ///
    /// # Example
    /// ```rust
    /// let client = TerminusDBHttpClient::local_node_test().await?;
    /// // Ready to use with "test" database
    /// ```
    #[instrument(name = "terminus.client.local_node_test")]
    pub async fn local_node_test() -> anyhow::Result<Self> {
        let client = Self::local_node().await;
        client.ensure_database("test").await
    }

    /// Creates a new TerminusDB HTTP client with custom connection parameters.
    ///
    /// # Arguments
    /// * `endpoint` - The TerminusDB server endpoint URL (will have "/api" appended)
    /// * `user` - Username for authentication
    /// * `pass` - Password for authentication
    /// * `org` - Organization name
    ///
    /// # Returns
    /// A configured client instance
    ///
    /// # Example
    /// ```rust
    /// use url::Url;
    ///
    /// let client = TerminusDBHttpClient::new(
    ///     Url::parse("https://my-terminusdb.com").unwrap(),
    ///     "my_user",
    ///     "my_password",
    ///     "my_org"
    /// ).await?;
    /// ```
    #[instrument(
        name = "terminus.client.new",
        skip(pass),
        fields(
            endpoint = %endpoint,
            user = %user,
            org = %org
        ),
        err
    )]
    pub async fn new(endpoint: Url, user: &str, pass: &str, org: &str) -> anyhow::Result<Self> {
        Self::new_with_timeout(endpoint, user, pass, org, None).await
    }

    /// Creates a new TerminusDB HTTP client with custom connection parameters and timeout.
    ///
    /// # Arguments
    /// * `endpoint` - The TerminusDB server endpoint URL (will have "/api" appended)
    /// * `user` - Username for authentication
    /// * `pass` - Password for authentication
    /// * `org` - Organization name
    /// * `request_timeout` - Optional request timeout. If None, uses TERMINUSDB_DEFAULT_REQUEST_TIMEOUT
    ///   env var or defaults to 60 seconds.
    ///
    /// # Returns
    /// A configured client instance
    ///
    /// # Example
    /// ```rust
    /// use url::Url;
    /// use std::time::Duration;
    ///
    /// // Create a client with a 15-minute timeout for test environments
    /// let client = TerminusDBHttpClient::new_with_timeout(
    ///     Url::parse("https://my-terminusdb.com").unwrap(),
    ///     "my_user",
    ///     "my_password",
    ///     "my_org",
    ///     Some(Duration::from_secs(900))
    /// ).await?;
    /// ```
    #[instrument(
        name = "terminus.client.new_with_timeout",
        skip(pass),
        fields(
            endpoint = %endpoint,
            user = %user,
            org = %org,
            timeout_secs = ?request_timeout.map(|d| d.as_secs())
        ),
        err
    )]
    pub async fn new_with_timeout(
        endpoint: Url,
        user: &str,
        pass: &str,
        org: &str,
        request_timeout: Option<Duration>,
    ) -> anyhow::Result<Self> {
        Self::new_with_headers(
            endpoint,
            user,
            pass,
            org,
            request_timeout,
            reqwest::header::HeaderMap::new(),
        )
        .await
    }

    /// As [`Self::new_with_timeout`], with headers sent on every request.
    ///
    /// Added for `terminusdb-cache`, where a derivation's reads have to be
    /// labelled with the scope that is recording their dependencies. Labelling
    /// them at each call site is exactly the bookkeeping that gets forgotten on
    /// one path and then silently under-tracks the result, so the label belongs
    /// to the client rather than to the call.
    ///
    /// The headers are reqwest defaults: a per-request header of the same name
    /// overrides them.
    pub async fn new_with_headers(
        mut endpoint: Url,
        user: &str,
        pass: &str,
        org: &str,
        request_timeout: Option<Duration>,
        default_headers: reqwest::header::HeaderMap,
    ) -> anyhow::Result<Self> {
        let err = format!("Cannot modify segments for endpoint: {}", &endpoint);

        endpoint.path_segments_mut().expect(&err).push("api");

        let timeout = request_timeout.unwrap_or_else(|| {
            let default_secs = env::var("TERMINUSDB_DEFAULT_REQUEST_TIMEOUT")
                .unwrap_or("60".to_string())
                .parse::<u64>()
                .unwrap_or(60);
            Duration::from_secs(default_secs)
        });

        let mut client = Self {
            user: user.to_string(),
            pass: pass.to_string(),
            endpoint: endpoint.clone(),
            http: Client::builder()
                .timeout(timeout)
                .default_headers(default_headers)
                .build()?,
            org: org.to_string(),
            auth_override: None,
            operation_log: OperationLog::default(),
            query_logger: Arc::new(RwLock::new(None)),
            debug_config: Arc::new(RwLock::new(DebugConfig::default())),
            ensured_databases: Arc::new(Mutex::new(HashSet::new())),
            sse_manager: Arc::new(RwLock::new(None)),
            read_semaphore: None,
            write_semaphore: None,
        };

        // Apply concurrency limiting from environment variables if present
        if let Some(config) = super::concurrency_limiter::ConcurrencyLimitConfig::from_env() {
            debug!("Applying concurrency limits from environment variables");
            client = client.with_concurrency_limit(config);
        }

        Ok(client)
    }

    #[instrument(
        name = "terminus.client.new_with_database",
        skip(pass),
        fields(
            endpoint = %endpoint,
            user = %user,
            org = %org,
            db = %db
        ),
        err
    )]
    pub async fn new_with_database(
        endpoint: Url,
        user: &str,
        pass: &str,
        db: &str,
        org: &str,
    ) -> anyhow::Result<Self> {
        let client = Self::new(endpoint, user, pass, org).await?;
        client.ensure_database(db).await
    }

    /// Creates a TerminusDB client from environment variables.
    ///
    /// Reads the following environment variables:
    /// - `TERMINUSDB_HOST`: The TerminusDB server URL (default: "http://localhost:6363")
    /// - `TERMINUSDB_USER`: Username for authentication (default: "admin")
    /// - `TERMINUSDB_PASS`: Password for authentication (default: "root")
    /// - `TERMINUSDB_ORG`: Organization name (default: "admin")
    /// - `TERMINUSDB_DB`: Optional database name to ensure exists
    /// - `TERMINUSDB_BRANCH`: Optional branch name (default: "main")
    ///
    /// # Returns
    /// A configured client instance
    ///
    /// # Example
    /// ```bash
    /// export TERMINUSDB_HOST="https://cloud.terminusdb.com"
    /// export TERMINUSDB_USER="my_user"
    /// export TERMINUSDB_PASS="my_password"
    /// export TERMINUSDB_ORG="my_org"
    /// export TERMINUSDB_DB="my_database"
    /// export TERMINUSDB_BRANCH="develop"
    /// ```
    ///
    /// ```rust
    /// let client = TerminusDBHttpClient::from_env().await?;
    /// ```
    #[instrument(name = "terminus.client.from_env", err)]
    pub async fn from_env() -> anyhow::Result<Self> {
        use std::env;

        let endpoint =
            env::var("TERMINUSDB_HOST").unwrap_or_else(|_| "http://localhost:6363".to_string());
        let user = env::var("TERMINUSDB_USER").unwrap_or_else(|_| "admin".to_string());
        let password = env::var("TERMINUSDB_PASS").unwrap_or_else(|_| "root".to_string());
        let org = env::var("TERMINUSDB_ORG").unwrap_or_else(|_| "admin".to_string());

        let endpoint_url =
            Url::parse(&endpoint).context(format!("Invalid TERMINUSDB_HOST URL: {}", endpoint))?;

        debug!(
            "Creating client from environment variables: endpoint={}, user={}, org={}",
            endpoint, user, org
        );

        let client = Self::new(endpoint_url, &user, &password, &org).await?;

        // If TERMINUSDB_DB is set, ensure the database exists
        if let Ok(db) = env::var("TERMINUSDB_DB") {
            debug!("Ensuring database '{}' exists", db);
            let client = client.ensure_database(&db).await?;

            // If TERMINUSDB_BRANCH is set, check it out (note: this would require adding branch support)
            if let Ok(branch) = env::var("TERMINUSDB_BRANCH") {
                debug!("Branch '{}' specified via TERMINUSDB_BRANCH", branch);
                // TODO: Add branch checkout functionality if needed
                // For now, just log it
            }

            return Ok(client);
        }

        Ok(client)
    }

    /// Creates a clone of this client configured for a different organization.
    ///
    /// This is useful when you need to perform operations in multiple organizations
    /// using the same server connection and credentials.
    ///
    /// # Arguments
    /// * `org` - The organization name to use
    ///
    /// # Returns
    /// A new client instance configured for the specified organization
    ///
    /// # Example
    /// ```rust,ignore
    /// let admin_client = TerminusDBHttpClient::local_node().await;
    ///
    /// // Create a client for the "my_org" organization
    /// let my_org_client = admin_client.for_org("my_org");
    ///
    /// // Now operations will use "my_org" as the organization
    /// my_org_client.ensure_database("my_db").await?;
    /// ```
    pub fn for_org(&self, org: &str) -> Self {
        let mut client = self.clone();
        client.org = org.to_string();
        // Clear the ensured databases cache since it's for a different org
        if let Ok(mut cache) = client.ensured_databases.lock() {
            cache.clear();
        }
        client
    }

    /// The organization/team this client operates within.
    pub fn org(&self) -> &str {
        &self.org
    }

    /// Returns a clone of the last executed WOQL query for debugging purposes.
    ///
    /// This method provides access to the most recently executed query, which can be
    /// useful for debugging, logging, or re-executing queries.
    ///
    /// # Returns
    /// `Some(Query)` if a query has been executed, `None` otherwise
    ///
    /// # Example
    /// ```ignore
    /// let client = TerminusDBHttpClient::local_node().await;
    ///
    /// // Execute a query
    /// let query = Query::select().triple("v:Subject", "rdf:type", "owl:Class");
    /// client.query(Some(spec), query).await?;
    ///
    /// // Retrieve the last executed query
    /// if let Some(last_query) = client.last_query() {
    ///     println!("Last query: {:?}", last_query);
    /// }
    /// ```
    pub fn last_query(&self) -> Option<terminusdb_woql2::prelude::Query> {
        self.operation_log.get_last_query()
    }

    /// Returns the last executed WOQL query as JSON for debugging purposes.
    ///
    /// This method converts the last executed query to its JSON-LD representation,
    /// which can be useful for debugging, API inspection, or external tools.
    ///
    /// # Returns
    /// `Some(serde_json::Value)` if a query has been executed, `None` otherwise
    ///
    /// # Example
    /// ```ignore
    /// let client = TerminusDBHttpClient::local_node().await;
    ///
    /// // Execute a query
    /// let query = Query::select().triple("v:Subject", "rdf:type", "owl:Class");
    /// client.query(Some(spec), query).await?;
    ///
    /// // Retrieve the last executed query as JSON
    /// if let Some(last_query_json) = client.last_query_json() {
    ///     println!("Last query JSON: {}", serde_json::to_string_pretty(&last_query_json).unwrap());
    /// }
    /// ```
    pub fn last_query_json(&self) -> Option<serde_json::Value> {
        use terminusdb_schema::{ToJson, ToTDBInstance};
        self.last_query()
            .map(|query| query.to_instance(None).to_json())
    }

    /// Centralized URL builder for TerminusDB API endpoints.
    /// Handles all URL construction patterns and eliminates duplication.
    pub(crate) fn build_url(&self) -> UrlBuilder<'_> {
        UrlBuilder::new(&self.endpoint, &self.org)
    }

    #[instrument(
        name = "terminus.client.info",
        skip(self),
        fields(
            endpoint = %self.endpoint,
            org = %self.org
        ),
        err
    )]
    #[pseudonym::alias(verify_connection)]
    pub async fn info(&self) -> anyhow::Result<Info> {
        let uri = self.build_url().endpoint("info").build();
        debug!(
            "📡 Making HTTP request to TerminusDB info endpoint: {}",
            &uri
        );

        // Acquire concurrency permit for read operations
        let _permit = self.acquire_read_permit().await;

        let res = self
            .http
            .get(uri.clone())
            .apply_auth(self)
            .send()
            .await
            .context(format!("failed to parse response for {}", &uri))?;

        debug!("📨 Received response from TerminusDB, parsing...");
        self.parse_response(res).await
    }

    /// Check server info without logging errors.
    ///
    /// Use this for health checks where errors are expected during startup.
    /// Same as `info()` but without the `err` attribute on instrument,
    /// so connection refused and other expected errors don't spam logs.
    #[instrument(
        name = "terminus.client.try_info",
        skip(self),
        fields(
            endpoint = %self.endpoint,
            org = %self.org
        )
    )]
    pub async fn try_info(&self) -> anyhow::Result<Info> {
        let uri = self.build_url().endpoint("info").build();
        debug!(
            "📡 Making HTTP request to TerminusDB info endpoint: {}",
            &uri
        );

        // Acquire concurrency permit for read operations
        let _permit = self.acquire_read_permit().await;

        let res = self
            .http
            .get(uri.clone())
            .apply_auth(self)
            .send()
            .await
            .context(format!("failed to parse response for {}", &uri))?;

        debug!("📨 Received response from TerminusDB, parsing...");
        self.try_parse_response(res).await
    }

    #[instrument(
        name = "terminus.client.is_running",
        skip(self),
        fields(
            endpoint = %self.endpoint
        )
    )]
    pub async fn is_running(&self) -> bool {
        self.info().await.is_ok()
    }

    /// Returns the SSE changeset stream endpoint URL
    ///
    /// This constructs the full URL for the TerminusDB Server-Sent Events (SSE)
    /// changeset stream endpoint. The URL includes the `/api` prefix that is
    /// automatically added by the client constructor.
    ///
    /// # Returns
    /// The full URL for the SSE changeset stream endpoint
    ///
    /// # Example
    /// ```rust,ignore
    /// let client = TerminusDBHttpClient::new(
    ///     Url::parse("http://localhost:6363").unwrap(),
    ///     "admin",
    ///     "root",
    ///     "admin"
    /// ).await?;
    ///
    /// let sse_url = client.get_sse_url();
    /// // Returns: "http://localhost:6363/api/changesets/stream"
    /// ```
    pub fn get_sse_url(&self) -> String {
        format!(
            "{}/changesets/stream",
            self.endpoint.to_string().trim_end_matches('/')
        )
    }

    // ===== Concurrency Limiting Methods =====

    /// Configure concurrency limiting for this client
    ///
    /// Semaphores are keyed per host, so multiple clients connecting to the same
    /// host will share the same semaphores, ensuring coordinated concurrency control.
    ///
    /// # Arguments
    ///
    /// * `config` - Concurrency limit configuration specifying max concurrent operations for reads and writes
    ///
    /// # Returns
    ///
    /// Self for method chaining
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use terminusdb_client::http::ConcurrencyLimitConfig;
    ///
    /// let client = TerminusDBHttpClient::new(url, "admin", "root", "admin")
    ///     .await?
    ///     .with_concurrency_limit(ConcurrencyLimitConfig {
    ///         max_concurrent_reads: Some(10),
    ///         max_concurrent_writes: Some(5),
    ///     });
    /// ```
    pub fn with_concurrency_limit(
        mut self,
        config: super::concurrency_limiter::ConcurrencyLimitConfig,
    ) -> Self {
        let host = self.endpoint.host_str().unwrap_or("localhost");
        let (read, write) = super::concurrency_limiter::get_or_create_semaphores(host, &config);
        self.read_semaphore = read;
        self.write_semaphore = write;
        debug!(
            "Concurrency limiting configured for host {}: read={:?}, write={:?}",
            host, config.max_concurrent_reads, config.max_concurrent_writes
        );
        self
    }

    /// Acquire a permit for a read operation
    ///
    /// This is called internally before GET requests. If concurrency limiting is not
    /// configured, this method returns None.
    ///
    /// The returned permit (if any) should be held for the duration of the operation.
    /// When the permit is dropped, the semaphore slot is released automatically.
    pub(crate) async fn acquire_read_permit(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        if let Some(semaphore) = &self.read_semaphore {
            Some(
                semaphore
                    .acquire()
                    .await
                    .expect("Semaphore should not be closed"),
            )
        } else {
            None
        }
    }

    /// Acquire a permit for a write operation
    ///
    /// This is called internally before POST, PUT, and DELETE requests. If concurrency
    /// limiting is not configured, this method returns None.
    ///
    /// The returned permit (if any) should be held for the duration of the operation.
    /// When the permit is dropped, the semaphore slot is released automatically.
    pub(crate) async fn acquire_write_permit(&self) -> Option<tokio::sync::SemaphorePermit<'_>> {
        if let Some(semaphore) = &self.write_semaphore {
            Some(
                semaphore
                    .acquire()
                    .await
                    .expect("Semaphore should not be closed"),
            )
        } else {
            None
        }
    }

    // ===== Debug/Logging Methods =====

    /// Get the operation log for debugging
    pub fn get_operation_log(&self) -> Vec<crate::debug::OperationEntry> {
        self.operation_log.get_all()
    }

    /// Get the most recent N operations
    pub fn get_recent_operations(&self, n: usize) -> Vec<crate::debug::OperationEntry> {
        self.operation_log.get_recent(n)
    }

    /// Clear the operation log
    pub fn clear_operation_log(&self) {
        self.operation_log.clear()
    }

    /// Set the maximum size of the operation log
    pub async fn set_operation_log_size(&self, size: usize) {
        if let Ok(mut config) = self.debug_config.write() {
            config.operation_log_size = size;
        }
        // Note: We'd need to make operation_log mutable or use interior mutability
        // to actually update the size. For now, new size applies to new logs.
    }

    /// Enable query logging to a file
    pub async fn enable_query_log<P: AsRef<std::path::Path>>(&self, path: P) -> anyhow::Result<()> {
        let logger = QueryLogger::new(path.as_ref()).await?;

        if let Ok(mut logger_guard) = self.query_logger.write() {
            *logger_guard = Some(logger);
        }

        if let Ok(mut config) = self.debug_config.write() {
            config.query_log_path = Some(path.as_ref().to_string_lossy().into_owned());
            config.enabled = true;
        }

        debug!("Query logging enabled");
        Ok(())
    }

    /// Disable query logging
    pub async fn disable_query_log(&self) {
        if let Ok(mut logger_guard) = self.query_logger.write() {
            *logger_guard = None;
        }

        if let Ok(mut config) = self.debug_config.write() {
            config.query_log_path = None;
        }

        debug!("Query logging disabled");
    }

    /// Check if query logging is enabled
    pub async fn is_query_log_enabled(&self) -> bool {
        if let Ok(logger_guard) = self.query_logger.read() {
            logger_guard.is_some()
        } else {
            false
        }
    }

    /// Rotate the query log file
    pub async fn rotate_query_log(&self) -> anyhow::Result<()> {
        if let Ok(logger_guard) = self.query_logger.read() {
            if let Some(logger) = logger_guard.as_ref() {
                logger.rotate().await?;
            }
        }
        Ok(())
    }

    /// Get slow queries from the query log
    ///
    /// # Arguments
    ///
    /// * `threshold` - Duration threshold for slow operations (default: 1 second)
    /// * `filter` - Filter by operation type (default: All)
    /// * `limit` - Maximum number of entries to return (default: unlimited)
    ///
    /// # Returns
    ///
    /// A vector of log entries sorted by duration (slowest first), or an error if query logging is not enabled
    pub async fn get_slow_queries(
        &self,
        threshold: Option<Duration>,
        filter: Option<OperationFilter>,
        limit: Option<usize>,
    ) -> anyhow::Result<Vec<QueryLogEntry>> {
        if let Ok(logger_guard) = self.query_logger.read() {
            if let Some(logger) = logger_guard.as_ref() {
                return logger.get_slow_entries(threshold, filter, limit).await;
            }
        }

        anyhow::bail!("Query logging is not enabled. Call enable_query_log() first.")
    }

    // ===== Change Listener =====

    /// Create a new ChangeListener for monitoring real-time database changes via SSE
    ///
    /// The ChangeListener connects to TerminusDB's SSE changeset stream and dispatches
    /// typed callbacks when documents are added, updated, or deleted.
    ///
    /// All listeners for the same client share a single SSE connection, which is
    /// automatically managed and routes events based on the resource path.
    ///
    /// # Arguments
    /// * `spec` - Branch specification indicating which database and branch to monitor
    ///
    /// # Returns
    /// A new ChangeListener instance that can be configured with typed callbacks
    ///
    /// # Example
    /// ```rust,ignore
    /// use terminusdb_client::*;
    ///
    /// #[derive(TerminusDBModel, FromTDBInstance, InstanceFromJson)]
    /// struct User {
    ///     name: String,
    ///     email: String,
    /// }
    ///
    /// let client = TerminusDBHttpClient::local_node().await;
    /// let spec = BranchSpec::new("mydb", Some("main"));
    ///
    /// let listener = client.change_listener(spec)?;
    ///
    /// // Register callbacks - listener automatically receives events in background
    /// listener
    ///     .on_added::<User>(|user| {
    ///         println!("User added: {} - {}", user.name, user.email);
    ///     })
    ///     .on_deleted::<User>(|iri| {
    ///         println!("User deleted: {}", iri);
    ///     });
    ///
    /// // Listener is active and will receive events
    /// // Keep listener in scope to continue receiving events
    /// ```
    ///
    /// # Note
    /// SSE is disabled by default. Set `TERMINUSDB_SSE=true` to enable real-time updates.
    #[instrument(
        name = "terminus.client.change_listener",
        skip(self),
        fields(
            db = %spec.db,
            branch = ?spec.branch
        )
    )]
    pub fn change_listener(
        &self,
        spec: crate::spec::BranchSpec,
    ) -> anyhow::Result<super::change_listener::ChangeListener> {
        // Check if SSE is enabled via environment variable
        if !is_sse_enabled() {
            debug!("SSE is disabled. Set TERMINUSDB_SSE=true to enable.");
            return Ok(super::change_listener::ChangeListener::disabled(
                self.clone(),
                spec,
            ));
        }

        self.change_listener_internal(spec)
    }

    /// Internal change_listener that bypasses the SSE enabled check.
    ///
    /// This is used by the CLI changestream command to always work regardless
    /// of the TERMINUSDB_SSE environment variable.
    #[instrument(
        name = "terminus.client.change_listener_internal",
        skip(self),
        fields(
            db = %spec.db,
            branch = ?spec.branch
        )
    )]
    pub(crate) fn change_listener_internal(
        &self,
        spec: crate::spec::BranchSpec,
    ) -> anyhow::Result<super::change_listener::ChangeListener> {
        // Get or create the SSE manager
        let manager = {
            let mut manager_lock = self.sse_manager.write().unwrap();

            if manager_lock.is_none() {
                debug!("Initializing SSE manager for client");
                let manager = Arc::new(super::sse_manager::SseManager::new(
                    self.endpoint.to_string(),
                    self.user.clone(),
                    self.pass.clone(),
                    self.auth_override().cloned(),
                ));
                *manager_lock = Some(manager.clone());
                manager
            } else {
                manager_lock.as_ref().unwrap().clone()
            }
        };

        // Create the listener with the shared SSE manager
        super::change_listener::ChangeListener::new(self.clone(), spec, manager)
    }
}

// Manual Debug implementation
impl TerminusDBHttpClient {
    /// Switch this client to Bearer-token authentication (e.g. DFRNT hub
    /// Personal Access Tokens — TERMINUSDB_ACCESS_TOKEN). Additive: Basic is
    /// preserved as the default.
    pub fn with_bearer(mut self, token: impl Into<String>) -> Self {
        self.auth_override = Some(AuthMethod::Bearer(token.into()));
        self
    }

    /// Switch this client to API-key authentication
    /// (`Authorization: Apikey <key>`). Additive: Basic is preserved as the
    /// default.
    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.auth_override = Some(AuthMethod::ApiKey(key.into()));
        self
    }

    pub(crate) fn auth_override(&self) -> Option<&AuthMethod> {
        self.auth_override.as_ref()
    }
}

impl std::fmt::Debug for TerminusDBHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminusDBHttpClient")
            .field("endpoint", &self.endpoint)
            .field("user", &self.user)
            .field("org", &self.org)
            .field("operation_log_size", &self.operation_log.len())
            .field(
                "query_log_enabled",
                &self
                    .query_logger
                    .read()
                    .map(|g| g.is_some())
                    .unwrap_or(false),
            )
            .field(
                "ensured_databases_count",
                &self.ensured_databases.lock().map(|g| g.len()).unwrap_or(0),
            )
            .finish()
    }
}

// Add a separate impl block for WASM
#[cfg(target_arch = "wasm32")]
impl TerminusDBHttpClient {
    // Implement a stub or alternative implementation for WASM
    // This is just a basic example, you'll need to adjust based on your needs
    pub async fn new(endpoint: Url, user: &str, pass: &str, org: &str) -> anyhow::Result<Self> {
        Ok(Self {
            endpoint,
            user: user.to_string(),
            pass: pass.to_string(),
            org: org.to_string(),
            auth_override: None,
            operation_log: OperationLog::default(),
            query_logger: Arc::new(RwLock::new(None)),
            debug_config: Arc::new(RwLock::new(DebugConfig::default())),
            ensured_databases: Arc::new(Mutex::new(HashSet::new())),
        })
    }

    /// Creates a TerminusDB client from environment variables (WASM version).
    ///
    /// Note: In WASM environments, environment variables might not be available
    /// in the same way as native environments. This implementation uses the same
    /// defaults as the native version.
    pub async fn from_env() -> anyhow::Result<Self> {
        // In WASM, we might not have access to std::env
        // You might need to use a different mechanism to get configuration
        // For now, we'll use the same defaults
        let endpoint = Url::parse("http://localhost:6363")?;
        let user = "admin";
        let pass = "root";
        let org = "admin";

        Self::new(endpoint, user, pass, org).await
    }

    // Implement other methods as needed for WASM
}
