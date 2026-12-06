//! Retained private parents for DuckDB-created files. No ambient umask changes.
use crate::platform_v1::{self as p, PrivateRoot};
use anyhow::{anyhow, bail, Result};
use duckdb::Connection;
use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

#[derive(Clone)]
pub(crate) struct PrivateLibraryRuntime(Arc<Runtime>);
struct Runtime {
    database: PathBuf,
    database_parent: Option<PrivateRoot>,
    // Drop children before their parent, after the last connection closes.
    spill: ScratchDirectory,
    extensions: ScratchDirectory,
    _root: ScratchDirectory,
}

/// Only freshly created library scratch directories get this lifetime.
/// PrivateRoot itself also represents persistent user data and must not delete it.
struct ScratchDirectory(Option<PrivateRoot>);

impl Deref for ScratchDirectory {
    type Target = PrivateRoot;
    fn deref(&self) -> &PrivateRoot {
        self.0.as_ref().expect("live scratch directory")
    }
}

impl Drop for ScratchDirectory {
    fn drop(&mut self) {
        let Some(root) = self.0.take() else { return };
        if let Err(error) = remove_scratch(root) {
            tracing::warn!(%error, "could not remove private DuckDB scratch directory");
        }
    }
}

fn remove_scratch(root: PrivateRoot) -> Result<()> {
    root.check_anchor()?;
    // DuckDB removes its spill files on close. Unexpected nonempty contents
    // are preserved: remove_dir is nonrecursive and refuses a nonempty root.
    let path = root.path().to_owned();
    // Windows pins deny directory deletion until all held handles close.
    drop(root);
    std::fs::remove_dir(path)?;
    Ok(())
}

/// Migration helpers must retain the runtime as long as their connection.
pub(crate) struct PrivateLibraryConnection {
    connection: Connection,
    _runtime: PrivateLibraryRuntime,
}

impl Deref for PrivateLibraryConnection {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.connection
    }
}

/// A checked connection view. Cloning retains both runtime and selected-file custody.
/// Raw DuckDB connections cannot escape this public boundary.
///
/// ```compile_fail
/// fn escape(store: &dendro_core::AnalyticsStore) -> anyhow::Result<duckdb::Connection> {
///     store.with_private_connection(|conn| Ok(duckdb::Connection::try_clone(conn)?))
/// }
/// ```
///
/// ```compile_fail
/// fn raw(store: &dendro_core::AnalyticsStore) -> anyhow::Result<()> {
///     store.with_private_connection(|conn| {
///         let _: &duckdb::Connection = conn;
///         Ok(())
///     })
/// }
/// ```
pub struct PrivateConnection<'a> {
    connection: &'a Connection,
    runtime: &'a PrivateLibraryRuntime,
    custody: Option<&'a Arc<p::ResolvedSelection>>,
}

impl PrivateConnection<'_> {
    pub fn execute_batch(&self, sql: &str) -> duckdb::Result<()> {
        self.connection.execute_batch(sql)
    }

    pub fn execute<P: duckdb::Params>(&self, sql: &str, params: P) -> duckdb::Result<usize> {
        self.connection.execute(sql, params)
    }

    pub fn query_row<T, P: duckdb::Params, F>(
        &self,
        sql: &str,
        params: P,
        f: F,
    ) -> duckdb::Result<T>
    where
        F: FnOnce(&duckdb::Row<'_>) -> duckdb::Result<T>,
    {
        self.connection.query_row(sql, params, f)
    }

    pub fn prepare(&self, sql: &str) -> duckdb::Result<duckdb::Statement<'_>> {
        self.connection.prepare(sql)
    }

    pub fn try_clone(&self) -> duckdb::Result<RetainedPrivateConnection> {
        Ok(RetainedPrivateConnection {
            connection: self.connection.try_clone()?,
            runtime: self.runtime.clone(),
            custody: self.custody.cloned(),
        })
    }
}

/// An owned clone. The engine connection closes before its runtime and custody.
pub struct RetainedPrivateConnection {
    connection: Connection,
    runtime: PrivateLibraryRuntime,
    custody: Option<Arc<p::ResolvedSelection>>,
}

impl RetainedPrivateConnection {
    pub fn with_private_connection<T>(
        &self,
        operation: impl FnOnce(&PrivateConnection<'_>) -> Result<T>,
    ) -> Result<T> {
        with_connection(
            &self.connection,
            &self.runtime,
            self.custody.as_ref(),
            operation,
        )
    }
}

pub(crate) fn with_connection<T>(
    connection: &Connection,
    runtime: &PrivateLibraryRuntime,
    custody: Option<&Arc<p::ResolvedSelection>>,
    operation: impl FnOnce(&PrivateConnection<'_>) -> Result<T>,
) -> Result<T> {
    runtime.verify(connection)?;
    let result = operation(&PrivateConnection {
        connection,
        runtime,
        custody,
    });
    runtime.verify(connection)?;
    result
}
static RUNTIMES: OnceLock<Mutex<HashMap<PathBuf, Weak<Runtime>>>> = OnceLock::new();
fn child(value: &std::ffi::OsStr) -> Result<p::ChildName> {
    p::parse_child_name(
        value
            .to_str()
            .ok_or_else(|| anyhow!("non-Unicode library leaf"))?,
        p::current_native_platform(),
    )
    .map_err(p::PlatformError::Rejected)
    .map_err(Into::into)
}
fn appended(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_owned();
    value.push(suffix);
    PathBuf::from(value)
}
fn setting(conn: &Connection, key: &str) -> Result<String> {
    Ok(
        conn.query_row("SELECT current_setting(?)::VARCHAR", [key], |row| {
            row.get(0)
        })?,
    )
}
fn native_path(path: &Path) -> Result<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("non-Unicode private runtime path"))
}
impl PrivateLibraryRuntime {
    pub(crate) fn retain(self, connection: Connection) -> PrivateLibraryConnection {
        PrivateLibraryConnection {
            connection,
            _runtime: self,
        }
    }
    pub(crate) fn prepare(database: &Path) -> Result<Self> {
        Self::prepare_for(database, true)
    }
    pub(crate) fn prepare_read_only(database: &Path) -> Result<Self> {
        Self::prepare_for(database, false)
    }
    fn prepare_for(database: &Path, writable: bool) -> Result<Self> {
        let database = std::path::absolute(database)?;
        let parent = database
            .parent()
            .ok_or_else(|| anyhow!("database parent absent"))?
            .to_owned();
        // Admission uses the lexical ancestry. Canonicalization must not waive
        // the ordinary no-ancestor-link policy for writable library outputs.
        let database_parent = match p::open_existing_private_root(&parent) {
            Ok(root) => Some(root),
            Err(error) if writable => return Err(error.into()),
            Err(_) => None, // immutable source input; no library outputs allowed here
        };
        let database = parent.join(
            database
                .file_name()
                .ok_or_else(|| anyhow!("database leaf absent"))?,
        );
        let registry = RUNTIMES.get_or_init(Default::default);
        let mut registry = registry
            .lock()
            .map_err(|_| anyhow!("library runtime registry poisoned"))?;
        registry.retain(|_, value| value.strong_count() != 0);
        if let Some(runtime) = registry.get(&database).and_then(Weak::upgrade) {
            if writable && runtime.database_parent.is_none() {
                bail!("writable DuckDB requires an admitted private database parent");
            }
            let result = Self(runtime);
            result.verify_files()?;
            return Ok(result);
        }
        // Existing default spill trees are never adopted, traversed or repaired.
        let default_spill = appended(&database, ".tmp");
        if std::fs::symlink_metadata(default_spill).is_ok() {
            bail!("unadmitted default DuckDB spill directory");
        }
        let root = ScratchDirectory(Some(p::create_user_private_root_with_choice(
            "dendro-library-",
            &p::StorageRootChoice::UserProfile,
        )?));
        let spill = ScratchDirectory(Some(p::create_unique_private_directory(&root, "spill-")?));
        let extensions = ScratchDirectory(Some(p::create_unique_private_directory(
            &root,
            "extensions-",
        )?));
        let result = Self(Arc::new(Runtime {
            database: database.clone(),
            database_parent,
            _root: root,
            spill,
            extensions,
        }));
        result.verify_files()?;
        registry.insert(database, Arc::downgrade(&result.0));
        Ok(result)
    }
    /// Opens with spill and extension options already in the startup config.
    /// DuckDB reads those during `open`, including WAL replay. `configure`
    /// still applies `allowed_configs` / `lock_configuration` afterwards.
    pub(crate) fn open(&self, read_only: bool) -> Result<Connection> {
        self.open_with(read_only, None)
    }

    /// Keeps a version-68 file on the v1.5.6 storage compatibility value.
    /// The setting is applied before `lock_configuration` and is not added to
    /// `allowed_configs`, so ordinary later sessions cannot change it.
    pub(crate) fn open_preserving_v156(&self, read_only: bool) -> Result<Connection> {
        self.open_with(read_only, Some("v1.5.6"))
    }

    /// Attaches the existing file in a private session at DuckDB 2.0 storage.
    /// `Connection::open` keeps an existing file on its header version.
    /// `ATTACH ... (STORAGE_VERSION 'v2.0.0')` is the upgrade path, and the
    /// returned connection's default catalog is that attached database.
    pub(crate) fn attach_upgrading_v200(&self) -> Result<Connection> {
        let spill = native_path(self.0.spill.path())?;
        let extensions = native_path(self.0.extensions.path())?;
        let config = duckdb::Config::default()
            .with("temp_directory", &spill)?
            .with("extension_directory", &extensions)?
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?;
        let conn = Connection::open_with_flags(":memory:", config)?;
        self.configure_with(&conn, None)?;
        let path = native_path(&self.0.database)?.replace('\'', "''");
        conn.execute_batch(&format!(
            "ATTACH '{path}' AS dendro_cutover (STORAGE_VERSION 'v2.0.0'); USE dendro_cutover;"
        ))?;
        Ok(conn)
    }

    fn open_with(
        &self,
        read_only: bool,
        storage_compatibility: Option<&str>,
    ) -> Result<Connection> {
        let mut config = duckdb::Config::default();
        if read_only {
            config = config.access_mode(duckdb::AccessMode::ReadOnly)?;
        }
        let spill = native_path(self.0.spill.path())?;
        let extensions = native_path(self.0.extensions.path())?;
        config = config
            .with("temp_directory", &spill)?
            .with("extension_directory", &extensions)?
            .with("autoinstall_known_extensions", "false")?
            .with("autoload_known_extensions", "false")?;
        if let Some(version) = storage_compatibility {
            config = config.with("storage_compatibility_version", version)?;
        }
        let conn = Connection::open_with_flags(&self.0.database, config)?;
        self.configure_with(&conn, storage_compatibility)?;
        Ok(conn)
    }
    #[allow(dead_code)]
    pub(crate) fn configure(&self, conn: &Connection) -> Result<()> {
        self.configure_with(conn, None)
    }
    fn configure_with(&self, conn: &Connection, storage_compatibility: Option<&str>) -> Result<()> {
        if setting(conn, "lock_configuration")? != "true" {
            if !setting(conn, "access_mode")?.eq_ignore_ascii_case("read_only")
                && self.0.database_parent.is_none()
            {
                bail!("writable DuckDB requires an admitted private database parent");
            }
            // DuckDB SET path syntax has no bind parameters. Quote only trusted,
            // freshly created native paths; never interpolate user SQL.
            let spill = native_path(self.0.spill.path())?.replace('\'', "''");
            let extensions = native_path(self.0.extensions.path())?.replace('\'', "''");
            let compat = match storage_compatibility {
                Some("v1.5.6") => "SET storage_compatibility_version='v1.5.6'; ",
                Some("v2.0.0") => "SET storage_compatibility_version='v2.0.0'; ",
                Some(_) => {
                    bail!("storage compatibility version is not a frozen v1.5.6 or v2.0.0 literal")
                }
                None => "",
            };
            conn.execute_batch(&format!("{compat}SET temp_directory='{spill}'; SET extension_directory='{extensions}'; SET autoinstall_known_extensions=false; SET autoload_known_extensions=false; SET allowed_configs=['memory_limit','threads','preserve_insertion_order']; SET lock_configuration=true;"))?;
        }
        self.verify(conn)
    }
    pub(crate) fn verify(&self, conn: &Connection) -> Result<()> {
        for (key, expected) in [
            ("temp_directory", self.0.spill.path()),
            ("extension_directory", self.0.extensions.path()),
        ] {
            if Path::new(&setting(conn, key)?) != expected {
                bail!("DuckDB {key} escaped its retained private parent");
            }
        }
        if setting(conn, "lock_configuration")? != "true"
            || setting(conn, "autoinstall_known_extensions")? != "false"
            || setting(conn, "autoload_known_extensions")? != "false"
        {
            bail!("DuckDB private runtime configuration changed");
        }
        self.verify_files()
    }
    fn verify_files(&self) -> Result<()> {
        self.0._root.check_anchor()?;
        for root in [&self.0.spill, &self.0.extensions] {
            root.check_anchor()?;
            for (index, entry) in std::fs::read_dir(root.path())?.enumerate() {
                if index >= 4096 {
                    bail!("library leaf enumeration limit");
                }
                p::verify_library_leaf(root, &child(&entry?.file_name())?)?;
            }
            root.check_anchor()?;
        }
        let wal = appended(&self.0.database, ".wal");
        if std::fs::symlink_metadata(&wal).is_ok() {
            let root = self
                .0
                .database_parent
                .as_ref()
                .ok_or_else(|| anyhow!("WAL has no admitted private parent"))?;
            p::verify_library_leaf(root, &child(wal.file_name().unwrap())?)?;
        }
        if let Some(root) = &self.0.database_parent {
            root.check_anchor()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    struct Fixture(Option<PrivateRoot>);
    impl Fixture {
        fn new() -> Self {
            Self(Some(
                p::create_user_private_root_with_choice(
                    "dendro-runtime-lifecycle-",
                    &p::StorageRootChoice::UserProfile,
                )
                .unwrap(),
            ))
        }
        fn path(&self) -> &Path {
            self.0.as_ref().unwrap().path()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let root = self.0.take().unwrap();
            let path = root.path().to_owned();
            drop(root);
            let _ = std::fs::remove_dir_all(path);
        }
    }

    #[test]
    fn scratch_lives_until_last_client_and_preserves_database() {
        let fixture = Fixture::new();
        let database = fixture.path().join("data.duckdb");
        let runtime = PrivateLibraryRuntime::prepare(&database).unwrap();
        let scratch = runtime.0._root.path().to_owned();
        let conn = runtime.open(false).unwrap();
        let conn = runtime.retain(conn);
        conn.execute_batch("CREATE TABLE durable AS SELECT 42 AS value")
            .unwrap();
        let shared = PrivateLibraryRuntime::prepare(&database).unwrap();
        assert_eq!(scratch, shared.0._root.path());
        drop(conn);
        assert!(scratch.is_dir(), "another client still owns the scratch");
        drop(shared);
        assert!(!scratch.exists(), "last close must remove the scratch tree");
        assert!(database.is_file(), "cleanup must preserve the database");
        let runtime = PrivateLibraryRuntime::prepare_read_only(&database).unwrap();
        let scratch = runtime.0._root.path().to_owned();
        let conn = runtime.open(true).unwrap();
        let conn = runtime.retain(conn);
        assert_eq!(
            conn.query_row("SELECT value FROM durable", [], |row| row.get::<_, i32>(0))
                .unwrap(),
            42
        );
        drop(conn);
        assert!(!scratch.exists(), "read-only opens must also clean scratch");
    }

    #[test]
    fn escaped_clone_retains_scratch_after_store_close() {
        let fixture = Fixture::new();
        let database = fixture.path().join("clone.duckdb");
        drop(crate::AnalyticsStore::open_path(&database, "clone").unwrap());
        let store = crate::AnalyticsStore::open_staged(&database).unwrap();
        let (scratch, connection) = store
            .with_private_connection(|conn| {
                let spill: String =
                    conn.query_row("SELECT current_setting('temp_directory')", [], |row| {
                        row.get(0)
                    })?;
                Ok((
                    PathBuf::from(spill).parent().unwrap().to_owned(),
                    conn.try_clone()?,
                ))
            })
            .unwrap();
        drop(store);
        assert!(scratch.is_dir(), "escaped live connection lost its runtime");
        connection
            .with_private_connection(|conn| {
                conn.execute_batch("CREATE TEMP TABLE after_close AS SELECT 42 AS value")?;
                assert_eq!(
                    conn.query_row("SELECT value FROM after_close", [], |row| row
                        .get::<_, i32>(0))?,
                    42
                );
                Ok(())
            })
            .unwrap();
        let next = connection
            .with_private_connection(|conn| Ok(conn.try_clone()?))
            .unwrap();
        drop(connection);
        assert!(
            scratch.is_dir(),
            "a clone of a clone still owns the runtime"
        );
        drop(next);
        assert!(
            !scratch.exists(),
            "last cloned connection must release its runtime"
        );
        assert!(database.is_file());
    }

    #[test]
    fn failed_database_open_releases_scratch() {
        let fixture = Fixture::new();
        let database = fixture.path().join("directory.duckdb");
        std::fs::create_dir(&database).unwrap();
        let runtime = PrivateLibraryRuntime::prepare(&database).unwrap();
        let scratch = runtime.0._root.path().to_owned();
        assert!(runtime.open(false).is_err());
        drop(runtime);
        assert!(!scratch.exists());
        assert!(database.is_dir());
    }

    #[test]
    fn cleanup_does_not_traverse_unknown_directories() {
        let fixture = Fixture::new();
        let database = fixture.path().join("data.duckdb");
        let runtime = PrivateLibraryRuntime::prepare(&database).unwrap();
        let scratch = runtime.0._root.path().to_owned();
        let unknown = p::create_unique_private_directory(&runtime.0._root, "unknown-").unwrap();
        let path = unknown.path().to_owned();
        drop(unknown);
        drop(runtime);
        assert!(path.is_dir(), "cleanup must not traverse unknown entries");
        std::fs::remove_dir(path).unwrap();
        std::fs::remove_dir(scratch).unwrap();
    }

    #[test]
    fn cleanup_preserves_unexpected_private_files() {
        let fixture = Fixture::new();
        let runtime = PrivateLibraryRuntime::prepare(&fixture.path().join("data.duckdb")).unwrap();
        let scratch = runtime.0._root.path().to_owned();
        let spill = runtime.0.spill.path().to_owned();
        drop(
            runtime
                .0
                .spill
                .create_file(&child(std::ffi::OsStr::new("unknown")).unwrap())
                .unwrap(),
        );
        drop(runtime);
        assert!(spill.join("unknown").is_file());
        std::fs::remove_file(spill.join("unknown")).unwrap();
        std::fs::remove_dir(spill).unwrap();
        std::fs::remove_dir(scratch).unwrap();
    }
}
