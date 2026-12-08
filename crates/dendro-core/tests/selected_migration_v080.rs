#![cfg(any(windows, target_os = "linux"))]
//! Actual selected-publication migration and restart-safe rollback, synthetic only.
use std::io::Write;
use std::path::{Path, PathBuf};

use dendro_core::migration_v4 as m;
use dendro_core::platform_v1 as p;
use dendro_core::selection_binding as binding;
use duckdb::Connection;

struct Fixture {
    root: p::PrivateRoot,
    db: PathBuf,
    key: PathBuf,
    db_hash: String,
    key_hash: String,
}
impl Fixture {
    fn build() -> Self {
        Self::build_with_schema(false)
    }
    fn build_with_schema(production: bool) -> Self {
        Self::build_variant(production, false)
    }
    /// `main` never created `message_facts`; it appears lazily on first ingest.
    fn build_main_style() -> Self {
        Self::build_variant(true, true)
    }
    fn build_variant(production: bool, without_message_facts: bool) -> Self {
        let native = if cfg!(windows) {
            p::NativePlatform::Windows
        } else {
            p::NativePlatform::Linux
        };
        #[cfg(windows)]
        let root = p::create_user_private_root_with_choice(
            "dendro-selected-migration-",
            &p::StorageRootChoice::UserProfile,
        )
        .unwrap();
        #[cfg(not(windows))]
        let root = p::create_user_private_root("dendro-selected-migration-").unwrap();
        let db = root.path().join("analytics.duckdb");
        let key = root.path().join("analytics.duckdb.key");
        if production {
            let store =
                dendro_core::AnalyticsStore::open_path(&db, "630dcd2966c4336691125448bbb25b4f")
                    .unwrap();
            store.checkpoint().unwrap();
            drop(store);
            if without_message_facts {
                let conn = Connection::open(&db).unwrap();
                // `main` created none of the additive tables either.
                conn.execute_batch(
                    "DROP TABLE message_facts; DROP TABLE process_samples;
                     DROP TABLE process_identities; DROP TABLE session_edges;
                     DROP TABLE security_facts; DROP TABLE git_evidence_facts;
                     DROP TABLE git_evidence_coverage; CHECKPOINT;",
                )
                .unwrap();
            }
        } else {
            let conn = Connection::open(&db).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o600)).unwrap();
            }
            conn.execute_batch(include_str!(
                "../../../tests/oracles/v080/T04/schema3-fixture.sql"
            ))
            .unwrap();
            conn.execute_batch("CHECKPOINT").unwrap();
            drop(conn);
        }
        let mut key_file = root
            .create_file(&p::parse_child_name("analytics.duckdb.key", native).unwrap())
            .unwrap();
        key_file
            .file_mut()
            .write_all(
                &m::encode_sidecar(
                    m::SIDECAR_VERSION,
                    &std::array::from_fn(|index| index as u8),
                )
                .unwrap(),
            )
            .unwrap();
        key_file.file_mut().sync_all().unwrap();
        drop(key_file);
        let db_hash = m::sha256_file(&db).unwrap();
        let key_hash = m::sha256_file(&key).unwrap();
        Self {
            root,
            db,
            key,
            db_hash,
            key_hash,
        }
    }
    fn choice(&self) -> p::StorageRootChoice {
        p::StorageRootChoice::Explicit(self.root.path().to_path_buf())
    }
    fn assert_unchanged(&self) {
        assert_eq!(m::sha256_file(&self.db).unwrap(), self.db_hash);
        assert_eq!(m::sha256_file(&self.key).unwrap(), self.key_hash);
    }
}

#[test]
fn semantic_refresh_is_readable_and_rollback_remains_available() {
    let fixture = Fixture::build_with_schema(true);
    let migrated = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    drop(migrated);
    dendro_core::semantic::refresh(
        &fixture.db,
        None,
        "2026-10-22T00:00:00Z",
        "2026-10-23T00:00:00Z",
    )
    .unwrap();
    assert_eq!(schema(&reopen(&fixture).database), 4);
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&restored.database), 3);
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    fixture.assert_unchanged();
}

#[test]
fn unsupported_candidate_schema_is_refused_before_pointer_switch() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let before = selected.selection();
    let result = binding::mutate_selected(&selected, |staged, _| {
        let conn = Connection::open(staged)?;
        conn.execute_batch("CREATE TABLE unreviewed_cache (value INTEGER); CHECKPOINT;")?;
        Ok(())
    });
    assert!(result.is_err());
    drop(selected);
    assert_eq!(reopen(&fixture).selection().sha256, before.sha256);
    fixture.assert_unchanged();
}

#[test]
fn selected_ingest_of_messages_publishes_on_a_main_era_schema3_source() {
    use dendro_core::domain_v1::{Direction, Grain, MessageRole, Modality};
    use dendro_core::{
        AnalyticsStore, CodexCounters, FileBaselineAttempt, MessageFact, ReaderState,
    };
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(table_count(&selected.database, "message_facts"), 0);
    let fact = |seq: i64, role, direction| MessageFact {
        source_key: format!("claude:msg-{seq}"),
        harness: "claude".into(),
        native_session: Some("native-M".into()),
        ts: None,
        seq,
        role,
        direction,
        modalities: [Modality::Text].into_iter().collect(),
        grain: Grain::Message,
        generation: 1,
    };
    let messages = [
        fact(1, MessageRole::User, Direction::Inbound),
        fact(2, MessageRole::Assistant, Direction::Outbound),
    ];
    let updated = binding::mutate_selected(&selected, |staged, _| {
        let store = AnalyticsStore::open_staged(staged)?;
        store.commit_file_batch_observed_messages(
            "src-M",
            "claude",
            "m.jsonl",
            1,
            10,
            "hash",
            None::<&CodexCounters>,
            &[],
            &[],
            &messages,
            &[],
            &ReaderState {
                complete: true,
                native_session: Some("native-M".into()),
            },
            &FileBaselineAttempt {
                attempted_at: "2026-10-22T00:00:00Z".into(),
                metadata: None,
            },
        )?;
        store.checkpoint()?;
        Ok(())
    })
    .expect("lazily created message_facts must not invalidate schema4 custody");
    assert_eq!(table_count(&updated.database, "message_facts"), 2);
    drop(updated);
    drop(selected);
    assert_eq!(table_count(&reopen(&fixture).database, "message_facts"), 2);
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&restored.database), 3);
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    fixture.assert_unchanged();
}

#[test]
fn selected_process_samples_publish_on_a_main_era_schema3_source() {
    use chrono::{TimeZone, Utc};
    use dendro_core::domain_v1::{CaptureMethod, EnvironmentKind, Unit, VisibilityLimit};
    use dendro_core::{AnalyticsStore, ProcessIdentityFact, ProcessSampleFact};
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(table_count(&selected.database, "process_identities"), 0);
    assert_eq!(table_count(&selected.database, "process_samples"), 0);
    let now = Utc.with_ymd_and_hms(2026, 10, 25, 0, 0, 0).unwrap();
    let identity = ProcessIdentityFact {
        identity_key: "id-1".into(),
        root_key: "id-1".into(),
        pid: 42,
        parent_pid: Some(1),
        platform: "linux".into(),
        start_time_unix_s: 1_800_000_000,
        exe_name: "claude".into(),
        harness: Some("claude".into()),
        cwd_fingerprint: None,
        session_link: None,
        environment_kind: EnvironmentKind::Unknown,
        isolation_hint: "undetected".into(),
        first_seen: now,
        last_seen: now,
        ended_at: None,
        visibility_limits: Default::default(),
        attribution: Some("launched".into()),
    };
    let sample = |seq: i64, rss: Option<i64>| ProcessSampleFact {
        watch_id: "watch-1".into(),
        identity_key: "id-1".into(),
        seq,
        ts: now,
        cpu_time_us: rss.map(|_| 1_000),
        rss_bytes: rss,
        rss_unit: Unit::LinuxRssBytes,
        disk_read_bytes: None,
        disk_write_bytes: None,
        capture_method: CaptureMethod::Procfs,
        visibility_limits: if rss.is_none() {
            [VisibilityLimit::PermissionDenied].into()
        } else {
            Default::default()
        },
    };
    let samples = [sample(0, Some(4096)), sample(1, None)];
    let updated = binding::mutate_selected(&selected, |staged, _| {
        let store = AnalyticsStore::open_staged(staged)?;
        store.commit_process_samples(std::slice::from_ref(&identity), &samples)?;
        store.checkpoint()?;
        Ok(())
    })
    .expect("lazily created process tables must not invalidate schema4 custody");
    assert_eq!(table_count(&updated.database, "process_identities"), 1);
    assert_eq!(table_count(&updated.database, "process_samples"), 2);
    drop(updated);
    drop(selected);
    let reopened = reopen(&fixture);
    assert_eq!(table_count(&reopened.database, "process_samples"), 2);
    let conn = Connection::open_with_flags(
        &reopened.database,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    let attribution: String = conn
        .query_row(
            "SELECT attribution FROM process_identities WHERE identity_key = ?",
            ["id-1"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attribution, "launched");
    drop(conn);
    drop(reopened);
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&restored.database), 3);
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    fixture.assert_unchanged();
}

/// `process_identities` as shipped before `attribution` (exact #82 columns).
const LEGACY_PROCESS_TABLES: &str = "
CREATE TABLE process_identities (
    identity_key VARCHAR PRIMARY KEY,
    root_key VARCHAR NOT NULL,
    pid BIGINT NOT NULL,
    parent_pid BIGINT,
    platform VARCHAR NOT NULL,
    start_time_unix_s BIGINT NOT NULL,
    exe_name VARCHAR NOT NULL,
    harness VARCHAR,
    cwd_fingerprint VARCHAR,
    session_link VARCHAR,
    environment_kind VARCHAR NOT NULL,
    isolation_hint VARCHAR NOT NULL,
    first_seen TIMESTAMP NOT NULL,
    last_seen TIMESTAMP NOT NULL,
    ended_at TIMESTAMP,
    visibility_limits VARCHAR NOT NULL
);
CREATE TABLE process_samples (
    watch_id VARCHAR NOT NULL,
    identity_key VARCHAR NOT NULL,
    seq BIGINT NOT NULL,
    ts TIMESTAMP NOT NULL,
    cpu_time_us BIGINT,
    rss_bytes BIGINT,
    rss_unit VARCHAR NOT NULL,
    disk_read_bytes BIGINT,
    disk_write_bytes BIGINT,
    capture_method VARCHAR NOT NULL,
    visibility_limits VARCHAR NOT NULL,
    PRIMARY KEY (watch_id, identity_key, seq)
)";

#[test]
fn selected_message_ingest_accepts_legacy_process_tables_without_attribution() {
    use dendro_core::domain_v1::{Direction, Grain, MessageRole, Modality};
    use dendro_core::{
        AnalyticsStore, CodexCounters, FileBaselineAttempt, MessageFact, ReaderState,
    };
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let fact = MessageFact {
        source_key: "claude:msg-1".into(),
        harness: "claude".into(),
        native_session: Some("native-M".into()),
        ts: None,
        seq: 1,
        role: MessageRole::User,
        direction: Direction::Inbound,
        modalities: [Modality::Text].into_iter().collect(),
        grain: Grain::Message,
        generation: 1,
    };
    let updated = binding::mutate_selected(&selected, |staged, _| {
        // #82 tables already on the candidate. This ingest writes messages only.
        let conn = Connection::open(staged)?;
        conn.execute_batch(LEGACY_PROCESS_TABLES)?;
        conn.execute(
            "INSERT INTO process_identities VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CAST(? AS TIMESTAMP), CAST(? AS TIMESTAMP), NULL, ?)",
            duckdb::params![
                "id-82",
                "id-82",
                7_i64,
                None::<i64>,
                "windows",
                1_800_000_000_i64,
                "claude",
                Some("claude"),
                None::<String>,
                None::<String>,
                "unknown",
                "undetected",
                "2026-10-25T00:00:00Z",
                "2026-10-25T00:00:00Z",
                ""
            ],
        )?;
        conn.execute_batch("CHECKPOINT")?;
        drop(conn);
        let store = AnalyticsStore::open_staged(staged)?;
        store.commit_file_batch_observed_messages(
            "src-M",
            "claude",
            "m.jsonl",
            1,
            10,
            "hash",
            None::<&CodexCounters>,
            &[],
            &[],
            std::slice::from_ref(&fact),
            &[],
            &ReaderState {
                complete: true,
                native_session: Some("native-M".into()),
            },
            &FileBaselineAttempt {
                attempted_at: "2026-10-22T00:00:00Z".into(),
                metadata: None,
            },
        )?;
        store.checkpoint()?;
        Ok(())
    })
    .expect("a message ingest must publish when process tables still have the #82 layout");
    assert_eq!(table_count(&updated.database, "message_facts"), 1);
    let conn = Connection::open_with_flags(
        &updated.database,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    let attribution: Option<String> = conn
        .query_row(
            "SELECT attribution FROM process_identities WHERE identity_key = ?",
            ["id-82"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attribution, None);
    drop(conn);
    drop(updated);
    drop(selected);
    assert_eq!(table_count(&reopen(&fixture).database, "message_facts"), 1);
    assert_eq!(schema(&reopen(&fixture).database), 4);
}

#[test]
fn schema4_validator_refuses_a_malformed_process_samples_table() {
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let source = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.duckdb");
    let key = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.key");
    let copy = fixture.root.path().join("bad-process-samples.duckdb");
    std::fs::copy(&selected.database, &copy).unwrap();
    let conn = Connection::open(&copy).unwrap();
    conn.execute_batch(
        "CREATE TABLE process_samples (identity_key VARCHAR, argv VARCHAR); CHECKPOINT;",
    )
    .unwrap();
    drop(conn);
    assert!(m::validate_selected_schema4(&copy, &source, &key).is_err());
}

#[test]
fn selected_session_edges_publish_on_a_main_era_schema3_source() {
    use chrono::{TimeZone, Utc};
    use dendro_core::{AnalyticsStore, SessionEdgeFact};
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(table_count(&selected.database, "session_edges"), 0);
    let observed = Utc.with_ymd_and_hms(2026, 10, 25, 0, 0, 0).unwrap();
    let edge = SessionEdgeFact {
        source_key: "src:lineage:spawn:child-session".into(),
        source_id: "src".into(),
        harness: "claude".into(),
        parent_session: "parent-session".into(),
        child_session: "child-session".into(),
        relation: "spawn".into(),
        status: "started".into(),
        observed_at: Some(observed),
        evidence_kind: "claude.sidechain".into(),
        generation: 1,
    };
    let updated = binding::mutate_selected(&selected, |staged, _| {
        let store = AnalyticsStore::open_staged(staged)?;
        store.commit_session_edges(std::slice::from_ref(&edge))?;
        store.checkpoint()?;
        Ok(())
    })
    .expect("lazily created session_edges must not invalidate schema4 custody");
    assert_eq!(table_count(&updated.database, "session_edges"), 1);
    drop(updated);
    drop(selected);
    let reopened = reopen(&fixture);
    assert_eq!(table_count(&reopened.database, "session_edges"), 1);
    let conn = Connection::open_with_flags(
        &reopened.database,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    let (relation, status, parent): (String, String, String) = conn
        .query_row(
            "SELECT relation, status, parent_session FROM session_edges WHERE child_session = ?",
            ["child-session"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(relation, "spawn");
    assert_eq!(status, "started");
    assert_eq!(parent, "parent-session");
    drop(conn);
    let roots = AnalyticsStore::open_read_only_selected(&reopened)
        .unwrap()
        .lineage_roots("claude", "child-session")
        .unwrap();
    assert_eq!(
        roots.roots,
        std::collections::BTreeSet::from(["parent-session".into()])
    );
    assert!(!roots.cycle);
    assert!(!roots.unresolved);
    drop(reopened);
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&restored.database), 3);
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    fixture.assert_unchanged();
}

#[test]
fn schema4_validator_refuses_a_malformed_session_edges_table() {
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let source = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.duckdb");
    let key = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.key");
    let copy = fixture.root.path().join("bad-session-edges.duckdb");
    std::fs::copy(&selected.database, &copy).unwrap();
    let conn = Connection::open(&copy).unwrap();
    conn.execute_batch(
        "CREATE TABLE session_edges (source_key VARCHAR, body VARCHAR); CHECKPOINT;",
    )
    .unwrap();
    drop(conn);
    assert!(m::validate_selected_schema4(&copy, &source, &key).is_err());
}

#[test]
fn selected_security_facts_publish_on_a_main_era_schema3_source() {
    use chrono::{TimeZone, Utc};
    use dendro_core::{AnalyticsStore, SecurityFact};
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(table_count(&selected.database, "security_facts"), 0);
    let observed = Utc.with_ymd_and_hms(2026, 10, 25, 0, 0, 0).unwrap();
    let fact = SecurityFact {
        source_key: "src:security:permission_mode:1".into(),
        source_id: "src".into(),
        harness: "claude".into(),
        native_session: Some("sess".into()),
        ts: Some(observed),
        kind: "permission_mode".into(),
        value: "plan".into(),
        source_field: "permissionMode".into(),
        generation: 1,
    };
    let updated = binding::mutate_selected(&selected, |staged, _| {
        let store = AnalyticsStore::open_staged(staged)?;
        store.commit_security_facts(std::slice::from_ref(&fact))?;
        store.checkpoint()?;
        Ok(())
    })
    .expect("lazily created security_facts must not invalidate schema4 custody");
    assert_eq!(table_count(&updated.database, "security_facts"), 1);
    drop(updated);
    drop(selected);
    let reopened = reopen(&fixture);
    assert_eq!(table_count(&reopened.database, "security_facts"), 1);
    let conn = Connection::open_with_flags(
        &reopened.database,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    let (kind, value, field): (String, String, String) = conn
        .query_row(
            "SELECT kind, value, source_field FROM security_facts WHERE source_key = ?",
            ["src:security:permission_mode:1"],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(kind, "permission_mode");
    assert_eq!(value, "plan");
    assert_eq!(field, "permissionMode");
    drop(conn);
    drop(reopened);
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&restored.database), 3);
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    fixture.assert_unchanged();
}

#[test]
fn git_evidence_coverage_survives_selected_publication_and_is_retained_on_rollback() {
    use dendro_core::{AnalyticsStore, GitEvidenceCoverage, IngestBatch};

    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let updated = binding::mutate_selected(&selected, |staged, _| {
        let store = AnalyticsStore::open_staged(staged)?;
        let mut batch = IngestBatch::new("src-git", "codex", "fixture", 1, 16, "synthetic");
        let coverage = GitEvidenceCoverage {
            unresolved_abbreviated: 1,
            ..Default::default()
        };
        batch.git_coverage = Some(&coverage);
        store.commit_ingest_batch(&batch)?;
        store.checkpoint()
    })
    .unwrap();
    drop(updated);
    drop(selected);
    let reopened = reopen(&fixture);
    assert_eq!(table_count(&reopened.database, "git_evidence_coverage"), 1);
    let selected_hash = m::sha256_file(&reopened.database).unwrap();
    drop(reopened);

    let (restored, loss) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(m::sha256_file(&restored.database).unwrap(), fixture.db_hash);
    assert_eq!(m::sha256_file(&restored.key).unwrap(), fixture.key_hash);
    assert_eq!(
        m::sha256_file(&loss.failed_schema4_path).unwrap(),
        selected_hash
    );
    assert_eq!(
        table_count(&loss.failed_schema4_path, "git_evidence_coverage"),
        1
    );
    assert!(loss.unresolved_loss && !loss.full_continuity_claim);
    fixture.assert_unchanged();
}

#[test]
fn schema4_validator_refuses_a_malformed_security_facts_table() {
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let source = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.duckdb");
    let key = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.key");
    let copy = fixture.root.path().join("bad-security-facts.duckdb");
    std::fs::copy(&selected.database, &copy).unwrap();
    let conn = Connection::open(&copy).unwrap();
    conn.execute_batch(
        "CREATE TABLE security_facts (source_key VARCHAR, body VARCHAR); CHECKPOINT;",
    )
    .unwrap();
    drop(conn);
    assert!(m::validate_selected_schema4(&copy, &source, &key).is_err());
}

#[test]
fn schema4_validator_refuses_a_malformed_message_facts_table() {
    let fixture = Fixture::build_main_style();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let source = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.duckdb");
    let key = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.key");
    let copy = fixture.root.path().join("bad-message-facts.duckdb");
    std::fs::copy(&selected.database, &copy).unwrap();
    let conn = Connection::open(&copy).unwrap();
    conn.execute_batch(
        "CREATE TABLE message_facts (source_key VARCHAR, body VARCHAR); CHECKPOINT;",
    )
    .unwrap();
    drop(conn);
    assert!(m::validate_selected_schema4(&copy, &source, &key).is_err());
}

fn table_count(path: &Path, table: &str) -> i64 {
    let conn = Connection::open_with_flags(
        path,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    let exists: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM information_schema.tables WHERE table_name = ?",
            [table],
            |row| row.get(0),
        )
        .unwrap();
    if exists == 0 {
        return 0;
    }
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap()
}

#[test]
fn remigration_never_discards_retained_rollback_loss_lineage() {
    let fixture = Fixture::build();
    drop(binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap());
    let (restored, _) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    let before = restored.selection();
    drop(restored);
    let error = binding::migrate_logical_db(&fixture.db, &fixture.choice())
        .err()
        .expect("retained lineage requires an explicit new migration epoch");
    assert!(error
        .to_string()
        .contains("remigration_refused_retained_rollback_lineage"));
    let unchanged = reopen(&fixture);
    assert_eq!(unchanged.selection().sha256, before.sha256);
    assert!(unchanged.custody.file("failed-schema4.duckdb").is_some());
    assert!(unchanged.custody.file("rollback-loss.json").is_some());
}

#[test]
fn schema4_validator_rejects_label_columns_key_and_unknown_tables() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let source = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.duckdb");
    let key = selected
        .custody
        .bundle()
        .path()
        .join("schema3-preimage.key");
    for (index, sql) in [
        "UPDATE dendro_meta SET schema_version=5;",
        "DROP VIEW legacy_usage_facts; ALTER TABLE usage_facts ALTER COLUMN output_tokens SET DATA TYPE VARCHAR; CREATE VIEW legacy_usage_facts AS SELECT * FROM usage_facts;",
        "UPDATE dendro_migration_operation SET source_sidecar_sha256='invented';",
        "CREATE TABLE unreviewed_extension (value INTEGER);",
        "CREATE TABLE git_evidence_facts (source_key VARCHAR PRIMARY KEY, body VARCHAR);",
        "CREATE TABLE git_evidence_coverage (source_id VARCHAR, observed VARCHAR);",
    ].iter().enumerate() {
        let copy = fixture.root.path().join(format!("tampered-{index}.duckdb"));
        std::fs::copy(&selected.database, &copy).unwrap();
        let conn = Connection::open(&copy).unwrap();
        conn.execute_batch(sql).unwrap();
        conn.execute_batch("CHECKPOINT").unwrap();
        drop(conn);
        assert!(m::validate_selected_schema4(&copy, &source, &key).is_err(), "tamper case {index} admitted");
    }
}

#[test]
fn old_binary_style_anchor_write_is_detected_without_changing_selection() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let manifest = selected.selection();
    let manifest_path = std::fs::read_dir(fixture.root.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            p::reopen_metadata(path).is_ok_and(|metadata| metadata.identity == manifest.identity)
        })
        .expect("persisted selected manifest identity");
    let manifest_before = std::fs::read(&manifest_path).unwrap();
    let selected_db = selected.database.clone();
    let selected_hash = m::sha256_file(&selected_db).unwrap();
    drop(selected);
    let conn = Connection::open(&fixture.db).unwrap();
    conn.execute_batch("UPDATE usage_facts SET output_tokens=output_tokens+1; CHECKPOINT;")
        .unwrap();
    drop(conn);
    let error = binding::resolve_logical_db(&fixture.db, &fixture.choice())
        .err()
        .expect("old anchor write must be explicit divergence");
    assert!(error
        .to_string()
        .contains("legacy_anchor_diverged_after_selection"));
    assert_eq!(m::sha256_file(&selected_db).unwrap(), selected_hash);
    assert_eq!(std::fs::read(manifest_path).unwrap(), manifest_before);
}
fn schema(path: &Path) -> i32 {
    let conn = Connection::open_with_flags(
        path,
        duckdb::Config::default()
            .access_mode(duckdb::AccessMode::ReadOnly)
            .unwrap(),
    )
    .unwrap();
    conn.query_row("SELECT schema_version FROM dendro_meta", [], |row| {
        row.get(0)
    })
    .unwrap()
}
fn reopen(fixture: &Fixture) -> binding::SelectedRead {
    match binding::resolve_logical_db(&fixture.db, &fixture.choice()).unwrap() {
        binding::SelectedDb::Selected(read) => *read,
        _ => panic!("selection lost after restart"),
    }
}

#[test]
fn real_migration_reopens_and_rollback_selects_exact_preserved_pair() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(schema(&selected.database), 4);
    assert_eq!(selected.custody.manifest.payload.files.len(), 9);
    let first = selected.selection();
    fixture.assert_unchanged();
    drop(selected);
    let reopened = reopen(&fixture);
    assert_eq!(reopened.selection().sha256, first.sha256);
    drop(reopened);
    let same = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    assert_eq!(
        same.selection().sha256,
        first.sha256,
        "repeat migration is idempotent"
    );
    drop(same);
    let (rollback, loss) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(schema(&rollback.database), 3);
    assert_eq!(m::sha256_file(&rollback.database).unwrap(), fixture.db_hash);
    assert_eq!(m::sha256_file(&rollback.key).unwrap(), fixture.key_hash);
    assert!(loss.pointer_changed && loss.full_continuity_claim && !loss.destructive_downmigration);
    assert_eq!(loss.excluded_fact_count, 0);
    assert_eq!(rollback.custody.manifest.payload.files.len(), 11);
    assert!(loss.failed_schema4_path.is_file());
    drop(rollback);
    let reopened = reopen(&fixture);
    assert_eq!(schema(&reopened.database), 3);
    assert!(reopened.custody.file("rollback-loss.json").is_some());
    fixture.assert_unchanged();
}

#[test]
fn rollback_retains_exact_loss_after_later_schema4_publication_and_restart() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let updated = binding::mutate_selected(&selected, |staged, _| {
        for (id, ts, range) in [
            ("v4-A", "2026-10-22 00:00:02", [512, 544]),
            ("v4-B", "2026-10-22 00:00:03", [544, 576]),
        ] {
            m::record_v4_only_fact(
                staged,
                &m::V4OnlyFact {
                    id: id.into(),
                    ts: ts.into(),
                    source_id: "src-A".into(),
                    generation: 2,
                    byte_range_half_open: range,
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    drop(selected);
    let failed_hash = m::sha256_file(&updated.database).unwrap();
    drop(updated);
    let (rollback, loss) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(loss.excluded_fact_count, 2);
    assert!(!loss.replay_available && loss.unresolved_loss && !loss.full_continuity_claim);
    assert_eq!(
        m::sha256_file(&loss.failed_schema4_path).unwrap(),
        failed_hash
    );
    assert_eq!(
        loss.excluded_source_ranges[0].byte_range_half_open,
        [512, 576]
    );
    drop(rollback);
    let reopened = reopen(&fixture);
    let next = binding::mutate_selected(&reopened, |_staged, _| Ok(())).unwrap();
    assert!(
        next.custody.file("rollback-loss.json").is_some(),
        "subsequent writes retain durable rollback evidence"
    );
    drop(next);
    drop(reopened);
    assert_eq!(schema(&reopen(&fixture).database), 3);
    fixture.assert_unchanged();
}

#[test]
fn rollback_derives_actual_new_usage_and_updated_source_coverage() {
    let fixture = Fixture::build();
    let selected = binding::migrate_logical_db(&fixture.db, &fixture.choice()).unwrap();
    let appended = binding::mutate_selected(&selected, |staged, _| {
        let conn = Connection::open(staged)?;
        conn.execute_batch("INSERT INTO usage_facts SELECT * REPLACE ('runtime-usage-new' AS source_key, TIMESTAMP '2026-10-22 00:00:04' AS ts) FROM usage_facts WHERE source_key = 'usage-1'; UPDATE source_files SET byte_offset = 768 WHERE source_id = 'src-A' AND generation = 2; CHECKPOINT;")?;
        Ok(())
    }).unwrap();
    drop(appended);
    drop(selected);
    let (rolled_back, loss) =
        binding::rollback_logical_db(&fixture.db, &fixture.choice(), false).unwrap();
    assert_eq!(loss.excluded_fact_count, 1);
    assert_eq!(loss.new_usage_fact_count, 1);
    assert_eq!(loss.new_usage_unknown_timestamp_count, 0);
    assert!(!loss.full_continuity_claim && loss.unresolved_loss);
    assert_eq!(
        loss.postmigration_watermarks
            .iter()
            .find(|w| w.source_id == "src-A" && w.generation == 2)
            .unwrap()
            .byte_offset,
        768
    );
    assert_eq!(
        loss.last_common_watermarks
            .iter()
            .find(|w| w.source_id == "src-A" && w.generation == 2)
            .unwrap()
            .byte_offset,
        512
    );
    assert!(loss
        .legacy_table_changes
        .iter()
        .any(|table| table.table == "usage_facts" && table.added_rows == 1));
    assert_eq!(
        m::sha256_file(&rolled_back.database).unwrap(),
        fixture.db_hash
    );
    drop(rolled_back);
    assert_eq!(schema(&reopen(&fixture).database), 3);
    fixture.assert_unchanged();
}
