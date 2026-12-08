use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::Result;
use dendro_core::file_metadata::{observe_path, FileMetadata};
use dendro_core::{
    classify_tool_invocation, tool_fingerprint, AnalyticsStore, CodexCounters, MessageFact,
    SkillFact, ToolCategory, ToolFact, UsageFact, WarningNote,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Default)]
struct Buckets {
    input_uncached: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    reasoning: i64,
    currency_total: Option<f64>,
    message_id: Option<String>,
    native_session: String,
    ts: Option<chrono::DateTime<chrono::Utc>>,
    predecessor_reason: Option<String>,
    prior_input_tokens: Option<i64>,
    prior_cached_input_tokens: Option<i64>,
    prior_cache_write_input_tokens: Option<i64>,
    prior_output_tokens: Option<i64>,
    prior_reasoning_output_tokens: Option<i64>,
    /// Set when one line carries its own model (Grok `modelUsage` keys).
    /// Empty means the file-level attribution still applies.
    model: Option<String>,
    /// When set, do not fill `model` from the file summary. A turn-level cost
    /// row uses this so the unsplit total is not attributed to one model.
    keep_model: bool,
}

#[derive(Default)]
struct UsageAttribution {
    model: Option<String>,
    effort: Option<String>,
}

impl UsageAttribution {
    /// Prefix records are observed too, restoring context after a watermark
    /// resume without carrying metadata from a replaced file generation.
    fn observe(&mut self, harness: &str, value: &Value) {
        let kind = value.get("type").and_then(Value::as_str);
        match harness {
            "codex" if matches!(kind, Some("session_meta" | "turn_context" | "event_msg")) => {
                update_attribution(&mut self.model, value, &["/payload/model", "/model"]);
                update_attribution(
                    &mut self.effort,
                    value,
                    &[
                        "/payload/effort",
                        "/payload/reasoning_effort",
                        "/payload/collaboration_mode/settings/reasoning_effort",
                        "/effort",
                        "/reasoning_effort",
                    ],
                );
            }
            "pi" => match kind {
                Some("model_change") => {
                    update_attribution(&mut self.model, value, &["/modelId", "/model"]);
                }
                Some("thinking_level_change") => {
                    update_attribution(&mut self.effort, value, &["/thinkingLevel"]);
                }
                Some("message")
                    if value.pointer("/message/role").and_then(Value::as_str)
                        == Some("assistant") =>
                {
                    update_attribution(&mut self.model, value, &["/message/model"]);
                    update_attribution(&mut self.effort, value, &["/message/thinkingLevel"]);
                }
                _ => {}
            },
            "claude" if kind == Some("assistant") => {
                // Claude records carry their own model; never borrow one from
                // another message (a file may also contain several sessions).
                *self = Self::default();
                update_attribution(&mut self.model, value, &["/message/model"]);
                update_attribution(
                    &mut self.effort,
                    value,
                    &["/message/effort", "/message/reasoning_effort", "/effort"],
                );
            }
            _ => {}
        }
    }
}

fn update_attribution(target: &mut Option<String>, value: &Value, paths: &[&str]) {
    if let Some(field) = paths.iter().find_map(|path| value.pointer(path)) {
        // An explicitly invalid or null value clears stale context.
        *target = field
            .as_str()
            .filter(|s| safe_attribution_token(s))
            .map(str::to_string);
    }
}

fn safe_attribution_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_'))
        && !dendro_core::contains_secret(token)
}

pub fn ingest_jsonl(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
) -> Result<()> {
    ingest_jsonl_with_key(store, source_id, harness, path, None).map(|_| ())
}

/// Observable tool-scan accounting across one or more ingest passes (D1 / F2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolScanCounts {
    /// Total unique tool calls observed in the scanned source (including Codex CommandExecution).
    pub calls: u64,
    /// Tool calls newly emitted after the ingestion watermark in this pass.
    pub new_calls: u64,
    /// Matched tool results attached to tool calls in the scanned source.
    pub results: u64,
    /// Matched tool results whose line is past the watermark while their call
    /// was recorded in an earlier pass or batch.
    pub late_results: u64,
    /// Tool results with no matching call (never invents a call).
    pub unmatched_results: u64,
    /// Calls observed at or before the ingestion watermark (`line_no <= new_from`).
    pub prefix_skipped: u64,
    /// Repeated call blocks suppressed because their `(session, call_id)` was already seen.
    pub duplicate_call_id: u64,
}

impl ToolScanCounts {
    pub fn merge(&mut self, other: Self) {
        self.calls += other.calls;
        self.new_calls += other.new_calls;
        self.results += other.results;
        self.late_results += other.late_results;
        self.unmatched_results += other.unmatched_results;
        self.prefix_skipped += other.prefix_skipped;
        self.duplicate_call_id += other.duplicate_call_id;
    }
}

/// What one ingest call read from a session file (AC1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileStats {
    pub coverage: crate::sdk::Coverage,
    /// Records read: complete, non-blank JSONL lines read by this call. Lines
    /// before the stored watermark were read by an earlier run and are not
    /// counted again; a trailing partial line is not a record yet.
    pub records_read: u64,
    /// Usage records stored by this call, after dedupe.
    pub usage_records: u64,
    /// Tool-scan call, result, late-result, unmatched-result, prefix-skipped, and duplicate-id counts.
    pub tool_scan: ToolScanCounts,
}

pub fn ingest_jsonl_with_key(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
) -> Result<FileStats> {
    ingest_jsonl_with_key_checking(store, source_id, harness, path, tool_key, || Ok(()))
}

/// Ingest a JSONL session file using an explicit [`dendro_core::SessionLinkConfig`]
/// to compute `agent.session.link_id` from the raw `native_session` BEFORE `seal_session`.
pub fn ingest_jsonl_with_link_config(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    link_config: &dendro_core::SessionLinkConfig,
) -> Result<FileStats> {
    let export_config = dendro_core::FactExportConfig::unconfigured();
    ingest_jsonl_with_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        link_config,
        &export_config,
    )
}

/// Ingest a JSONL session file using an explicit [`dendro_core::FactExportConfig`]
/// to derive `fact-export-v1` pseudonyms (`commit_hmac`, `parent_hmacs`, `session_key`, `git_evidence_key`).
pub fn ingest_jsonl_with_export_config(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    fact_export_config: &dendro_core::FactExportConfig,
) -> Result<FileStats> {
    let link_config = dendro_core::SessionLinkConfig::unconfigured();
    ingest_jsonl_with_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        &link_config,
        fact_export_config,
    )
}

/// Ingest a JSONL session file with explicit [`dendro_core::SessionLinkConfig`] and
/// [`dendro_core::FactExportConfig`].
pub fn ingest_jsonl_with_configs(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    link_config: &dendro_core::SessionLinkConfig,
    fact_export_config: &dendro_core::FactExportConfig,
) -> Result<FileStats> {
    let limits = crate::capture_registry_v1::Registry::reader_limits(harness);
    ingest_jsonl_limited_with_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        None,
        || Ok(()),
        &limits,
        link_config,
        fact_export_config,
    )
}

/// Read a sealed prefix through the same read-only handle used by the parser.
/// Verification happens both before parsing and against the bytes consumed.
pub fn ingest_jsonl_with_cutoff(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
) -> Result<FileStats> {
    ingest_jsonl_bounded(store, source_id, harness, path, tool_key, cutoff, || Ok(()))
}

pub fn ingest_jsonl_with_cutoff_and_link_config(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    link_config: &dendro_core::SessionLinkConfig,
) -> Result<FileStats> {
    let export_config = dendro_core::FactExportConfig::unconfigured();
    ingest_jsonl_with_cutoff_and_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        link_config,
        &export_config,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn ingest_jsonl_with_cutoff_and_configs(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    link_config: &dendro_core::SessionLinkConfig,
    fact_export_config: &dendro_core::FactExportConfig,
) -> Result<FileStats> {
    let limits = crate::capture_registry_v1::Registry::reader_limits(harness);
    ingest_jsonl_limited_with_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        || Ok(()),
        &limits,
        link_config,
        fact_export_config,
    )
}

// Tests substitute names at the real read boundary; production has no fault switch.
fn ingest_jsonl_with_key_checking(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    after_header: impl FnOnce() -> Result<()>,
) -> Result<FileStats> {
    ingest_jsonl_bounded(
        store,
        source_id,
        harness,
        path,
        tool_key,
        None,
        after_header,
    )
}

fn ingest_jsonl_bounded(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    after_header: impl FnOnce() -> Result<()>,
) -> Result<FileStats> {
    let limits = crate::capture_registry_v1::Registry::reader_limits(harness);
    ingest_jsonl_limited(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        after_header,
        &limits,
    )
}

#[allow(clippy::too_many_arguments)]
fn ingest_jsonl_limited(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    after_header: impl FnOnce() -> Result<()>,
    limits: &crate::sdk::ReadLimits,
) -> Result<FileStats> {
    let link_config = dendro_core::SessionLinkConfig::unconfigured();
    ingest_jsonl_limited_with_link(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        after_header,
        limits,
        &link_config,
    )
}

#[allow(clippy::too_many_arguments)]
fn ingest_jsonl_limited_with_link(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    after_header: impl FnOnce() -> Result<()>,
    limits: &crate::sdk::ReadLimits,
    link_config: &dendro_core::SessionLinkConfig,
) -> Result<FileStats> {
    let export_config = dendro_core::FactExportConfig::unconfigured();
    ingest_jsonl_limited_with_configs(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        after_header,
        limits,
        link_config,
        &export_config,
    )
}

#[allow(clippy::too_many_arguments)]
fn ingest_jsonl_limited_with_configs(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    after_header: impl FnOnce() -> Result<()>,
    limits: &crate::sdk::ReadLimits,
    link_config: &dendro_core::SessionLinkConfig,
    fact_export_config: &dendro_core::FactExportConfig,
) -> Result<FileStats> {
    let mut header = Some(after_header);
    ingest_jsonl_file(
        store,
        source_id,
        harness,
        path,
        tool_key,
        cutoff,
        &mut header,
        limits,
        link_config,
        fact_export_config,
    )
}

enum CappedLine {
    Eof,
    /// Unterminated, or an oversize line that never found a newline. Not committed.
    Partial,
    Line(Vec<u8>),
    /// A newline-terminated line longer than `limit`. The body was not kept.
    Oversize {
        len: u64,
    },
}

/// Read one JSONL line without retaining more than `limit` bytes of it.
/// An oversize line is hashed and counted, then discarded up to its newline.
fn read_capped_line(
    reader: &mut impl BufRead,
    limit: u64,
    hasher: &mut Sha256,
) -> Result<CappedLine> {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    if limit == 0 {
        anyhow::bail!("record limit is zero");
    }
    let checkpoint = hasher.clone();
    let mut buf = Vec::new();
    let mut oversize = false;
    let mut total = 0u64;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !oversize && buf.is_empty() {
                return Ok(CappedLine::Eof);
            }
            *hasher = checkpoint;
            return Ok(CappedLine::Partial);
        }
        if let Some(i) = available.iter().position(|byte| *byte == b'\n') {
            let take = i + 1;
            if !oversize && buf.len().saturating_add(take) <= limit {
                buf.extend_from_slice(&available[..take]);
                hasher.update(&buf);
                reader.consume(take);
                return Ok(CappedLine::Line(buf));
            }
            if !oversize && !buf.is_empty() {
                hasher.update(&buf);
                total += buf.len() as u64;
                buf.clear();
            }
            // `available` is the reader's fixed scratch, not a copy of the line.
            hasher.update(&available[..take]);
            total += take as u64;
            reader.consume(take);
            return Ok(CappedLine::Oversize { len: total });
        }
        let n = available.len();
        if !oversize {
            let room = limit - buf.len();
            if n > room {
                buf.extend_from_slice(&available[..room]);
                hasher.update(&buf);
                total += buf.len() as u64;
                buf.clear();
                reader.consume(room);
                oversize = true;
                continue;
            }
            buf.extend_from_slice(available);
            reader.consume(n);
            continue;
        }
        hasher.update(&available[..n]);
        total += n as u64;
        reader.consume(n);
    }
}

#[allow(clippy::too_many_arguments)]
fn ingest_jsonl_file<F: FnOnce() -> Result<()>>(
    store: &AnalyticsStore,
    source_id: &str,
    harness: &str,
    path: &Path,
    tool_key: Option<&[u8]>,
    cutoff: Option<&dendro_core::FileCutoff>,
    after_header: &mut Option<F>,
    limits: &crate::sdk::ReadLimits,
    link_config: &dendro_core::SessionLinkConfig,
    fact_export_config: &dendro_core::FactExportConfig,
) -> Result<FileStats> {
    let mismatch = |reason: &str| {
        anyhow::anyhow!(
            "mismatch: source {} {}",
            dendro_core::redact(
                cutoff
                    .map(|entry| entry.source_id.as_str())
                    .unwrap_or(source_id)
            ),
            reason
        )
    };
    let mut file = File::open(path).map_err(|error| {
        if cutoff.is_some() {
            mismatch("file missing or unreadable")
        } else {
            error.into()
        }
    })?;
    if let Some(entry) = cutoff {
        if file.metadata()?.len() < entry.byte_length {
            return Err(mismatch("file shorter than byte cutoff"));
        }
        if hash_prefix(&mut file, entry.byte_length)? != entry.prefix_sha256 {
            return Err(mismatch("file prefix digest differs"));
        }
    }
    let mut held_before = FileMetadata::from_file(&file);
    let mut named_before = observe_path(path);
    let byte_limit = cutoff
        .map(|entry| entry.byte_length)
        .unwrap_or(file.metadata()?.len());
    let file_len = i64::try_from(byte_limit)?;
    let prior = store.source_state(source_id)?;
    let (mut generation, mut offset, expected_hash) =
        prior.clone().unwrap_or((1, 0, String::new()));
    if offset > file_len {
        generation += 1;
        offset = 0;
    } else if offset > 0 {
        let actual = hash_prefix(&mut file, offset as u64)?;
        if actual != expected_hash {
            generation += 1;
            offset = 0;
        }
    }
    file.seek(SeekFrom::Start(0))?;
    let prefix_end = offset;
    let mut hasher = Sha256::new();
    // The bounded header read uses the same opened file as the streaming parser.
    // A pathname replacement cannot silently supply a different session header.
    let file_session = match harness {
        "pi" | "codex" | "grok" => Some(file_session(
            harness,
            &mut (&mut file).take(byte_limit),
            source_id,
        )?),
        _ => None,
    };
    if let Some(after_header) = after_header.take() {
        after_header()?;
    }
    file.seek(SeekFrom::Start(0))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(byte_limit));
    let mut line_no = 0i64;
    let mut consumed = 0i64;
    let reset_generation = generation_was_reset(prior, generation);
    let partial_reason = format!("coverage-partial generation={generation}");
    let prior_partial =
        !reset_generation && store.has_warning(&path.display().to_string(), &partial_reason)?;
    let mut counters = if reset_generation {
        CodexCounters::default()
    } else {
        store.codex_counters(source_id, generation)?
    };
    let start_offset = prefix_end;
    let mut warnings = Vec::new();
    // K10: Pi and Codex sessions are named by the id on line 1 of the file.
    if let Some(session) = &file_session {
        if !session.from_header && start_offset == 0 {
            warnings.push(WarningNote {
                path: path.display().to_string(),
                line: Some(1),
                reason: "missing session header".into(),
            });
        }
    }
    let mut first_codex_in_this_call = true;
    let mut usages = Vec::new();
    let mut usage_models = Vec::new();
    let mut usage_attribution = UsageAttribution::default();
    let mut tools = Vec::new();
    let mut messages: Vec<MessageFact> = Vec::new();
    let mut session_edges: Vec<dendro_core::SessionEdgeFact> = Vec::new();
    let mut security_facts: Vec<dendro_core::SecurityFact> = Vec::new();
    let mut security_dedupe = crate::security_facts::PolicyDedupe::default();
    security_dedupe.seed_from(&store.load_security_facts()?, source_id, generation);
    let mut open_agents = crate::lineage::OpenAgents::default();
    let mut tool_categories: Vec<(String, ToolCategory)> = Vec::new();
    let mut seen_messages = HashSet::new();
    let mut unknown_types = HashSet::new();
    let mut records_read = 0u64;
    let mut coverage = crate::sdk::Coverage::default();
    let mut coverage_defect = prior_partial;
    let mut reader_complete = true;
    let mut header_conflict = store.source_has_header_conflict(source_id)?;
    // Git scans the entire prefix and reconstructs the conflict at its record.
    // The persistent latch still controls attribution when facts are materialized.
    let mut git_prefix_header_conflict = false;
    let mut session_facts_by_key = std::collections::BTreeMap::new();
    let mut claude_sessions = HashSet::new();
    if !reset_generation && prefix_end > 0 {
        let fallback_raw = if harness == "claude" {
            Some("claude-session".to_string())
        } else {
            file_session
                .as_ref()
                .map(|_| format!("{harness}-file:{source_id}"))
        };
        let fallback_source_key = fallback_raw.as_deref().map(|raw| {
            link_and_seal_session(
                link_config,
                tool_key,
                source_id,
                generation,
                harness,
                raw,
                false,
                false,
            )
            .1
            .source_key
        });
        for existing in store.source_session_facts(source_id)? {
            if existing.generation == generation
                && fallback_source_key.as_deref() != Some(existing.source_key.as_str())
            {
                if harness == "claude" && tool_key.is_some() {
                    claude_sessions.insert(existing.native_session.clone());
                }
                record_session_fact(&mut session_facts_by_key, existing);
            }
        }
        if harness == "claude" && tool_key.is_none() {
            if let Some(existing_session) = store.source_native_session(source_id)? {
                if !existing_session.is_empty() {
                    claude_sessions.insert(existing_session);
                }
            }
        }
    }
    let mut source_session = file_session
        .as_ref()
        .map(|session| seal_session(tool_key, harness, &session.raw));

    // Claude, Pi, Grok, and Codex tool calls are read through the shared
    // watermark-gated tool scan over every complete line of this generation
    // (#35, Q5, D1/F2), so usage dedupe never drops a call and replay never
    // double-counts prefix calls.
    let mut tool_scan = if matches!(harness, "claude" | "pi" | "grok" | "codex") {
        Some(ToolScan::new(
            harness,
            file_session.as_ref().map(|session| session.raw.as_str()),
            0,
            tool_key,
            source_id,
            generation,
        ))
    } else {
        None
    };
    if harness == "grok" {
        // Model and effort live in the sibling summary, not on usage lines.
        apply_grok_summary(
            path,
            &mut usage_attribution,
            &mut reader_complete,
            &mut warnings,
        );
    }
    let attempt_limit = limits.effective_line_attempts();
    let mut usage_records = 0u64;
    let initial_offset = offset;
    let mut git_scanner = dendro_core::GitEvidenceScanner::new();
    // One streaming pass: each full batch is committed and the same reader,
    // hasher and tool scan carry on from the committed position, so every
    // line is parsed once however many batches the file needs.
    loop {
        let mut batch_capped = false;
        let mut decoded_in_batch = 0usize;
        let mut attempts_in_batch = 0usize;
        let batch_start = offset;
        loop {
            if decoded_in_batch >= limits.decoded_records_per_batch
                || attempts_in_batch >= attempt_limit
            {
                batch_capped = true;
                break;
            }
            dendro_core::RUN_CANCEL.check()?;
            let capped = read_capped_line(&mut reader, limits.encoded_bytes, &mut hasher)?;
            let buf = match capped {
                CappedLine::Eof => break,
                CappedLine::Partial => {
                    reader_complete = false;
                    coverage.partial = true;
                    coverage.held_tail = 1;
                    warnings.push(WarningNote {
                        path: path.display().to_string(),
                        line: Some(line_no + 1),
                        reason: "unterminated-tail-held".into(),
                    });
                    break;
                }
                CappedLine::Oversize { len } => {
                    consumed += i64::try_from(len)?;
                    line_no += 1;
                    let is_new = consumed > prefix_end;
                    attempts_in_batch += usize::from(is_new);
                    reader_complete = false;
                    if !is_new {
                        if let Some(scan) = tool_scan.as_mut() {
                            scan.new_from = line_no;
                        }
                    }
                    if is_new {
                        records_read += 1;
                        coverage.quarantined_oversize += 1;
                        warnings.push(WarningNote {
                            path: path.display().to_string(),
                            line: Some(line_no),
                            reason: crate::sdk::oversize_reason(limits).into(),
                        });
                    }
                    continue;
                }
                CappedLine::Line(buf) => {
                    consumed += i64::try_from(buf.len())?;
                    buf
                }
            };
            if !buf.ends_with(b"\n") {
                break;
            }
            line_no += 1;
            let is_new = consumed > prefix_end;
            // The legacy prefix is re-read on every batch; only new lines spend the caps.
            attempts_in_batch += usize::from(is_new);
            if !is_new {
                if let Some(scan) = tool_scan.as_mut() {
                    scan.new_from = line_no;
                }
            }
            let bytes = &buf[..buf.len() - 1];
            if is_new && !bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
                records_read += 1;
            }
            let text = match std::str::from_utf8(bytes) {
                Ok(text) => text,
                Err(_) => {
                    reader_complete = false;
                    if is_new {
                        coverage.malformed += 1;
                        warnings.push(WarningNote {
                            path: path.display().to_string(),
                            line: Some(line_no),
                            reason: "invalid-utf8".into(),
                        });
                    }
                    continue;
                }
            };
            if text.trim().is_empty() {
                continue;
            }
            if crate::sdk::container_depth(bytes) > limits.nesting_depth {
                reader_complete = false;
                if is_new {
                    coverage.quarantined_depth += 1;
                    warnings.push(WarningNote {
                        path: path.display().to_string(),
                        line: Some(line_no),
                        reason: "nesting_depth_exceeds_limit".into(),
                    });
                }
                continue;
            }
            // Reader completion describes every complete line, including a legacy prefix.
            #[cfg(test)]
            PARSED_LINES.with(|parsed| parsed.set(parsed.get() + 1));
            let value = match serde_json::from_str::<Value>(text) {
                Ok(value) => {
                    decoded_in_batch += usize::from(is_new);
                    value
                }
                Err(_) => {
                    reader_complete = false;
                    if is_new {
                        coverage.malformed += 1;
                        warnings.push(WarningNote {
                            path: path.display().to_string(),
                            line: Some(line_no),
                            reason: "malformed-json".into(),
                        });
                    }
                    continue;
                }
            };
            if unknown_record_type(harness, &value).is_some() {
                reader_complete = false;
            }
            usage_attribution.observe(harness, &value);
            if harness == "claude" {
                if let Some(id) = value.get("sessionId").and_then(Value::as_str) {
                    let (sealed, fact) = link_and_seal_session(
                        link_config,
                        tool_key,
                        source_id,
                        generation,
                        harness,
                        id,
                        true,
                        false,
                    );
                    claude_sessions.insert(sealed);
                    record_session_fact(&mut session_facts_by_key, fact);
                } else if value.pointer("/message/usage").is_some() {
                    let (_, fact) = link_and_seal_session(
                        link_config,
                        tool_key,
                        source_id,
                        generation,
                        harness,
                        "claude-session",
                        false,
                        false,
                    );
                    record_session_fact(&mut session_facts_by_key, fact);
                }
            }
            if let Some(session) = &file_session {
                if session.from_header
                    && line_no > 1
                    && conflicting_session(harness, text, &session.raw)
                {
                    header_conflict = true;
                    git_prefix_header_conflict = true;
                    if is_new {
                        warnings.push(WarningNote {
                            path: path.display().to_string(),
                            line: Some(line_no),
                            reason: "conflicting session header".into(),
                        });
                    }
                }
            }
            if unknown_record_type(harness, &value).is_none() {
                observe_record_git_evidence(
                    harness,
                    &value,
                    file_session.as_ref(),
                    git_prefix_header_conflict,
                    &mut git_scanner,
                );
            }
            if !is_new {
                if let Some(scan) = tool_scan.as_mut() {
                    if unknown_record_type(harness, &value).is_none() {
                        reader_complete &= scan.observe(line_no, text, &value)?;
                    }
                }
                continue;
            }
            if let Some(reason) = unknown_record_type(harness, &value) {
                coverage_defect = true;
                coverage.unknown_kind += 1;
                let repeat = !unknown_types.insert(reason.clone())
                    || store.has_warning(&path.display().to_string(), &reason)?;
                if !repeat {
                    warnings.push(WarningNote {
                        path: path.display().to_string(),
                        line: Some(line_no),
                        reason,
                    });
                }
                continue;
            }
            crate::security_facts::observe(
                &crate::security_facts::ObserveCtx {
                    harness,
                    source_id,
                    generation,
                    line_no,
                    tool_key,
                    file_session: file_session.as_ref().map(|session| session.raw.as_str()),
                    ts: timestamp_of(&value),
                },
                &value,
                &mut security_dedupe,
                &mut security_facts,
            );
            let mut projected_tool = false;
            if let Some(scan) = tool_scan.as_mut() {
                let before = scan.calls.len() + scan.results.len() + scan.skills.len();
                reader_complete &= scan.observe(line_no, text, &value)?;
                projected_tool = scan.calls.len() + scan.results.len() + scan.skills.len() > before;
            }
            // Safe message metadata only: role, direction, modality, source order.
            let projected_message = match crate::messages::observe(harness, &value) {
                Some(obs) => {
                    let session = file_session
                        .as_ref()
                        .map(|session| session.raw.as_str())
                        .or(obs.session.as_deref())
                        .map(|raw| seal_session(tool_key, harness, raw));
                    messages.push(MessageFact {
                        source_key: format!("{source_id}:{generation}:{line_no}:message"),
                        harness: harness.to_string(),
                        native_session: session,
                        ts: if harness == "grok" {
                            grok_timestamp(&value)
                        } else {
                            timestamp_of(&value)
                        },
                        seq: line_no,
                        role: obs.role,
                        direction: obs.direction,
                        modalities: obs.modalities,
                        grain: obs.grain,
                        generation,
                    });
                    true
                }
                None => false,
            };
            let mut projected_edge = false;
            let mut lineage_gap = false;
            match crate::lineage::observe(
                harness,
                &value,
                file_session.as_ref().map(|session| session.raw.as_str()),
                &mut open_agents,
            ) {
                crate::lineage::Hit::None => {}
                crate::lineage::Hit::Gap => lineage_gap = true,
                crate::lineage::Hit::Resume(edge) => {
                    let source_key = format!("{source_id}:lineage:{}", edge.body);
                    match store.session_edge_parent(&source_key)? {
                        Some(parent) => {
                            session_edges.push(session_edge_fact(
                                source_id, harness, generation, tool_key, &edge, &parent,
                            ));
                            projected_edge = true;
                            coverage.edges += 1;
                        }
                        None => lineage_gap = true,
                    }
                }
                crate::lineage::Hit::Edge(edge) => {
                    let parent = edge.parent_raw.clone();
                    session_edges.push(session_edge_fact(
                        source_id, harness, generation, tool_key, &edge, &parent,
                    ));
                    projected_edge = true;
                    coverage.edges += 1;
                }
            }
            match parse_value(harness, &value, &mut counters) {
                Ok((buckets, partial)) => {
                    if !partial.is_empty() {
                        reader_complete = false;
                        coverage_defect = true;
                    }
                    if projected_tool || projected_message || !buckets.is_empty() || projected_edge
                    {
                        coverage.projected += 1;
                    } else if lineage_gap {
                        coverage.lineage_not_explicit += 1;
                    } else if !partial.is_empty() {
                        coverage.unsupported_schema += 1;
                    } else {
                        coverage.not_projected += 1;
                    }
                    for reason in partial {
                        warnings.push(WarningNote {
                            path: path.display().to_string(),
                            line: Some(line_no),
                            reason,
                        });
                    }
                    let split = buckets.len() > 1;
                    for (index, mut bucket) in buckets.into_iter().enumerate() {
                        if let Some(session) = &file_session {
                            // The file's line-1 session wins over any per-line id.
                            bucket.native_session = session.raw.clone();
                        } else if harness == "claude" {
                            let is_minted =
                                value.get("sessionId").and_then(Value::as_str).is_some();
                            let (_, fact) = link_and_seal_session(
                                link_config,
                                tool_key,
                                source_id,
                                generation,
                                harness,
                                &bucket.native_session,
                                is_minted,
                                false,
                            );
                            record_session_fact(&mut session_facts_by_key, fact);
                        }
                        if let Some(id) = &bucket.message_id {
                            let sealed_session =
                                seal_session(tool_key, harness, &bucket.native_session);
                            let sealed_id = seal_message(tool_key, id);
                            let seen = format!("{harness}\n{sealed_session}\n{sealed_id}");
                            if !seen_messages.insert(seen)
                                || store.message_seen(
                                    harness,
                                    &sealed_session,
                                    &sealed_id,
                                    generation,
                                )?
                            {
                                continue;
                            }
                        }
                        let source_key = if split {
                            format!("{source_id}:{generation}:{line_no}:{index}")
                        } else {
                            format!("{source_id}:{generation}:{line_no}")
                        };
                        let model = if bucket.keep_model {
                            bucket.model.clone()
                        } else {
                            bucket
                                .model
                                .clone()
                                .or_else(|| usage_attribution.model.clone())
                        };
                        usage_models.push((
                            source_key.clone(),
                            model,
                            usage_attribution.effort.clone(),
                        ));
                        usages.push(UsageFact {
                            source_key,
                            harness: harness.to_string(),
                            native_session: seal_session(tool_key, harness, &bucket.native_session),
                            message_id: bucket
                                .message_id
                                .as_deref()
                                .map(|id| seal_message(tool_key, id)),
                            ts: bucket.ts,
                            seq: line_no,
                            input_uncached: bucket.input_uncached,
                            output: bucket.output,
                            cache_read: bucket.cache_read,
                            cache_write: bucket.cache_write,
                            reasoning: bucket.reasoning,
                            currency_total: bucket.currency_total,
                            generation,
                            predecessor_source_key: None,
                            predecessor_reason: bucket.predecessor_reason.clone(),
                            prior_input_tokens: bucket.prior_input_tokens,
                            prior_cached_input_tokens: bucket.prior_cached_input_tokens,
                            prior_cache_write_input_tokens: bucket.prior_cache_write_input_tokens,
                            prior_output_tokens: bucket.prior_output_tokens,
                            prior_reasoning_output_tokens: bucket.prior_reasoning_output_tokens,
                        });
                        if harness == "codex" && reset_generation && first_codex_in_this_call {
                            if let Some(current) = usages.last_mut() {
                                current.predecessor_reason = Some("reset".into());
                                current.predecessor_source_key = None;
                                current.prior_input_tokens = None;
                                current.prior_cached_input_tokens = None;
                                current.prior_cache_write_input_tokens = None;
                                current.prior_output_tokens = None;
                                current.prior_reasoning_output_tokens = None;
                            }
                        } else if bucket.predecessor_reason.as_deref() == Some("prior") {
                            let key = usages
                                .iter()
                                .rev()
                                .nth(1)
                                .map(|prior| prior.source_key.clone())
                                .or(store.latest_usage_key(source_id, generation).ok().flatten());
                            if let Some(current) = usages.last_mut() {
                                current.predecessor_source_key = key;
                            }
                        }
                        if harness == "codex" {
                            first_codex_in_this_call = false;
                        }
                    }
                }
                Err(reason) => {
                    reader_complete = false;
                    coverage_defect = true;
                    if projected_tool {
                        coverage.projected += 1;
                    } else {
                        coverage.malformed += 1;
                    }
                    warnings.push(WarningNote {
                        path: path.display().to_string(),
                        line: Some(line_no),
                        reason,
                    });
                }
            }
        }
        let is_final_batch = !(batch_capped && consumed != batch_start);
        let mut retired_fallback_keys = Vec::new();
        // Every batch's transaction persists all facts derived from the lines
        // covered by its committed watermark, including session_facts observed
        // in that batch, the sticky header_conflict latch, and source_session.
        // The final batch recomputes the final link decision for the pass.
        // Intermediate states are safe because each committed state reflects
        // the exact lines covered by its watermark: a later header conflict can
        // only flip linked -> unlinked (never unlinked -> linked), and the D3
        // session_facts upsert enforces that sticky transition.
        let session_facts: Vec<dendro_core::SessionFact> = if harness == "claude" {
            // A file with several session identities has no unique source linkage.
            source_session = if claude_sessions.len() == 1 {
                claude_sessions.iter().next().cloned()
            } else {
                None
            };
            let (_, fallback_fact) = link_and_seal_session(
                link_config,
                tool_key,
                source_id,
                generation,
                harness,
                "claude-session",
                false,
                false,
            );
            if session_facts_by_key.is_empty() {
                vec![fallback_fact]
            } else {
                if !claude_sessions.is_empty()
                    && !session_facts_by_key.contains_key(&fallback_fact.source_key)
                {
                    retired_fallback_keys.push(fallback_fact.source_key);
                }
                session_facts_by_key.values().cloned().collect()
            }
        } else if let Some(session) = &file_session {
            let is_minted = session.from_header && !header_conflict;
            let (sealed, fact) = link_and_seal_session(
                link_config,
                tool_key,
                source_id,
                generation,
                harness,
                &session.raw,
                is_minted,
                header_conflict,
            );
            source_session = Some(sealed);
            record_session_fact(&mut session_facts_by_key, fact);
            if session.from_header {
                let (_, fallback_fact) = link_and_seal_session(
                    link_config,
                    tool_key,
                    source_id,
                    generation,
                    harness,
                    &format!("{harness}-file:{source_id}"),
                    false,
                    false,
                );
                retired_fallback_keys.push(fallback_fact.source_key);
            }
            session_facts_by_key.values().cloned().collect()
        } else {
            session_facts_by_key.values().cloned().collect()
        };
        coverage_defect |= coverage.unknown_kind
            + coverage.quarantined_oversize
            + coverage.quarantined_depth
            + coverage.malformed
            + coverage.unsupported_schema
            != 0;
        coverage.partial |= !reader_complete || coverage_defect;
        reader_complete &= !coverage_defect;
        // A batch that stopped early is not a finished reader: a crash before the
        // pass drains the file must not report the unread tail as read.
        let batch_complete = reader_complete && !batch_capped;
        let prefix_sha = hex::encode(hasher.clone().finalize());
        if let Some(entry) = cutoff {
            let at_cutoff = consumed as u64 == entry.byte_length;
            if consumed as u64 > entry.byte_length
                || ((at_cutoff || !batch_capped)
                    && (consumed as u64 != entry.byte_length || prefix_sha != entry.prefix_sha256))
            {
                return Err(mismatch(
                    "file prefix changed while reading or incomplete cutoff",
                ));
            }
        }
        offset = consumed;
        let mut settled = Vec::new();
        let mut skills = Vec::new();
        if let Some(scan) = tool_scan.as_mut() {
            let pass = scan.flush(line_no);
            tools = pass.new_calls;
            settled = pass.settled;
            tool_categories.extend(pass.categories);
            skills = pass.skills;
        }
        let held_after = FileMetadata::from_file(reader.get_ref().get_ref());
        let named_after = observe_path(path);
        let metadata = stable_ingest_metadata(
            held_before,
            named_before.metadata,
            held_after,
            named_after.metadata,
        );
        let baseline = dendro_core::FileBaselineAttempt {
            attempted_at: named_after
                .checked_at
                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
            metadata,
        };
        let display_path = path.display().to_string();
        // One row per defective generation, however many runs or batches see it.
        if coverage_defect && !store.has_warning(&display_path, &partial_reason)? {
            warnings.push(WarningNote {
                path: display_path.clone(),
                line: None,
                reason: partial_reason.clone(),
            });
        }
        // Only partial coverage is a warning; a complete read is not a defect. An
        // idle re-run that reads no new bytes adds no row for the same defect.
        if is_final_batch && coverage.partial && consumed != initial_offset {
            warnings.push(WarningNote {
                path: display_path.clone(),
                line: None,
                reason: coverage.summary(),
            });
        }
        let reader_state = dendro_core::ReaderState {
            complete: batch_complete,
            native_session: source_session.clone(),
        };
        let (git_evidence, git_coverage) = git_scanner.materialize(
            source_id,
            generation,
            harness,
            header_conflict,
            tool_key,
            fact_export_config,
            |raw_s| {
                tool_key
                    .filter(|key| !key.is_empty())
                    .map(|key| dendro_core::git_evidence::seal_git_session(key, harness, raw_s))
                    .unwrap_or_default()
            },
        );
        let ingest_batch = dendro_core::IngestBatch {
            source_id,
            harness,
            display_path: &display_path,
            generation,
            byte_offset: offset,
            prefix_sha256: &prefix_sha,
            counters: (harness == "codex").then_some(&counters),
            usages: &usages,
            usage_models: &usage_models,
            tools: &tools,
            tool_categories: &tool_categories,
            settled: &settled,
            messages: &messages,
            skills: &skills,
            session_edges: &session_edges,
            security_facts: &security_facts,
            session_facts: &session_facts,
            retired_fallback_keys: &retired_fallback_keys,
            git_evidence: &git_evidence,
            git_coverage: git_coverage.has_activity().then_some(&git_coverage),
            warnings: &warnings,
            reader: Some(&reader_state),
            baseline: Some(&baseline),
        };
        commit_ingest_batch_checked(store, &ingest_batch)?;
        usage_records += usages.len() as u64;
        usages.clear();
        tools.clear();
        messages.clear();
        session_edges.clear();
        security_facts.clear();
        warnings.clear();
        tool_categories.clear();
        usage_models.clear();
        if is_final_batch {
            break;
        }
        // The next batch is judged against what this one left on the file.
        held_before = FileMetadata::from_file(reader.get_ref().get_ref());
        named_before = observe_path(path);
    }
    Ok(FileStats {
        coverage,
        records_read,
        usage_records,
        tool_scan: tool_scan.map(|scan| scan.counts).unwrap_or_default(),
    })
}

/// Both held and no-follow named metadata must agree across the complete read.
/// Comparison intentionally excludes consumed offsets: a partial tail is file data.
fn stable_ingest_metadata(
    held_before: Option<FileMetadata>,
    named_before: Option<FileMetadata>,
    held_after: Option<FileMetadata>,
    named_after: Option<FileMetadata>,
) -> Option<FileMetadata> {
    let before = held_before?;
    (named_before.as_ref() == Some(&before)
        && held_after.as_ref() == Some(&before)
        && named_after.as_ref() == Some(&before))
    .then_some(before)
}

/// A session file's native session: the line-1 header id, or a per-file
/// fallback that never links by guess.
struct FileSession {
    raw: String,
    from_header: bool,
}

/// Longest line 1 read for the header; a longer first line is malformed.
const HEADER_LIMIT: u64 = 1 << 20;

/// Reads only line 1, buffered and bounded, independent of the watermark.
fn file_session(harness: &str, file: &mut impl Read, source_id: &str) -> Result<FileSession> {
    let mut line = Vec::new();
    BufReader::new(file.take(HEADER_LIMIT)).read_until(b'\n', &mut line)?;
    // Header identity is evidence only after its line is complete, just like
    // usage/tool records. Otherwise a zero-byte manifest could not replay it.
    let id = line
        .strip_suffix(b"\n")
        .and_then(|line| serde_json::from_slice::<Value>(line).ok())
        .and_then(|value| header_id(harness, &value));
    Ok(match id {
        Some(raw) => FileSession {
            raw,
            from_header: true,
        },
        None => FileSession {
            raw: format!("{harness}-file:{source_id}"),
            from_header: false,
        },
    })
}

fn record_session_fact(
    map: &mut std::collections::BTreeMap<String, dendro_core::SessionFact>,
    fact: dendro_core::SessionFact,
) {
    match map.get(&fact.source_key) {
        Some(existing) if existing.header_conflict => {}
        _ => {
            map.insert(fact.source_key.clone(), fact);
        }
    }
}

/// The native id a header line declares: Pi `{"type":"session","id"}`, Codex
/// `{"type":"session_meta","payload":{"id"}}`.
fn header_id(harness: &str, value: &Value) -> Option<String> {
    let kind = value.get("type").and_then(|v| v.as_str());
    let id = match (harness, kind) {
        ("pi", Some("session")) => value.get("id"),
        ("codex", Some("session_meta")) => value.pointer("/payload/id"),
        ("grok", _) => value.pointer("/params/sessionId"),
        _ => None,
    };
    id.and_then(|v| v.as_str())
        .filter(|id| !id.trim().is_empty())
        .map(str::to_string)
}

/// A later line that names a different session: a repeated header, or a
/// Codex line whose payload.session_id differs. Same-id repeats are fine.
fn conflicting_session(harness: &str, text: &str, first: &str) -> bool {
    if !text.contains("session") {
        return false;
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    let named = header_id(harness, &value).or_else(|| {
        (harness == "codex")
            .then(|| {
                value
                    .pointer("/payload/session_id")
                    .and_then(|v| v.as_str())
            })
            .flatten()
            .map(str::to_string)
    });
    named.is_some_and(|id| id != first)
}

fn session_edge_fact(
    source_id: &str,
    harness: &str,
    generation: i64,
    tool_key: Option<&[u8]>,
    edge: &crate::lineage::ObservedEdge,
    parent_raw: &str,
) -> dendro_core::SessionEdgeFact {
    dendro_core::SessionEdgeFact {
        // `body` holds raw child/attempt ids; seal it like the session columns.
        source_key: format!(
            "{source_id}:lineage:{}",
            seal_session(tool_key, harness, &edge.body)
        ),
        source_id: source_id.to_string(),
        harness: harness.to_string(),
        parent_session: seal_session(tool_key, harness, parent_raw),
        child_session: seal_session(tool_key, harness, &edge.child_raw),
        relation: edge.relation.to_string(),
        status: edge.status.to_string(),
        observed_at: edge.observed_at,
        evidence_kind: edge.evidence_kind.to_string(),
        generation,
    }
}

/// Computes `agent.session.link_id` (`link-id-v1`) from the RAW `native_session` BEFORE
/// calling `seal_session`. Synthetic, fallback, or header-less sessions (`!is_harness_minted`)
/// resolve to `"unlinked"`. Native harness-log parsers assign `origin = "harness"`.
#[allow(clippy::too_many_arguments)]
fn link_and_seal_session(
    link_config: &dendro_core::SessionLinkConfig,
    tool_key: Option<&[u8]>,
    source_id: &str,
    generation: i64,
    harness: &str,
    raw_session: &str,
    is_harness_minted: bool,
    header_conflict: bool,
) -> (String, dendro_core::SessionFact) {
    let candidate_raw = (is_harness_minted && !header_conflict).then_some(raw_session);
    let (link_id, unlinked_reason) =
        link_config.resolve_session_link(Some(harness), candidate_raw, Some("harness"));

    let sealed = seal_session(tool_key, harness, raw_session);
    let fact_sealed = match tool_key {
        Some(_) => sealed.clone(),
        None => dendro_core::seal_identifier(
            b"dendro-unkeyed-session-fact",
            &format!("session:{harness}"),
            raw_session,
        ),
    };
    let fact = dendro_core::SessionFact {
        source_key: format!("{source_id}:{harness}:{fact_sealed}"),
        source_id: source_id.to_string(),
        harness: harness.to_string(),
        native_session: fact_sealed,
        link_id,
        unlinked_reason: unlinked_reason.map(|r| r.as_str().to_string()),
        header_conflict,
        generation,
    };
    (sealed, fact)
}

fn seal_session(key: Option<&[u8]>, harness: &str, raw: &str) -> String {
    match key {
        Some(key) => dendro_core::seal_identifier(key, &format!("session:{harness}"), raw),
        None => raw.to_string(),
    }
}

fn seal_message(key: Option<&[u8]>, raw: &str) -> String {
    match key {
        Some(key) => dendro_core::seal_identifier(key, "message", raw),
        None => raw.to_string(),
    }
}

fn seal_skill(key: Option<&[u8]>, raw: &str) -> String {
    match key {
        Some(key) => dendro_core::seal_identifier(key, "skill", raw),
        None => dendro_core::seal_identifier(b"", "skill", raw),
    }
}

/// Extract git evidence from a single decoded session record across Claude, Codex, Pi, and Grok
/// strictly from record content (no repository access, no process spawning).
fn observe_record_git_evidence(
    harness: &str,
    value: &Value,
    file_session: Option<&FileSession>,
    header_conflict: bool,
    scanner: &mut dendro_core::GitEvidenceScanner,
) {
    match harness {
        "claude" => observe_claude_git_evidence(value, scanner),
        "codex" => observe_codex_git_evidence(value, file_session, header_conflict, scanner),
        "pi" => observe_pi_git_evidence(value, file_session, header_conflict, scanner),
        "grok" => observe_grok_git_evidence(value, file_session, header_conflict, scanner),
        _ => {}
    }
}

fn extract_json_command_input_inner(
    val: &Value,
    allow_json_string_decode: bool,
) -> Option<dendro_core::GitCommandInput> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return None;
        }
        if allow_json_string_decode && (trimmed.starts_with('{') || trimmed.starts_with('[')) {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                if let Some(cmd) = extract_json_command_input_inner(&parsed, false) {
                    return Some(cmd);
                }
            }
        }
        return Some(dendro_core::GitCommandInput::CommandString(s.to_string()));
    }
    if let Some(arr) = val.as_array() {
        let mut argv = Vec::with_capacity(arr.len());
        for item in arr {
            let s = item.as_str()?;
            argv.push(s.to_string());
        }
        return (!argv.is_empty()).then_some(dendro_core::GitCommandInput::Argv(argv));
    }
    if let Some(obj) = val.as_object() {
        for key in ["command", "cmd", "raw_command"] {
            if let Some(v) = obj.get(key) {
                if let Some(cmd) = extract_json_command_input_inner(v, false) {
                    return Some(cmd);
                }
            }
        }
    }
    None
}

fn extract_json_command_input(val: &Value) -> Option<dendro_core::GitCommandInput> {
    extract_json_command_input_inner(val, true)
}

fn extract_json_output_text(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => Some(s.clone()),
        Value::Array(arr) => {
            let mut out = String::new();
            for item in arr.iter().take(64) {
                if let Some(s) = item.as_str() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(s);
                } else if let Some(t) = item
                    .get("text")
                    .or_else(|| item.get("output"))
                    .or_else(|| item.get("stdout"))
                    .or_else(|| item.get("content"))
                    .and_then(Value::as_str)
                {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                }
            }
            (!out.is_empty()).then_some(out)
        }
        Value::Object(obj) => {
            for key in ["stdout", "output", "aggregated_output", "text", "content"] {
                if let Some(v) = obj.get(key) {
                    if let Some(s) = extract_json_output_text(v) {
                        return Some(s);
                    }
                }
            }
            None
        }
        _ => None,
    }
}

/// S1: ONLY the record's own `cwd` field is used (no `cd` handling, no tool-input `cwd` override,
/// no session fallback).
fn extract_record_cwd(value: &Value) -> Option<&str> {
    value
        .get("cwd")
        .or_else(|| value.pointer("/payload/cwd"))
        .or_else(|| value.pointer("/params/cwd"))
        .or_else(|| value.pointer("/params/update/cwd"))
        .or_else(|| value.pointer("/message/cwd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[derive(Default)]
struct ClaudeGitResult<'a> {
    id: &'a str,
    text: Option<String>,
    failed: bool,
    conflicted: bool,
}

impl ClaudeGitResult<'_> {
    fn add(&mut self, text: Option<String>, failed: bool) {
        self.failed |= failed;
        if let Some(text) = text {
            if let Some(previous) = &self.text {
                self.conflicted |= previous != &text;
            } else {
                self.text = Some(text);
            }
        }
    }
}

fn claude_git_result<'a, 'b>(
    outcomes: &'b mut Vec<ClaudeGitResult<'a>>,
    slots: &mut std::collections::HashMap<&'a str, usize>,
    id: &'a str,
) -> &'b mut ClaudeGitResult<'a> {
    let slot = slots.entry(id).or_insert_with(|| {
        outcomes.push(ClaudeGitResult {
            id,
            ..Default::default()
        });
        outcomes.len() - 1
    });
    &mut outcomes[*slot]
}

fn claude_git_result_failed(value: &Value) -> bool {
    ["is_error", "interrupted"]
        .into_iter()
        .any(|field| value.get(field).and_then(Value::as_bool) == Some(true))
}

fn observe_claude_git_evidence(value: &Value, scanner: &mut dendro_core::GitEvidenceScanner) {
    let raw_session = value
        .get("sessionId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ts = timestamp_of(value);
    let record_cwd = extract_record_cwd(value);
    let mut outcomes = Vec::new();
    let mut slots = std::collections::HashMap::new();
    let mut call_ids = HashSet::new();
    let mut result_ids = HashSet::new();
    let mut unidentified_result = false;

    if let Some(content) = value.pointer("/message/content").and_then(Value::as_array) {
        for block in content {
            match block.get("type").and_then(Value::as_str) {
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    if let Some(duplicate) = id.filter(|id| !call_ids.insert(*id)) {
                        claude_git_result(&mut outcomes, &mut slots, duplicate).conflicted = true;
                        scanner.observe_tool_call_input_with_context(
                            Some(duplicate),
                            None,
                            None,
                            None,
                        );
                        continue;
                    }
                    let name = block.get("name").and_then(Value::as_str);
                    let input_val = block.get("input").or_else(|| block.get("arguments"));
                    let command = input_val.and_then(extract_json_command_input);
                    scanner.observe_tool_call_input_with_context(
                        id,
                        name,
                        command.as_ref(),
                        record_cwd,
                    );
                    let text = block
                        .get("output")
                        .or_else(|| block.get("stdout"))
                        .and_then(extract_json_output_text);
                    let failed = claude_git_result_failed(block);
                    if let Some(id) = id.filter(|_| text.is_some() || failed) {
                        claude_git_result(&mut outcomes, &mut slots, id).add(text, failed);
                    } else if id.is_none() && (text.is_some() || failed) {
                        unidentified_result = true;
                    }
                }
                Some("tool_result") => {
                    if let Some(id) = block
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        result_ids.insert(id);
                        claude_git_result(&mut outcomes, &mut slots, id).add(
                            block.get("content").and_then(extract_json_output_text),
                            claude_git_result_failed(block),
                        );
                    } else {
                        unidentified_result = true;
                    }
                }
                _ => {}
            }
        }
    }

    if let Some(result) = value.get("toolUseResult") {
        let explicit_id = result
            .get("tool_use_id")
            .or_else(|| result.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        // An id-less result can corroborate an otherwise unambiguous call.
        let sole_id = if !unidentified_result && outcomes.len() == 1 {
            let id = outcomes[0].id;
            (result_ids.contains(id) || call_ids.len() == 1).then_some(id)
        } else {
            None
        };
        let id = explicit_id.or(sole_id);
        if let Some(id) = id {
            claude_git_result(&mut outcomes, &mut slots, id).add(
                extract_json_output_text(result),
                claude_git_result_failed(result),
            );
        }
    }

    let mut cat_file_outputs = Vec::new();
    let observe = |scanner: &mut dendro_core::GitEvidenceScanner, result: ClaudeGitResult<'_>| {
        if result.failed || result.conflicted {
            return;
        }
        if let Some(text) = result.text {
            scanner.observe_tool_output_input_with_cwd(
                Some(result.id),
                None,
                raw_session,
                false,
                ts,
                None,
                record_cwd,
                &text,
            );
        }
    };
    for result in outcomes {
        if scanner.is_pending_cat_file(Some(result.id), None) {
            cat_file_outputs.push(result);
        } else {
            observe(scanner, result);
        }
    }
    for result in cat_file_outputs {
        observe(scanner, result);
    }
}

fn resolve_file_or_record_session<'a>(
    harness: &str,
    value: &'a Value,
    file_session: Option<&'a FileSession>,
    header_conflict: bool,
) -> Option<&'a str> {
    if header_conflict {
        return None;
    }
    if let Some(fs) = file_session {
        if fs.from_header {
            return Some(fs.raw.as_str());
        }
    }
    match harness {
        "codex" => value
            .pointer("/payload/session_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        "grok" => value
            .pointer("/params/sessionId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn observe_codex_git_evidence(
    value: &Value,
    file_session: Option<&FileSession>,
    header_conflict: bool,
    scanner: &mut dendro_core::GitEvidenceScanner,
) {
    let raw_session = resolve_file_or_record_session("codex", value, file_session, header_conflict);
    let ts = timestamp_of(value);
    let record_cwd = extract_record_cwd(value);

    let envelope = value.get("type").and_then(Value::as_str);
    let kind = value.pointer("/payload/type").and_then(Value::as_str);
    match (envelope, kind) {
        (Some("event_msg"), Some("item_completed")) => {
            if let Some(item) = value.pointer("/payload/item") {
                let id = item
                    .get("id")
                    .or_else(|| item.get("call_id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let item_type = item.get("type").and_then(Value::as_str);
                if item_type == Some("CommandExecution") {
                    let cmd = item.get("command").and_then(extract_json_command_input);
                    let failed = item
                        .get("exit_code")
                        .and_then(Value::as_i64)
                        .map(|code| code != 0)
                        .or_else(|| {
                            item.get("exit_code")
                                .and_then(Value::as_u64)
                                .map(|code| code != 0)
                        });
                    if let Some(out_text) = extract_json_output_text(item) {
                        scanner.observe_tool_output_input_with_cwd(
                            id,
                            cmd.as_ref(),
                            raw_session,
                            header_conflict,
                            ts,
                            failed,
                            record_cwd,
                            &out_text,
                        );
                    }
                } else {
                    scanner.observe_tool_call_input_with_context(id, item_type, None, record_cwd);
                }
            }
        }
        (
            Some("response_item"),
            Some("custom_tool_call" | "function_call" | "tool_call" | "local_shell_call"),
        ) => {
            if let Some(payload) = value.pointer("/payload") {
                let id = payload
                    .get("call_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let name = payload.get("name").and_then(Value::as_str).or(
                    if kind == Some("local_shell_call") {
                        Some("local_shell_call")
                    } else {
                        None
                    },
                );
                let args_val = payload
                    .get("arguments")
                    .or_else(|| payload.get("input"))
                    .or_else(|| payload.get("action"));
                let cmd = args_val
                    .and_then(extract_json_command_input)
                    .or_else(|| payload.get("command").and_then(extract_json_command_input));
                scanner.observe_tool_call_input_with_context(id, name, cmd.as_ref(), record_cwd);
            }
        }
        (
            Some("response_item"),
            Some(
                "custom_tool_call_output"
                | "function_call_output"
                | "tool_call_output"
                | "local_shell_call_output",
            ),
        ) => {
            if let Some(payload) = value.pointer("/payload") {
                let id = payload
                    .get("call_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let failed = codex_output_outcome(payload);
                if let Some(out_text) = payload
                    .get("output")
                    .and_then(extract_json_output_text)
                    .or_else(|| extract_json_output_text(payload))
                {
                    scanner.observe_tool_output_input_with_cwd(
                        id,
                        None,
                        raw_session,
                        header_conflict,
                        ts,
                        failed,
                        record_cwd,
                        &out_text,
                    );
                }
            }
        }
        _ => {}
    }
}

fn observe_pi_git_evidence(
    value: &Value,
    file_session: Option<&FileSession>,
    header_conflict: bool,
    scanner: &mut dendro_core::GitEvidenceScanner,
) {
    let raw_session = resolve_file_or_record_session("pi", value, file_session, header_conflict);
    let ts = timestamp_of(value);
    let record_cwd = extract_record_cwd(value);

    if value.pointer("/message/role").and_then(Value::as_str) == Some("toolResult") {
        let id = value
            .pointer("/message/toolCallId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let is_err = value.pointer("/message/isError").and_then(Value::as_bool);
        let out_text = value
            .pointer("/message/content")
            .and_then(extract_json_output_text)
            .or_else(|| {
                value
                    .pointer("/message/details")
                    .and_then(extract_json_output_text)
            })
            .or_else(|| {
                value
                    .pointer("/message/output")
                    .and_then(extract_json_output_text)
            });
        if let Some(text) = out_text {
            scanner.observe_tool_output_input_with_cwd(
                id,
                None,
                raw_session,
                header_conflict,
                ts,
                is_err,
                record_cwd,
                &text,
            );
        }
        return;
    }

    if let Some(content) = value.pointer("/message/content").and_then(Value::as_array) {
        for block in content {
            if block.get("type").and_then(Value::as_str) == Some("toolCall") {
                let id = block
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let name = block.get("name").and_then(Value::as_str);
                let args_val = block.get("arguments").or_else(|| block.get("input"));
                let cmd = args_val.and_then(extract_json_command_input);
                scanner.observe_tool_call_input_with_context(id, name, cmd.as_ref(), record_cwd);
            }
        }
    }
}

fn observe_grok_git_evidence(
    value: &Value,
    file_session: Option<&FileSession>,
    header_conflict: bool,
    scanner: &mut dendro_core::GitEvidenceScanner,
) {
    let raw_session = resolve_file_or_record_session("grok", value, file_session, header_conflict);
    let ts = grok_timestamp(value);
    let record_cwd = extract_record_cwd(value);

    let Some(update) = value.pointer("/params/update") else {
        return;
    };
    match grok_session_update(value) {
        Some("tool_call") => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let name = update
                .get("toolName")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("title"))
                .and_then(Value::as_str);
            let input_val = update.get("rawInput").or_else(|| update.get("input"));
            let cmd = input_val.and_then(extract_json_command_input);
            scanner.observe_tool_call_input_with_context(id, name, cmd.as_ref(), record_cwd);
            if let Some(out_text) = update
                .get("rawOutput")
                .or_else(|| update.get("output"))
                .and_then(extract_json_output_text)
            {
                let failed = match update.get("status").and_then(Value::as_str) {
                    Some("failed") => Some(true),
                    Some("completed") => Some(false),
                    _ => None,
                };
                scanner.observe_tool_output_input_with_cwd(
                    id,
                    cmd.as_ref(),
                    raw_session,
                    header_conflict,
                    ts,
                    failed,
                    record_cwd,
                    &out_text,
                );
            }
        }
        Some("tool_call_update") => {
            let id = update
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let failed = match update.get("status").and_then(Value::as_str) {
                Some("failed") => Some(true),
                Some("completed") => Some(false),
                _ => None,
            };
            if let Some(out_text) = update
                .get("rawOutput")
                .or_else(|| update.get("output"))
                .or_else(|| update.get("content"))
                .and_then(extract_json_output_text)
            {
                scanner.observe_tool_output_input_with_cwd(
                    id,
                    None,
                    raw_session,
                    header_conflict,
                    ts,
                    failed,
                    record_cwd,
                    &out_text,
                );
            }
        }
        _ => {}
    }
}

pub(crate) fn extract_skills_from_text(text: &str) -> Vec<String> {
    let needle = "skills/";
    let mut search_from = 0;
    let mut skills = Vec::new();
    while let Some(pos) = text[search_from..].find(needle) {
        let actual_pos = search_from + pos;
        let is_valid_prefix = actual_pos == 0
            || text.as_bytes()[actual_pos - 1] == b'/'
            || text.as_bytes()[actual_pos - 1] == b'\\'
            || text.as_bytes()[actual_pos - 1] == b'"'
            || text.as_bytes()[actual_pos - 1] == b'\''
            || text.as_bytes()[actual_pos - 1].is_ascii_whitespace();
        let rest = &text[actual_pos + needle.len()..];
        if is_valid_prefix {
            if let Some((name, after)) = rest.split_once('/') {
                let matches_skill_md = after == "SKILL.md"
                    || after.starts_with("SKILL.md/")
                    || after.starts_with("SKILL.md\\")
                    || after.starts_with("SKILL.md\"")
                    || after.starts_with("SKILL.md'")
                    || after.starts_with("SKILL.md ")
                    || after.starts_with("SKILL.md\t")
                    || after.starts_with("SKILL.md\n")
                    || after.starts_with("SKILL.md\r")
                    || after.starts_with("SKILL.md;")
                    || after.starts_with("SKILL.md&")
                    || after.starts_with("SKILL.md|");
                let is_clean_name = !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.');
                if matches_skill_md && is_clean_name && !skills.contains(&name.to_string()) {
                    skills.push(name.to_string());
                }
            }
        }
        search_from = actual_pos + needle.len();
    }
    skills
}

fn collect_skills_from_value(val: &Value, out: &mut Vec<String>) {
    match val {
        Value::String(s) => {
            if let Ok(decoded) = serde_json::from_str::<Value>(s) {
                if !matches!(decoded, Value::String(_)) {
                    collect_skills_from_value(&decoded, out);
                    return;
                }
            }
            for skill in extract_skills_from_text(s) {
                if !out.contains(&skill) {
                    out.push(skill);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_skills_from_value(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_skills_from_value(v, out);
            }
        }
        _ => {}
    }
}

fn extract_skills_from_codex_call(call: &Value) -> Vec<String> {
    let mut skills = Vec::new();
    let name = call.get("name").and_then(Value::as_str).unwrap_or_default();
    let arg_val = call.get("arguments").or_else(|| call.get("input"));
    let parsed_args: Option<Value> = match arg_val {
        Some(Value::Object(_)) => arg_val.cloned(),
        Some(Value::String(s)) => serde_json::from_str(s).ok(),
        _ => None,
    };
    if matches!(name, "Skill" | "use_skill") {
        if let Some(s) = parsed_args
            .as_ref()
            .and_then(|inp| {
                inp.get("skill")
                    .or_else(|| inp.get("name"))
                    .or_else(|| inp.get("skill_name"))
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            skills.push(s.to_string());
        }
    }
    if let Some(args) = arg_val {
        collect_skills_from_value(args, &mut skills);
    }
    if let Some(cmd) = call
        .pointer("/action/command")
        .or_else(|| call.get("command"))
    {
        collect_skills_from_value(cmd, &mut skills);
    }
    skills
}

fn generation_was_reset(prior: Option<(i64, i64, String)>, generation: i64) -> bool {
    prior.map(|(g, _, _)| g != generation).unwrap_or(false)
}

fn hash_prefix(file: &mut File, len: u64) -> Result<String> {
    file.seek(SeekFrom::Start(0))?;
    let mut limited = file.take(len);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = limited.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Top-level record types each parser knows (AC2, F4). Derived from the sealed
/// corpus of the harness versions in use on 2026-10-11 (Claude 15, Codex 7,
/// Pi 6), not from a published schema. Any other type, or none, is unknown.
pub(crate) const CLAUDE_RECORD_TYPES: &[&str] = &[
    "agent-name",
    "assistant",
    "atis-latch",
    "attachment",
    "cost-state",
    "custom-title",
    "file-history-delta",
    "file-history-snapshot",
    "last-prompt",
    "mode",
    "permission-mode",
    "pr-link",
    "queue-operation",
    "system",
    "user",
];
pub(crate) const CODEX_RECORD_TYPES: &[&str] = &[
    "compacted",
    "event_msg",
    "response_item",
    "session_meta",
    "token_usage_record",
    "turn_context",
    "world_state",
];
pub(crate) const PI_RECORD_TYPES: &[&str] = &[
    "custom",
    "message",
    "model_change",
    "session",
    "session_info",
    "thinking_level_change",
];
/// Grok `params.update.sessionUpdate` values from the session format.
/// Every named kind is a record (`records_read`). Only `turn_completed`
/// becomes usage, and only `tool_call` / `tool_call_update` become tool
/// facts. Message, thought, hook, compaction, and background-task bodies
/// are counted and then dropped. `subagent_spawned` / `subagent_finished`
/// are lineage evidence. Explicit `parent_session_id` and `child_session_id`
/// become a `session_edges` spawn. `tokens_used` is not a usage fact.
pub(crate) const GROK_RECORD_TYPES: &[&str] = &[
    "agent_message_chunk",
    "agent_thought_chunk",
    "auto_compact_completed",
    "auto_compact_started",
    "background_tasks",
    "compaction_checkpoint",
    "hook_execution",
    "subagent_finished",
    "subagent_spawned",
    "tool_call",
    "tool_call_update",
    "turn_completed",
    "user_message_chunk",
];

pub(crate) const UNKNOWN_RECORD_TYPE: &str = "unknown-record-type";
#[cfg(test)]
pub(crate) const CODEX_TOOLS_NOT_READ: &str = "tool calls not read for codex";

/// The warning reason for a record of a type the parser does not know, or
/// None. The type is shown only when it is a plain identifier of at most 64
/// characters; storage still applies the AC10 redaction to it.
fn unknown_record_type(harness: &str, value: &Value) -> Option<String> {
    if harness == "grok" {
        return unknown_named_kind(grok_session_update(value), GROK_RECORD_TYPES);
    }
    let known = match harness {
        "claude" => CLAUDE_RECORD_TYPES,
        "codex" => CODEX_RECORD_TYPES,
        "pi" => PI_RECORD_TYPES,
        _ => return None,
    };
    let kind = value.get("type").and_then(|v| v.as_str());
    if kind.is_some_and(|kind| known.contains(&kind)) {
        return None;
    }
    let plain = kind.filter(|kind| {
        !kind.is_empty()
            && kind.len() <= 64
            && kind
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    });
    Some(match plain {
        Some(kind) => format!("{UNKNOWN_RECORD_TYPE}: {kind}"),
        None => UNKNOWN_RECORD_TYPE.to_string(),
    })
}

fn unknown_named_kind(kind: Option<&str>, known: &[&str]) -> Option<String> {
    if kind.is_some_and(|kind| known.contains(&kind)) {
        return None;
    }
    let plain = kind.filter(|kind| {
        !kind.is_empty()
            && kind.len() <= 64
            && kind
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    });
    Some(match plain {
        Some(kind) => format!("{UNKNOWN_RECORD_TYPE}: {kind}"),
        None => UNKNOWN_RECORD_TYPE.to_string(),
    })
}

/// `sessionUpdate` when the envelope method is one this reader accepts.
fn grok_session_update(value: &Value) -> Option<&str> {
    let method = value.get("method").and_then(Value::as_str)?;
    if method != "session/update" && method != "_x.ai/session/update" {
        return None;
    }
    value
        .pointer("/params/update/sessionUpdate")
        .and_then(Value::as_str)
}

fn parse_value(
    harness: &str,
    value: &Value,
    counters: &mut CodexCounters,
) -> Result<(Vec<Buckets>, Vec<String>), String> {
    match harness {
        "codex" => {
            parse_codex(value, counters).map(|bucket| (bucket.into_iter().collect(), Vec::new()))
        }
        "claude" => parse_claude(value).map(|bucket| (bucket.into_iter().collect(), Vec::new())),
        "pi" => parse_pi(value).map(|bucket| (bucket.into_iter().collect(), Vec::new())),
        "grok" => parse_grok(value),
        _ => Err("unknown-harness".into()),
    }
}

fn parse_codex(value: &Value, counters: &mut CodexCounters) -> Result<Option<Buckets>, String> {
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if kind == "token_usage_record" {
        return Ok(None);
    }
    if kind != "event_msg" {
        return Ok(None);
    }
    let payload = value.get("payload").ok_or("missing-payload")?;
    if payload.get("type").and_then(|v| v.as_str()) != Some("token_count") {
        return Ok(None);
    }
    let total = payload
        .pointer("/info/total_token_usage")
        .ok_or("missing-total-usage")?;
    let next = CodexCounters {
        input_tokens: json_i64(total, "input_tokens")?,
        cached_input_tokens: json_i64(total, "cached_input_tokens")?,
        cache_write_input_tokens: json_i64(total, "cache_write_input_tokens")?,
        output_tokens: json_i64(total, "output_tokens")?,
        reasoning_output_tokens: json_i64(total, "reasoning_output_tokens")?,
    };
    let reset = next.input_tokens < counters.input_tokens
        || next.cached_input_tokens < counters.cached_input_tokens
        || next.cache_write_input_tokens < counters.cache_write_input_tokens
        || next.output_tokens < counters.output_tokens
        || next.reasoning_output_tokens < counters.reasoning_output_tokens;
    let input_delta = if reset {
        next.input_tokens
    } else {
        next.input_tokens - counters.input_tokens
    };
    let cached_delta = if reset {
        next.cached_input_tokens
    } else {
        next.cached_input_tokens - counters.cached_input_tokens
    };
    let write_delta = if reset {
        next.cache_write_input_tokens
    } else {
        next.cache_write_input_tokens - counters.cache_write_input_tokens
    };
    let output_delta = if reset {
        next.output_tokens
    } else {
        next.output_tokens - counters.output_tokens
    };
    let reasoning_delta = if reset {
        next.reasoning_output_tokens
    } else {
        next.reasoning_output_tokens - counters.reasoning_output_tokens
    };
    let (predecessor_reason, priors) = if reset {
        ("reset".to_string(), None)
    } else if counters.input_tokens == 0
        && counters.cached_input_tokens == 0
        && counters.cache_write_input_tokens == 0
        && counters.output_tokens == 0
        && counters.reasoning_output_tokens == 0
    {
        ("baseline".to_string(), None)
    } else {
        (
            "prior".to_string(),
            Some((
                counters.input_tokens,
                counters.cached_input_tokens,
                counters.cache_write_input_tokens,
                counters.output_tokens,
                counters.reasoning_output_tokens,
            )),
        )
    };
    *counters = next;
    let input_uncached = input_delta - cached_delta - write_delta;
    if input_uncached < 0 {
        return Err("negative-exclusive-input".into());
    }
    Ok(Some(Buckets {
        input_uncached,
        output: output_delta,
        cache_read: cached_delta,
        cache_write: write_delta,
        reasoning: reasoning_delta,
        currency_total: None,
        message_id: None,
        native_session: value
            .pointer("/payload/session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("codex-session")
            .to_string(),
        ts: timestamp_of(value),
        predecessor_reason: Some(predecessor_reason),
        prior_input_tokens: priors.map(|p| p.0),
        prior_cached_input_tokens: priors.map(|p| p.1),
        prior_cache_write_input_tokens: priors.map(|p| p.2),
        prior_output_tokens: priors.map(|p| p.3),
        prior_reasoning_output_tokens: priors.map(|p| p.4),
        model: None,
        keep_model: false,
    }))
}

/// Usage stays on `sessionId`. In a sidechain file (`agent-<id>.jsonl`) that
/// id is the parent session, so the parent's per-session total includes the
/// sidechain usage. `agentId` is the child on the lineage edge only. Do not
/// re-key these rows onto `agentId`.
fn parse_claude(value: &Value) -> Result<Option<Buckets>, String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("assistant") {
        return Ok(None);
    }
    let usage = value.pointer("/message/usage").ok_or("missing-usage")?;
    Ok(Some(Buckets {
        input_uncached: json_i64(usage, "input_tokens")?,
        output: json_i64(usage, "output_tokens")?,
        cache_read: json_i64(usage, "cache_read_input_tokens")?,
        cache_write: json_i64(usage, "cache_creation_input_tokens")?,
        reasoning: 0,
        currency_total: None,
        message_id: value
            .pointer("/message/id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        native_session: value
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or("claude-session")
            .to_string(),
        ts: timestamp_of(value),
        predecessor_reason: None,
        prior_input_tokens: None,
        prior_cached_input_tokens: None,
        prior_cache_write_input_tokens: None,
        prior_output_tokens: None,
        prior_reasoning_output_tokens: None,
        model: None,
        keep_model: false,
    }))
}

fn parse_pi(value: &Value) -> Result<Option<Buckets>, String> {
    if value.get("type").and_then(|v| v.as_str()) != Some("message") {
        return Ok(None);
    }
    let message = value.get("message").ok_or("missing-message")?;
    if message.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return Ok(None);
    }
    let usage = message.get("usage").ok_or("missing-usage")?;
    let currency_total = usage.pointer("/cost/total").and_then(|v| v.as_f64());
    Ok(Some(Buckets {
        input_uncached: json_i64(usage, "input")?,
        output: json_i64(usage, "output")?,
        cache_read: json_i64(usage, "cacheRead")?,
        cache_write: json_i64(usage, "cacheWrite")?,
        reasoning: json_i64(usage, "reasoning").unwrap_or(0),
        currency_total,
        message_id: value.get("id").and_then(|v| v.as_str()).map(str::to_string),
        native_session: "pi-session".into(),
        ts: timestamp_of(value),
        predecessor_reason: None,
        prior_input_tokens: None,
        prior_cached_input_tokens: None,
        prior_cache_write_input_tokens: None,
        prior_output_tokens: None,
        prior_reasoning_output_tokens: None,
        model: None,
        keep_model: false,
    }))
}

/// xAI `costUsdTicks` scale: 1 USD = 10^10 ticks. Raw ticks are not a column;
/// [`grok_observed_usd`] stores observed USD in `currency_total`. Change this
/// constant if the provider scale changes.
pub const GROK_USD_TICKS_PER_USD: i64 = 10_000_000_000;

fn grok_observed_usd(usage: &Value) -> Result<Option<f64>, String> {
    match usage.get("costUsdTicks") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let ticks = value.as_i64().ok_or("non-integer-costUsdTicks")?;
            if ticks < 0 {
                return Err("negative-costUsdTicks".into());
            }
            // Ticks stay out of the row. USD = ticks / GROK_USD_TICKS_PER_USD.
            let usd = (ticks as f64) / (GROK_USD_TICKS_PER_USD as f64);
            if !usd.is_finite() {
                return Err("non-finite-costUsdTicks".into());
            }
            Ok(Some(usd))
        }
    }
}

/// One usage row per model inside `turn_completed`. The parent usage object is
/// not stored again: `modelUsage` repeats it, and writing both would double
/// count. A turn with no `modelUsage` object stores the parent once.
/// `subagent_finished.tokens_used` is a lineage statistic. FORMAT.md does not
/// define parent `turn_completed.usage` as including the child, and the child
/// session file carries its own `turn_completed` rows. Do not add `tokens_used`
/// here or fleet totals would count the child twice. Claude Task tool results
/// are not usage records either; only assistant `/message/usage` is stored.
/// A `turn_completed` with no usage object is normal and stores nothing.
/// One bad `modelUsage` entry warns and is skipped; sibling models are kept.
fn parse_grok(value: &Value) -> Result<(Vec<Buckets>, Vec<String>), String> {
    if grok_session_update(value) != Some("turn_completed") {
        return Ok((Vec::new(), Vec::new()));
    }
    let Some(update) = value.pointer("/params/update") else {
        return Ok((Vec::new(), Vec::new()));
    };
    let Some(usage) = update.get("usage").filter(|usage| usage.is_object()) else {
        return Ok((Vec::new(), Vec::new()));
    };
    let session = value
        .pointer("/params/sessionId")
        .and_then(Value::as_str)
        .unwrap_or("grok-session");
    let ts = grok_timestamp(value);
    let parent_cost = grok_observed_usd(usage);
    if let Some(models) = usage.get("modelUsage").and_then(Value::as_object) {
        if !models.is_empty() {
            let mut rows = Vec::new();
            let mut skipped = Vec::new();
            for (name, part) in models {
                if !part.is_object() {
                    skipped.push("invalid-model-usage".into());
                    continue;
                }
                let model = safe_attribution_token(name).then(|| name.clone());
                match grok_usage_row(part, session, ts, model) {
                    Ok((row, warning)) => {
                        if let Some(reason) = warning {
                            skipped.push(reason);
                        }
                        rows.push(row);
                    }
                    Err(reason) => skipped.push(reason),
                }
            }
            if let Err(reason) = &parent_cost {
                skipped.push(reason.clone());
            }
            // Per-model `costUsdTicks` wins. With exactly one model and no
            // model cost, the parent ticks belong to that model. With several
            // models and no per-model cost, the parent ticks stay on one
            // zero-token row and are not divided. A mix of priced and unpriced
            // models also refuses the split: the parent total is not stored again.
            let parent_usd = parent_cost.as_ref().ok().copied().flatten();
            let any_priced = rows.iter().any(|row| row.currency_total.is_some());
            if !any_priced {
                if rows.len() == 1 && skipped.is_empty() && rows[0].currency_total.is_none() {
                    if let Some(cost) = parent_usd {
                        rows[0].currency_total = Some(cost);
                    }
                } else if let Some(cost) = parent_usd {
                    if rows.len() > 1 || !skipped.is_empty() {
                        skipped.push("cost_not_attributable".into());
                        rows.push(grok_turn_cost(session, ts, cost));
                    }
                }
            } else if parent_usd.is_some()
                && rows.iter().any(|row| row.currency_total.is_none())
                && (rows.len() > 1 || !skipped.is_empty())
            {
                skipped.push("cost_not_attributable".into());
            }
            return Ok((rows, skipped));
        }
    }
    match grok_usage_row(usage, session, ts, None) {
        Ok((row, warning)) => Ok((vec![row], warning.into_iter().collect())),
        Err(reason) => Err(reason),
    }
}

/// Turn-level observed cost with no token columns, so model rows are not given
/// an invented share. `keep_model` stops summary attribution from pinning the
/// cost to one model name.
fn grok_turn_cost(session: &str, ts: Option<chrono::DateTime<chrono::Utc>>, usd: f64) -> Buckets {
    Buckets {
        input_uncached: 0,
        output: 0,
        cache_read: 0,
        cache_write: 0,
        reasoning: 0,
        currency_total: Some(usd),
        message_id: None,
        native_session: session.to_string(),
        ts,
        predecessor_reason: None,
        prior_input_tokens: None,
        prior_cached_input_tokens: None,
        prior_cache_write_input_tokens: None,
        prior_output_tokens: None,
        prior_reasoning_output_tokens: None,
        model: None,
        keep_model: true,
    }
}

/// `inputTokens` is the prompt total: sampled turns have
/// `totalTokens == inputTokens + outputTokens`, so cache is not an extra
/// addend. That matches Codex `input_tokens` (cache included) and not Claude
/// `input_tokens` (already exclusive of `cache_read_input_tokens`). Exclusive
/// uncached is `inputTokens - cachedReadTokens - cacheCreationTokens`, and the
/// cache columns are stored beside it. Copying Claude's assignment would add
/// `cachedReadTokens` a second time whenever the read fits inside input.
/// FORMAT.md still marks that inclusion unverified; a negative remainder is
/// `negative-exclusive-input` and the line is warned, not stored, so cache is
/// never added on top of a total that cannot hold it. Checked on 523 local
/// `turn_completed` records: `cacheCreationTokens` is never greater than 0,
/// `totalTokens == inputTokens + outputTokens` on every turn that has usage,
/// and `cachedReadTokens + cacheCreationTokens` never exceeds `inputTokens`.
/// Keep this refusal. Do not clamp the uncached remainder to 0.
/// `reasoningTokens` is inside `outputTokens` and stays in `reasoning` only.
/// Absent `reasoningTokens` and `cacheCreationTokens` are 0. `inputTokens`,
/// `outputTokens`, and `cachedReadTokens` stay required.
fn grok_usage_row(
    usage: &Value,
    session: &str,
    ts: Option<chrono::DateTime<chrono::Utc>>,
    model: Option<String>,
) -> Result<(Buckets, Option<String>), String> {
    let input = json_i64(usage, "inputTokens")?;
    let cache_read = json_i64(usage, "cachedReadTokens")?;
    let cache_write = json_i64_or_zero(usage, "cacheCreationTokens")?;
    let input_uncached = input
        .checked_sub(cache_read)
        .and_then(|value| value.checked_sub(cache_write))
        .ok_or("negative-exclusive-input")?;
    if input_uncached < 0 {
        return Err("negative-exclusive-input".into());
    }
    let (currency_total, warning) = match grok_observed_usd(usage) {
        Ok(cost) => (cost, None),
        Err(reason) => (None, Some(reason)),
    };
    Ok((
        Buckets {
            input_uncached,
            output: json_i64(usage, "outputTokens")?,
            cache_read,
            cache_write,
            reasoning: json_i64_or_zero(usage, "reasoningTokens")?,
            currency_total,
            message_id: None,
            native_session: session.to_string(),
            ts,
            predecessor_reason: None,
            prior_input_tokens: None,
            prior_cached_input_tokens: None,
            prior_cache_write_input_tokens: None,
            prior_output_tokens: None,
            prior_reasoning_output_tokens: None,
            model,
            keep_model: false,
        },
        warning,
    ))
}

fn grok_timestamp(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    value
        .get("timestamp")
        .and_then(Value::as_i64)
        .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0))
}

/// Sibling `summary.json` only. Never `auth.json` or any other file in the directory.
/// The read is capped at 64 KiB. A symlink is skipped, same as `walk_jsonl`.
const GROK_SUMMARY_MAX_BYTES: u64 = 64 * 1024;

fn apply_grok_summary(
    jsonl: &Path,
    attribution: &mut UsageAttribution,
    reader_complete: &mut bool,
    warnings: &mut Vec<WarningNote>,
) {
    let Some(path) = jsonl.parent().map(|dir| dir.join("summary.json")) else {
        return;
    };
    if path.file_name().and_then(|name| name.to_str()) != Some("summary.json") {
        return;
    }
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(_) => return,
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return;
    }
    if meta.len() > GROK_SUMMARY_MAX_BYTES {
        return;
    }
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(_) => {
            *reader_complete = false;
            warnings.push(WarningNote {
                path: path.display().to_string(),
                line: None,
                reason: "malformed-json".into(),
            });
            return;
        }
    };
    let mut buf = Vec::new();
    if file
        .take(GROK_SUMMARY_MAX_BYTES)
        .read_to_end(&mut buf)
        .is_err()
    {
        *reader_complete = false;
        warnings.push(WarningNote {
            path: path.display().to_string(),
            line: None,
            reason: "malformed-json".into(),
        });
        return;
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        *reader_complete = false;
        warnings.push(WarningNote {
            path: path.display().to_string(),
            line: None,
            reason: "malformed-json".into(),
        });
        return;
    };
    let value = match serde_json::from_str::<Value>(text) {
        Ok(value) => value,
        Err(_) => {
            *reader_complete = false;
            warnings.push(WarningNote {
                path: path.display().to_string(),
                line: None,
                reason: "malformed-json".into(),
            });
            return;
        }
    };
    attribution.model = value
        .get("current_model_id")
        .and_then(Value::as_str)
        .filter(|token| safe_attribution_token(token))
        .map(str::to_string);
    attribution.effort = value
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .filter(|token| safe_attribution_token(token))
        .map(str::to_string);
    let supported = match value.get("chat_format_version") {
        None => true,
        Some(version) => version.as_i64() == Some(1),
    };
    if !supported {
        *reader_complete = false;
        warnings.push(WarningNote {
            path: path.display().to_string(),
            line: None,
            reason: "unknown-grok-format-version".into(),
        });
    }
}

fn parse_unambiguous_exit_code(text: &str) -> Option<i64> {
    let mut found: Option<i64> = None;
    let mut saw_output_header = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("output:") {
            saw_output_header = true;
            break;
        }
        let lower = trimmed.to_ascii_lowercase();
        let mut matched_exit = false;
        for prefix in [
            "process exited with exit code:",
            "process exited with exit code ",
            "process exited with code:",
            "process exited with code ",
            "exit code:",
            "exit_code:",
            "exit code ",
        ] {
            if lower.starts_with(prefix) {
                let rest = trimmed[prefix.len()..].trim();
                let code = rest.parse::<i64>().ok()?;
                if let Some(prev) = found {
                    if prev != code {
                        return None;
                    }
                }
                found = Some(code);
                matched_exit = true;
                break;
            }
        }
        if matched_exit {
            continue;
        }
        let is_header_meta = [
            "chunk id:",
            "wall time:",
            "original token count:",
            "total output lines:",
            "session id:",
            "process running with session id",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix));
        if !is_header_meta {
            return None;
        }
    }
    saw_output_header.then_some(found).flatten()
}

fn codex_output_outcome(payload: &Value) -> Option<bool> {
    if let Some(err) = payload
        .get("is_error")
        .or_else(|| payload.get("isError"))
        .and_then(Value::as_bool)
    {
        return Some(err);
    }
    if let Some(status) = payload.get("status").and_then(Value::as_str) {
        match status {
            "failed" | "error" | "errored" => return Some(true),
            "completed" | "success" | "succeeded" | "ok" => return Some(false),
            _ => {}
        }
    }
    if let Some(code) = payload
        .get("exit_code")
        .or_else(|| payload.pointer("/metadata/exit_code"))
        .or_else(|| payload.pointer("/output/exit_code"))
        .or_else(|| payload.pointer("/output/metadata/exit_code"))
        .and_then(Value::as_i64)
    {
        return Some(code != 0);
    }
    if payload
        .get("error")
        .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
    {
        return Some(true);
    }
    if let Some(output_str) = payload.get("output").and_then(Value::as_str) {
        if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(output_str) {
            if let Some(err) = obj
                .get("is_error")
                .or_else(|| obj.get("isError"))
                .and_then(Value::as_bool)
            {
                return Some(err);
            }
            if let Some(status) = obj.get("status").and_then(Value::as_str) {
                match status {
                    "failed" | "error" | "errored" => return Some(true),
                    "completed" | "success" | "succeeded" | "ok" => return Some(false),
                    _ => {}
                }
            }
            if let Some(code) = obj
                .get("exit_code")
                .or_else(|| obj.get("metadata").and_then(|m| m.get("exit_code")))
                .and_then(Value::as_i64)
            {
                return Some(code != 0);
            }
            if obj
                .get("error")
                .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
            {
                return Some(true);
            }
            if let Some(inner_out) = obj.get("output").and_then(Value::as_str) {
                if let Some(code) = parse_unambiguous_exit_code(inner_out) {
                    return Some(code != 0);
                }
            }
        } else if let Some(code) = parse_unambiguous_exit_code(output_str) {
            return Some(code != 0);
        }
    }
    if let Some(arr) = payload.get("output").and_then(Value::as_array) {
        if arr.len() == 1 {
            if let Some(text) = arr[0].get("text").and_then(Value::as_str) {
                if let Some(code) = parse_unambiguous_exit_code(text) {
                    return Some(code != 0);
                }
            }
        }
    }
    None
}

fn raw_codex_command(text: &str) -> Option<&serde_json::value::RawValue> {
    use serde_json::value::RawValue;
    let line: std::collections::HashMap<&str, &RawValue> = serde_json::from_str(text).ok()?;
    let payload: std::collections::HashMap<&str, &RawValue> =
        serde_json::from_str(line.get("payload")?.get()).ok()?;
    let item: std::collections::HashMap<&str, &RawValue> =
        serde_json::from_str(payload.get("item")?.get()).ok()?;
    item.get("command").copied()
}

/// The tool calls of one Claude, Pi, Grok, or Codex file generation (#35, #36,
/// #37, Q5, Phase 1 0002, D1/F2). A call is the first call block of its
/// (session, call id), at that position and time; a repeat of the id is the
/// same call. Claude: a `tool_use` block, settled by `tool_result` blocks
/// (`tool_use_id`, `is_error`). Pi: a `toolCall` block, settled by
/// `toolResult` messages (`toolCallId`, `isError`), in the file's K10 session.
/// Codex: `response_item` (`function_call` / `custom_tool_call` / `tool_call` /
/// `local_shell_call`) with its real `name` (or `"local_shell"`), settled by
/// `function_call_output` / `custom_tool_call_output` / `tool_call_output` /
/// `local_shell_call_output` (`call_id`), plus native `CommandExecution` items.
/// Its outcome comes only from explicit signals on the matching results
/// in the same file and session: all true is a failure, all false a success,
/// anything else (none, absent, not a boolean, disagreeing) unknown. A result
/// with no call creates nothing. Rejected records (unknown type, malformed)
/// give nothing. Lines up to `new_from` were stored by an earlier run: their
/// calls are not inserted again, and their outcome is re-settled only when a
/// result for them arrives in the new lines.
struct ToolPass {
    new_calls: Vec<ToolFact>,
    settled: Vec<(String, Option<bool>)>,
    skills: Vec<SkillFact>,
    categories: Vec<(String, ToolCategory)>,
}

struct ToolCall {
    fact: ToolFact,
    line: i64,
    results: Vec<Option<bool>>,
    result_in_new_lines: bool,
    category: ToolCategory,
}

struct PendingToolResult {
    id: Option<(String, String)>,
    outcome: Option<bool>,
    line_no: i64,
}

struct ToolScan<'a> {
    harness: &'a str,
    file_session: Option<&'a str>,
    /// Lines up to here were stored by an earlier run or batch.
    new_from: i64,
    key: Option<&'a [u8]>,
    source_id: &'a str,
    generation: i64,
    codex_ordinal: i64,
    calls: Vec<ToolCall>,
    by_id: std::collections::HashMap<(String, String), usize>,
    results: Vec<PendingToolResult>,
    skills: Vec<(i64, SkillFact)>,
    counts: ToolScanCounts,
}

impl<'a> ToolScan<'a> {
    fn new(
        harness: &'a str,
        file_session: Option<&'a str>,
        new_from: i64,
        key: Option<&'a [u8]>,
        source_id: &'a str,
        generation: i64,
    ) -> Self {
        Self {
            harness,
            file_session,
            new_from,
            key,
            source_id,
            generation,
            codex_ordinal: 0,
            calls: Vec::new(),
            by_id: std::collections::HashMap::new(),
            results: Vec::new(),
            skills: Vec::new(),
            counts: ToolScanCounts::default(),
        }
    }

    fn observe(&mut self, line_no: i64, text: &str, value: &Value) -> Result<bool> {
        if self.harness == "grok" {
            self.observe_grok(line_no, value);
            return Ok(true);
        }
        if self.harness == "codex" {
            return self.observe_codex(line_no, text, value);
        }
        let harness = self.harness;
        let file_session = self.file_session;
        let key = self.key;
        let source_id = self.source_id;
        let generation = self.generation;
        let from_prefix = line_no <= self.new_from;
        let session = match file_session {
            Some(session) => session.to_string(),
            None => value
                .get("sessionId")
                .and_then(|item| item.as_str())
                .unwrap_or("claude-session")
                .to_string(),
        };
        if harness == "pi"
            && value
                .pointer("/message/role")
                .and_then(|item| item.as_str())
                == Some("toolResult")
        {
            let id = value
                .pointer("/message/toolCallId")
                .and_then(|item| item.as_str())
                .filter(|s| !s.is_empty())
                .map(|id| (session.clone(), id.to_string()));
            let outcome = value
                .pointer("/message/isError")
                .and_then(|item| item.as_bool());
            self.results.push(PendingToolResult {
                id,
                outcome,
                line_no,
            });
            return Ok(true);
        }
        let Some(content) = value
            .pointer("/message/content")
            .and_then(|item| item.as_array())
        else {
            return Ok(true);
        };
        let (call_type, input_field) = if harness == "pi" {
            ("toolCall", "arguments")
        } else {
            ("tool_use", "input")
        };
        let ts = timestamp_of(value);
        let raw_blocks = raw_content_blocks(text);
        let mut line_skill_idx = 0usize;
        for (index, block) in content.iter().enumerate() {
            match block.get("type").and_then(|item| item.as_str()) {
                Some(kind) if kind == call_type => {
                    let Some(name) = block.get("name").and_then(|item| item.as_str()) else {
                        continue;
                    };
                    let id = block
                        .get("id")
                        .and_then(|item| item.as_str())
                        .filter(|s| !s.is_empty());
                    if let Some(id) = id {
                        if self.by_id.contains_key(&(session.clone(), id.to_string())) {
                            self.counts.duplicate_call_id += 1;
                            continue;
                        }
                        self.by_id
                            .insert((session.clone(), id.to_string()), self.calls.len());
                    }
                    if from_prefix {
                        self.counts.prefix_skipped += 1;
                    }
                    let lexical = tool_input_lexical(block, raw_blocks.get(index), input_field);
                    let fingerprint =
                        key.and_then(|key| tool_fingerprint(key, name, lexical.as_deref()));
                    let input_val = block
                        .get(input_field)
                        .or_else(|| block.get("input"))
                        .or_else(|| block.get("arguments"));
                    let input_str = input_val.map(|v| {
                        if let Some(s) = v.as_str() {
                            s.to_string()
                        } else {
                            v.to_string()
                        }
                    });
                    let raw_command_or_input = lexical.as_deref().or(input_str.as_deref());
                    let category = classify_tool_invocation(harness, name, raw_command_or_input);
                    let parsed_input: Option<Value> = match input_val {
                        Some(Value::Object(_)) => input_val.cloned(),
                        Some(Value::String(s)) => serde_json::from_str(s).ok(),
                        _ => None,
                    };
                    let extracted_skills: Vec<String> = if matches!(name, "Skill" | "use_skill") {
                        parsed_input
                            .as_ref()
                            .and_then(|inp| {
                                inp.get("skill")
                                    .or_else(|| inp.get("name"))
                                    .or_else(|| inp.get("skill_name"))
                            })
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .into_iter()
                            .collect()
                    } else if matches!(name, "Read" | "read" | "view_file") {
                        parsed_input
                            .as_ref()
                            .and_then(|inp| inp.get("file_path").or_else(|| inp.get("path")))
                            .and_then(Value::as_str)
                            .map(extract_skills_from_text)
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    for skill_name in extracted_skills {
                        self.skills.push((
                            line_no,
                            SkillFact {
                                source_key: format!(
                                    "{source_id}:{generation}:{line_no}:skill:{line_skill_idx}"
                                ),
                                seat: format!("{harness}:{}", seal_session(key, harness, &session)),
                                skill: seal_skill(key, &skill_name),
                                invoked: true,
                            },
                        ));
                        line_skill_idx += 1;
                    }
                    self.calls.push(ToolCall {
                        fact: ToolFact {
                            source_key: format!("{source_id}:{generation}:{line_no}:{index}"),
                            harness: harness.into(),
                            // Sealed like the usage session, so tools join the same
                            // session and seat and two secret-shaped sessions stay distinct.
                            native_session: seal_session(key, harness, &session),
                            ts,
                            seq: line_no * 100 + index as i64,
                            name: name.to_string(),
                            fingerprint,
                            failed: None,
                            structured_write: if harness == "pi" {
                                matches!(name, "write" | "edit")
                            } else {
                                matches!(name, "Write" | "Edit" | "MultiEdit" | "NotebookEdit")
                            },
                            generation,
                        },
                        line: line_no,
                        results: Vec::new(),
                        result_in_new_lines: false,
                        category,
                    });
                    self.counts.calls += 1;
                }
                Some("tool_result") if harness == "claude" => {
                    let id = block
                        .get("tool_use_id")
                        .and_then(|item| item.as_str())
                        .filter(|s| !s.is_empty())
                        .map(|id| (session.clone(), id.to_string()));
                    let outcome = block.get("is_error").and_then(|item| item.as_bool());
                    self.results.push(PendingToolResult {
                        id,
                        outcome,
                        line_no,
                    });
                }
                _ => {}
            }
        }
        Ok(true)
    }

    fn observe_codex(&mut self, line_no: i64, text: &str, value: &Value) -> Result<bool> {
        let from_prefix = line_no <= self.new_from;
        let fallback;
        let raw_session = match self.file_session {
            Some(session) => session,
            None => {
                fallback = format!("codex-file:{}", self.source_id);
                &fallback
            }
        };
        let sealed_session = seal_session(self.key, "codex", raw_session);
        let envelope = value.get("type").and_then(Value::as_str);
        let kind = value.pointer("/payload/type").and_then(Value::as_str);
        match (envelope, kind) {
            (Some("event_msg"), Some("item_completed")) => {
                let Some(item) = value.pointer("/payload/item") else {
                    return Ok(true);
                };
                match item.get("type").and_then(Value::as_str) {
                    Some("CommandExecution") => {
                        if from_prefix {
                            self.counts.prefix_skipped += 1;
                        }
                        let cmd_text =
                            if let Some(parts) = item.get("command").and_then(Value::as_array) {
                                parts
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            } else if let Some(cmd) = item.get("command").and_then(Value::as_str) {
                                cmd.to_string()
                            } else {
                                String::new()
                            };
                        let cmd_raw = item
                            .get("command")
                            .map(Value::to_string)
                            .unwrap_or_else(|| cmd_text.clone());
                        let category =
                            classify_tool_invocation("codex", "CommandExecution", Some(&cmd_raw));
                        for (idx, skill_name) in
                            extract_skills_from_text(&cmd_text).into_iter().enumerate()
                        {
                            self.skills.push((
                                line_no,
                                SkillFact {
                                    source_key: format!(
                                        "{}:{}:{line_no}:skill:{idx}",
                                        self.source_id, self.generation
                                    ),
                                    seat: format!("codex:{sealed_session}"),
                                    skill: seal_skill(self.key, &skill_name),
                                    invoked: true,
                                },
                            ));
                        }
                        let failed = item
                            .get("exit_code")
                            .and_then(Value::as_i64)
                            .map(|code| code != 0)
                            .or_else(|| {
                                item.get("exit_code")
                                    .and_then(Value::as_u64)
                                    .map(|code| code != 0)
                            });
                        let valid =
                            item.get("command")
                                .and_then(Value::as_array)
                                .is_some_and(|parts| {
                                    !parts.is_empty() && parts.iter().all(Value::is_string)
                                });
                        let lexical = raw_codex_command(text);
                        let fingerprint = if valid {
                            self.key.zip(lexical).map(|(key, raw)| {
                                dendro_core::codex_command_fingerprint(key, raw.get())
                            })
                        } else {
                            None
                        };
                        self.codex_ordinal = self
                            .codex_ordinal
                            .checked_add(1)
                            .ok_or_else(|| anyhow::anyhow!("Codex observation order overflow"))?;
                        let source_key =
                            format!("{}:{}:{line_no}:codex:0", self.source_id, self.generation);
                        self.calls.push(ToolCall {
                            fact: ToolFact {
                                source_key,
                                harness: "codex".into(),
                                native_session: sealed_session,
                                ts: timestamp_of(value),
                                seq: self.codex_ordinal,
                                name: dendro_core::CODEX_COMMAND.into(),
                                fingerprint,
                                failed,
                                structured_write: false,
                                generation: self.generation,
                            },
                            line: line_no,
                            results: vec![failed],
                            result_in_new_lines: false,
                            category,
                        });
                        self.counts.calls += 1;
                        Ok(true)
                    }
                    Some(
                        "AgentMessage" | "Reasoning" | "Plan" | "FileChange" | "McpToolCall"
                        | "WebSearch" | "ImageView" | "UserMessage" | "Extension"
                        | "ContextCompaction",
                    ) => Ok(true),
                    Some(
                        "tool_call" | "custom_tool_call" | "function_call" | "local_shell_call",
                    ) => {
                        for (idx, skill_name) in
                            extract_skills_from_codex_call(item).into_iter().enumerate()
                        {
                            self.skills.push((
                                line_no,
                                SkillFact {
                                    source_key: format!(
                                        "{}:{}:{line_no}:skill:{idx}",
                                        self.source_id, self.generation
                                    ),
                                    seat: format!("codex:{sealed_session}"),
                                    skill: seal_skill(self.key, &skill_name),
                                    invoked: true,
                                },
                            ));
                        }
                        Ok(true)
                    }
                    _ => Ok(false),
                }
            }
            (
                Some("response_item"),
                kind
                @ Some("custom_tool_call" | "function_call" | "tool_call" | "local_shell_call"),
            ) => {
                let Some(payload) = value.pointer("/payload") else {
                    return Ok(false);
                };
                for (idx, skill_name) in extract_skills_from_codex_call(payload)
                    .into_iter()
                    .enumerate()
                {
                    self.skills.push((
                        line_no,
                        SkillFact {
                            source_key: format!(
                                "{}:{}:{line_no}:skill:{idx}",
                                self.source_id, self.generation
                            ),
                            seat: format!("codex:{sealed_session}"),
                            skill: seal_skill(self.key, &skill_name),
                            invoked: true,
                        },
                    ));
                }
                let tool_name = if kind == Some("local_shell_call") {
                    "local_shell"
                } else {
                    let Some(name) = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|name| !name.is_empty() && name.len() <= 64)
                    else {
                        return Ok(false);
                    };
                    name
                };
                let id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                if let Some(id) = id {
                    if self
                        .by_id
                        .contains_key(&(raw_session.to_string(), id.to_string()))
                    {
                        self.counts.duplicate_call_id += 1;
                        return Ok(true);
                    }
                    self.by_id
                        .insert((raw_session.to_string(), id.to_string()), self.calls.len());
                }
                if from_prefix {
                    self.counts.prefix_skipped += 1;
                }
                let arg_str = if let Some(args) = payload.get("arguments") {
                    if let Some(s) = args.as_str() {
                        Some(s.to_string())
                    } else {
                        Some(args.to_string())
                    }
                } else if let Some(input) = payload.get("input") {
                    if let Some(s) = input.as_str() {
                        Some(s.to_string())
                    } else {
                        Some(input.to_string())
                    }
                } else if let Some(cmd) = payload
                    .pointer("/action/command")
                    .or_else(|| payload.get("command"))
                {
                    if let Some(s) = cmd.as_str() {
                        Some(s.to_string())
                    } else {
                        Some(cmd.to_string())
                    }
                } else {
                    None
                };
                let fingerprint = self
                    .key
                    .and_then(|key| tool_fingerprint(key, tool_name, arg_str.as_deref()));
                let category = classify_tool_invocation("codex", tool_name, arg_str.as_deref());
                self.codex_ordinal = self
                    .codex_ordinal
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("Codex observation order overflow"))?;
                let source_key =
                    format!("{}:{}:{line_no}:codex:0", self.source_id, self.generation);
                self.calls.push(ToolCall {
                    fact: ToolFact {
                        source_key,
                        harness: "codex".into(),
                        native_session: sealed_session,
                        ts: timestamp_of(value),
                        seq: self.codex_ordinal,
                        name: tool_name.to_string(),
                        fingerprint,
                        failed: None,
                        structured_write: matches!(
                            tool_name,
                            "apply_patch" | "write_file" | "edit_file" | "create_file"
                        ),
                        generation: self.generation,
                    },
                    line: line_no,
                    results: Vec::new(),
                    result_in_new_lines: false,
                    category,
                });
                self.counts.calls += 1;
                Ok(true)
            }
            (
                Some("response_item"),
                Some(
                    "custom_tool_call_output"
                    | "function_call_output"
                    | "tool_call_output"
                    | "local_shell_call_output",
                ),
            ) => {
                let Some(payload) = value.pointer("/payload") else {
                    return Ok(false);
                };
                let id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(|id| (raw_session.to_string(), id.to_string()));
                let outcome = codex_output_outcome(payload);
                self.results.push(PendingToolResult {
                    id,
                    outcome,
                    line_no,
                });
                Ok(true)
            }
            (
                Some("response_item"),
                Some(
                    "message" | "reasoning" | "additional_tools" | "agent_message"
                    | "web_search_call",
                ),
            ) => Ok(true),
            (Some("response_item"), _) => Ok(false),
            (
                Some("event_msg"),
                Some(
                    "token_count"
                    | "user_message"
                    | "agent_message"
                    | "agent_reasoning"
                    | "task_started"
                    | "task_complete"
                    | "task_completed"
                    | "turn_started"
                    | "turn_complete"
                    | "turn_aborted"
                    | "item_started"
                    | "item_updated"
                    | "context_compacted"
                    | "thread_settings_applied"
                    | "warning",
                ),
            ) => Ok(true),
            (Some("event_msg"), _) => Ok(false),
            _ => Ok(true),
        }
    }

    /// Join `tool_call` to later `tool_call_update` rows by `toolCallId`.
    /// `rawInput` is fingerprinted and dropped. Progress updates have no
    /// `status` and do not settle the call. `completed` is success and
    /// `failed` is failure, matching the Claude `is_error` boolean.
    fn observe_grok(&mut self, line_no: i64, value: &Value) {
        let kind = grok_session_update(value);
        let from_prefix = line_no <= self.new_from;
        let session = match self.file_session {
            Some(session) => session.to_string(),
            None => value
                .pointer("/params/sessionId")
                .and_then(Value::as_str)
                .unwrap_or("grok-session")
                .to_string(),
        };
        let Some(update) = value.pointer("/params/update") else {
            return;
        };
        match kind {
            Some("tool_call_update") => {
                let Some(id) = update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                let outcome = match update.get("status").and_then(Value::as_str) {
                    Some("failed") => Some(true),
                    Some("completed") => Some(false),
                    Some(_) => None,
                    None => return,
                };
                self.results.push(PendingToolResult {
                    id: Some((session, id.to_string())),
                    outcome,
                    line_no,
                });
            }
            Some("tool_call") => {
                let Some(id) = update.get("toolCallId").and_then(Value::as_str) else {
                    return;
                };
                if self.by_id.contains_key(&(session.clone(), id.to_string())) {
                    self.counts.duplicate_call_id += 1;
                    return;
                }
                let Some(name) = update
                    .get("_meta")
                    .and_then(|meta| meta.get("x.ai/tool"))
                    .and_then(|tool| tool.get("name"))
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty() && name.len() <= 64)
                else {
                    return;
                };
                if from_prefix {
                    self.counts.prefix_skipped += 1;
                }
                let kind_name = update
                    .get("_meta")
                    .and_then(|meta| meta.get("x.ai/tool"))
                    .and_then(|tool| tool.get("kind"))
                    .and_then(Value::as_str);
                let lexical = update.get("rawInput").map(Value::to_string);
                let fingerprint = self
                    .key
                    .and_then(|key| tool_fingerprint(key, name, lexical.as_deref()));
                let category = classify_tool_invocation(self.harness, name, None);
                let source_key = format!("{}:{}:{line_no}:0", self.source_id, self.generation);
                self.by_id
                    .insert((session.clone(), id.to_string()), self.calls.len());
                self.calls.push(ToolCall {
                    fact: ToolFact {
                        source_key,
                        harness: self.harness.into(),
                        native_session: seal_session(self.key, self.harness, &session),
                        ts: grok_timestamp(value),
                        seq: line_no,
                        name: name.to_string(),
                        fingerprint,
                        failed: None,
                        structured_write: kind_name == Some("edit"),
                        generation: self.generation,
                    },
                    line: line_no,
                    results: Vec::new(),
                    result_in_new_lines: false,
                    category,
                });
                self.counts.calls += 1;
            }
            _ => {}
        }
    }

    /// Settle what the lines read so far say, then treat them all as stored:
    /// the scan keeps its calls and any not-yet-matched results so a later
    /// batch can still match and settle them.
    fn flush(&mut self, upto: i64) -> ToolPass {
        let new_from = self.new_from;
        let results = std::mem::take(&mut self.results);
        let mut still_unmatched = Vec::new();
        for res in results {
            if let Some(&at) = res.id.as_ref().and_then(|id| self.by_id.get(id)) {
                self.calls[at].results.push(res.outcome);
                self.calls[at].result_in_new_lines |= res.line_no > new_from;
                self.counts.results += 1;
                if self.calls[at].line <= new_from && res.line_no > new_from {
                    self.counts.late_results += 1;
                }
            } else {
                still_unmatched.push(res);
            }
        }
        self.counts.unmatched_results = still_unmatched.len() as u64;
        self.results = still_unmatched;
        let mut pass = ToolPass {
            new_calls: Vec::new(),
            settled: Vec::new(),
            skills: Vec::new(),
            categories: Vec::new(),
        };
        for (line, fact) in std::mem::take(&mut self.skills) {
            if line > new_from {
                pass.skills.push(fact);
            }
        }
        for call in &mut self.calls {
            let first = call.results.first().copied().flatten();
            call.fact.failed = match first {
                Some(outcome) if call.results.iter().all(|item| *item == Some(outcome)) => {
                    Some(outcome)
                }
                _ => None,
            };
            if call.line > new_from {
                pass.categories
                    .push((call.fact.source_key.clone(), call.category));
                pass.new_calls.push(call.fact.clone());
                self.counts.new_calls += 1;
            } else if call.result_in_new_lines {
                pass.settled
                    .push((call.fact.source_key.clone(), call.fact.failed));
            }
            call.result_in_new_lines = false;
        }
        self.new_from = upto;
        pass
    }
}

/// The exact source text of each `message.content` block, in order, so a
/// tool input is compared as written (§4 rule 2, Q4).
fn raw_content_blocks(text: &str) -> Vec<&serde_json::value::RawValue> {
    use serde_json::value::RawValue;
    #[derive(serde::Deserialize)]
    struct Line<'a> {
        #[serde(borrow)]
        message: Option<&'a RawValue>,
    }
    #[derive(serde::Deserialize)]
    struct Message<'a> {
        #[serde(borrow)]
        content: Option<&'a RawValue>,
    }
    let blocks = || -> Option<Vec<&RawValue>> {
        let line: Line = serde_json::from_str(text).ok()?;
        let message: Message = serde_json::from_str(line.message?.get()).ok()?;
        serde_json::from_str(message.content?.get()).ok()
    };
    blocks().unwrap_or_default()
}

/// A tool call's input for its fingerprint: a string input is its body, as
/// before; any other input is its exact JSON text with only the ends trimmed.
/// No reordering or other normalization, and the text is never stored.
fn tool_input_lexical(
    block: &Value,
    raw_block: Option<&&serde_json::value::RawValue>,
    field: &str,
) -> Option<String> {
    let input = block.get(field)?;
    if let Some(body) = input.as_str() {
        return Some(body.to_string());
    }
    let raw: std::collections::HashMap<&str, &serde_json::value::RawValue> =
        serde_json::from_str(raw_block?.get()).ok()?;
    Some(raw.get(field)?.get().trim().to_string())
}

fn timestamp_of(value: &Value) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = value
        .get("timestamp")
        .and_then(|item| item.as_str())
        .or_else(|| {
            value
                .pointer("/message/timestamp")
                .and_then(|item| item.as_str())
        })?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
}

fn json_i64(value: &Value, key: &str) -> Result<i64, String> {
    value
        .get(key)
        .ok_or_else(|| format!("missing-{key}"))?
        .as_i64()
        .ok_or_else(|| format!("non-integer-{key}"))
}

fn json_i64_or_zero(value: &Value, key: &str) -> Result<i64, String> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(item) => item.as_i64().ok_or_else(|| format!("non-integer-{key}")),
    }
}

pub fn file_sha256(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;
    use serde_json::json;

    #[test]
    fn claude_same_record_commit_observation_confirms_deferred_cat_file() {
        let commit = "a".repeat(40);
        let tree = "b".repeat(40);
        let parent = "c".repeat(40);
        let second_parent = "d".repeat(40);
        let unrelated = "e".repeat(40);
        let mut scanner = dendro_core::GitEvidenceScanner::new();
        let record = json!({
            "sessionId": "synthetic",
            "cwd": "/synthetic",
            "message": {"content": [
                {"type": "tool_use", "id": "rev", "name": "Bash",
                 "input": {"command": "git rev-parse HEAD"}},
                {"type": "tool_use", "id": "cat", "name": "Bash",
                 "input": {"command": format!("git cat-file -p {commit}")}},
                {"type": "tool_use", "id": "other", "name": "Bash",
                 "input": {"command": "git rev-parse HEAD"}},
                {"type": "tool_result", "tool_use_id": "other",
                 "content": format!("{unrelated}\n")},
                {"type": "tool_result", "tool_use_id": "cat",
                 "content": format!(
                    "tree {tree}\nparent {parent}\nparent {second_parent}\nauthor Fixture <fixture@example.invalid> 1 +0000\ncommitter Fixture <fixture@example.invalid> 1 +0000\n\nSynthetic commit\n"
                 )}
            ]},
            "toolUseResult": {"tool_use_id": "rev", "stdout": format!("{commit}\n")}
        });
        observe_claude_git_evidence(&record, &mut scanner);
        let (facts, coverage) = scanner.materialize(
            "fixture",
            1,
            "claude",
            false,
            None,
            &dendro_core::FactExportConfig::from_vars(&Default::default(), None),
            |raw| dendro_core::git_evidence::seal_git_session(b"fixture", "claude", raw),
        );
        assert_eq!(coverage.cat_file_unconfirmed, 0);
        assert_eq!(facts.len(), 2);
        let row = facts.iter().find(|row| row.is_merge == Some(true)).unwrap();
        assert_eq!(
            row.commit_sealed,
            dendro_core::git_evidence::seal_commit(None, &commit),
        );
        assert_eq!(
            row.parent_sealed,
            [&parent, &second_parent].map(|id| dendro_core::git_evidence::seal_commit(None, id)),
        );
        assert_eq!(
            row.native_session.as_deref(),
            Some(
                dendro_core::git_evidence::seal_git_session(b"fixture", "claude", "synthetic")
                    .as_str()
            ),
        );
    }

    #[test]
    fn git_sha256_evidence_converges_on_replay_after_codex_header_conflict() {
        let scratch = AdmittedTestDir::new("dendro-git-header-conflict");
        let path = scratch.path().join("codex.jsonl");
        let store = open_test_analytics(&scratch.path().join("evidence.duckdb"));
        let commit = "a".repeat(64);
        let key = b"fixture-tool-key";
        let header = |id| json!({"type": "session_meta", "payload": {"id": id}});
        let outcome = |id, command, output| {
            json!({
                "type": "event_msg",
                "cwd": "/synthetic",
                "payload": {"type": "item_completed", "item": {
                    "type": "CommandExecution", "id": id, "command": command,
                    "exit_code": 0, "aggregated_output": output
                }}
            })
        };
        let records = [
            header("first"),
            outcome("format", "git rev-parse --show-object-format", "sha256"),
            outcome("commit", "git rev-parse HEAD", &commit),
            header("conflict"),
        ];
        let mut lines = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        lines.push('\n');
        fs::write(&path, &lines).unwrap();
        ingest_jsonl_with_key(&store, "fixture", "codex", &path, Some(key)).unwrap();
        let first = store.load_git_evidence().unwrap();
        let first_coverage = store.total_git_evidence_coverage().unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].session_match_status, "ambiguous");
        assert!(first[0].native_session.is_none());
        assert_eq!(first_coverage.observed, 1);
        assert_eq!(first_coverage.unverified_object_format, 0);

        lines.push_str(&format!("{}\n", header("conflict")));
        fs::write(&path, &lines).unwrap();
        ingest_jsonl_with_key(&store, "fixture", "codex", &path, Some(key)).unwrap();
        assert_eq!(store.load_git_evidence().unwrap(), first);
        assert_eq!(store.total_git_evidence_coverage().unwrap(), first_coverage);
    }

    #[test]
    fn claude_interrupted_top_result_cannot_contribute_git_evidence() {
        let commit = "a".repeat(40);
        let call = json!({"type": "tool_use", "id": "rev", "name": "Bash",
                         "input": {"command": "git rev-parse HEAD"}});
        let mut inline_call = call.clone();
        inline_call["output"] = json!(commit);
        inline_call["is_error"] = json!(false);
        let result_block = json!({
            "type": "tool_result", "tool_use_id": "rev", "content": commit, "is_error": false
        });
        let explicit = json!({"tool_use_id": "rev", "is_error": false, "interrupted": true});
        let implicit = json!({"is_error": false, "interrupted": true});
        for (content, top_result) in [
            (vec![call, result_block], explicit.clone()),
            (vec![inline_call.clone()], explicit),
            (vec![inline_call], implicit),
        ] {
            let record = json!({
                "sessionId": "synthetic",
                "cwd": "/synthetic",
                "message": {"content": content},
                "toolUseResult": top_result
            });
            let mut scanner = dendro_core::GitEvidenceScanner::new();
            observe_claude_git_evidence(&record, &mut scanner);
            let (facts, coverage) = scanner.materialize(
                "fixture",
                1,
                "claude",
                false,
                None,
                &dendro_core::FactExportConfig::from_vars(&Default::default(), None),
                str::to_string,
            );
            assert!(facts.is_empty());
            assert_eq!(coverage.observed, 0);
        }
    }

    #[test]
    fn claude_competing_reports_for_one_call_fail_closed() {
        let inline_commit = "a".repeat(40);
        let conflicting_commit = "b".repeat(40);
        let inline_call = json!({
            "type": "tool_use", "id": "rev", "name": "Bash",
            "input": {"command": "git rev-parse HEAD"}, "output": inline_commit
        });
        for result in [
            json!({"type": "tool_result", "tool_use_id": " rev ", "is_error": true}),
            json!({"type": "tool_result", "tool_use_id": "rev", "content": conflicting_commit}),
        ] {
            let record = json!({
                "sessionId": "synthetic",
                "cwd": "/synthetic",
                "message": {"content": [inline_call, result]}
            });
            let mut scanner = dendro_core::GitEvidenceScanner::new();
            observe_claude_git_evidence(&record, &mut scanner);
            let (facts, coverage) = scanner.materialize(
                "fixture",
                1,
                "claude",
                false,
                None,
                &dendro_core::FactExportConfig::from_vars(&Default::default(), None),
                str::to_string,
            );
            assert!(facts.is_empty());
            assert_eq!(coverage.observed, 0);
        }
    }

    #[test]
    fn claude_duplicate_call_identity_stays_ambiguous_for_a_later_result() {
        let calls = json!({
            "sessionId": "synthetic",
            "cwd": "/synthetic",
            "message": {"content": [
                {"type": "tool_use", "id": "rev", "name": "Bash",
                 "input": {"command": "git rev-parse HEAD"}},
                {"type": "tool_use", "id": " rev ", "name": "Bash",
                 "input": {"command": "git rev-parse --show-object-format"}}
            ]}
        });
        let result = json!({
            "sessionId": "synthetic",
            "cwd": "/synthetic",
            "message": {"content": [
                {"type": "tool_result", "tool_use_id": "rev", "content": "a".repeat(40)}
            ]}
        });
        let mut scanner = dendro_core::GitEvidenceScanner::new();
        observe_claude_git_evidence(&calls, &mut scanner);
        observe_claude_git_evidence(&result, &mut scanner);
        let (facts, coverage) = scanner.materialize(
            "fixture",
            1,
            "claude",
            false,
            None,
            &dendro_core::FactExportConfig::from_vars(&Default::default(), None),
            str::to_string,
        );
        assert!(facts.is_empty());
        assert_eq!(coverage.observed, 0);
    }

    #[test]
    fn grok_cost_usd_ticks_divide_by_1e10() {
        // Raw integer ticks are not stored. 1_208_611_600 ticks is the
        // observed cost on a real turn (~31k input, ~49k output).
        let usage = json!({"costUsdTicks": 1_208_611_600});
        let usd = grok_observed_usd(&usage).unwrap().unwrap();
        assert_eq!(usd, 1_208_611_600.0 / (GROK_USD_TICKS_PER_USD as f64));
        assert_eq!(GROK_USD_TICKS_PER_USD, 10_000_000_000);
    }

    #[test]
    fn grok_single_model_without_its_own_ticks_takes_the_turn_cost() {
        let value = json!({
            "method": "_x.ai/session/update",
            "params": {
                "sessionId": "s",
                "update": {
                    "sessionUpdate": "turn_completed",
                    "usage": {
                        "inputTokens": 10,
                        "outputTokens": 2,
                        "cachedReadTokens": 0,
                        "costUsdTicks": 2_000_000_000,
                        "modelUsage": {
                            "grok-4.7-build-fast": {
                                "inputTokens": 10,
                                "outputTokens": 2,
                                "cachedReadTokens": 0
                            }
                        }
                    }
                }
            }
        });
        let (rows, warnings) = parse_grok(&value).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].currency_total, Some(0.2));
        assert_eq!(rows[0].input_uncached, 10);
    }

    #[test]
    fn grok_multi_model_turn_cost_is_not_split() {
        let value = json!({
            "method": "_x.ai/session/update",
            "params": {
                "sessionId": "s",
                "update": {
                    "sessionUpdate": "turn_completed",
                    "usage": {
                        "inputTokens": 30,
                        "outputTokens": 3,
                        "cachedReadTokens": 0,
                        "costUsdTicks": 5_000_000_000i64,
                        "modelUsage": {
                            "grok-a": {
                                "inputTokens": 10,
                                "outputTokens": 1,
                                "cachedReadTokens": 0
                            },
                            "grok-b": {
                                "inputTokens": 20,
                                "outputTokens": 2,
                                "cachedReadTokens": 0
                            }
                        }
                    }
                }
            }
        });
        let (rows, warnings) = parse_grok(&value).unwrap();
        assert!(warnings
            .iter()
            .any(|reason| reason == "cost_not_attributable"));
        assert!(rows
            .iter()
            .filter(|row| row.model.is_some())
            .all(|row| row.currency_total.is_none()));
        let turn: Vec<_> = rows.iter().filter(|row| row.model.is_none()).collect();
        assert_eq!(turn.len(), 1);
        assert_eq!(turn[0].currency_total, Some(0.5));
        assert_eq!(turn[0].input_uncached, 0);
        assert_eq!(turn[0].output, 0);
        let tokens: i64 = rows.iter().map(|row| row.input_uncached + row.output).sum();
        assert_eq!(tokens, 33);
    }
    use std::io::Write;

    #[test]
    fn ingest_baseline_uses_full_size_and_refreshes_partial_tail_noops() {
        let dir = std::env::temp_dir().join(format!("dendro-baseline-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let database = dir.join("analytics.duckdb");
        let baseline = |harness: &str| -> (String, String, String) {
            duckdb::Connection::open(&database).unwrap().query_row(
                "SELECT latest_association, last_stable_size, latest_attempt_at FROM file_source_baselines WHERE source_id = ?",
                [harness], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            ).unwrap()
        };
        for harness in ["claude", "pi", "codex"] {
            let store = AnalyticsStore::open_path(&database, "key").unwrap();
            let path = dir.join(format!("{harness}.jsonl"));
            let header = match harness {
                "pi" => r#"{"type":"session","id":"session"}"#,
                "codex" => r#"{"type":"session_meta","payload":{"id":"session"}}"#,
                _ => r#"{"type":"system","sessionId":"session"}"#,
            };
            fs::write(&path, format!("{header}\n{{\"partial\":")).unwrap();
            ingest_jsonl(&store, harness, harness, &path).unwrap();
            let offset = store.source_state(harness).unwrap().unwrap().1;
            store.checkpoint().unwrap();
            drop(store);
            let before = baseline(harness);
            assert_eq!(before.0, "verified", "{harness}");
            assert_eq!(before.1, fs::metadata(&path).unwrap().len().to_string());
            assert!(before.1.parse::<i64>().unwrap() > offset);
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(b"42")
                .unwrap();
            let store = AnalyticsStore::open_path(&database, "key").unwrap();
            let stats = ingest_jsonl_with_key(&store, harness, harness, &path, None).unwrap();
            assert_eq!(stats.records_read, 0);
            store.checkpoint().unwrap();
            drop(store);
            let after = baseline(harness);
            assert_eq!(after.0, "verified");
            assert_eq!(after.1, fs::metadata(&path).unwrap().len().to_string());
            assert_ne!(after.1, before.1);
            assert_ne!(after.2, before.2);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn header_reads_the_held_file_when_its_name_is_replaced() {
        let dir = std::env::temp_dir().join(format!("dendro-header-held-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for harness in ["pi", "codex"] {
            let header = |id| {
                if harness == "pi" {
                    format!(r#"{{"type":"session","id":"{id}"}}"#)
                } else {
                    format!(r#"{{"type":"session_meta","payload":{{"id":"{id}"}}}}"#)
                }
            };
            let path = dir.join(format!("{harness}.jsonl"));
            fs::write(&path, format!("{}\n", header("original"))).unwrap();
            let mut held = File::open(&path).unwrap();
            let before = FileMetadata::from_file(&held);
            let named_before = observe_path(&path).metadata;
            let replacement = dir.join("replacement.jsonl");
            fs::write(&replacement, format!("{}\n", header("replacement"))).unwrap();
            fs::rename(&replacement, &path).unwrap();
            let session = file_session(harness, &mut held, "source").unwrap();
            assert!(session.from_header);
            assert_eq!(session.raw, "original");
            assert!(stable_ingest_metadata(
                before,
                named_before,
                FileMetadata::from_file(&held),
                observe_path(&path).metadata
            )
            .is_none());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn accepted_ingest_substitution_keeps_old_header_and_tracks_association_recovery() {
        let dir = std::env::temp_dir().join(format!("dendro-ingest-swap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let database = dir.join("analytics.duckdb");
        let path = dir.join("pi.jsonl");
        let original = concat!(
            "{\"type\":\"session\",\"id\":\"original\"}\n",
            "{\"type\":\"message\",\"id\":\"m\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":3,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0}}}\n"
        );
        fs::write(&path, original).unwrap();
        let store = AnalyticsStore::open_path(&database, "key").unwrap();
        let replacement = dir.join("replacement.jsonl");
        let swap = |text: &str| -> Result<()> {
            fs::write(&replacement, text)?;
            fs::rename(&replacement, &path)?;
            Ok(())
        };
        let baseline = || -> Vec<Option<String>> {
            store.checkpoint().unwrap();
            duckdb::Connection::open(&database)
                .unwrap()
                .query_row(
                    "SELECT latest_association, latest_attempt_at, last_stable_observed_at,
                        last_stable_type, last_stable_device, last_stable_inode,
                        last_stable_size, last_stable_mtime_ns, association_reason
                 FROM file_source_baselines WHERE source_id = 'source' AND generation = 1",
                    [],
                    |row| (0..9).map(|i| row.get(i)).collect(),
                )
                .unwrap()
        };
        ingest_jsonl_with_key_checking(&store, "source", "pi", &path, None, || {
            swap(&original.replace("original", "replacement"))
        })
        .unwrap();
        let usage = store.load_usage().unwrap();
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0].native_session, "original");
        assert_eq!(
            store.load_sources().unwrap()[0].4.as_deref(),
            Some("original")
        );
        let first = baseline();
        assert_eq!(first[0].as_deref(), Some("unavailable"));
        assert!(first[2..8].iter().all(Option::is_none));
        assert_eq!(first[8].as_deref(), Some("association_unverified"));
        // Return the original content so this generation's producing prefix is unchanged.
        fs::write(&path, original).unwrap();
        ingest_jsonl(&store, "source", "pi", &path).unwrap();
        let stable = baseline();
        assert_eq!(stable[0].as_deref(), Some("verified"));
        assert!(stable[2..8].iter().all(Option::is_some));
        let noop =
            ingest_jsonl_with_key_checking(&store, "source", "pi", &path, None, || swap(original))
                .unwrap();
        assert_eq!(noop.records_read, 0);
        let stale = baseline();
        assert_eq!(stale[0].as_deref(), Some("unavailable"));
        assert_ne!(stale[1], stable[1]);
        assert_eq!(
            &stale[2..8],
            &stable[2..8],
            "accepted uncertainty retains prior stable data"
        );
        assert_eq!(store.source_state("source").unwrap().unwrap().0, 1);
        ingest_jsonl(&store, "source", "pi", &path).unwrap();
        let recovered = baseline();
        assert_eq!(recovered[0].as_deref(), Some("verified"));
        assert_ne!(
            recovered[5], stable[5],
            "stable recovery records the replacement inode"
        );
        assert_eq!(
            store.load_usage().unwrap().len(),
            1,
            "metadata transitions never duplicate facts"
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_association_rejects_substitutions_and_unavailable_checks() {
        let metadata = |inode: &str| FileMetadata {
            r#type: "regular".into(),
            device: "7".into(),
            inode: inode.into(),
            size: "40".into(),
            mtime_ns: "123".into(),
        };
        assert!(stable_ingest_metadata(
            Some(metadata("1")),
            Some(metadata("1")),
            Some(metadata("1")),
            Some(metadata("1"))
        )
        .is_some());
        for position in 0..4 {
            let mut values = [
                Some(metadata("1")),
                Some(metadata("1")),
                Some(metadata("1")),
                Some(metadata("1")),
            ];
            values[position] = Some(metadata("2"));
            let [a, b, c, d] = values;
            assert!(stable_ingest_metadata(a, b, c, d).is_none());
            let mut values = [
                Some(metadata("1")),
                Some(metadata("1")),
                Some(metadata("1")),
                Some(metadata("1")),
            ];
            values[position] = None;
            let [a, b, c, d] = values;
            assert!(stable_ingest_metadata(a, b, c, d).is_none());
        }
    }

    mod header_identity {
        use super::*;

        const KEY: &[u8] = b"header-key-32-bytes-pad-pad-pad!";

        fn pi_header(id: &str) -> String {
            format!("{{\"type\":\"session\",\"version\":3,\"id\":\"{id}\",\"timestamp\":\"2026-10-09T00:00:00Z\"}}")
        }

        fn pi_usage(msg: &str, input: i64) -> String {
            format!("{{\"type\":\"message\",\"id\":\"{msg}\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{{\"role\":\"assistant\",\"usage\":{{\"input\":{input},\"output\":0,\"cacheRead\":0,\"cacheWrite\":0}}}}}}")
        }

        fn codex_header(id: &str) -> String {
            format!("{{\"type\":\"session_meta\",\"timestamp\":\"2026-10-09T00:00:00Z\",\"payload\":{{\"id\":\"{id}\"}}}}")
        }

        fn codex_count(total: i64, session: Option<&str>) -> String {
            let sid = session
                .map(|s| format!(",\"session_id\":\"{s}\""))
                .unwrap_or_default();
            format!("{{\"type\":\"event_msg\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"payload\":{{\"type\":\"token_count\"{sid},\"info\":{{\"total_token_usage\":{{\"input_tokens\":{total},\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0}}}}}}}}")
        }

        struct Fixture {
            dir: PathBuf,
            db: AnalyticsStore,
        }

        impl Fixture {
            fn new(name: &str) -> Self {
                let dir = std::env::temp_dir()
                    .join(format!("dendro-header-{name}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&dir);
                fs::create_dir_all(&dir).unwrap();
                let db = AnalyticsStore::open_path(&dir.join("a.duckdb"), "key").unwrap();
                Fixture { dir, db }
            }

            fn file(&self, name: &str, lines: &[String]) -> PathBuf {
                let path = self.dir.join(name);
                fs::write(
                    &path,
                    lines.iter().map(|l| format!("{l}\n")).collect::<String>(),
                )
                .unwrap();
                path
            }

            fn append(&self, path: &Path, lines: &[String]) {
                let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
                for l in lines {
                    writeln!(f, "{l}").unwrap();
                }
            }

            fn ingest(&self, harness: &str, path: &Path) {
                let id = format!("src-{}", path.file_name().unwrap().to_string_lossy());
                ingest_jsonl_with_key(&self.db, &id, harness, path, Some(KEY)).unwrap();
            }

            /// (sealed session, total tokens) per session.
            fn sessions(&self, harness: &str) -> std::collections::BTreeMap<String, i64> {
                let mut out = std::collections::BTreeMap::new();
                for u in self
                    .db
                    .load_usage()
                    .unwrap()
                    .into_iter()
                    .filter(|u| u.harness == harness)
                {
                    *out.entry(u.native_session).or_insert(0) +=
                        u.input_uncached + u.cache_read + u.cache_write + u.output;
                }
                out
            }

            fn sealed(&self, harness: &str, raw: &str) -> String {
                seal_session(Some(KEY), harness, raw)
            }

            fn warnings(&self) -> Vec<String> {
                self.db.warning_reasons().unwrap()
            }
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.dir);
            }
        }

        fn claude_usage(msg: &str, input: i64, at: Option<&str>) -> String {
            let ts = at
                .map(|t| format!(",\"timestamp\":\"{t}\""))
                .unwrap_or_default();
            format!("{{\"type\":\"assistant\",\"sessionId\":\"s\"{ts},\"message\":{{\"id\":\"{msg}\",\"usage\":{{\"input_tokens\":{input},\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}")
        }

        fn unknown_warnings(f: &Fixture) -> Vec<String> {
            f.warnings()
                .into_iter()
                .filter(|w| w.starts_with(UNKNOWN_RECORD_TYPE))
                .collect()
        }

        fn with_message_metadata(line: String, model: &str, field: &str, effort: &str) -> String {
            let mut value: Value = serde_json::from_str(&line).unwrap();
            value["message"]["model"] = model.into();
            value["message"][field] = effort.into();
            value.to_string()
        }

        fn model_rows(f: &Fixture) -> Vec<(Option<String>, Option<String>)> {
            let models = f.db.load_usage_models().unwrap();
            let mut usages = f.db.load_usage().unwrap();
            usages.sort_by_key(|usage| (usage.generation, usage.seq));
            usages
                .iter()
                .map(|usage| models.get(&usage.source_key).cloned().unwrap_or_default())
                .collect()
        }

        #[test]
        fn codex_model_effort_tracks_context_and_resumes_from_prefix() {
            let fresh = Fixture::new("codex-model-fresh");
            let split = Fixture::new("codex-model-split");
            let part1 = vec![
                r#"{"type":"session_meta","payload":{"id":"sku-session","model":"gpt-6.1","effort":"low"}}"#.into(),
                codex_count(10, None),
                r#"{"type":"turn_context","payload":{"model":"gpt-6.1-sol","collaboration_mode":{"settings":{"reasoning_effort":"high"}}}}"#.into(),
            ];
            let part2 = vec![
                codex_count(15, None),
                r#"{"type":"event_msg","payload":{"type":"model_selected","model":"gpt-6","reasoning_effort":"medium"}}"#.into(),
                codex_count(20, None),
                r#"{"type":"turn_context","payload":{"effort":"xhigh"}}"#.into(),
                codex_count(25, None),
            ];
            let whole = fresh.file("sku.jsonl", &[part1.clone(), part2.clone()].concat());
            fresh.ingest("codex", &whole);
            let file = split.file("sku.jsonl", &part1);
            split.ingest("codex", &file);
            // Resume with the context in the prior prefix and no metadata on
            // the next token_count. Prefix counters must not be reapplied.
            split.append(&file, &part2);
            split.ingest("codex", &file);
            split.ingest("codex", &file);
            assert_eq!(model_rows(&fresh), model_rows(&split));
            assert_eq!(
                model_rows(&split),
                [
                    (Some("gpt-6.1".into()), Some("low".into())),
                    (Some("gpt-6.1-sol".into()), Some("high".into())),
                    (Some("gpt-6".into()), Some("medium".into())),
                    (Some("gpt-6".into()), Some("xhigh".into())),
                ]
            );
            assert_eq!(split.sessions("codex").values().sum::<i64>(), 25);
        }

        #[test]
        fn pi_model_effort_tracks_changes_messages_and_resumes() {
            let f = Fixture::new("pi-model");
            let file = f.file(
                "sku.jsonl",
                &[
                    pi_header("sku-session"),
                    r#"{"type":"model_change","modelId":"grok-4"}"#.into(),
                    r#"{"type":"thinking_level_change","thinkingLevel":"medium"}"#.into(),
                    pi_usage("first", 10),
                ],
            );
            f.ingest("pi", &file);
            f.append(
                &file,
                &[
                    pi_usage("resumed", 20),
                    with_message_metadata(
                        pi_usage("override", 30),
                        "claude-opus-4.1",
                        "thinkingLevel",
                        "high",
                    ),
                    pi_usage("after-override", 40),
                    r#"{"type":"model_change","model":"gpt-6"}"#.into(),
                    r#"{"type":"thinking_level_change","thinkingLevel":"low"}"#.into(),
                    pi_usage("changed", 50),
                ],
            );
            f.ingest("pi", &file);
            assert_eq!(
                model_rows(&f),
                [
                    (Some("grok-4".into()), Some("medium".into())),
                    (Some("grok-4".into()), Some("medium".into())),
                    (Some("claude-opus-4.1".into()), Some("high".into())),
                    (Some("claude-opus-4.1".into()), Some("high".into())),
                    (Some("gpt-6".into()), Some("low".into())),
                ]
            );
        }

        #[test]
        fn claude_model_effort_is_per_message_and_keeps_usage_dedupe() {
            let f = Fixture::new("claude-model");
            let first = with_message_metadata(
                claude_usage("first", 10, None),
                "claude-opus-4.1",
                "effort",
                "high",
            );
            let file = f.file(
                "sku.jsonl",
                &[
                    first.clone(),
                    first,
                    claude_usage("unknown", 20, None),
                    with_message_metadata(
                        claude_usage("last", 30, None),
                        "claude-sonnet-4.5",
                        "reasoning_effort",
                        "medium",
                    ),
                ],
            );
            f.ingest("claude", &file);
            assert_eq!(
                model_rows(&f),
                [
                    (Some("claude-opus-4.1".into()), Some("high".into())),
                    (None, None),
                    (Some("claude-sonnet-4.5".into()), Some("medium".into())),
                ]
            );
        }

        #[test]
        fn usage_model_metadata_rejects_secrets_and_invalid_tokens() {
            for token in [
                "",
                " ",
                "claude/opus",
                "gpt model",
                "éffort",
                "sk-model-secret-canary",
                "ghp_model-secret-canary",
                "Bearer model-secret-canary",
            ] {
                assert!(!safe_attribution_token(token));
            }
            assert!(!safe_attribution_token(&"a".repeat(65)));
            assert!(safe_attribution_token(&"a".repeat(64)));
            assert!(safe_attribution_token("GPT-6.1_sol"));

            let f = Fixture::new("model-privacy");
            for harness in ["codex", "pi", "claude"] {
                let lines = match harness {
                    "codex" => vec![
                        codex_header("session"),
                        r#"{"type":"turn_context","payload":{"model":"gpt-6","effort":"high"}}"#.into(),
                        r#"{"type":"turn_context","payload":{"model":"sk-model-secret-canary","effort":"ghp_effort-secret-canary"}}"#.into(),
                        codex_count(10, None),
                    ],
                    "pi" => vec![
                        pi_header("session"),
                        r#"{"type":"model_change","modelId":"gpt-6"}"#.into(),
                        r#"{"type":"thinking_level_change","thinkingLevel":"high"}"#.into(),
                        r#"{"type":"model_change","modelId":"sk-model-secret-canary"}"#.into(),
                        r#"{"type":"thinking_level_change","thinkingLevel":"ghp_effort-secret-canary"}"#.into(),
                        pi_usage("message", 10),
                    ],
                    _ => vec![with_message_metadata(
                        claude_usage("message", 10, None),
                        "sk-model-secret-canary",
                        "effort",
                        "ghp_effort-secret-canary",
                    )],
                };
                let file = f.file(&format!("{harness}.jsonl"), &lines);
                f.ingest(harness, &file);
            }
            assert_eq!(f.db.load_usage().unwrap().len(), 3);
            assert!(f.db.load_usage_models().unwrap().is_empty());
        }

        #[test]
        fn replacement_generation_drops_previous_model_context() {
            let f = Fixture::new("model-generation");
            let file = f.file(
                "sku.jsonl",
                &[
                    codex_header("session"),
                    r#"{"type":"turn_context","payload":{"model":"gpt-6","effort":"high"}}"#.into(),
                    codex_count(10, None),
                ],
            );
            f.ingest("codex", &file);
            fs::write(
                &file,
                format!(
                    "{}\n{}\n",
                    codex_header("new-session"),
                    codex_count(5, None)
                ),
            )
            .unwrap();
            f.ingest("codex", &file);
            assert_eq!(
                model_rows(&f),
                [(Some("gpt-6".into()), Some("high".into())), (None, None)]
            );
        }

        #[test]
        fn an_unknown_claude_record_warns_beside_malformed_lines_qa_fixture() {
            // QA's six lines: valid 10, malformed JSON, invalid UTF-8, an
            // invented type, valid 20, no timestamp 5.
            let f = Fixture::new("unknown-qa");
            let path = f.dir.join("c.jsonl");
            let mut bytes = Vec::new();
            for line in [
                claude_usage("m1", 10, Some("2026-10-09T00:00:01Z")).into_bytes(),
                b"{not json".to_vec(),
                vec![0xff, 0xfe, b'{', b'}'],
                b"{\"type\":\"qa_unknown_record_version_999\",\"timestamp\":\"2026-10-09T00:00:02Z\"}".to_vec(),
                claude_usage("m2", 20, Some("2026-10-09T00:00:03Z")).into_bytes(),
                claude_usage("m3", 5, None).into_bytes(),
            ] {
                bytes.extend(line);
                bytes.push(b'\n');
            }
            fs::write(&path, bytes).unwrap();
            f.ingest("claude", &path);
            let mut reasons = f.warnings();
            reasons.sort();
            assert_eq!(
                reasons,
                [
                    "coverage-partial generation=1",
                    "coverage=partial projected=3 unprojected=3 held_tail=0 edges=0 (unknown_kind=1 malformed=2)",
                    "invalid-utf8",
                    "malformed-json",
                    "unknown-record-type: qa_unknown_record_version_999"
                ]
            );
            let usage = f.db.load_usage().unwrap();
            let timed: i64 = usage
                .iter()
                .filter(|u| u.ts.is_some())
                .map(|u| u.input_uncached)
                .sum();
            let untimed: i64 = usage
                .iter()
                .filter(|u| u.ts.is_none())
                .map(|u| u.input_uncached)
                .sum();
            assert_eq!((timed, untimed), (30, 5));
        }

        #[test]
        fn each_harness_warns_once_per_file_and_unknown_type() {
            let f = Fixture::new("unknown-parity");
            let unknown = |kind: &str| {
                format!("{{\"type\":\"{kind}\",\"timestamp\":\"2026-10-09T00:00:02Z\"}}")
            };
            let c = f.file(
                "c.jsonl",
                &[
                    claude_usage("m1", 1, Some("2026-10-09T00:00:01Z")),
                    unknown("future_kind"),
                    unknown("future_kind"),
                    "{\"timestamp\":\"2026-10-09T00:00:03Z\"}".to_string(),
                ],
            );
            let x = f.file(
                "x.jsonl",
                &[
                    codex_header("cx"),
                    unknown("future_kind"),
                    codex_count(4, None),
                ],
            );
            let p = f.file(
                "p.jsonl",
                &[pi_header("pi"), unknown("future_kind"), pi_usage("a", 2)],
            );
            f.ingest("claude", &c);
            f.ingest("codex", &x);
            f.ingest("pi", &p);
            let mut found = unknown_warnings(&f);
            found.sort();
            // Claude: the type once (not per line) and one missing-type record.
            assert_eq!(
                found,
                [
                    "unknown-record-type",
                    "unknown-record-type: future_kind",
                    "unknown-record-type: future_kind",
                    "unknown-record-type: future_kind",
                ]
            );
            // Known records still count beside unknown ones.
            assert_eq!(f.sessions("codex").values().sum::<i64>(), 4);
            assert_eq!(f.sessions("pi").values().sum::<i64>(), 2);
            // Appending the same unknown type later adds no warning.
            f.append(&c, &[unknown("future_kind"), unknown("other_kind")]);
            f.ingest("claude", &c);
            let after = unknown_warnings(&f);
            assert_eq!(after.len(), found.len() + 1);
            assert!(after.contains(&"unknown-record-type: other_kind".to_string()));
        }

        /// One Claude assistant line: message id, session, time offset in
        /// seconds, content blocks as raw JSON text, usage input tokens.
        fn chunk(msg: &str, session: &str, at: u32, blocks: &[String], input: i64) -> String {
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"{session}\",\"timestamp\":\"2026-10-09T00:00:{at:02}Z\",\"message\":{{\"id\":\"{msg}\",\"content\":[{}],\"usage\":{{\"input_tokens\":{input},\"output_tokens\":0,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}",
                blocks.join(",")
            )
        }

        fn tool_use(id: &str, name: &str, input: &str) -> String {
            format!(
                "{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"{name}\",\"input\":{input}}}"
            )
        }

        /// A user line carrying tool results, as real Claude logs record them.
        fn results(session: &str, at: u32, outcomes: &[(&str, &str)]) -> String {
            let blocks: Vec<String> = outcomes
                .iter()
                .map(|(id, is_error)| {
                    let flag = if is_error.is_empty() {
                        String::new()
                    } else {
                        format!(",\"is_error\":{is_error}")
                    };
                    format!("{{\"type\":\"tool_result\",\"tool_use_id\":\"{id}\",\"content\":\"x\"{flag}}}")
                })
                .collect();
            format!(
                "{{\"type\":\"user\",\"sessionId\":\"{session}\",\"timestamp\":\"2026-10-09T00:00:{at:02}Z\",\"message\":{{\"role\":\"user\",\"content\":[{}]}}}}",
                blocks.join(",")
            )
        }

        /// (seq, failed) of every stored tool call, in order.
        fn calls(f: &Fixture) -> Vec<(i64, Option<bool>)> {
            let mut out: Vec<_> =
                f.db.load_tools()
                    .unwrap()
                    .into_iter()
                    .map(|t| (t.seq, t.failed))
                    .collect();
            out.sort();
            out
        }

        #[test]
        fn streamed_copies_keep_each_distinct_tool_once_and_usage_once_35() {
            let f = Fixture::new("stream-tools");
            let read = tool_use("t1", "Read", "{\"p\":1}");
            let c = f.file(
                "c.jsonl",
                &[
                    chunk("m1", "s", 1, std::slice::from_ref(&read), 5),
                    chunk("m1", "s", 2, &[tool_use("t2", "Write", "{\"p\":2}")], 5),
                    chunk("m1", "s", 3, &[tool_use("t3", "Read", "{\"p\":3}")], 5),
                    chunk("m1", "s", 4, &[read], 5),
                ],
            );
            f.ingest("claude", &c);
            assert_eq!(
                f.db.load_usage().unwrap().len(),
                1,
                "usage dedupe unchanged"
            );
            let tools = f.db.load_tools().unwrap();
            assert_eq!(tools.len(), 3, "a streamed repeat of t1 is the same call");
            assert_eq!(tools.iter().filter(|t| t.structured_write).count(), 1);
            f.ingest("claude", &c);
            assert_eq!(
                f.db.load_tools().unwrap().len(),
                3,
                "identical rerun adds nothing"
            );
        }

        #[test]
        fn tool_outcomes_come_only_from_matching_results_37() {
            let f = Fixture::new("results");
            let uses: Vec<String> = ["a", "b", "c", "d", "e", "f", "g"]
                .iter()
                .map(|id| tool_use(id, "Read", "{\"p\":1}"))
                .collect();
            let mut old_shape = tool_use("g", "Read", "{\"p\":1}");
            old_shape.insert_str(old_shape.len() - 1, ",\"is_error\":true");
            let c = f.file(
                "c.jsonl",
                &[
                    chunk("m1", "s", 1, &uses[..6], 1),
                    chunk("m2", "s", 2, &[old_shape], 1),
                    results(
                        "s",
                        3,
                        &[
                            ("a", "true"),
                            ("b", "false"),
                            ("c", ""),
                            ("d", "\"yes\""),
                            ("f", "true"),
                            ("f", "false"),
                            ("z", "true"),
                        ],
                    ),
                    // The same id in another session never settles this call.
                    results("other", 4, &[("e", "true")]),
                ],
            );
            f.ingest("claude", &c);
            let got: Vec<Option<bool>> = calls(&f).into_iter().map(|(_, failed)| failed).collect();
            assert_eq!(
                got,
                [
                    Some(true),  // a: true
                    Some(false), // b: false
                    None,        // c: absent
                    None,        // d: not a boolean
                    None,        // e: only another session's result
                    None,        // f: disagreeing results
                    None,        // g: is_error on tool_use is not an outcome; no result
                ],
                "the orphan result z creates no call"
            );
        }

        #[test]
        fn rejected_records_yield_no_tool_facts_36() {
            let f = Fixture::new("rejected-tools");
            let mut lines = vec![chunk(
                "m1",
                "s",
                1,
                &[tool_use("ok", "Read", "{\"p\":1}")],
                1,
            )];
            for n in 0..3 {
                lines.push(format!(
                    "{{\"type\":\"future_kind\",\"sessionId\":\"s\",\"timestamp\":\"2026-10-09T00:00:0{}Z\",\"message\":{{\"id\":\"x{n}\",\"content\":[{}]}}}}",
                    n + 2,
                    tool_use(&format!("u{n}"), "Read", "{\"p\":1}")
                ));
            }
            lines.push(format!(
                "{{\"type\":\"assistant\",\"message\":{{\"content\":[{}]",
                tool_use("broken", "Read", "1")
            ));
            let c = f.file("c.jsonl", &lines);
            f.ingest("claude", &c);
            assert_eq!(
                f.db.load_tools().unwrap().len(),
                1,
                "only the known record's call"
            );
        }

        /// The same bytes ingested at once and in parts give the same calls.
        fn split_equals_fresh(name: &str, parts: &[&[String]]) -> Vec<(i64, Option<bool>)> {
            let all: Vec<String> = parts.iter().flat_map(|p| p.iter().cloned()).collect();
            let fresh = Fixture::new(&format!("{name}-fresh"));
            let whole = fresh.file("c.jsonl", &all);
            fresh.ingest("claude", &whole);
            let split = Fixture::new(&format!("{name}-split"));
            let file = split.file("c.jsonl", parts[0]);
            split.ingest("claude", &file);
            for part in &parts[1..] {
                split.append(&file, part);
                split.ingest("claude", &file);
            }
            split.ingest("claude", &file);
            assert_eq!(
                calls(&fresh),
                calls(&split),
                "{name}: fresh and resumed agree"
            );
            calls(&split)
        }

        #[test]
        fn appended_results_settle_and_unsettle_like_a_fresh_ingest_37() {
            let uses: Vec<String> = ["a", "b", "c"]
                .iter()
                .map(|id| tool_use(id, "Read", "{\"p\":1}"))
                .collect();
            let part1 = vec![chunk("m1", "s", 1, &uses, 1)];
            let part2 = vec![results(
                "s",
                2,
                &[("a", "true"), ("b", "true"), ("c", "true")],
            )];
            let part3 = vec![results("s", 3, &[("b", "false")])];
            let settled = split_equals_fresh("append", &[&part1, &part2]);
            assert!(settled.iter().all(|(_, failed)| *failed == Some(true)));
            // A later disagreeing result turns a failure back to unknown.
            let conflicted = split_equals_fresh("conflict", &[&part1, &part2, &part3]);
            let got: Vec<_> = conflicted.iter().map(|(_, failed)| *failed).collect();
            assert_eq!(got, [Some(true), None, Some(true)]);
            // A result arriving before its call's line is appended is kept.
            let early = split_equals_fresh("result-first", &[&part2, &part1]);
            assert!(early.iter().all(|(_, failed)| *failed == Some(true)));
        }

        #[test]
        fn a_replaced_file_reads_its_new_generation_whole_37() {
            let f = Fixture::new("replace-tools");
            let c = f.file(
                "c.jsonl",
                &[chunk(
                    "m1",
                    "s",
                    1,
                    &[tool_use("a", "Read", "{\"p\":1}")],
                    1,
                )],
            );
            f.ingest("claude", &c);
            fs::write(
                &c,
                format!(
                    "{}\n{}\n",
                    chunk("m9", "s", 5, &[tool_use("a", "Read", "{\"p\":1}")], 1),
                    results("s", 6, &[("a", "true")])
                ),
            )
            .unwrap();
            f.ingest("claude", &c);
            let tools = f.db.load_tools().unwrap();
            let gens: Vec<(i64, Option<bool>)> =
                tools.iter().map(|t| (t.generation, t.failed)).collect();
            assert!(gens.contains(&(1, None)), "generation 1 is kept as it was");
            assert!(
                gens.contains(&(2, Some(true))),
                "generation 2 is settled on its own"
            );
        }

        #[test]
        fn object_inputs_match_only_when_written_the_same_q4() {
            let f = Fixture::new("fingerprints");
            let raw = |id: &str, input: &str| {
                format!(
                    "{{\"type\":\"tool_use\",\"id\":\"{id}\",\"name\":\"Read\",\"input\":{input}}}"
                )
            };
            let c = f.file(
                "c.jsonl",
                &[chunk(
                    "m1",
                    "s",
                    1,
                    &[
                        raw("same1", "{\"path\":\"/a\",\"n\":1}"),
                        raw("same2", "  {\"path\":\"/a\",\"n\":1}  "),
                        raw("other", "{\"path\":\"/b\",\"n\":1}"),
                        raw("inner", "{\"path\": \"/a\",\"n\":1}"),
                        raw("order", "{\"n\":1,\"path\":\"/a\"}"),
                        raw("text", "\"  body  \""),
                    ],
                    1,
                )],
            );
            f.ingest("claude", &c);
            let tools = f.db.load_tools().unwrap();
            let fp = |seq_index: i64| {
                tools
                    .iter()
                    .find(|t| t.seq % 100 == seq_index)
                    .and_then(|t| t.fingerprint.clone())
            };
            assert!(
                tools.iter().all(|t| t.fingerprint.is_some()),
                "every object input is fingerprinted"
            );
            assert_eq!(fp(0), fp(1), "outer whitespace only");
            assert_ne!(fp(0), fp(2), "different input");
            assert_ne!(fp(0), fp(3), "interior whitespace is not normalized");
            assert_ne!(fp(0), fp(4), "key order is not normalized");
            assert_eq!(
                fp(5),
                Some(tool_fingerprint(KEY, "Read", Some("  body  ")).unwrap()),
                "a string input keeps its body fingerprint"
            );
        }

        #[test]
        fn an_unknown_type_name_never_shows_secret_or_odd_text() {
            let f = Fixture::new("unknown-secret");
            let c = f.file(
                "c.jsonl",
                &[
                    "{\"type\":\"sk-ant-api03-ZZTYPEsecretvalue\"}".to_string(),
                    "{\"type\":\"has space\"}".to_string(),
                    format!("{{\"type\":\"{}\"}}", "a".repeat(65)),
                    "{\"type\":7}".to_string(),
                ],
            );
            f.ingest("claude", &c);
            let found = unknown_warnings(&f);
            assert_eq!(found.len(), 2, "{found:?}");
            assert!(found.iter().all(|w| !w.contains("ZZTYPEsecretvalue")));
            assert!(found.contains(&"unknown-record-type: [redacted]".to_string()));
            assert!(found.contains(&"unknown-record-type".to_string()));
        }

        #[test]
        fn pi_sessions_come_from_line_one_and_never_collapse() {
            let f = Fixture::new("pi");
            let a = f.file(
                "a.jsonl",
                &[
                    pi_header("native-pi-1"),
                    pi_usage("same", 10),
                    pi_usage("same", 10),
                ],
            );
            let b = f.file("b.jsonl", &[pi_header("native-pi-2"), pi_usage("same", 20)]);
            f.ingest("pi", &a);
            f.ingest("pi", &b);
            let sessions = f.sessions("pi");
            assert_eq!(
                sessions.get(&f.sealed("pi", "native-pi-1")),
                Some(&10),
                "in-session duplicate counted once"
            );
            assert_eq!(
                sessions.get(&f.sealed("pi", "native-pi-2")),
                Some(&20),
                "same local id, other session"
            );
            assert_eq!(sessions.values().sum::<i64>(), 30);
            assert!(!sessions.contains_key(&f.sealed("pi", "pi-session")));
        }

        #[test]
        fn codex_sessions_come_from_session_meta_with_reset_arithmetic_unchanged() {
            let f = Fixture::new("codex");
            let a = f.file(
                "a.jsonl",
                &[
                    codex_header("native-codex-1"),
                    codex_count(10, None),
                    codex_count(5, None),
                ],
            );
            let b = f.file(
                "b.jsonl",
                &[codex_header("native-codex-2"), codex_count(20, None)],
            );
            f.ingest("codex", &a);
            f.ingest("codex", &b);
            let sessions = f.sessions("codex");
            assert_eq!(
                sessions.get(&f.sealed("codex", "native-codex-1")),
                Some(&15),
                "10, then reset 5"
            );
            assert_eq!(
                sessions.get(&f.sealed("codex", "native-codex-2")),
                Some(&20)
            );
            assert_eq!(sessions.values().sum::<i64>(), 35);
            let reasons: Vec<_> =
                f.db.load_usage()
                    .unwrap()
                    .into_iter()
                    .filter_map(|u| u.predecessor_reason)
                    .collect();
            assert!(
                reasons.contains(&"reset".to_string()) && reasons.contains(&"baseline".to_string()),
                "{reasons:?}"
            );
        }

        #[test]
        fn a_missing_or_malformed_header_uses_a_per_file_fallback_and_is_never_rescued() {
            for (harness, later) in [
                ("pi", pi_header("late-id")),
                ("codex", codex_header("late-id")),
            ] {
                let f = Fixture::new(&format!("missing-{harness}"));
                let usage = |t| {
                    if harness == "pi" {
                        pi_usage("m", t)
                    } else {
                        codex_count(t, Some("late-id"))
                    }
                };
                let a = f.file("a.jsonl", &[usage(4), later.clone(), usage(6)]);
                let b = f.file("b.jsonl", &["not json".to_string(), usage(9)]);
                f.ingest(harness, &a);
                f.ingest(harness, &b);
                let sessions = f.sessions(harness);
                let fa = f.sealed(harness, &format!("{harness}-file:src-a.jsonl"));
                let fb = f.sealed(harness, &format!("{harness}-file:src-b.jsonl"));
                assert!(
                    sessions.contains_key(&fa) && sessions.contains_key(&fb),
                    "{harness}: {sessions:?}"
                );
                assert_eq!(
                    sessions.len(),
                    2,
                    "{harness}: files never merge, the late id never rescues"
                );
                assert!(!sessions.contains_key(&f.sealed(harness, "late-id")));
                assert_eq!(
                    f.warnings()
                        .iter()
                        .filter(|w| *w == "missing session header")
                        .count(),
                    2,
                    "{harness}"
                );
            }
        }

        #[test]
        fn a_later_conflicting_header_or_codex_id_warns_and_keeps_the_first() {
            let f = Fixture::new("conflict");
            let p = f.file(
                "p.jsonl",
                &[
                    pi_header("first"),
                    pi_usage("a", 3),
                    pi_header("first"),
                    pi_header("second"),
                    pi_usage("b", 4),
                ],
            );
            let c = f.file(
                "c.jsonl",
                &[
                    codex_header("first"),
                    codex_count(3, Some("other")),
                    codex_count(7, Some("first")),
                ],
            );
            f.ingest("pi", &p);
            f.ingest("codex", &c);
            assert_eq!(
                f.sessions("pi"),
                [(f.sealed("pi", "first"), 7)].into_iter().collect()
            );
            assert_eq!(
                f.sessions("codex"),
                [(f.sealed("codex", "first"), 7)].into_iter().collect()
            );
            let conflicts = f
                .warnings()
                .iter()
                .filter(|w| *w == "conflicting session header")
                .count();
            assert_eq!(
                conflicts, 2,
                "one per real conflict; a same-id repeat is not one"
            );
        }

        #[test]
        fn a_conflict_appended_after_ingest_keeps_earlier_facts_and_adds_only_new_tokens() {
            let f = Fixture::new("append");
            let p = f.file("p.jsonl", &[pi_header("first"), pi_usage("a", 10)]);
            f.ingest("pi", &p);
            let before = f.db.load_usage().unwrap();
            f.append(&p, &[pi_header("second"), pi_usage("b", 5)]);
            f.ingest("pi", &p);
            let after = f.db.load_usage().unwrap();
            assert_eq!(after.len(), 2);
            assert_eq!(
                after[0].source_key, before[0].source_key,
                "earlier fact untouched"
            );
            assert_eq!(
                f.sessions("pi"),
                [(f.sealed("pi", "first"), 15)].into_iter().collect(),
                "exactly +5, same session"
            );
            assert!(f
                .warnings()
                .contains(&"conflicting session header".to_string()));
            // Replacement with a new header: new generation, new session.
            fs::write(
                &p,
                format!("{}\n{}\n", pi_header("replaced"), pi_usage("c", 7)),
            )
            .unwrap();
            f.ingest("pi", &p);
            let sessions = f.sessions("pi");
            assert_eq!(sessions.get(&f.sealed("pi", "replaced")), Some(&7));
            let generations: std::collections::BTreeSet<_> =
                f.db.load_usage()
                    .unwrap()
                    .iter()
                    .map(|u| u.generation)
                    .collect();
            assert_eq!(generations.len(), 2, "replacement is a new generation");
        }

        /// A Pi assistant message with tool calls: (id, name, raw JSON arguments).
        fn pi_calls(msg: &str, at: u32, calls: &[(&str, &str, &str)]) -> String {
            let blocks: Vec<String> = calls
                .iter()
                .map(|(id, name, args)| {
                    format!("{{\"type\":\"toolCall\",\"id\":\"{id}\",\"name\":\"{name}\",\"arguments\":{args}}}")
                })
                .collect();
            format!(
                "{{\"type\":\"message\",\"id\":\"{msg}\",\"timestamp\":\"2026-10-09T00:00:{at:02}Z\",\"message\":{{\"role\":\"assistant\",\"content\":[{}],\"usage\":{{\"input\":1,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0}}}}}}",
                blocks.join(",")
            )
        }

        /// A Pi toolResult message; `is_error` is raw JSON, or empty to omit it.
        fn pi_result(at: u32, id: &str, is_error: &str) -> String {
            let flag = if is_error.is_empty() {
                String::new()
            } else {
                format!(",\"isError\":{is_error}")
            };
            format!(
                "{{\"type\":\"message\",\"id\":\"r-{id}-{at}\",\"timestamp\":\"2026-10-09T00:00:{at:02}Z\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"{id}\",\"toolName\":\"read\",\"content\":[{{\"type\":\"text\",\"text\":\"x\"}}]{flag}}}}}"
            )
        }

        #[test]
        fn pi_tool_calls_are_settled_by_their_tool_results_q5() {
            let f = Fixture::new("pi-tools");
            let read = |id: &'static str| (id, "read", "{\"path\":\"/a\"}");
            let p = f.file(
                "p.jsonl",
                &[
                    pi_header("pi-s"),
                    pi_calls("m1", 1, &[read("a"), read("b"), read("c"), read("d")]),
                    pi_calls("m2", 2, &[read("e"), read("a")]),
                    pi_result(3, "a", "true"),
                    pi_result(3, "b", "false"),
                    pi_result(3, "c", ""),
                    pi_result(3, "e", "true"),
                    pi_result(3, "e", "false"),
                    pi_result(3, "orphan", "true"),
                ],
            );
            f.ingest("pi", &p);
            let got: Vec<Option<bool>> = calls(&f).into_iter().map(|(_, failed)| failed).collect();
            // a true; b false; c isError absent; d no result; e disagreeing.
            // The repeated id a is the same call; the orphan creates none.
            assert_eq!(got, [Some(true), Some(false), None, None, None]);
            let tools = f.db.load_tools().unwrap();
            assert!(tools
                .iter()
                .all(|t| t.harness == "pi" && t.fingerprint.is_some()));
            assert_eq!(
                tools[0].native_session,
                f.sealed("pi", "pi-s"),
                "the call joins the file's K10 session"
            );
            assert_eq!(f.db.load_usage().unwrap().len(), 2, "usage unchanged");
        }

        #[test]
        fn pi_write_and_edit_are_structured_writes_bash_and_read_are_not_q5() {
            let f = Fixture::new("pi-writes");
            let p = f.file(
                "p.jsonl",
                &[
                    pi_header("pi-w"),
                    pi_calls(
                        "m1",
                        1,
                        &[
                            ("w", "write", "{\"path\":\"/a\"}"),
                            ("e", "edit", "{\"path\":\"/a\"}"),
                            ("b", "bash", "{\"command\":\"ls\"}"),
                            ("r", "read", "{\"path\":\"/a\"}"),
                        ],
                    ),
                ],
            );
            f.ingest("pi", &p);
            let writes: Vec<String> =
                f.db.load_tools()
                    .unwrap()
                    .into_iter()
                    .filter(|t| t.structured_write)
                    .map(|t| t.name)
                    .collect();
            assert_eq!(writes, ["write", "edit"]);
        }

        #[test]
        fn pi_results_appended_later_match_a_fresh_ingest_q5() {
            let read = |id: &'static str| (id, "read", "{\"path\":\"/a\"}");
            let header = vec![
                pi_header("pi-x"),
                pi_calls("m1", 1, &[read("a"), read("b"), read("c")]),
            ];
            let results = vec![
                pi_result(2, "a", "true"),
                pi_result(2, "b", "true"),
                pi_result(2, "c", "true"),
            ];
            let conflict = vec![pi_result(3, "b", "false")];
            let all: Vec<String> = header
                .iter()
                .chain(&results)
                .chain(&conflict)
                .cloned()
                .collect();
            let fresh = Fixture::new("pi-fresh");
            let whole = fresh.file("p.jsonl", &all);
            fresh.ingest("pi", &whole);
            let split = Fixture::new("pi-split");
            let file = split.file("p.jsonl", &header);
            split.ingest("pi", &file);
            split.append(&file, &results);
            split.ingest("pi", &file);
            assert!(calls(&split)
                .iter()
                .all(|(_, failed)| *failed == Some(true)));
            split.append(&file, &conflict);
            split.ingest("pi", &file);
            assert_eq!(calls(&fresh), calls(&split));
            let got: Vec<_> = calls(&split)
                .into_iter()
                .map(|(_, failed)| failed)
                .collect();
            assert_eq!(
                got,
                [Some(true), None, Some(true)],
                "a late conflict is unknown"
            );
        }

        #[test]
        fn codex_partial_replay_and_unsupported_append_track_committed_prefix() {
            let f = Fixture::new("codex-prefix");
            let command = r#"{"type":"event_msg","timestamp":"2026-10-09T00:00:02Z","payload":{"type":"item_completed","item":{"type":"CommandExecution","command":["probe"],"exit_code":1}}}"#.to_string();
            let p = f.file(
                "x.jsonl",
                &[codex_header("cx"), codex_count(9, None), command.clone()],
            );
            f.ingest("codex", &p);
            assert_eq!(f.db.load_codex_observations().unwrap().len(), 1);
            assert!(f.db.load_source_coverage().unwrap()[0].complete);
            let before = f.db.source_state("src-x.jsonl").unwrap();
            let mut tail = fs::OpenOptions::new().append(true).open(&p).unwrap();
            write!(tail, "{command}").unwrap();
            drop(tail);
            f.ingest("codex", &p);
            assert_eq!(f.db.source_state("src-x.jsonl").unwrap(), before);
            assert_eq!(f.db.load_codex_observations().unwrap().len(), 1);
            let mut tail = fs::OpenOptions::new().append(true).open(&p).unwrap();
            writeln!(tail).unwrap();
            drop(tail);
            f.ingest("codex", &p);
            f.ingest("codex", &p);
            assert_eq!(f.db.load_codex_observations().unwrap().len(), 2);
            assert_eq!(
                f.db.load_usage().unwrap().len(),
                1,
                "prefix usage not recounted"
            );
            f.append(&p, &["malformed".into()]);
            f.ingest("codex", &p);
            assert!(!f.db.load_source_coverage().unwrap()[0].complete);
            assert_eq!(
                f.db.load_codex_observations().unwrap().len(),
                2,
                "valid prefix remains visible"
            );
            fs::write(&p, format!("{}\n{command}\n", codex_header("cx"))).unwrap();
            f.ingest("codex", &p);
            let facts = f.db.load_codex_observations().unwrap();
            assert_eq!(facts.len(), 1, "obsolete generation excluded");
            assert_eq!(facts[0].fact.generation, 2);
            assert!(f.db.load_source_coverage().unwrap()[0].complete);
        }

        #[test]
        fn reader_coverage_never_assigns_a_multisession_claude_source_to_the_first_session() {
            let f = Fixture::new("claude-reader-identity");
            let p = f.file(
                "x.jsonl",
                &[
                    r#"{"type":"user","sessionId":"first","message":{"content":"one"}}"#.into(),
                    r#"{"type":"user","sessionId":"second","message":{"content":"two"}}"#.into(),
                ],
            );
            f.ingest("claude", &p);
            let source = &f.db.load_source_coverage().unwrap()[0];
            assert!(
                source.complete,
                "prefix processing is independent of linkage"
            );
            assert!(
                source.native_session.is_none(),
                "no guessed source attribution"
            );
        }

        #[test]
        fn each_codex_file_says_once_that_its_tool_calls_are_not_read_q6() {
            let f = Fixture::new("codex-not-read");
            let x = f.file("x.jsonl", &[codex_header("cx"), codex_count(4, None)]);
            let y = f.file("y.jsonl", &[codex_header("cy"), codex_count(2, None)]);
            f.ingest("codex", &x);
            f.ingest("codex", &y);
            f.append(&x, &[codex_count(6, None)]);
            f.ingest("codex", &x);
            f.ingest("codex", &x);
            let notes = f
                .warnings()
                .into_iter()
                .filter(|w| w == CODEX_TOOLS_NOT_READ)
                .count();
            assert_eq!(
                notes, 0,
                "Codex files now route through ToolScan and emit no tools-not-read warning"
            );
            assert!(f.db.load_tools().unwrap().is_empty(), "no Codex tool facts");
        }

        #[test]
        fn a_zero_usage_file_records_its_header_session_for_discovery() {
            let f = Fixture::new("zero");
            let p = f.file("p.jsonl", &[pi_header("idle-session")]);
            f.ingest("pi", &p);
            let sources = f.db.load_sources().unwrap();
            let row = sources.iter().find(|s| s.0 == "src-p.jsonl").unwrap();
            assert_eq!(
                row.4.as_deref(),
                Some(f.sealed("pi", "idle-session").as_str())
            );
            assert!(f.db.load_usage().unwrap().is_empty());
        }

        #[test]
        fn a_secret_shaped_header_id_is_sealed_and_distinct() {
            let f = Fixture::new("secret");
            let a = f.file(
                "a.jsonl",
                &[pi_header("sk-ant-ZZHDRaaaa"), pi_usage("m", 1)],
            );
            let b = f.file(
                "b.jsonl",
                &[pi_header("sk-ant-ZZHDRbbbb"), pi_usage("m", 2)],
            );
            f.ingest("pi", &a);
            f.ingest("pi", &b);
            let sessions = f.sessions("pi");
            assert_eq!(sessions.len(), 2);
            assert!(sessions
                .keys()
                .all(|k| k.contains("[redacted]") && !k.contains("ZZHDR")));
        }
    }

    fn store() -> AnalyticsStore {
        AnalyticsStore::open_in_memory("kid").unwrap()
    }

    fn write(path: &Path, body: &str) {
        let mut file = File::create(path).unwrap();
        file.write_all(body.as_bytes()).unwrap();
    }

    /// Directory on a filesystem `platform_v1` admits. `/tmp` is often tmpfs, which
    /// is refused, and umask 0022 would otherwise leave the directory at 0755.
    pub(super) struct AdmittedTestDir {
        path: PathBuf,
        #[cfg(windows)]
        _root: Option<dendro_core::platform_v1::PrivateRoot>,
    }

    impl AdmittedTestDir {
        pub(super) fn new(label: &str) -> Self {
            #[cfg(windows)]
            {
                let root = dendro_core::platform_v1::create_user_private_root_with_choice(
                    &format!("{label}-"),
                    &dendro_core::platform_v1::StorageRootChoice::UserProfile,
                )
                .expect("explicit UserProfile staged ingest fixture");
                let path = root.path().to_path_buf();
                Self {
                    path,
                    _root: Some(root),
                }
            }
            #[cfg(not(windows))]
            {
                let preferred =
                    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
                // `..` is a ParentDir component, which platform_v1 refuses.
                let base = if fs::create_dir_all(&preferred).is_ok() {
                    fs::canonicalize(&preferred).unwrap_or(preferred)
                } else {
                    std::env::temp_dir()
                };
                let path = base.join(format!("{label}-{}", std::process::id()));
                let _ = fs::remove_dir_all(&path);
                fs::create_dir_all(&path).expect("admitted test directory");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
                        .expect("mode 0700 test directory");
                }
                Self { path }
            }
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for AdmittedTestDir {
        fn drop(&mut self) {
            #[cfg(windows)]
            drop(self._root.take());
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// Opens the staged database, then forces mode 0o600 when umask left it wider.
    pub(super) fn open_test_analytics(db_path: &Path) -> AnalyticsStore {
        let store = AnalyticsStore::open_path(db_path, "key").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(db_path).unwrap().permissions().mode() & 0o777;
            if mode != 0o600 {
                fs::set_permissions(db_path, fs::Permissions::from_mode(0o600))
                    .expect("mode 0600 test database");
            }
        }
        store
    }

    #[test]
    fn native_command_inputs_outputs_and_metadata_leave_no_canary_in_wal() {
        let dir = std::env::temp_dir().join(format!("dendro-command-wal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("codex.jsonl");
        let raw = r#"{"type":"session_meta","payload":{"id":"session"}}
{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","command":["sk-FAKE40A","CONTENT40_ARGS"],"exit_code":1,"stdout":"CONTENT40_STDOUT","stderr":"CONTENT40_STDERR","prompt":"CONTENT40_PROMPT","other":"CONTENT40_EXTRA"}}}
"#;
        fs::write(&path, raw).unwrap();
        let db = dir.join("analytics.duckdb");
        let store = AnalyticsStore::open_path(&db, "synthetic-key-id").unwrap();
        ingest_jsonl_with_key(
            &store,
            "source",
            "codex",
            &path,
            Some(b"QA40_SYNTHETIC_KEY_A_NOT_A_CREDENTIAL"),
        )
        .unwrap();
        assert_eq!(store.load_codex_observations().unwrap().len(), 1);
        assert!(store.load_source_coverage().unwrap()[0].complete);
        let wal = dir.join("analytics.duckdb.wal");
        assert!(
            fs::metadata(&wal).unwrap().len() > 0,
            "nonvacuous pre-checkpoint WAL"
        );
        // Native DuckDB holds its WAL exclusively on Windows. Live WAL byte
        // visibility is unverified there; decoded and closed-database scans
        // below remain required. Unix also inspects the live WAL bytes.
        #[cfg(not(windows))]
        let bytes = fs::read(&wal).unwrap();
        #[cfg(not(windows))]
        assert!(!bytes.is_empty(), "nonvacuous pre-checkpoint WAL");
        let needles = [
            "sk-FAKE40A",
            "CONTENT40_ARGS",
            "CONTENT40_STDOUT",
            "CONTENT40_STDERR",
            "CONTENT40_PROMPT",
            "CONTENT40_EXTRA",
        ];
        for needle in needles {
            assert!(
                !store.contains_text(needle).unwrap(),
                "decoded physical text scan"
            );
            #[cfg(not(windows))]
            assert!(
                !String::from_utf8_lossy(&bytes).contains(needle),
                "WAL canary"
            );
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), raw, "source custody");
        drop(store);
        let persisted = fs::read(&db).unwrap();
        for needle in needles {
            assert!(
                !String::from_utf8_lossy(&persisted).contains(needle),
                "closed database canary"
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_tail_and_unknown_line_do_not_move_totals() {
        let dir = std::env::temp_dir().join(format!("dendro-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claude.jsonl");
        write(
            &path,
            "{\"type\":\"assistant\",\"sessionId\":\"s\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3,\"cache_read_input_tokens\":4,\"cache_creation_input_tokens\":5,\"cache_creation\":{\"ephemeral_5m_input_tokens\":5}}}}\nnot-json\n{\"type\":\"assistant\",\"sessionId\":\"s\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":9,\"output_tokens\":9,\"cache_read_input_tokens\":9,\"cache_creation_input_tokens\":9}}}\npartial",
        );
        let db = store();
        let stats = ingest_jsonl_with_key(&db, "c1", "claude", &path, None).unwrap();
        assert_eq!(db.latest_usage_totals("c1").unwrap(), (2, 3, 4, 5));
        assert_eq!(db.warning_count().unwrap(), 4);
        assert!(stats.coverage.partial);
        assert_eq!(stats.coverage.malformed, 1);
        assert_eq!(stats.coverage.held_tail, 1);
        assert!(db
            .has_warning(&path.display().to_string(), &stats.coverage.summary())
            .unwrap());
        let state = db.source_state("c1").unwrap().unwrap();
        assert!(state.1 < fs::metadata(&path).unwrap().len() as i64);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_tool_names_do_not_keep_credential_families() {
        let families = [
            "sk-ZZZ1",
            "sk-ant-ZZZ2",
            "ghp_ZZZ3",
            "gho_ZZZ4",
            "github_pat_ZZZ5",
            "xai-ZZZ6",
            "AKIAZZZ7",
            "xoxb-ZZZ8",
            "xoxp-ZZZ9",
            "Bearer ZZZ0",
        ];
        let dir = std::env::temp_dir().join(format!("dendro-tool-secret-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("claude.jsonl");
        let mut body = String::new();
        for (index, token) in families.iter().enumerate() {
            body.push_str(&format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s{index}\",\"message\":{{\"id\":\"m{index}\",\"content\":[{{\"type\":\"tool_use\",\"name\":\"{token}\",\"input\":\"x\",\"is_error\":false}}]}}}}\n"
            ));
        }
        body.push_str("{\"type\":\"assistant\",\"sessionId\":\"plain\",\"message\":{\"id\":\"plain\",\"content\":[{\"type\":\"tool_use\",\"name\":\"Read\",\"input\":\"x\",\"is_error\":false}]}}\n");
        write(&path, &body);
        let db_path = dir.join("analytics.duckdb");
        let db = AnalyticsStore::open_path(&db_path, "key").unwrap();
        ingest_jsonl(&db, "c1", "claude", &path).unwrap();
        let tools = db.load_tools().unwrap();
        assert!(tools.iter().any(|tool| tool.name == "Read"));
        assert!(tools.iter().all(|tool| !tool.name.contains("ZZZ")));
        drop(db);
        let bytes = fs::read(&db_path).unwrap();
        let blob = String::from_utf8_lossy(&bytes);
        for token in families {
            assert!(!blob.contains(token), "{token}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_identity_activity_and_warning_paths_drop_credential_text() {
        let scratch = AdmittedTestDir::new("dendro-source-cols");
        let dir = scratch.path();
        let secret_dir = dir.join("sk-ant-ZZZPATH");
        fs::create_dir_all(&secret_dir).unwrap();
        let jsonl = secret_dir.join("session.jsonl");
        write(
            &jsonl,
            concat!(
                "not-json\n",
                "{\"type\":\"assistant\",\"sessionId\":\"sk-ant-ZZZSESS\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
                "{\"type\":\"assistant\",\"sessionId\":\"plain-session\",\"message\":{\"id\":\"m2\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
            ),
        );
        let sqlite_path = dir.join("openrig.sqlite");
        let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
        conn.execute(
            "CREATE TABLE events (seq INTEGER, type TEXT, payload TEXT, created_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE queue_transitions (
                transition_id INTEGER, qitem_id TEXT, ts TEXT, state TEXT,
                transition_note TEXT, actor_session TEXT, closure_reason TEXT, closure_target TEXT
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events VALUES (1,'seat.activity_changed',?,?)",
            rusqlite::params![
                "{\"sessionName\":\"plain-activity-seat\",\"state\":\"sk-ant-ZZZSTATE\",\"at\":\"2026-10-09T00:00:00Z\"}",
                "2026-10-09T00:00:00Z"
            ],
        ).unwrap();
        conn.execute(
            "INSERT INTO events VALUES (2,'node.launched',?,?)",
            rusqlite::params![
                "{\"sessionName\":\"sk-ant-ZZZSEAT\"}",
                "2026-10-09T00:00:00Z"
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events VALUES (3,'agent.session_identity',?,?)",
            rusqlite::params![
                "{\"sessionId\":\"plain-session\",\"runtime\":\"claude\",\"sessionName\":\"plain-seat\",\"rigId\":\"rig-one\"}",
                "2026-10-09T00:00:00Z"
            ],
        ).unwrap();
        // Live OpenRig writes created_at as UTC seconds without a zone (K4).
        for (seq, kind, payload, created) in [
            (
                4,
                "node.launched",
                "{\"rigId\":\"rig-one\",\"nodeId\":\"n1\",\"sessionName\":\"life-seat\"}",
                "2026-10-09 01:00:00",
            ),
            (
                5,
                "session.detached",
                "{\"rigId\":\"rig-one\",\"nodeId\":\"n1\",\"sessionName\":\"life-seat\"}",
                "2026-10-09 01:30:00",
            ),
            (
                6,
                "rig.stopped",
                "{\"rigId\":\"rig-one\"}",
                "2026-10-09 02:00:00",
            ),
            (
                7,
                "node.launched",
                "{\"rigId\":\"rig-one\",\"nodeId\":\"n1\",\"sessionName\":\"life-seat\"}",
                "2026-10-09 03:00:00",
            ),
        ] {
            conn.execute(
                "INSERT INTO events VALUES (?,?,?,?)",
                rusqlite::params![seq, kind, payload, created],
            )
            .unwrap();
        }
        drop(conn);
        let db_path = dir.join("analytics.duckdb");
        drop(open_test_analytics(&db_path));
        let roots = [
            crate::SourceRoot {
                name: "claude".into(),
                path: secret_dir,
            },
            crate::SourceRoot {
                name: "openrig".into(),
                path: sqlite_path,
            },
        ];
        crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let db = open_test_analytics(&db_path);
        let activity = db.load_activity().unwrap();
        assert!(activity.iter().any(|row| row.state == "unknown"));
        assert!(activity.iter().all(|row| !row.state.contains("ZZZ")));
        let seats = db.load_seat_bounds().unwrap();
        assert!(seats.iter().all(|row| !row.seat.contains("ZZZSEAT")));
        let at = |text: &str| dendro_core::parse_utc_time(text);
        let mut lives: Vec<_> = seats
            .iter()
            .filter(|row| row.seat == "life-seat")
            .map(|row| (row.created_at, row.stopped_at))
            .collect();
        lives.sort();
        assert_eq!(
            lives,
            vec![
                (at("2026-10-09T01:00:00Z"), at("2026-10-09T02:00:00Z")),
                (at("2026-10-09T03:00:00Z"), None),
            ],
            "detach is not a stop; rig stop ends the life; relaunch opens a new one"
        );
        let identities = db.load_identity().unwrap();
        assert!(identities.iter().any(|row| row.seat == "plain-seat"));
        assert!(identities
            .iter()
            .any(|row| row.native_session == "plain-session"));
        let usage = db.load_usage().unwrap();
        assert!(usage
            .iter()
            .any(|row| row.native_session == "plain-session"));
        assert!(usage
            .iter()
            .all(|row| !row.native_session.contains("ZZZSESS")));
        drop(db);
        let bytes = fs::read(&db_path).unwrap();
        let blob = String::from_utf8_lossy(&bytes);
        for token in ["ZZZPATH", "ZZZSESS", "ZZZSTATE", "ZZZSEAT"] {
            assert!(!blob.contains(token), "{token}");
        }
    }

    #[test]
    fn source_message_closure_and_mission_drop_credential_text() {
        let scratch = AdmittedTestDir::new("dendro-source-msg");
        let dir = scratch.path();
        let claude = dir.join("claude");
        fs::create_dir_all(&claude).unwrap();
        write(
            &claude.join("s.jsonl"),
            "{\"type\":\"assistant\",\"sessionId\":\"plain-session\",\"message\":{\"id\":\"sk-ant-ZZZMSG\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        );
        let sqlite_path = dir.join("openrig.sqlite");
        let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
        conn.execute(
            "CREATE TABLE events (seq INTEGER, type TEXT, payload TEXT, created_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE queue_transitions (transition_id INTEGER, qitem_id TEXT, ts TEXT, state TEXT, actor_session TEXT, closure_reason TEXT, closure_target TEXT, transition_note TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_transitions VALUES (1,'plain-item','2026-10-09T00:00:00Z','handed-off','plain-seat','handed_off_to','plain-seat',?)",
            rusqlite::params!["[\"plain-mission\",\"sk-ant-ZZZMISSION\"]"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_transitions VALUES (2,'plain-item','2026-10-09T00:00:10Z','done','plain-seat','note sk-ant-ZZZREASON','plain-seat','[]')",
            [],
        )
        .unwrap();
        // Missions come from mission: tags on the item (K3), not from notes.
        conn.execute(
            "CREATE TABLE queue_items (qitem_id TEXT, destination_session TEXT, ts_updated TEXT, tags TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_items VALUES ('plain-item','plain-seat','2026-10-09T00:00:10Z',?)",
            rusqlite::params![
                "[\"mission:plain-mission\",\"mission:sk-ant-ZZZMISSION\",\"slice:x\"]"
            ],
        )
        .unwrap();
        drop(conn);
        let db_path = dir.join("analytics.duckdb");
        drop(open_test_analytics(&db_path));
        let roots = [
            crate::SourceRoot {
                name: "claude".into(),
                path: claude,
            },
            crate::SourceRoot {
                name: "openrig".into(),
                path: sqlite_path,
            },
        ];
        crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let db = open_test_analytics(&db_path);
        let usage = db.load_usage().unwrap();
        assert!(usage.iter().all(|row| !row
            .message_id
            .as_deref()
            .unwrap_or("")
            .contains("ZZZMSG")));
        let queue = db.load_queue().unwrap();
        assert!(queue
            .iter()
            .any(|row| row.closure_reason.as_deref() == Some("handed_off_to")));
        assert!(queue.iter().all(|row| !row
            .closure_reason
            .as_deref()
            .unwrap_or("")
            .contains("ZZZREASON")));
        assert!(
            queue.iter().all(|row| row.missions.is_empty()),
            "notes are not missions"
        );
        let snapshots = db.load_destination_snapshots().unwrap();
        let missions: Vec<&String> = snapshots.iter().flat_map(|(_, s)| &s.missions).collect();
        assert!(missions.iter().any(|mission| *mission == "plain-mission"));
        assert!(missions
            .iter()
            .all(|mission| !mission.contains("ZZZMISSION")));
        assert_eq!(
            missions.len(),
            2,
            "only mission: tags, the secret one sealed"
        );
        assert!(queue.iter().all(|row| row.chain_id.is_none()));
        assert_eq!(db.skill_count().unwrap(), 0);
        drop(db);
        let bytes = fs::read(&db_path).unwrap();
        let blob = String::from_utf8_lossy(&bytes);
        for token in ["ZZZMSG", "ZZZREASON", "ZZZMISSION"] {
            assert!(!blob.contains(token), "{token}");
        }
    }

    #[test]
    fn source_identity_follows_path_not_directory_order() {
        let scratch = AdmittedTestDir::new("dendro-source-id");
        let dir = scratch.path();
        let root = dir.join("codex");
        fs::create_dir_all(&root).unwrap();
        let line = |input: i64| {
            format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":{input},\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":{input}}}}}}}}}\n"
            )
        };
        write(&root.join("a.jsonl"), &line(10));
        write(&root.join("b.jsonl"), &line(20));
        let db_path = dir.join("analytics.duckdb");
        drop(open_test_analytics(&db_path));
        let roots = [crate::SourceRoot {
            name: "codex".into(),
            path: root.clone(),
        }];
        let ingest =
            || crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let id = |name: &str| {
            crate::ingest::stable_source_id(
                "codex",
                &root,
                &root.join(name),
                b"source-column-test-key",
            )
        };
        ingest();
        let db = open_test_analytics(&db_path);
        let a = db.source_state(&id("a.jsonl")).unwrap().unwrap();
        let b = db.source_state(&id("b.jsonl")).unwrap().unwrap();
        assert!(db.source_state("codex:0").unwrap().is_none());
        assert_ne!(id("a.jsonl"), id("b.jsonl"));
        drop(db);
        let mut extra = fs::OpenOptions::new()
            .append(true)
            .open(root.join("b.jsonl"))
            .unwrap();
        extra.write_all(line(30).as_bytes()).unwrap();
        ingest();
        let db = open_test_analytics(&db_path);
        let b_after = db.source_state(&id("b.jsonl")).unwrap().unwrap();
        assert_eq!(b_after.0, b.0);
        assert!(b_after.1 > b.1);
        assert_eq!(db.source_state(&id("a.jsonl")).unwrap().unwrap().0, a.0);
        drop(db);
        fs::remove_file(root.join("a.jsonl")).unwrap();
        write(&root.join("c.jsonl"), &line(4));
        ingest();
        let db = open_test_analytics(&db_path);
        assert!(db.source_state(&id("c.jsonl")).unwrap().is_some());
        assert!(db.source_state(&id("a.jsonl")).unwrap().is_some());
        assert_ne!(
            db.source_state(&id("c.jsonl")).unwrap().unwrap().2,
            db.source_state(&id("a.jsonl")).unwrap().unwrap().2
        );
        drop(db);
        write(&root.join("b.jsonl"), &line(1));
        ingest();
        let db = open_test_analytics(&db_path);
        let replaced = db.source_state(&id("b.jsonl")).unwrap().unwrap();
        assert!(replaced.0 > b.0);
        drop(db);
    }

    #[test]
    fn same_relative_name_under_two_roots_does_not_share_a_watermark() {
        let scratch = AdmittedTestDir::new("dendro-two-roots");
        let dir = scratch.path();
        let left = dir.join("left");
        let right = dir.join("right");
        fs::create_dir_all(&left).unwrap();
        fs::create_dir_all(&right).unwrap();
        let line = |input: i64| {
            format!(
                "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":{input},\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":{input}}}}}}}}}\n"
            )
        };
        write(&left.join("x.jsonl"), &line(10));
        write(&right.join("x.jsonl"), &line(40));
        let db_path = dir.join("analytics.duckdb");
        let left_id = crate::ingest::stable_source_id(
            "codex",
            &left,
            &left.join("x.jsonl"),
            b"source-column-test-key",
        );
        let right_id = crate::ingest::stable_source_id(
            "codex",
            &right,
            &right.join("x.jsonl"),
            b"source-column-test-key",
        );
        assert_ne!(left_id, right_id);
        let secret_left = dir.join("sk-ant-ZZZONE");
        let secret_right = dir.join("sk-ant-ZZZTWO");
        let secret_left_id = crate::ingest::stable_source_id(
            "codex",
            &secret_left,
            &secret_left.join("x.jsonl"),
            b"source-column-test-key",
        );
        let secret_right_id = crate::ingest::stable_source_id(
            "codex",
            &secret_right,
            &secret_right.join("x.jsonl"),
            b"source-column-test-key",
        );
        assert_ne!(secret_left_id, secret_right_id);
        assert!(!secret_left_id.contains("ZZZONE"));
        assert!(!secret_right_id.contains("ZZZTWO"));
        drop(open_test_analytics(&db_path));
        let roots = [
            crate::SourceRoot {
                name: "codex".into(),
                path: left.clone(),
            },
            crate::SourceRoot {
                name: "codex".into(),
                path: right.clone(),
            },
        ];
        crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let db = open_test_analytics(&db_path);
        let left_state = db.source_state(&left_id).unwrap().unwrap();
        let right_state = db.source_state(&right_id).unwrap().unwrap();
        assert_ne!(left_state.2, right_state.2);
        drop(db);
        write(&left.join("x.jsonl"), &line(1));
        crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let db = open_test_analytics(&db_path);
        assert!(db.source_state(&left_id).unwrap().unwrap().0 > left_state.0);
        assert_eq!(
            db.source_state(&right_id).unwrap().unwrap().0,
            right_state.0
        );
        drop(db);
    }

    #[test]
    fn source_hash_counter_snapshot_and_warning_reason_are_not_raw_secrets() {
        let scratch = AdmittedTestDir::new("dendro-source-rest");
        let dir = scratch.path();
        let codex = dir.join("codex");
        fs::create_dir_all(&codex).unwrap();
        write(
            &codex.join("rollout.jsonl"),
            "not-json sk-ant-ZZZLINE\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":10}}}}\n",
        );
        let sqlite_path = dir.join("openrig.sqlite");
        let conn = rusqlite::Connection::open(&sqlite_path).unwrap();
        conn.execute(
            "CREATE TABLE events (seq INTEGER, type TEXT, payload TEXT, created_at TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE queue_transitions (
                transition_id INTEGER, qitem_id TEXT, ts TEXT, state TEXT,
                transition_note TEXT, actor_session TEXT, closure_reason TEXT, closure_target TEXT
            )",
            [],
        )
        .unwrap();
        conn.execute(
            "CREATE TABLE queue_items (qitem_id TEXT, destination_session TEXT, ts_updated TEXT)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_items VALUES ('plain-item','sk-ant-ZZZDEST','2026-10-09T00:00:00Z')",
            [],
        )
        .unwrap();
        drop(conn);
        let db_path = dir.join("analytics.duckdb");
        let source_id = crate::ingest::stable_source_id(
            "codex",
            &codex,
            &codex.join("rollout.jsonl"),
            b"source-column-test-key",
        );
        drop(open_test_analytics(&db_path));
        let roots = [
            crate::SourceRoot {
                name: "codex".into(),
                path: codex,
            },
            crate::SourceRoot {
                name: "openrig".into(),
                path: sqlite_path,
            },
        ];
        crate::ingest_staged(&db_path, &roots, false, b"source-column-test-key").unwrap();
        let db = open_test_analytics(&db_path);
        let state = db.source_state(&source_id).unwrap().unwrap();
        assert_eq!(state.2.len(), 64);
        assert!(state.2.chars().all(|ch| ch.is_ascii_hexdigit()));
        assert!(!state.2.contains("ZZZ"));
        let snapshots = db.load_destination_snapshots().unwrap();
        assert!(snapshots
            .iter()
            .all(|row| !row.1.destination.contains("ZZZDEST")));
        assert!(!snapshots.is_empty());
        let reasons = db.warning_reasons().unwrap();
        assert!(reasons.iter().any(|reason| reason == "malformed-json"));
        assert!(reasons.iter().all(|reason| !reason.contains("ZZZLINE")));
        drop(db);
        let bytes = fs::read(&db_path).unwrap();
        let blob = String::from_utf8_lossy(&bytes);
        for token in ["ZZZLINE", "ZZZDEST"] {
            assert!(!blob.contains(token), "{token}");
        }
    }

    #[test]
    fn codex_uses_only_cumulative_token_count_and_reset() {
        let dir = std::env::temp_dir().join(format!("dendro-codex-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        write(
            &path,
            concat!(
                "{\"type\":\"token_usage_record\",\"payload\":{\"usage\":{\"input_tokens\":999}}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":4,\"cache_write_input_tokens\":1,\"output_tokens\":2,\"reasoning_output_tokens\":1,\"total_tokens\":12}}}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":30,\"cached_input_tokens\":10,\"cache_write_input_tokens\":1,\"output_tokens\":5,\"reasoning_output_tokens\":2,\"total_tokens\":35}}}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":5,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":1,\"reasoning_output_tokens\":0,\"total_tokens\":6}}}}\n",
            ),
        );
        let db = store();
        ingest_jsonl(&db, "x", "codex", &path).unwrap();
        // first exclusive 10-4-1=5; second delta input 20 cached 6 write 0 => 14; reset contributes 5.
        assert_eq!(db.latest_usage_totals("x").unwrap().0, 5 + 14 + 5);
        assert_eq!(db.latest_usage_totals("x").unwrap().1, 2 + 3 + 1);
        let rows = db.load_usage().unwrap();
        assert_eq!(rows[0].predecessor_reason.as_deref(), Some("baseline"));
        assert!(rows[0].prior_input_tokens.is_none());
        assert_eq!(rows[1].predecessor_reason.as_deref(), Some("prior"));
        assert_eq!(rows[1].prior_input_tokens, Some(10));
        assert_eq!(
            rows[1].predecessor_source_key.as_deref(),
            Some(rows[0].source_key.as_str())
        );
        assert_eq!(rows[2].predecessor_reason.as_deref(), Some("reset"));
        assert!(rows[2].prior_input_tokens.is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_append_keeps_same_generation_prior_and_replacement_resets() {
        let dir = std::env::temp_dir().join(format!("dendro-codex-append-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        write(
            &path,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":10}}}}\n",
        );
        let db = store();
        ingest_jsonl(&db, "x", "codex", &path).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":30,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":30}}}}\n").unwrap();
        ingest_jsonl(&db, "x", "codex", &path).unwrap();
        let rows = db.load_usage().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].predecessor_reason.as_deref(), Some("prior"));
        assert_eq!(rows[1].prior_input_tokens, Some(10));
        assert_eq!(rows[1].generation, rows[0].generation);
        assert_eq!(
            rows[1].predecessor_source_key.as_deref(),
            Some(rows[0].source_key.as_str())
        );
        write(
            &path,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":4,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":0,\"reasoning_output_tokens\":0,\"total_tokens\":4}}}}\n",
        );
        ingest_jsonl(&db, "x", "codex", &path).unwrap();
        let rows = db.load_usage().unwrap();
        let newest = rows.iter().max_by_key(|row| row.generation).unwrap();
        assert!(newest.generation > rows[0].generation);
        assert_eq!(newest.predecessor_reason.as_deref(), Some("reset"));
        assert!(newest.prior_input_tokens.is_none());
        assert_eq!(newest.input_uncached, 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_adds_only_new_lines_and_replacement_drops_old_generation() {
        let dir = std::env::temp_dir().join(format!("dendro-append-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("pi.jsonl");
        write(
            &path,
            "{\"type\":\"message\",\"id\":\"a\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":1,\"output\":2,\"cacheRead\":3,\"cacheWrite\":4,\"reasoning\":9,\"totalTokens\":99,\"cost\":{\"total\":1.5}}}}\n",
        );
        let db = store();
        ingest_jsonl(&db, "p", "pi", &path).unwrap();
        assert_eq!(db.latest_usage_totals("p").unwrap(), (1, 2, 3, 4));
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"message\",\"id\":\"b\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":10,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"reasoning\":0,\"totalTokens\":10,\"cost\":{\"total\":0}}}}\n").unwrap();
        ingest_jsonl(&db, "p", "pi", &path).unwrap();
        assert_eq!(db.latest_usage_totals("p").unwrap().0, 11);
        write(
            &path,
            "{\"type\":\"message\",\"id\":\"c\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":7,\"output\":0,\"cacheRead\":0,\"cacheWrite\":0,\"reasoning\":0,\"totalTokens\":7,\"cost\":{\"total\":0}}}}\n",
        );
        ingest_jsonl(&db, "p", "pi", &path).unwrap();
        assert_eq!(db.latest_usage_totals("p").unwrap().0, 7);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claude_and_pi_extract_skill_invocations() {
        let dir = std::env::temp_dir().join(format!("dendro-skill-stream-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = AnalyticsStore::open_path(&dir.join("test.duckdb"), "k").unwrap();

        // 1. Claude session invoking Skill tool and reading a SKILL.md
        let claude_path = dir.join("claude.jsonl");
        let claude_data = concat!(
            "{\"sessionId\":\"c-sess-1\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"Skill\",\"input\":{\"skill\":\"unit-test\"}}",
            "]}}\n",
            "{\"sessionId\":\"c-sess-1\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"tool_use\",\"id\":\"call_2\",\"name\":\"view_file\",\"input\":{\"file_path\":\"/path/to/skills/git-workflow/SKILL.md\"}}",
            "]}}\n",
            "{\"sessionId\":\"c-sess-1\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"tool_use\",\"id\":\"call_3\",\"name\":\"Skill\",\"input\":{\"skill\":\"sk-ant-secret-token\"}}",
            "]}}\n",
        );
        write(&claude_path, claude_data);
        ingest_jsonl_with_key(&db, "claude-src", "claude", &claude_path, Some(b"key")).unwrap();

        // 2. Pi session invoking use_skill and read
        let pi_path = dir.join("pi.jsonl");
        let pi_data = concat!(
            "{\"sessionId\":\"pi-sess-1\"}\n",
            "{\"sessionId\":\"pi-sess-1\",\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[",
            "{\"type\":\"toolCall\",\"id\":\"pi_call_1\",\"name\":\"use_skill\",\"arguments\":{\"name\":\"pr-review\"}}",
            "]}}\n",
            "{\"sessionId\":\"pi-sess-1\",\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[",
            "{\"type\":\"toolCall\",\"id\":\"pi_call_2\",\"name\":\"read\",\"arguments\":{\"path\":\"skills/deploy/SKILL.md\"}}",
            "]}}\n",
        );
        write(&pi_path, pi_data);
        ingest_jsonl_with_key(&db, "pi-src", "pi", &pi_path, Some(b"key")).unwrap();

        let skills = db.load_skills().unwrap();
        assert_eq!(skills.len(), 5);
        for skill in &skills {
            assert!(skill.invoked);
            assert!(!skill.skill.contains("sk-ant-secret-token"));
        }
        assert!(skills.iter().any(|s| s.skill == "unit-test"));
        assert!(skills.iter().any(|s| s.skill == "git-workflow"));
        assert!(skills.iter().any(|s| s.skill == "pr-review"));
        assert!(skills.iter().any(|s| s.skill == "deploy"));
        assert!(skills.iter().any(|s| s.skill.contains("[redacted]")));

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn codex_extracts_skill_from_command_execution() {
        let dir = std::env::temp_dir().join(format!("dendro-skill-codex-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = AnalyticsStore::open_path(&dir.join("test.duckdb"), "k").unwrap();

        let codex_path = dir.join("codex.jsonl");
        let codex_data = concat!(
            "{\"session_id\":\"codex-sess-1\"}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":[\"cat\",\"/opt/skills/build-step/SKILL.md\"]}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":\"node /skills/sk-ant-codex-secret/SKILL.md\"}}}\n",
        );
        write(&codex_path, codex_data);
        ingest_jsonl_with_key(&db, "codex-src", "codex", &codex_path, Some(b"key")).unwrap();

        let skills = db.load_skills().unwrap();
        assert_eq!(skills.len(), 2);
        for skill in &skills {
            assert!(skill.invoked);
            assert!(!skill.skill.contains("sk-ant-codex-secret"));
        }
        assert!(skills.iter().any(|s| s.skill == "build-step"));
        assert!(skills.iter().any(|s| s.skill.contains("[redacted]")));

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multiple_skills_on_same_line_have_unique_deterministic_keys() {
        let dir = std::env::temp_dir().join(format!("dendro-multi-skill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = AnalyticsStore::open_path(&dir.join("test.duckdb"), "k").unwrap();

        // 1. Codex line with multiple skills in a single command
        let codex_path = dir.join("codex.jsonl");
        let codex_data = concat!(
            "{\"session_id\":\"codex-multi\"}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":\"cat skills/alpha/SKILL.md skills/beta/SKILL.md\"}}}\n",
        );
        write(&codex_path, codex_data);
        ingest_jsonl_with_key(&db, "codex-src", "codex", &codex_path, Some(b"key")).unwrap();

        // 2. Claude line with multiple tool uses
        let claude_path = dir.join("claude.jsonl");
        let claude_data = concat!(
            "{\"sessionId\":\"claude-multi\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"Skill\",\"input\":{\"skill\":\"gamma\"}},",
            "{\"type\":\"tool_use\",\"id\":\"call_2\",\"name\":\"view_file\",\"input\":{\"file_path\":\"/skills/delta/SKILL.md\"}}",
            "]}}\n",
        );
        write(&claude_path, claude_data);
        ingest_jsonl_with_key(&db, "claude-src", "claude", &claude_path, Some(b"key")).unwrap();

        let skills = db.load_skills().unwrap();
        assert_eq!(skills.len(), 4);

        let alpha = skills.iter().find(|s| s.skill == "alpha").unwrap();
        assert!(alpha.source_key.ends_with(":skill:0"));
        assert!(alpha.seat.starts_with("codex:"));

        let beta = skills.iter().find(|s| s.skill == "beta").unwrap();
        assert!(beta.source_key.ends_with(":skill:1"));
        assert!(beta.seat.starts_with("codex:"));

        let gamma = skills.iter().find(|s| s.skill == "gamma").unwrap();
        assert!(gamma.source_key.ends_with(":skill:0"));
        assert!(gamma.seat.starts_with("claude:"));

        let delta = skills.iter().find(|s| s.skill == "delta").unwrap();
        assert!(delta.source_key.ends_with(":skill:1"));
        assert!(delta.seat.starts_with("claude:"));

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn messages_and_prompts_mentioning_skills_are_ignored() {
        let dir = std::env::temp_dir().join(format!("dendro-skill-ignore-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = AnalyticsStore::open_path(&dir.join("test.duckdb"), "k").unwrap();

        // Codex message mentioning SKILL.md
        let codex_path = dir.join("codex.jsonl");
        let codex_data = concat!(
            "{\"session_id\":\"codex-msg\"}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"AgentMessage\",\"text\":\"Please refer to skills/secret-agent/SKILL.md\"}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"UserMessage\",\"text\":\"I want you to use skills/user-prompt/SKILL.md\"}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"Reasoning\",\"text\":\"Thinking about skills/reasoning-skill/SKILL.md\"}}}\n",
        );
        write(&codex_path, codex_data);
        ingest_jsonl_with_key(&db, "codex-src", "codex", &codex_path, Some(b"key")).unwrap();

        // Claude text message mentioning SKILL.md (not a tool call)
        let claude_path = dir.join("claude.jsonl");
        let claude_data = concat!(
            "{\"sessionId\":\"claude-msg\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"text\",\"text\":\"You should read skills/fake-skill/SKILL.md\"}",
            "]}}\n",
        );
        write(&claude_path, claude_data);
        ingest_jsonl_with_key(&db, "claude-src", "claude", &claude_path, Some(b"key")).unwrap();

        let skills = db.load_skills().unwrap();
        assert_eq!(
            skills.len(),
            0,
            "Non-tool messages must not produce skill facts"
        );

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn frozen_sqlite_copy_preserves_source_hashes_and_reads_wal() {
        #[cfg(windows)]
        let root = dendro_core::platform_v1::create_user_private_root_with_choice(
            "dendro-frozen-",
            &dendro_core::platform_v1::StorageRootChoice::UserProfile,
        )
        .expect("explicit UserProfile frozen snapshot fixture");
        #[cfg(windows)]
        let dir = root.path().to_path_buf();
        #[cfg(not(windows))]
        let dir = std::env::temp_dir().join(format!("dendro-frozen-{}", std::process::id()));
        #[cfg(not(windows))]
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("src.sqlite");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute("CREATE TABLE t(id INTEGER)", []).unwrap();
        conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
            .unwrap();
        conn.execute("INSERT INTO t VALUES (2)", []).unwrap();
        #[cfg(windows)]
        let snap = dir.join(dendro_core::lifecycle::SNAPSHOT_DIR);
        #[cfg(not(windows))]
        let snap = dir.join("snap");
        let copied = crate::snapshot::snapshot_sqlite(&db_path, &snap, &dendro_core::Cancel::new())
            .unwrap()
            .path;
        let before = ["", "-wal", "-shm"].map(|suffix| {
            let path = PathBuf::from(format!("{}{suffix}", db_path.display()));
            (
                suffix.to_string(),
                path.exists().then(|| file_sha256(&path).unwrap()),
            )
        });
        let uri = format!("file:{}?mode=ro", copied.display());
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
        let ro = rusqlite::Connection::open_with_flags(uri, flags).unwrap();
        let mut ids = Vec::new();
        let mut stmt = ro.prepare("SELECT id FROM t ORDER BY id").unwrap();
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0)).unwrap();
        for id in rows {
            ids.push(id.unwrap());
        }
        let after = ["", "-wal", "-shm"].map(|suffix| {
            let path = PathBuf::from(format!("{}{suffix}", db_path.display()));
            (
                suffix.to_string(),
                path.exists().then(|| file_sha256(&path).unwrap()),
            )
        });
        assert_eq!(before, after);
        assert_eq!(ids, vec![1, 2]);
        drop(conn);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "reads this machine's local logs; run explicitly for AC1"]
    fn ac1_real_logs_finish_within_five_minutes() {
        let started = std::time::Instant::now();
        let home = std::env::var("HOME").unwrap();
        let db = store();
        let mut found = Vec::new();
        let roots = [
            ("claude", PathBuf::from(&home).join(".claude/projects")),
            ("codex", PathBuf::from(&home).join(".codex/sessions")),
            ("pi", PathBuf::from(&home).join(".openrig/state/pi")),
        ];
        for (harness, root) in roots {
            if !root.exists() {
                found.push(format!("{harness} missing"));
                continue;
            }
            let mut files = 0usize;
            for entry in walk_jsonl(&root) {
                files += 1;
                ingest_jsonl(&db, &format!("{harness}:{files}"), harness, &entry).unwrap();
            }
            found.push(format!("{harness} files={files}"));
        }
        let sqlite = PathBuf::from(&home).join(".openrig/openrig.sqlite");
        if sqlite.exists() {
            let snap = std::env::temp_dir().join(format!("dendro-ac1-snap-{}", std::process::id()));
            let copied =
                crate::snapshot::snapshot_sqlite(&sqlite, &snap, &dendro_core::Cancel::new())
                    .unwrap()
                    .path;
            let uri = format!("file:{}?mode=ro", copied.display());
            let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
            let conn = rusqlite::Connection::open_with_flags(uri, flags).unwrap();
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
                .unwrap();
            found.push(format!("openrig events={n}"));
            let _ = fs::remove_dir_all(&snap);
        } else {
            found.push("openrig missing".into());
        }
        for label in ["agy", "grok"] {
            found.push(format!("{label} not-required"));
        }
        let elapsed = started.elapsed();
        eprintln!("AC1 {} ms {:?}", elapsed.as_millis(), found);
        assert!(elapsed.as_secs() <= 300, "AC1 exceeded 300s: {elapsed:?}");
    }

    #[test]
    fn codex_json_encoded_function_call_arguments_extract_skills() {
        let dir = std::env::temp_dir().join(format!("dendro-codex-fc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("codex.jsonl");
        let content = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-fc\"}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"cat skills/build-step/SKILL.md\\\"}\"}}\n"
        );
        fs::write(&path, content).unwrap();
        let db = store();
        ingest_jsonl(&db, "codex-fc", "codex", &path).unwrap();
        let skills = db.load_skills().unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].seat, "codex:sess-fc");
        assert_eq!(skills[0].skill, "build-step");
        assert!(skills[0].invoked);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_all_8_tool_categories_across_claude_codex_pi() {
        let dir = std::env::temp_dir().join(format!("dendro-cat-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db = store();

        // 1. Claude session with tool calls covering all categories
        let claude_path = dir.join("claude.jsonl");
        let claude_content = concat!(
            "{\"sessionId\":\"c-sess\",\"type\":\"assistant\",\"message\":{\"content\":[",
            "{\"type\":\"tool_use\",\"id\":\"c_1\",\"name\":\"Write\",\"input\":{\"path\":\"foo.rs\",\"content\":\"// test\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_2\",\"name\":\"Read\",\"input\":{\"file_path\":\"foo.rs\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_3\",\"name\":\"bash\",\"input\":{\"command\":\"cargo check\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_4\",\"name\":\"bash\",\"input\":{\"command\":\"git status\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_5\",\"name\":\"bash\",\"input\":{\"command\":\"rig queue pop\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_6\",\"name\":\"bash\",\"input\":{\"command\":\"rig whoami\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_7\",\"name\":\"bash\",\"input\":{\"command\":\"agentflow-sdlc next\"}},",
            "{\"type\":\"tool_use\",\"id\":\"c_8\",\"name\":\"bash\",\"input\":{\"command\":\"curl -s https://example.com\"}}",
            "]}}\n"
        );
        fs::write(&claude_path, claude_content).unwrap();
        ingest_jsonl(&db, "src-claude", "claude", &claude_path).unwrap();

        // 2. Codex session
        let codex_path = dir.join("codex.jsonl");
        let codex_content = concat!(
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-codex\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":\"cargo test\"}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":\"git diff\"}}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"exit_code\":0,\"command\":\"rig ps\"}}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"function_call\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"cat skills/build/SKILL.md\\\"}\"}}\n"
        );
        fs::write(&codex_path, codex_content).unwrap();
        ingest_jsonl(&db, "src-codex", "codex", &codex_path).unwrap();

        // 3. Pi session
        let pi_path = dir.join("pi.jsonl");
        let pi_content = concat!(
            "{\"sessionId\":\"pi-sess\"}\n",
            "{\"sessionId\":\"pi-sess\",\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[",
            "{\"type\":\"toolCall\",\"id\":\"p_1\",\"name\":\"write\",\"arguments\":{\"path\":\"bar.rs\",\"content\":\"\"}},",
            "{\"type\":\"toolCall\",\"id\":\"p_2\",\"name\":\"read\",\"arguments\":{\"path\":\"bar.rs\"}},",
            "{\"type\":\"toolCall\",\"id\":\"p_3\",\"name\":\"bash\",\"arguments\":{\"command\":\"npm test\"}}",
            "]}}\n"
        );
        fs::write(&pi_path, pi_content).unwrap();
        ingest_jsonl(&db, "src-pi", "pi", &pi_path).unwrap();

        let categories = db.load_tool_categories().unwrap();

        // Check Claude categories
        assert_eq!(
            categories.get("src-claude:1:1:0"),
            Some(&ToolCategory::EngCodeEdit)
        ); // Write
        assert_eq!(
            categories.get("src-claude:1:1:1"),
            Some(&ToolCategory::InspectRead)
        ); // Read
        assert_eq!(
            categories.get("src-claude:1:1:2"),
            Some(&ToolCategory::EngBuildTest)
        ); // cargo check
        assert_eq!(
            categories.get("src-claude:1:1:3"),
            Some(&ToolCategory::EngVcs)
        ); // git status
        assert_eq!(
            categories.get("src-claude:1:1:4"),
            Some(&ToolCategory::CoordQueue)
        ); // rig queue pop
        assert_eq!(
            categories.get("src-claude:1:1:5"),
            Some(&ToolCategory::CoordStatus)
        ); // rig whoami
        assert_eq!(
            categories.get("src-claude:1:1:6"),
            Some(&ToolCategory::GovernancePhase)
        ); // agentflow-sdlc
        assert_eq!(
            categories.get("src-claude:1:1:7"),
            Some(&ToolCategory::Other)
        ); // curl

        // Check Codex categories
        assert_eq!(
            categories.get("src-codex:1:2:codex:0"),
            Some(&ToolCategory::EngBuildTest)
        ); // cargo test
        assert_eq!(
            categories.get("src-codex:1:3:codex:0"),
            Some(&ToolCategory::EngVcs)
        ); // git diff
        assert_eq!(
            categories.get("src-codex:1:4:codex:0"),
            Some(&ToolCategory::CoordStatus)
        ); // rig ps
        assert_eq!(
            categories.get("src-codex:1:5:codex:0"),
            Some(&ToolCategory::InspectRead)
        ); // cat

        // Check Pi categories
        assert_eq!(
            categories.get("src-pi:1:2:0"),
            Some(&ToolCategory::EngCodeEdit)
        ); // write
        assert_eq!(
            categories.get("src-pi:1:2:1"),
            Some(&ToolCategory::InspectRead)
        ); // read
        assert_eq!(
            categories.get("src-pi:1:2:2"),
            Some(&ToolCategory::EngBuildTest)
        ); // npm test

        let _ = fs::remove_dir_all(&dir);
    }

    mod d1_codex_tool_scan_tests {
        use super::*;

        fn g0a_s1_lines() -> Vec<&'static str> {
            vec![
                r#"{"payload":{"id":"SESSION_cbee0a64728e9ee3","model_provider":"openai","timestamp":"2026-11-12T17:44:10.303Z"},"timestamp":"2026-11-12T17:44:10.340Z","type":"session_meta"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_3bd6e64974fc5975"},"timestamp":"2026-11-12T17:44:10.343Z","type":"turn_context"}"#,
                r#"{"payload":{"content":[{"text":"<str:len=98>","type":"input_text"}],"role":"user","type":"message"},"timestamp":"2026-11-12T17:44:10.342Z","type":"response_item"}"#,
                r#"{"payload":{"content":null,"summary":[{"text":"<str:len=72>","type":"summary_text"}],"type":"reasoning"},"timestamp":"2026-11-12T17:44:12.617Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_7d46d9f09a10ac91","id":"MSG_6b90c66c8eb165a3","input":"<str:len=40>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:12.646Z","type":"response_item"}"#,
                r#"{"payload":{"KEY_5a5dc2dc8fd6ac6e":"MSG_2a7e5c5f9df8bc51","type":"item_completed"},"timestamp":"2026-11-12T17:44:12.669Z","type":"event_msg"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_7d46d9f09a10ac91","id":"MSG_065b78764233f85e","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:12.669Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_52d2f18215b71e53","id":"MSG_9fbcf47f14b26f13","input":"<str:len=39>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:13.997Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_52d2f18215b71e53","id":"MSG_f579215faeb7ff25","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:14.017Z","type":"response_item"}"#,
                r#"{"payload":{"tools":[],"type":"additional_tools"},"timestamp":"2026-11-12T17:44:15.174Z","type":"response_item"}"#,
                r#"{"payload":{"id":"MSG_4345ec49f359ae2a","type":"agent_message"},"timestamp":"2026-11-12T17:44:15.174Z","type":"response_item"}"#,
                r#"{"payload":{"turn_id":"TURN_3bd6e64974fc5975","type":"task_complete"},"timestamp":"2026-11-12T17:44:15.199Z","type":"event_msg"}"#,
            ]
        }

        fn g0a_s2_lines() -> Vec<&'static str> {
            vec![
                r#"{"payload":{"id":"SESSION_f525343f6fc4cd4c","model_provider":"openai","timestamp":"2026-11-12T17:44:16.718Z"},"timestamp":"2026-11-12T17:44:16.753Z","type":"session_meta"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_f17ca5b32e2ef52b"},"timestamp":"2026-11-12T17:44:16.756Z","type":"turn_context"}"#,
                r#"{"payload":{"call_id":"CALL_b2e246ea99be94c2","id":"MSG_c07323efab141b74","input":"<str:len=40>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:18.921Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_b2e246ea99be94c2","id":"MSG_1a084152267d3965","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:18.943Z","type":"response_item"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_fc2981cdcd14fa7d"},"timestamp":"2026-11-12T17:44:21.961Z","type":"turn_context"}"#,
                r#"{"payload":{"call_id":"CALL_897495c64783cd67","id":"MSG_c00201aa36426fe9","input":"<str:len=39>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:23.916Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_897495c64783cd67","id":"MSG_3772133fc3a84587","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:23.937Z","type":"response_item"}"#,
            ]
        }

        fn g0a_s3_lines() -> Vec<&'static str> {
            vec![
                r#"{"payload":{"id":"SESSION_2e0872793de1abdd","model_provider":"openai","timestamp":"2026-11-12T17:44:26.153Z"},"timestamp":"2026-11-12T17:44:26.191Z","type":"session_meta"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_b4c57ebaa76ff23c"},"timestamp":"2026-11-12T17:44:26.193Z","type":"turn_context"}"#,
                r#"{"payload":{"arguments":"<str:len=610>","call_id":"CALL_8d3399e6a4530cb2","id":"CALL_1393f3481a9ac34d","name":"spawn_agent","status":"completed","type":"function_call"},"timestamp":"2026-11-12T17:44:28.594Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_8d3399e6a4530cb2","id":"CALL_f04dbd8d0de60994","output":"<str:len=36>","type":"function_call_output"},"timestamp":"2026-11-12T17:44:28.622Z","type":"response_item"}"#,
                r#"{"payload":{"arguments":"<str:len=20>","call_id":"CALL_70ae1b2a6f4740b8","id":"CALL_0c1ba2d5e8c28d93","name":"wait_agent","status":"completed","type":"function_call"},"timestamp":"2026-11-12T17:44:29.419Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_70ae1b2a6f4740b8","id":"CALL_e39d8fd927f32d48","output":"<str:len=47>","type":"function_call_output"},"timestamp":"2026-11-12T17:44:34.230Z","type":"response_item"}"#,
                r#"{"payload":{"arguments":"<str:len=610>","call_id":"CALL_8d3399e6a4530cb2","id":"CALL_1393f3481a9ac34d","name":"spawn_agent","status":"completed","type":"function_call"},"timestamp":"2026-11-12T17:44:28.609Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_403270ba7403f1bd","id":"MSG_bbdc9de341016437","input":"<str:len=40>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:31.594Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_403270ba7403f1bd","id":"MSG_9853b278a88d4271","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:31.616Z","type":"response_item"}"#,
            ]
        }

        fn g0a_s4_lines() -> Vec<&'static str> {
            vec![
                r#"{"payload":{"id":"SESSION_7bc870d163c0fd76","model_provider":"openai","timestamp":"2026-11-12T17:44:37.314Z"},"timestamp":"2026-11-12T17:44:37.351Z","type":"session_meta"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_2199b098ca515c37"},"timestamp":"2026-11-12T17:44:37.353Z","type":"turn_context"}"#,
                r#"{"payload":{"call_id":"CALL_2066413585fca71f","id":"MSG_4e55fb1a48a9432d","input":"<str:len=40>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:39.423Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_2066413585fca71f","id":"MSG_04b035940c704008","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:39.444Z","type":"response_item"}"#,
                r#"{"payload":{"type":"context_compacted"},"timestamp":"2026-11-12T17:44:41.519Z","type":"event_msg"}"#,
                r#"{"payload":{"call_id":"CALL_a804c921c9ae7649","id":"MSG_f12977ab7f6c8a65","input":"<str:len=39>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:43.829Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_a804c921c9ae7649","id":"MSG_79b73b569ca75ca7","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:43.851Z","type":"response_item"}"#,
            ]
        }

        fn g0a_s5_lines() -> Vec<&'static str> {
            vec![
                r#"{"payload":{"id":"SESSION_a6b48238361087c0","model_provider":"openai","timestamp":"2026-11-12T17:44:46.224Z"},"timestamp":"2026-11-12T17:44:46.261Z","type":"session_meta"}"#,
                r#"{"payload":{"model":"gpt-5.4","turn_id":"TURN_049334d39959ce90"},"timestamp":"2026-11-12T17:44:46.263Z","type":"turn_context"}"#,
                r#"{"payload":{"call_id":"CALL_4160cb42b893f746","id":"MSG_f146fd8265a155fd","input":"<str:len=40>","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:48.463Z","type":"response_item"}"#,
                r#"{"metadata":{"KEY_5853e2f4b78f0f69":false,"KEY_68443f689d1b35aa":12000},"payload":{"call_id":"CALL_4160cb42b893f746","id":"MSG_04b3ab6830bfcb05","output":[{"text":"<str:len=47>","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:48.485Z","type":"response_item"}"#,
            ]
        }

        #[test]
        fn d1_a_g0a_codex_s1_through_s5_shapes_record_real_tool_names_and_counts() {
            let dir = AdmittedTestDir::new("d1-g0a-shapes");
            let cases: [(&str, Vec<&str>, Vec<&str>, ToolScanCounts); 5] = [
                (
                    "s1",
                    g0a_s1_lines(),
                    vec!["exec", "exec"],
                    ToolScanCounts {
                        calls: 2,
                        new_calls: 2,
                        results: 2,
                        late_results: 0,
                        unmatched_results: 0,
                        prefix_skipped: 0,
                        duplicate_call_id: 0,
                    },
                ),
                (
                    "s2",
                    g0a_s2_lines(),
                    vec!["exec", "exec"],
                    ToolScanCounts {
                        calls: 2,
                        new_calls: 2,
                        results: 2,
                        late_results: 0,
                        unmatched_results: 0,
                        prefix_skipped: 0,
                        duplicate_call_id: 0,
                    },
                ),
                (
                    "s3",
                    g0a_s3_lines(),
                    vec!["spawn_agent", "wait_agent", "exec"],
                    ToolScanCounts {
                        calls: 3,
                        new_calls: 3,
                        results: 3,
                        late_results: 0,
                        unmatched_results: 0,
                        prefix_skipped: 0,
                        duplicate_call_id: 1,
                    },
                ),
                (
                    "s4",
                    g0a_s4_lines(),
                    vec!["exec", "exec"],
                    ToolScanCounts {
                        calls: 2,
                        new_calls: 2,
                        results: 2,
                        late_results: 0,
                        unmatched_results: 0,
                        prefix_skipped: 0,
                        duplicate_call_id: 0,
                    },
                ),
                (
                    "s5",
                    g0a_s5_lines(),
                    vec!["exec"],
                    ToolScanCounts {
                        calls: 1,
                        new_calls: 1,
                        results: 1,
                        late_results: 0,
                        unmatched_results: 0,
                        prefix_skipped: 0,
                        duplicate_call_id: 0,
                    },
                ),
            ];

            for (label, lines, expected_names, expected_counts) in cases {
                let db = store();
                let path = dir.path().join(format!("{label}.jsonl"));
                let body = format!("{}\n", lines.join("\n"));
                fs::write(&path, body).unwrap();
                let stats =
                    ingest_jsonl_with_key(&db, label, "codex", &path, Some(b"d1-key")).unwrap();
                assert_eq!(stats.tool_scan, expected_counts, "case {label}");
                let tools = db.load_tools().unwrap();
                let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
                assert_eq!(names, expected_names, "case {label}: real tool names");
                let codex_obs = db.load_codex_observations().unwrap();
                let obs_names: Vec<&str> = codex_obs.iter().map(|o| o.fact.name.as_str()).collect();
                assert_eq!(
                    obs_names, expected_names,
                    "case {label}: load_codex_observations includes real-named Codex tool calls"
                );
                assert!(
                    tools.iter().all(|t| t.name != dendro_core::CODEX_CALL),
                    "case {label}: never emits constant CodexSeatCall"
                );
                assert!(
                    tools.iter().all(|t| t.failed.is_none()),
                    "case {label}: outputs without explicit error/status/exit_code stay None (unknown)"
                );
                assert!(
                    tools.iter().all(|t| t.fingerprint.is_some()),
                    "case {label}: inputs are fingerprinted"
                );
            }
        }

        #[test]
        fn d1_b_replay_of_same_codex_log_twice_yields_identical_counts_and_no_duplicates() {
            let dir = AdmittedTestDir::new("d1-replay");
            let db = store();
            let path = dir.path().join("s1.jsonl");
            let body = format!("{}\n", g0a_s1_lines().join("\n"));
            fs::write(&path, body).unwrap();

            let first =
                ingest_jsonl_with_key(&db, "src-s1", "codex", &path, Some(b"d1-key")).unwrap();
            let tools_first = db.load_tools().unwrap();
            assert_eq!(first.tool_scan.calls, 2);
            assert_eq!(first.tool_scan.new_calls, 2);
            assert_eq!(first.tool_scan.results, 2);
            assert_eq!(first.tool_scan.late_results, 0);
            assert_eq!(first.tool_scan.prefix_skipped, 0);
            assert_eq!(first.tool_scan.duplicate_call_id, 0);
            assert_eq!(tools_first.len(), 2);

            let second =
                ingest_jsonl_with_key(&db, "src-s1", "codex", &path, Some(b"d1-key")).unwrap();
            let tools_second = db.load_tools().unwrap();
            assert_eq!(second.tool_scan.calls, first.tool_scan.calls);
            assert_eq!(second.tool_scan.results, first.tool_scan.results);
            assert_eq!(second.tool_scan.late_results, 0);
            assert_eq!(second.tool_scan.new_calls, 0);
            assert_eq!(
                second.tool_scan.prefix_skipped, 2,
                "both prefix calls skipped by watermark on replay"
            );
            assert_eq!(second.tool_scan.duplicate_call_id, 0);
            assert_eq!(
                serde_json::to_value(&tools_second).unwrap(),
                serde_json::to_value(&tools_first).unwrap(),
                "no duplicate tool facts on replay"
            );
        }

        #[test]
        fn d1_c_extended_log_appended_late_result_attaches_and_is_counted_as_late() {
            let dir = AdmittedTestDir::new("d1-late-result");
            let db = store();
            let path = dir.path().join("extended.jsonl");
            // CALL_1 and CALL_2 are issued in pass 1 alongside CALL_1's output (same pass/batch,
            // so late_results == 0). CALL_2's output arrives in pass 2 past the watermark.
            let initial_lines = [
                r#"{"payload":{"id":"SESSION_late","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                r#"{"payload":{"call_id":"CALL_1","id":"MSG_1","input":"cargo check","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"arguments":"{\"cmd\":\"cargo test\"}","call_id":"CALL_2","id":"CALL_2_id","name":"exec_command","status":"in_progress","type":"function_call"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_1","id":"MSG_2","output":[{"text":"ok","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:13.000Z","type":"response_item"}"#,
            ];
            fs::write(&path, format!("{}\n", initial_lines.join("\n"))).unwrap();

            let first =
                ingest_jsonl_with_key(&db, "src-late", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                first.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 2,
                    results: 1,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools_before = db.load_tools().unwrap();
            assert_eq!(tools_before.len(), 2);
            assert_eq!(tools_before[0].name, "exec");
            assert_eq!(tools_before[0].failed, None);
            assert_eq!(tools_before[1].name, "exec_command");
            assert_eq!(tools_before[1].failed, None, "unsettled before late output");

            // Append the late function_call_output for CALL_2 in a second pass.
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                f,
                r#"{{"payload":{{"call_id":"CALL_2","id":"CALL_2_out","is_error":true,"output":"test failed","type":"function_call_output"}},"timestamp":"2026-11-12T17:44:19.000Z","type":"response_item"}}"#
            )
            .unwrap();
            drop(f);

            let second =
                ingest_jsonl_with_key(&db, "src-late", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                second.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 0,
                    results: 2,
                    late_results: 1,
                    unmatched_results: 0,
                    prefix_skipped: 2,
                    duplicate_call_id: 0,
                }
            );
            let tools_after = db.load_tools().unwrap();
            assert_eq!(tools_after.len(), 2, "no call invented or duplicated");
            assert_eq!(tools_after[1].name, "exec_command");
            assert_eq!(
                tools_after[1].failed,
                Some(true),
                "late result attached and settled original call"
            );

            // Pure replay of the unchanged extended log reports late_results == 0.
            let replay =
                ingest_jsonl_with_key(&db, "src-late", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                replay.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 0,
                    results: 2,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 2,
                    duplicate_call_id: 0,
                }
            );
        }

        #[test]
        fn d1_d_output_with_no_matching_call_is_counted_unmatched_and_invents_no_call() {
            let dir = AdmittedTestDir::new("d1-unmatched");
            let db = store();
            let path = dir.path().join("unmatched.jsonl");
            let lines = [
                r#"{"payload":{"id":"SESSION_unmatched","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                r#"{"payload":{"call_id":"CALL_orphan_1","id":"OUT_1","output":"orphan output","type":"function_call_output"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_real","id":"MSG_real","input":"ls","name":"exec","status":"completed","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_real","id":"OUT_real","output":[{"text":"ok","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:13.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_orphan_2","id":"OUT_2","output":[{"text":"orphan 2","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:14.000Z","type":"response_item"}"#,
            ];
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let stats =
                ingest_jsonl_with_key(&db, "src-unmatched", "codex", &path, Some(b"d1-key"))
                    .unwrap();
            assert_eq!(
                stats.tool_scan,
                ToolScanCounts {
                    calls: 1,
                    new_calls: 1,
                    results: 1,
                    late_results: 0,
                    unmatched_results: 2,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools = db.load_tools().unwrap();
            assert_eq!(tools.len(), 1, "unmatched outputs never invent calls");
            assert_eq!(tools[0].name, "exec");
            assert_eq!(tools[0].failed, None);
        }

        #[test]
        fn d1_e_mixed_claude_and_codex_workspace_scans_both_through_shared_path() {
            let dir = AdmittedTestDir::new("d1-mixed-workspace");
            let claude_root = dir.path().join("claude");
            let codex_root = dir.path().join("codex");
            fs::create_dir_all(&claude_root).unwrap();
            fs::create_dir_all(&codex_root).unwrap();

            let claude_file = claude_root.join("claude-session.jsonl");
            let claude_lines = [
                r#"{"sessionId":"claude-s1","type":"assistant","timestamp":"2026-11-12T17:44:10Z","message":{"id":"m1","role":"assistant","content":[{"type":"tool_use","id":"tu_1","name":"Read","input":{"file_path":"src/lib.rs"}},{"type":"tool_use","id":"tu_2","name":"Edit","input":{"file_path":"src/lib.rs"}}],"usage":{"input_tokens":10,"output_tokens":5,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
                r#"{"sessionId":"claude-s1","type":"user","timestamp":"2026-11-12T17:44:11Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"tu_1","is_error":false,"content":"ok"},{"type":"tool_result","tool_use_id":"tu_2","is_error":false,"content":"ok"}]}}"#,
            ];
            fs::write(&claude_file, format!("{}\n", claude_lines.join("\n"))).unwrap();

            let codex_file = codex_root.join("rollout.jsonl");
            fs::write(&codex_file, format!("{}\n", g0a_s3_lines().join("\n"))).unwrap();

            // Direct per-file ingest assertions for Claude parallel calls (late_results == 0)
            // and Codex S3 calls, plus pure replay stability.
            let mem_db = store();
            let claude_pass1 = ingest_jsonl_with_key(
                &mem_db,
                "claude-direct",
                "claude",
                &claude_file,
                Some(b"d1-mixed-key"),
            )
            .unwrap();
            assert_eq!(
                claude_pass1.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 2,
                    results: 2,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                },
                "parallel Claude calls in the same batch must have late_results == 0"
            );
            let claude_pass2 = ingest_jsonl_with_key(
                &mem_db,
                "claude-direct",
                "claude",
                &claude_file,
                Some(b"d1-mixed-key"),
            )
            .unwrap();
            assert_eq!(
                claude_pass2.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 0,
                    results: 2,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 2,
                    duplicate_call_id: 0,
                }
            );

            let db_path = dir.path().join("analytics.duckdb");
            drop(open_test_analytics(&db_path));
            let roots = vec![
                crate::SourceRoot {
                    name: "claude".into(),
                    path: claude_root,
                },
                crate::SourceRoot {
                    name: "codex".into(),
                    path: codex_root,
                },
            ];
            crate::ingest_staged(&db_path, &roots, false, b"d1-mixed-key").unwrap();
            // Re-ingest the mixed workspace to verify watermark replay safety across both harnesses.
            crate::ingest_staged(&db_path, &roots, false, b"d1-mixed-key").unwrap();

            let store = AnalyticsStore::open_staged(&db_path).unwrap();
            let tools = store.load_tools().unwrap();
            let claude_tools: Vec<_> = tools.iter().filter(|t| t.harness == "claude").collect();
            let codex_tools: Vec<_> = tools.iter().filter(|t| t.harness == "codex").collect();
            let claude_names: Vec<&str> = claude_tools.iter().map(|t| t.name.as_str()).collect();
            let codex_names: Vec<&str> = codex_tools.iter().map(|t| t.name.as_str()).collect();
            assert_eq!(claude_names, vec!["Read", "Edit"]);
            assert_eq!(codex_names, vec!["spawn_agent", "wait_agent", "exec"]);
            assert!(
                claude_tools.iter().all(|t| t.failed == Some(false)),
                "Claude calls with explicit is_error:false settle to Some(false)"
            );
            assert!(
                codex_tools.iter().all(|t| t.failed.is_none()),
                "Codex S3 outputs without explicit outcome signal remain None"
            );
        }

        #[test]
        fn d1_f_explicit_exit_codes_and_error_flags_settle_while_ambiguous_stays_unknown() {
            let dir = AdmittedTestDir::new("d1-outcomes");
            let db = store();
            let path = dir.path().join("outcomes.jsonl");
            let lines = [
                r#"{"payload":{"id":"SESSION_outcomes","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                // 1. Explicit failing exit_code in JSON object output -> Some(true)
                r#"{"payload":{"arguments":"{\"cmd\":\"false\"}","call_id":"CALL_fail_json","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_fail_json","output":"{\"output\":\"boom\",\"metadata\":{\"exit_code\":2}}","type":"function_call_output"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
                // 2. Explicit succeeding exit_code in JSON object output -> Some(false)
                r#"{"payload":{"arguments":"{\"cmd\":\"true\"}","call_id":"CALL_ok_json","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:13.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_ok_json","output":"{\"output\":\"done\",\"metadata\":{\"exit_code\":0}}","type":"function_call_output"},"timestamp":"2026-11-12T17:44:14.000Z","type":"response_item"}"#,
                // 3. Explicit failing "Process exited with code N" in exec_command text -> Some(true)
                r#"{"payload":{"arguments":"{\"cmd\":\"cargo test\"}","call_id":"CALL_fail_text","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:15.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_fail_text","output":"Chunk ID: 1a2b\nWall time: 0.12 seconds\nProcess exited with code 101\nOutput:\ntest result: FAILED\n","type":"function_call_output"},"timestamp":"2026-11-12T17:44:16.000Z","type":"response_item"}"#,
                // 4. Explicit succeeding "Exit code: 0" in text (with misleading stdout after Output:) -> Some(false)
                r#"{"payload":{"arguments":"{\"cmd\":\"echo\"}","call_id":"CALL_ok_text","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:17.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_ok_text","output":"Exit code: 0\nWall time: 0.01 seconds\nOutput:\nExit code: 99 in user stdout\n","type":"function_call_output"},"timestamp":"2026-11-12T17:44:18.000Z","type":"response_item"}"#,
                // 5. Ambiguous / unformatted output (like G0A_ERR_SENTINEL_S1) -> None
                r#"{"payload":{"call_id":"CALL_sentinel","input":"run","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:19.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_sentinel","output":[{"text":"G0A_ERR_SENTINEL_S1: exit code 1 trailing words","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:20.000Z","type":"response_item"}"#,
                // 6. Output body containing "Exit code: 1" without an exec_command header (string) -> None
                r#"{"payload":{"arguments":"{\"cmd\":\"echo\"}","call_id":"CALL_body_str","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:21.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_body_str","output":"Exit code: 1\nuser program printed its own exit code\n","type":"function_call_output"},"timestamp":"2026-11-12T17:44:22.000Z","type":"response_item"}"#,
                // 7. Output body containing "Exit code: 1" without an exec_command header (array) -> None
                r#"{"payload":{"call_id":"CALL_body_arr","input":"echo","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:23.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_body_arr","output":[{"text":"some log line\nExit code: 1\n","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:24.000Z","type":"response_item"}"#,
                // 8. Array output with a proper exec_command header -> Some(true)
                r#"{"payload":{"call_id":"CALL_hdr_arr","input":"false","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:25.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_hdr_arr","output":[{"text":"Exit code: 1\nWall time: 0.02 seconds\nOutput:\nfailed\n","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:26.000Z","type":"response_item"}"#,
            ];
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let stats = ingest_jsonl_with_key(&db, "src-outcomes", "codex", &path, Some(b"d1-key"))
                .unwrap();
            assert_eq!(stats.tool_scan.calls, 8);
            assert_eq!(stats.tool_scan.results, 8);
            let tools = db.load_tools().unwrap();
            let outcomes: Vec<Option<bool>> = tools.iter().map(|t| t.failed).collect();
            assert_eq!(
                outcomes,
                vec![
                    Some(true),
                    Some(false),
                    Some(true),
                    Some(false),
                    None,
                    None,
                    None,
                    Some(true),
                ]
            );
        }

        #[test]
        fn d1_g_output_before_call_in_one_batch_and_split_across_batches() {
            let dir = AdmittedTestDir::new("d1-out-before-call");
            let lines = [
                r#"{"payload":{"id":"SESSION_order","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                r#"{"payload":{"call_id":"CALL_early_out","is_error":true,"output":"failed","type":"function_call_output"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"arguments":"{\"cmd\":\"false\"}","call_id":"CALL_early_out","name":"exec_command","type":"function_call"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
            ];
            let path = dir.path().join("early.jsonl");
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            // 1. Within a single batch:
            let db_one = store();
            let stats_one =
                ingest_jsonl_with_key(&db_one, "src-one", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                stats_one.tool_scan,
                ToolScanCounts {
                    calls: 1,
                    new_calls: 1,
                    results: 1,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools_one = db_one.load_tools().unwrap();
            assert_eq!(tools_one.len(), 1);
            assert_eq!(tools_one[0].failed, Some(true));

            // 2. Split across batches (batch size 2 puts session_meta + output in batch 1, call in batch 2):
            let db_split = store();
            let small_limits = crate::sdk::ReadLimits {
                encoded_bytes: 8 * 1024 * 1024,
                nesting_depth: 64,
                decoded_records_per_batch: 2,
                line_attempts: None,
            };
            let stats_split = ingest_jsonl_limited(
                &db_split,
                "src-split",
                "codex",
                &path,
                Some(b"d1-key"),
                None,
                || Ok(()),
                &small_limits,
            )
            .unwrap();
            assert_eq!(
                stats_split.tool_scan,
                ToolScanCounts {
                    calls: 1,
                    new_calls: 1,
                    results: 1,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools_split = db_split.load_tools().unwrap();
            assert_eq!(tools_split.len(), 1);
            assert_eq!(tools_split[0].failed, Some(true));
        }

        #[test]
        fn d1_h_codex_without_session_header_uses_distinct_per_file_fallback_matching_other_facts()
        {
            let dir = AdmittedTestDir::new("d1-no-header");
            let path_a = dir.path().join("no_header_a.jsonl");
            let path_b = dir.path().join("no_header_b.jsonl");
            // Two header-less Codex files, each with usage, message, and 2 failing tool calls.
            let lines_a = [
                r#"{"payload":{"content":[{"text":"prompt a","type":"input_text"}],"role":"user","type":"message"},"timestamp":"2026-11-12T17:44:10.000Z","type":"response_item"}"#,
                r#"{"payload":{"info":{"total_token_usage":{"cache_write_input_tokens":0,"cached_input_tokens":0,"input_tokens":5,"output_tokens":3,"reasoning_output_tokens":0}},"type":"token_count"},"timestamp":"2026-11-12T17:44:10.500Z","type":"event_msg"}"#,
                r#"{"payload":{"call_id":"CALL_nh_a1","input":"ls","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_nh_a1","exit_code":1,"output":[{"text":"err","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
                r#"{"payload":{"item":{"command":["cargo","check"],"exit_code":1,"type":"CommandExecution"},"type":"item_completed"},"timestamp":"2026-11-12T17:44:13.000Z","type":"event_msg"}"#,
            ];
            let lines_b = [
                r#"{"payload":{"content":[{"text":"prompt b","type":"input_text"}],"role":"user","type":"message"},"timestamp":"2026-11-12T17:44:14.000Z","type":"response_item"}"#,
                r#"{"payload":{"info":{"total_token_usage":{"cache_write_input_tokens":0,"cached_input_tokens":0,"input_tokens":7,"output_tokens":2,"reasoning_output_tokens":0}},"type":"token_count"},"timestamp":"2026-11-12T17:44:14.500Z","type":"event_msg"}"#,
                r#"{"payload":{"call_id":"CALL_nh_b1","input":"ls","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:15.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_nh_b1","exit_code":1,"output":[{"text":"err","type":"input_text"}],"type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:16.000Z","type":"response_item"}"#,
                r#"{"payload":{"item":{"command":["cargo","check"],"exit_code":1,"type":"CommandExecution"},"type":"item_completed"},"timestamp":"2026-11-12T17:44:17.000Z","type":"event_msg"}"#,
            ];
            fs::write(&path_a, format!("{}\n", lines_a.join("\n"))).unwrap();
            fs::write(&path_b, format!("{}\n", lines_b.join("\n"))).unwrap();

            let key = b"d1-key";
            let db_keyed = store();
            let stats_a =
                ingest_jsonl_with_key(&db_keyed, "src-nh-a", "codex", &path_a, Some(key)).unwrap();
            let stats_b =
                ingest_jsonl_with_key(&db_keyed, "src-nh-b", "codex", &path_b, Some(key)).unwrap();
            assert_eq!(stats_a.tool_scan.calls, 2);
            assert_eq!(stats_b.tool_scan.calls, 2);

            let expected_a = seal_session(Some(key), "codex", "codex-file:src-nh-a");
            let expected_b = seal_session(Some(key), "codex", "codex-file:src-nh-b");
            assert_ne!(
                expected_a, expected_b,
                "two header-less files must receive different per-file fallback sessions"
            );

            let tools = db_keyed.load_tools().unwrap();
            assert_eq!(tools.len(), 4);
            let tools_a: Vec<_> = tools
                .iter()
                .filter(|t| t.source_key.starts_with("src-nh-a:"))
                .collect();
            let tools_b: Vec<_> = tools
                .iter()
                .filter(|t| t.source_key.starts_with("src-nh-b:"))
                .collect();
            assert_eq!(tools_a.len(), 2);
            assert_eq!(tools_b.len(), 2);
            assert!(tools_a.iter().all(|t| t.native_session == expected_a));
            assert!(tools_b.iter().all(|t| t.native_session == expected_b));

            // Tool sessions match the session used by the same file's other facts.
            let usages = db_keyed.load_usage().unwrap();
            assert_eq!(usages.len(), 2);
            let usage_a = usages
                .iter()
                .find(|u| u.source_key.starts_with("src-nh-a:"))
                .unwrap();
            let usage_b = usages
                .iter()
                .find(|u| u.source_key.starts_with("src-nh-b:"))
                .unwrap();
            assert_eq!(usage_a.native_session, expected_a);
            assert_eq!(usage_b.native_session, expected_b);

            let messages = db_keyed.load_messages().unwrap();
            assert_eq!(messages.len(), 2);
            let msg_a = messages
                .iter()
                .find(|m| m.source_key.starts_with("src-nh-a:"))
                .unwrap();
            let msg_b = messages
                .iter()
                .find(|m| m.source_key.starts_with("src-nh-b:"))
                .unwrap();
            assert_eq!(msg_a.native_session.as_deref(), Some(expected_a.as_str()));
            assert_eq!(msg_b.native_session.as_deref(), Some(expected_b.as_str()));

            // Loop evaluation (3 consecutive failures within 600s) does not span header-less files:
            // 2 failures in file A + 2 failures in file B must not combine into a 4-failure loop.
            let obs = db_keyed.load_codex_observations().unwrap();
            assert_eq!(obs.len(), 4);
            let loops = dendro_core::codex_command_loops(&obs);
            assert!(
                loops.is_empty(),
                "failure runs must not carry over across header-less files: {loops:?}"
            );
        }

        #[test]
        fn d1_i_local_shell_call_recorded_and_command_content_never_persisted() {
            let dir = AdmittedTestDir::new("d1-local-shell");
            let path = dir.path().join("local_shell.jsonl");
            let lines = [
                r#"{"payload":{"id":"SESSION_shell","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                r#"{"payload":{"action":{"command":["bash","-lc","cat skills/shell-audit/SKILL.md && echoD1_LOCAL_SHELL_CMD_CANARY"],"type":"exec"},"call_id":"CALL_sh_1","status":"completed","type":"local_shell_call"},"timestamp":"2026-11-12T17:44:11.000Z","type":"response_item"}"#,
                r#"{"payload":{"call_id":"CALL_sh_1","output":"{\"output\":\"D1_LOCAL_SHELL_OUT_CANARY\",\"metadata\":{\"exit_code\":0}}","type":"local_shell_call_output"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
            ];
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let db_path = dir.path().join("analytics.duckdb");
            let db = open_test_analytics(&db_path);
            let stats =
                ingest_jsonl_with_key(&db, "src-sh", "codex", &path, Some(b"d1-key")).unwrap();
            assert!(!stats.coverage.partial, "coverage must be complete");
            assert_eq!(
                stats.tool_scan,
                ToolScanCounts {
                    calls: 1,
                    new_calls: 1,
                    results: 1,
                    late_results: 0,
                    unmatched_results: 0,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools = db.load_tools().unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name, "local_shell");
            assert_eq!(tools[0].failed, Some(false));
            assert!(tools[0].fingerprint.is_some());

            let skills = db.load_skills().unwrap();
            assert_eq!(skills.len(), 1);
            assert_eq!(skills[0].skill, "shell-audit");

            for canary in ["D1_LOCAL_SHELL_CMD_CANARY", "D1_LOCAL_SHELL_OUT_CANARY"] {
                assert!(
                    !db.contains_text(canary).unwrap(),
                    "command/output canary leaked into store: {canary}"
                );
            }
            drop(db);
            let raw_bytes = fs::read(&db_path).unwrap();
            let lossy = String::from_utf8_lossy(&raw_bytes);
            for canary in ["D1_LOCAL_SHELL_CMD_CANARY", "D1_LOCAL_SHELL_OUT_CANARY"] {
                assert!(!lossy.contains(canary), "canary in db file: {canary}");
            }
        }

        #[test]
        fn d1_j_command_execution_and_call_id_only_matching_semantics() {
            let dir = AdmittedTestDir::new("d1-cmd-and-callid");
            let db = store();
            let path = dir.path().join("cmd_callid.jsonl");
            let lines = [
                r#"{"payload":{"id":"SESSION_cc","model_provider":"openai","timestamp":"2026-11-12T17:44:10.000Z"},"timestamp":"2026-11-12T17:44:10.000Z","type":"session_meta"}"#,
                // CommandExecution item: counted in calls, new_calls, and prefix_skipped on replay
                r#"{"payload":{"item":{"command":["cargo","test"],"exit_code":0,"type":"CommandExecution"},"type":"item_completed"},"timestamp":"2026-11-12T17:44:11.000Z","type":"event_msg"}"#,
                // Call without call_id (only message id): counted as call-only, never matched by id
                r#"{"payload":{"id":"MSG_only_1","input":"ls","name":"exec","type":"custom_tool_call"},"timestamp":"2026-11-12T17:44:12.000Z","type":"response_item"}"#,
                // Output with id=="MSG_only_1" and no call_id: must NOT match the call above
                r#"{"payload":{"id":"MSG_only_1","is_error":true,"output":"err","type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:13.000Z","type":"response_item"}"#,
                // Output with call_id=="MSG_only_1": also must NOT match because the call had no call_id
                r#"{"payload":{"call_id":"MSG_only_1","is_error":true,"output":"err","type":"custom_tool_call_output"},"timestamp":"2026-11-12T17:44:14.000Z","type":"response_item"}"#,
            ];
            fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();

            let first =
                ingest_jsonl_with_key(&db, "src-cc", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                first.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 2,
                    results: 0,
                    late_results: 0,
                    unmatched_results: 2,
                    prefix_skipped: 0,
                    duplicate_call_id: 0,
                }
            );
            let tools = db.load_tools().unwrap();
            assert_eq!(tools.len(), 2);
            assert_eq!(tools[0].name, "CommandExecution");
            assert_eq!(tools[0].failed, Some(false));
            assert_eq!(tools[1].name, "exec");
            assert_eq!(
                tools[1].failed, None,
                "call without call_id is never matched"
            );

            let replay =
                ingest_jsonl_with_key(&db, "src-cc", "codex", &path, Some(b"d1-key")).unwrap();
            assert_eq!(
                replay.tool_scan,
                ToolScanCounts {
                    calls: 2,
                    new_calls: 0,
                    results: 0,
                    late_results: 0,
                    unmatched_results: 2,
                    prefix_skipped: 2,
                    duplicate_call_id: 0,
                }
            );
        }
    }
}

pub fn walk_jsonl(root: &Path) -> Vec<PathBuf> {
    collect_jsonl(root)
        .map(|found| found.files)
        .unwrap_or_default()
}

/// Files found under a root, and how many entries or directories below the
/// root could not be listed or inspected and were skipped.
pub(crate) struct JsonlDiscovery {
    pub files: Vec<PathBuf>,
    pub skipped: u64,
}

/// An unreadable root is an error. One bad entry below it is skipped and
/// counted, so the readable files around it are still discovered.
pub(crate) fn walk_jsonl_checked(root: &Path) -> Result<JsonlDiscovery> {
    collect_jsonl(root)
}

#[cfg(test)]
type IngestFailpointHook = Box<dyn FnMut(usize, dendro_core::IngestBatchStage) -> Result<()>>;

#[cfg(test)]
thread_local! {
    static UNINSPECTABLE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static PARSED_LINES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static INGEST_FAILPOINT: std::cell::RefCell<Option<IngestFailpointHook>> = const { std::cell::RefCell::new(None) };
    static INGEST_BATCH_INDEX: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn commit_ingest_batch_checked(
    store: &AnalyticsStore,
    batch: &dendro_core::IngestBatch<'_>,
) -> Result<()> {
    #[cfg(test)]
    {
        let has_hook = INGEST_FAILPOINT.with(|slot| slot.borrow().is_some());
        if has_hook {
            let batch_idx = INGEST_BATCH_INDEX.with(|idx| {
                let current = idx.get();
                idx.set(current + 1);
                current
            });
            return store.commit_ingest_batch_with_hook(batch, |stage| {
                INGEST_FAILPOINT.with(|slot| {
                    if let Some(hook) = slot.borrow_mut().as_mut() {
                        hook(batch_idx, stage)
                    } else {
                        Ok(())
                    }
                })
            });
        }
    }
    store.commit_ingest_batch(batch)
}

#[cfg(test)]
pub(crate) fn with_ingest_failpoint<T>(
    hook: impl FnMut(usize, dendro_core::IngestBatchStage) -> Result<()> + 'static,
    f: impl FnOnce() -> T,
) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            INGEST_FAILPOINT.with(|slot| *slot.borrow_mut() = None);
            INGEST_BATCH_INDEX.with(|idx| idx.set(0));
        }
    }
    INGEST_BATCH_INDEX.with(|idx| idx.set(0));
    INGEST_FAILPOINT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    let _reset = Reset;
    f()
}

/// Tests make one named entry fail at the real inspection boundary, as a file
/// that vanishes or turns unreadable between listing and inspection does.
#[cfg(test)]
pub(crate) fn make_uninspectable(path: Option<PathBuf>) {
    UNINSPECTABLE.with(|slot| *slot.borrow_mut() = path);
}

fn inspect_entry(path: &Path) -> std::io::Result<fs::Metadata> {
    #[cfg(test)]
    if UNINSPECTABLE.with(|slot| slot.borrow().as_deref() == Some(path)) {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    fs::symlink_metadata(path)
}

fn collect_jsonl(root: &Path) -> Result<JsonlDiscovery> {
    let mut out = Vec::new();
    let mut skipped = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if dir == root => return Err(error.into()),
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            let path = entry.path();
            let meta = match inspect_entry(&path) {
                Ok(meta) => meta,
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.file_type().is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl") {
                out.push(path);
            }
        }
    }
    Ok(JsonlDiscovery {
        files: out,
        skipped,
    })
}

#[cfg(test)]
mod sealed_header_tests {
    #[test]
    fn partial_first_header_is_not_identity_evidence_beyond_the_complete_line_cutoff() {
        let header = br#"{"type":"session_meta","payload":{"id":"future-session"}}"#;
        let partial = super::file_session("codex", &mut &header[..], "source").unwrap();
        assert!(!partial.from_header);
        let mut complete = header.to_vec();
        complete.push(b'\n');
        let complete = super::file_session("codex", &mut &complete[..], "source").unwrap();
        assert!(complete.from_header);
        assert_eq!(complete.raw, "future-session");
    }
}

#[cfg(test)]
mod hostile_input_tests {
    use super::*;
    use crate::sdk::ReadLimits;

    const LINE: &str = r#"{"type":"system","sessionId":"s"}"#;

    fn limits(encoded_bytes: u64, per_batch: usize) -> ReadLimits {
        ReadLimits {
            encoded_bytes,
            nesting_depth: 64,
            decoded_records_per_batch: per_batch,
            line_attempts: None,
        }
    }

    fn run(
        name: &str,
        body: &str,
        limits: &ReadLimits,
    ) -> (AnalyticsStore, std::path::PathBuf, FileStats) {
        let dir =
            std::env::temp_dir().join(format!("dendro-hostile-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let store = AnalyticsStore::open_path(&dir.join("a.duckdb"), "key").unwrap();
        let path = dir.join("claude.jsonl");
        fs::write(&path, body).unwrap();
        let stats = ingest_jsonl_limited(
            &store,
            "claude",
            "claude",
            &path,
            None,
            None,
            || Ok(()),
            limits,
        )
        .unwrap();
        (store, path, stats)
    }

    #[test]
    fn oversize_line_is_quarantined_and_following_lines_ingest() {
        let big = "x".repeat(5000);
        let body = format!("{LINE}\n{{\"pad\":\"{big}\"}}\n{LINE}\n");
        let limits = limits(200, 1024);
        let (store, path, stats) = run("oversize", &body, &limits);
        assert_eq!(stats.records_read, 3);
        let shown = path.display().to_string();
        assert!(store
            .has_warning(&shown, "encoded_record_exceeds_adapter_limit")
            .unwrap());
        let (_, offset, _) = store.source_state("claude").unwrap().unwrap();
        assert_eq!(offset as usize, body.len());
        // A re-run reads nothing new and does not move the watermark.
        let again = ingest_jsonl_limited(
            &store,
            "claude",
            "claude",
            &path,
            None,
            None,
            || Ok(()),
            &limits,
        )
        .unwrap();
        assert_eq!(again.records_read, 0);
        let (_, offset, _) = store.source_state("claude").unwrap().unwrap();
        assert_eq!(offset as usize, body.len());
    }

    #[test]
    fn capped_line_reader_never_retains_more_than_the_limit() {
        let body = format!("{}\nok\n", "y".repeat(100_000));
        let mut reader = BufReader::with_capacity(64, body.as_bytes());
        let mut hasher = Sha256::new();
        match read_capped_line(&mut reader, 50, &mut hasher).unwrap() {
            CappedLine::Oversize { len } => assert_eq!(len, 100_001),
            _ => panic!("expected oversize"),
        }
        match read_capped_line(&mut reader, 50, &mut hasher).unwrap() {
            CappedLine::Line(line) => assert_eq!(line, b"ok\n"),
            _ => panic!("expected line"),
        }
        let mut whole = Sha256::new();
        whole.update(body.as_bytes());
        assert_eq!(hasher.finalize(), whole.finalize());
    }

    #[test]
    fn unterminated_oversize_tail_is_not_committed() {
        let body = format!("{LINE}\n{}", "z".repeat(5000));
        let (store, _, _) = run("tail", &body, &limits(200, 1024));
        let (_, offset, _) = store.source_state("claude").unwrap().unwrap();
        assert_eq!(offset as usize, LINE.len() + 1);
    }

    #[test]
    fn depth_64_is_accepted_and_65_is_quarantined() {
        let nest = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        let body = format!("{}\n{}\n", nest(64), nest(65));
        let (store, path, stats) = run("depth", &body, &limits(8 * 1024, 1024));
        assert_eq!(stats.records_read, 2);
        let shown = path.display().to_string();
        assert!(store
            .has_warning(&shown, "nesting_depth_exceeds_limit")
            .unwrap());
        let only_64 = format!("{}\n", nest(64));
        let (store, path, _) = run("depth64", &only_64, &limits(8 * 1024, 1024));
        assert!(!store
            .has_warning(&path.display().to_string(), "nesting_depth_exceeds_limit")
            .unwrap());
        // Brackets inside strings do not count.
        let quoted = format!("{{\"s\":\"{}\"}}\n", "[".repeat(200));
        let (store, path, _) = run("depthstr", &quoted, &limits(8 * 1024, 1024));
        assert!(!store
            .has_warning(&path.display().to_string(), "nesting_depth_exceeds_limit")
            .unwrap());
    }

    #[test]
    fn batch_cap_continues_without_losing_records() {
        let body = format!("{LINE}\n").repeat(10);
        let (store, _, stats) = run("batch", &body, &limits(8 * 1024, 3));
        assert_eq!(stats.records_read, 10);
        let (_, offset, _) = store.source_state("claude").unwrap().unwrap();
        assert_eq!(offset as usize, body.len());
    }

    fn read_facts(store: &AnalyticsStore) -> String {
        let mut usage: Vec<_> = store
            .load_usage()
            .unwrap()
            .iter()
            .map(|fact| format!("{fact:?}"))
            .collect();
        let mut tools: Vec<_> = store
            .load_tools()
            .unwrap()
            .iter()
            .map(|fact| format!("{fact:?}"))
            .collect();
        let mut messages: Vec<_> = store
            .load_messages()
            .unwrap()
            .iter()
            .map(|fact| format!("{fact:?}"))
            .collect();
        usage.sort();
        tools.sort();
        messages.sort();
        format!("{usage:#?}\n{tools:#?}\n{messages:#?}")
    }

    /// Tool calls and their results fall on opposite sides of a batch cap, and
    /// every fourth call fails, so pairing has to survive the batch boundary.
    fn conversation(rounds: usize) -> String {
        let mut body = String::new();
        for round in 0..rounds {
            let failed = round % 4 == 0;
            body.push_str(&format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{{\"id\":\"a{round}\",\"role\":\"assistant\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"t{round}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"f{round}\"}}}}],\"usage\":{{\"input_tokens\":3,\"output_tokens\":4,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
            ));
            body.push_str(&format!(
                "{{\"type\":\"user\",\"sessionId\":\"s\",\"timestamp\":\"2026-10-09T00:00:02Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"t{round}\",\"is_error\":{failed},\"content\":\"ok\"}}]}}}}\n"
            ));
            body.push_str(
                "{\"type\":\"user\",\"sessionId\":\"s\",\"timestamp\":\"2026-10-09T00:00:03Z\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n",
            );
        }
        body
    }

    fn parsed_lines() -> u64 {
        PARSED_LINES.with(|parsed| parsed.get())
    }

    #[test]
    fn a_multi_batch_read_matches_a_single_batch_read_and_parses_each_line_once() {
        // Many small batches against one batch over the same file.
        let rounds = 40;
        let body = conversation(rounds);
        let lines = body.lines().count() as u64;
        let before = parsed_lines();
        let (batched, path, stats) = run("many-batches", &body, &limits(8 * 1024, 7));
        let batched_parses = parsed_lines() - before;
        let before = parsed_lines();
        let (single, _, whole) = run("one-batch", &body, &limits(8 * 1024, 1 << 20));
        let single_parses = parsed_lines() - before;
        assert_eq!(batched_parses, lines, "every line is parsed exactly once");
        assert_eq!(single_parses, lines);
        assert_eq!(stats.records_read, whole.records_read);
        assert_eq!(stats.usage_records, whole.usage_records);
        assert_eq!(read_facts(&batched), read_facts(&single));
        let failed = batched
            .load_tools()
            .unwrap()
            .iter()
            .filter(|tool| tool.failed == Some(true))
            .count();
        assert_eq!(failed, rounds.div_ceil(4));
        let (_, offset, digest) = batched.source_state("claude").unwrap().unwrap();
        assert_eq!(offset as usize, body.len());
        assert_eq!(
            digest,
            single.source_state("claude").unwrap().unwrap().2,
            "the carried hash equals a whole-file hash"
        );
        // An idle re-run reads the prefix once and adds nothing.
        let again = ingest_jsonl_limited(
            &batched,
            "claude",
            "claude",
            &path,
            None,
            None,
            || Ok(()),
            &limits(8 * 1024, 7),
        )
        .unwrap();
        assert_eq!(again.records_read, 0);
        assert_eq!(read_facts(&batched), read_facts(&single));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn idle_reruns_of_a_defective_file_add_no_warning_rows() {
        let body = format!("{LINE}\nnot-json\n{LINE}\n");
        // A private root: only the staged open serves direct runtime queries.
        let root = dendro_core::platform_v1::create_user_private_root_with_choice(
            "dendro-idle-",
            &dendro_core::platform_v1::StorageRootChoice::UserProfile,
        )
        .unwrap();
        let db = root.path().join("a.duckdb");
        drop(AnalyticsStore::open_path(&db, "key").unwrap());
        let store = AnalyticsStore::open_staged(&db).unwrap();
        let path = root.path().join("claude.jsonl");
        fs::write(&path, &body).unwrap();
        let first = ingest_jsonl_limited(
            &store,
            "claude",
            "claude",
            &path,
            None,
            None,
            || Ok(()),
            &limits(8 * 1024, 1024),
        )
        .unwrap();
        assert!(first.coverage.partial);
        let rerun = |store: &AnalyticsStore| {
            ingest_jsonl_limited(
                store,
                "claude",
                "claude",
                &path,
                None,
                None,
                || Ok(()),
                &limits(8 * 1024, 1024),
            )
            .unwrap()
        };
        let rows = store.warning_count().unwrap();
        assert!(rows > 0);
        for _ in 0..2 {
            let again = rerun(&store);
            assert_eq!(again.records_read, 0);
        }
        assert_eq!(store.warning_count().unwrap(), rows);
        // New bytes that are defective in the same generation add no second
        // partial-generation row.
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut file, b"still-not-json\n").unwrap();
        let grown = rerun(&store);
        assert_eq!(grown.records_read, 1);
        let partial_rows: i64 = store
            .with_private_connection(|conn| {
                Ok(conn.query_row(
                    "SELECT COUNT(*) FROM warnings WHERE reason LIKE 'coverage-partial generation=%'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(partial_rows, 1);
    }

    #[test]
    fn registry_limits_never_exceed_the_global_ceilings() {
        for source in ["claude", "codex", "pi", "grok", "unknown"] {
            let limits = crate::capture_registry_v1::Registry::reader_limits(source);
            assert!(limits.encoded_bytes <= crate::sdk::GLOBAL_MAX_RECORD_BYTES);
            assert!(limits.nesting_depth <= crate::sdk::GLOBAL_MAX_DEPTH);
            assert!(limits.decoded_records_per_batch <= crate::sdk::GLOBAL_MAX_BATCH_RECORDS);
        }
    }

    #[test]
    fn d3_ingest_computes_link_id_before_sealing_and_matches_g0a_cross_product_vectors() {
        let dir = std::env::temp_dir().join(format!(
            "dendro-d3-ingest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = AnalyticsStore::open_in_memory("d3-key").unwrap();
        let tool_key = b"0123456789abcdef0123456789abcdef";

        // Load expected values from vendored docs/contracts/link-id-v1/vectors/g0a.json:
        let g0a_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../docs/contracts/link-id-v1/vectors/g0a.json");
        let g0a_json: Value =
            serde_json::from_str(&fs::read_to_string(&g0a_path).unwrap()).unwrap();
        let vectors = g0a_json["vectors"].as_array().unwrap();
        let find_vec = |id: &str| {
            vectors
                .iter()
                .find(|v| v["id"].as_str() == Some(id))
                .unwrap()
        };
        let claude_vec = find_vec("g0a_claude_s2_session_a_dendro_session");
        let codex_vec = find_vec("g0a_codex_s2_session_1_rollout");

        let g0a_k_link_hex = claude_vec["intermediates"]["k_link_hex"].as_str().unwrap();
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            g0a_k_link_hex,
            claude_vec["inputs"]["org"].as_str(),
            claude_vec["inputs"]["endpoint_scope"].as_str(),
            claude_vec["inputs"]["team"].as_str(),
            claude_vec["inputs"]["epoch"].as_str(),
        );

        // 1. Claude session with g0a raw sessionId (g0a_claude_s2_session_a_dendro_session)
        let claude_raw = claude_vec["inputs"]["native_session"].as_str().unwrap();
        let claude_expected_link = claude_vec["expected"]["link_id"].as_str().unwrap();
        let claude_path = dir.join("claude.jsonl");
        fs::write(
            &claude_path,
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"{claude_raw}\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude",
            "claude",
            &claude_path,
            Some(tool_key),
            &link_cfg,
        )
        .unwrap();

        // 2. Codex session with header (g0a_codex_s2_session_1_rollout)
        let codex_raw = codex_vec["inputs"]["native_session"].as_str().unwrap();
        let codex_expected_link = codex_vec["expected"]["link_id"].as_str().unwrap();
        let codex_path = dir.join("codex.jsonl");
        fs::write(
            &codex_path,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{codex_raw}\"}}}}\n{{\"timestamp\":\"2026-10-09T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"total_token_usage\":{{\"input_tokens\":12,\"cached_input_tokens\":2,\"cache_write_input_tokens\":0,\"output_tokens\":4,\"reasoning_output_tokens\":1}}}}}}}}\n"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex",
            "codex",
            &codex_path,
            Some(tool_key),
            &link_cfg,
        )
        .unwrap();

        // 3. Pi session with header
        let pi_raw = "0984094a-e1e0-442e-8da4-06bf7c61e265";
        let (pi_expected_link, pi_expected_reason) =
            link_cfg.resolve_session_link(Some("pi"), Some(pi_raw), None);
        assert!(pi_expected_reason.is_none());
        assert_ne!(pi_expected_link, "unlinked");
        let pi_path = dir.join("pi.jsonl");
        fs::write(
            &pi_path,
            format!(
                "{{\"type\":\"session\",\"id\":\"{pi_raw}\"}}\n{{\"type\":\"message\",\"id\":\"p1\",\"timestamp\":\"2026-10-09T00:00:03Z\",\"message\":{{\"role\":\"assistant\",\"usage\":{{\"input\":8,\"output\":3,\"cacheRead\":0,\"cacheWrite\":0,\"reasoning\":0}}}}}}\n"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(&store, "src-pi", "pi", &pi_path, Some(tool_key), &link_cfg)
            .unwrap();

        // 4. Session ID transformed by seal_session (contains secret-shaped token):
        //    proves link_id is computed from the RAW session BEFORE seal_session, while
        //    only the sealed native_session (`<opaque>\t[redacted]`) is persisted.
        let secret_session_raw = "sk-ant-session-raw-before-seal-987654";
        let (expected_secret_link, expected_secret_reason) =
            link_cfg.resolve_session_link(Some("claude"), Some(secret_session_raw), None);
        assert!(expected_secret_reason.is_none());
        assert_ne!(expected_secret_link, "unlinked");
        let secret_claude_path = dir.join("claude_sealed.jsonl");
        fs::write(
            &secret_claude_path,
            format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"{secret_session_raw}\",\"timestamp\":\"2026-10-09T00:00:04Z\",\"message\":{{\"id\":\"m-sec\",\"role\":\"assistant\",\"usage\":{{\"input_tokens\":5,\"output_tokens\":2,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}}}}\n"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude-sealed",
            "claude",
            &secret_claude_path,
            Some(tool_key),
            &link_cfg,
        )
        .unwrap();

        let facts = store.load_session_facts().unwrap();
        assert_eq!(facts.len(), 4);

        let claude_sealed = seal_session(Some(tool_key), "claude", claude_raw);
        let codex_sealed = seal_session(Some(tool_key), "codex", codex_raw);
        let pi_sealed = seal_session(Some(tool_key), "pi", pi_raw);
        let secret_sealed = seal_session(Some(tool_key), "claude", secret_session_raw);
        assert_ne!(secret_sealed, secret_session_raw);
        assert!(secret_sealed.ends_with("\t[redacted]"));

        let claude_fact = facts.iter().find(|f| f.source_id == "src-claude").unwrap();
        assert_eq!(claude_fact.native_session, claude_sealed);
        assert_eq!(claude_fact.link_id, claude_expected_link);
        assert_eq!(claude_fact.unlinked_reason, None);

        let codex_fact = facts.iter().find(|f| f.source_id == "src-codex").unwrap();
        assert_eq!(codex_fact.native_session, codex_sealed);
        assert_eq!(codex_fact.link_id, codex_expected_link);
        assert_eq!(codex_fact.unlinked_reason, None);

        let pi_fact = facts.iter().find(|f| f.source_id == "src-pi").unwrap();
        assert_eq!(pi_fact.native_session, pi_sealed);
        assert_eq!(pi_fact.link_id, pi_expected_link);
        assert_eq!(pi_fact.unlinked_reason, None);

        let secret_fact = facts
            .iter()
            .find(|f| f.source_id == "src-claude-sealed")
            .unwrap();
        assert_eq!(secret_fact.native_session, secret_sealed);
        assert_eq!(secret_fact.link_id, expected_secret_link);
        assert_eq!(secret_fact.unlinked_reason, None);
        // Verify that computing link_id AFTER seal_session would NOT have produced expected_secret_link:
        let (wrong_after_seal, _) =
            link_cfg.resolve_session_link(Some("claude"), Some(&secret_sealed), None);
        assert_eq!(wrong_after_seal, "unlinked");
        assert_ne!(secret_fact.link_id, wrong_after_seal);

        // Verify usage_facts still carry the exact same sealed native_session as pre-D3:
        let usages = store.load_usage().unwrap();
        assert!(usages.iter().any(|u| u.native_session == claude_sealed));
        assert!(usages.iter().any(|u| u.native_session == codex_sealed));
        assert!(usages.iter().any(|u| u.native_session == pi_sealed));
        assert!(usages.iter().any(|u| u.native_session == secret_sealed));

        // Verify raw secret session ID and K_link are never persisted in session_facts or usage_facts:
        let dumped = format!("{facts:?}\n{usages:?}");
        assert!(!dumped.contains(secret_session_raw));
        assert!(!dumped.contains(g0a_k_link_hex));

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn d3_ingest_unlinks_headerless_synthetic_non_harness_origin_unconfigured_and_short_key() {
        let dir = std::env::temp_dir().join(format!(
            "dendro-d3-unlinked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = AnalyticsStore::open_in_memory("d3-unlinked-key").unwrap();
        let tool_key = b"0123456789abcdef0123456789abcdef";

        let valid_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"22".repeat(32),
            Some("acme"),
            Some("host-01"),
            Some("core"),
            Some("2026-11"),
        );

        // 1. Header-less Codex file -> synthetic `codex-file:src-codex-no-hdr` -> unlinked (missing_native_session)
        let codex_no_hdr = dir.join("codex_no_hdr.jsonl");
        fs::write(
            &codex_no_hdr,
            "{\"timestamp\":\"2026-10-09T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":2,\"reasoning_output_tokens\":0}}}}\n",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-no-hdr",
            "codex",
            &codex_no_hdr,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        // 2. Missing sessionId on Claude line -> parser fallback `claude-session` -> unlinked (missing_native_session)
        let claude_syn = dir.join("claude_syn.jsonl");
        fs::write(
            &claude_syn,
            "{\"type\":\"assistant\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{\"id\":\"m-syn\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude-syn",
            "claude",
            &claude_syn,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        // 3. Transcript line containing `"origin": "x"` does NOT unlink a native session
        //    (origin is assigned by dendro's parser, never read from transcript content).
        let claude_content_origin = dir.join("claude_origin.jsonl");
        fs::write(
            &claude_content_origin,
            "{\"type\":\"assistant\",\"origin\":\"x\",\"sessionId\":\"real-session-123\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{\"id\":\"m-orig\",\"origin\":\"x\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude-origin",
            "claude",
            &claude_content_origin,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        // 4. No link config -> unlinked (invalid_key_material)
        let unconfigured = dendro_core::SessionLinkConfig::unconfigured();
        let claude_unconf = dir.join("claude_unconf.jsonl");
        fs::write(
            &claude_unconf,
            "{\"type\":\"assistant\",\"sessionId\":\"real-session-456\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{\"id\":\"m-unc\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude-unconf",
            "claude",
            &claude_unconf,
            Some(tool_key),
            &unconfigured,
        )
        .unwrap();

        // 5. Short key (< 32 bytes) -> unlinked (invalid_key_material)
        let short_cfg = dendro_core::SessionLinkConfig::from_key_slice(
            &[0x99; 16],
            Some("acme"),
            Some("host-01"),
            None,
            None,
        );
        let claude_short = dir.join("claude_short.jsonl");
        fs::write(
            &claude_short,
            "{\"type\":\"assistant\",\"sessionId\":\"real-session-789\",\"timestamp\":\"2026-10-09T00:00:01Z\",\"message\":{\"id\":\"m-short\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-claude-short",
            "claude",
            &claude_short,
            Some(tool_key),
            &short_cfg,
        )
        .unwrap();

        let facts = store.load_session_facts().unwrap();
        let find_fact = |src: &str| facts.iter().find(|f| f.source_id == src).unwrap();

        let f_no_hdr = find_fact("src-codex-no-hdr");
        assert_eq!(f_no_hdr.link_id, "unlinked");
        assert_eq!(
            f_no_hdr.unlinked_reason.as_deref(),
            Some("missing_native_session")
        );
        assert_eq!(
            f_no_hdr.native_session,
            seal_session(Some(tool_key), "codex", "codex-file:src-codex-no-hdr")
        );

        let f_syn = find_fact("src-claude-syn");
        assert_eq!(f_syn.link_id, "unlinked");
        assert_eq!(
            f_syn.unlinked_reason.as_deref(),
            Some("missing_native_session")
        );

        let (expected_origin_link, _) = valid_cfg.resolve_session_link(
            Some("claude"),
            Some("real-session-123"),
            Some("harness"),
        );
        let f_origin = find_fact("src-claude-origin");
        assert_eq!(f_origin.link_id, expected_origin_link);
        assert_ne!(f_origin.link_id, "unlinked");
        assert_eq!(f_origin.unlinked_reason, None);

        // Non-native caller path (export / imported origin) sets non-harness origin -> unlinked:
        let (non_native_link, non_native_reason) = valid_cfg.resolve_session_link(
            Some("claude"),
            Some("real-session-123"),
            Some("imported"),
        );
        assert_eq!(non_native_link, "unlinked");
        assert_eq!(
            non_native_reason.map(|r| r.as_str()),
            Some("non_harness_origin")
        );

        let f_unconf = find_fact("src-claude-unconf");
        assert_eq!(f_unconf.link_id, "unlinked");
        assert_eq!(
            f_unconf.unlinked_reason.as_deref(),
            Some("invalid_key_material")
        );

        let f_short = find_fact("src-claude-short");
        assert_eq!(f_short.link_id, "unlinked");
        assert_eq!(
            f_short.unlinked_reason.as_deref(),
            Some("invalid_key_material")
        );

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn d3_reingest_persists_header_conflict_and_upserts_one_row_per_session_identity() {
        let dir = std::env::temp_dir().join(format!(
            "dendro-d3-reingest-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let store = AnalyticsStore::open_in_memory("d3-reingest-key").unwrap();
        let tool_key = b"0123456789abcdef0123456789abcdef";
        let valid_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"33".repeat(32),
            Some("acme"),
            Some("host-01"),
            Some("core"),
            Some("2026-11"),
        );

        // 1. Plain append -> exactly one row across appends
        let codex_plain = dir.join("codex_plain.jsonl");
        let line1 = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-plain-1\"}}\n";
        let usage1 = "{\"timestamp\":\"2026-10-09T00:00:01Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":2,\"reasoning_output_tokens\":0}}}}\n";
        let usage2 = "{\"timestamp\":\"2026-10-09T00:00:02Z\",\"type\":\"event_msg\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":20,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":4,\"reasoning_output_tokens\":0}}}}\n";
        fs::write(&codex_plain, format!("{line1}{usage1}")).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-plain",
            "codex",
            &codex_plain,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        fs::write(&codex_plain, format!("{line1}{usage1}{usage2}")).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-plain",
            "codex",
            &codex_plain,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        let plain_rows: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-plain")
            .collect();
        assert_eq!(plain_rows.len(), 1);
        assert_ne!(plain_rows[0].link_id, "unlinked");
        assert_eq!(plain_rows[0].unlinked_reason, None);

        // 2. Conflicting header in gen 1 plus an appended batch -> still unlinked, with exactly one row
        let codex_conflict = dir.join("codex_conflict.jsonl");
        let hdr1 = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-conflict-a\"}}\n";
        let hdr2 = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-conflict-b\"}}\n";
        fs::write(&codex_conflict, format!("{hdr1}{hdr2}{usage1}")).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-conflict",
            "codex",
            &codex_conflict,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        // Append non-conflicting usage in second pass:
        fs::write(&codex_conflict, format!("{hdr1}{hdr2}{usage1}{usage2}")).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-conflict",
            "codex",
            &codex_conflict,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        let conflict_rows_after_append: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-conflict")
            .collect();
        assert_eq!(conflict_rows_after_append.len(), 1);
        assert_eq!(conflict_rows_after_append[0].link_id, "unlinked");
        assert_eq!(
            conflict_rows_after_append[0].unlinked_reason.as_deref(),
            Some("missing_native_session")
        );

        // Even if the file is rewritten in generation 2 without the conflicting second header,
        // a session unlinked in generation 1 can never become linked in generation 2:
        fs::write(&codex_conflict, format!("{hdr1}{usage1}")).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-conflict",
            "codex",
            &codex_conflict,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();

        let conflict_rows_gen2: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-conflict")
            .collect();
        assert_eq!(conflict_rows_gen2.len(), 1);
        assert_eq!(conflict_rows_gen2[0].link_id, "unlinked");
        assert_eq!(
            conflict_rows_gen2[0].unlinked_reason.as_deref(),
            Some("missing_native_session")
        );
        assert!(conflict_rows_gen2[0].header_conflict);
        assert_eq!(conflict_rows_gen2[0].generation, 2);

        // Even if the path string changes for the same source_id in generation 3,
        // the header_conflict lock (keyed by source_id, not path.display()) still holds:
        let codex_conflict_relocated = dir.join("codex_conflict_relocated.jsonl");
        fs::write(&codex_conflict_relocated, hdr1).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-conflict",
            "codex",
            &codex_conflict_relocated,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        let conflict_rows_gen3: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-conflict")
            .collect();
        assert_eq!(conflict_rows_gen3.len(), 1);
        assert_eq!(conflict_rows_gen3[0].link_id, "unlinked");
        assert!(conflict_rows_gen3[0].header_conflict);
        assert_eq!(conflict_rows_gen3[0].generation, 3);

        // 3. Unconfigured run, then configured -> linked (claude, codex, pi, grok)
        let unconfigured_cfg = dendro_core::SessionLinkConfig::unconfigured();
        let claude_unconf_then_conf = dir.join("claude_unconf_then_conf.jsonl");
        fs::write(
            &claude_unconf_then_conf,
            "{\"type\":\"assistant\",\"timestamp\":\"2026-10-09T00:00:00Z\",\"sessionId\":\"claude-relink-1\",\"message\":{\"id\":\"m-relink-1\",\"usage\":{\"input_tokens\":5,\"output_tokens\":1,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n",
        )
        .unwrap();
        let codex_unconf_then_conf = dir.join("codex_unconf_then_conf.jsonl");
        fs::write(
            &codex_unconf_then_conf,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-relink-1\"}}}}\n{usage1}"
            ),
        )
        .unwrap();
        let pi_unconf_then_conf = dir.join("pi_unconf_then_conf.jsonl");
        fs::write(
            &pi_unconf_then_conf,
            "{\"type\":\"session\",\"id\":\"pi-relink-1\"}\n{\"type\":\"message\",\"timestamp\":\"2026-10-09T00:00:00Z\",\"message\":{\"role\":\"assistant\",\"usage\":{\"input\":4,\"output\":1,\"cacheRead\":0,\"cacheWrite\":0}}}\n",
        )
        .unwrap();
        let grok_dir = dir.join("grok_relink");
        fs::create_dir_all(&grok_dir).unwrap();
        let grok_unconf_then_conf = grok_dir.join("updates.jsonl");
        fs::write(
            &grok_unconf_then_conf,
            "{\"method\":\"session/update\",\"params\":{\"sessionId\":\"grok-relink-1\",\"update\":{\"sessionUpdate\":\"usage_update\",\"_meta\":{\"tokenUsage\":{\"inputTokens\":3,\"outputTokens\":1,\"cachedInputTokens\":0,\"reasoningOutputTokens\":0}}}}}\n",
        )
        .unwrap();

        for (src_id, harness, file_path) in [
            ("src-relink-claude", "claude", &claude_unconf_then_conf),
            ("src-relink-codex", "codex", &codex_unconf_then_conf),
            ("src-relink-pi", "pi", &pi_unconf_then_conf),
            ("src-relink-grok", "grok", &grok_unconf_then_conf),
        ] {
            ingest_jsonl_with_link_config(
                &store,
                src_id,
                harness,
                file_path,
                Some(tool_key),
                &unconfigured_cfg,
            )
            .unwrap();
            let before: Vec<_> = store
                .load_session_facts()
                .unwrap()
                .into_iter()
                .filter(|f| f.source_id == src_id)
                .collect();
            assert_eq!(before.len(), 1);
            assert_eq!(before[0].link_id, "unlinked");
            assert_eq!(
                before[0].unlinked_reason.as_deref(),
                Some("invalid_key_material")
            );
            assert!(!before[0].header_conflict);

            // Second run with valid_cfg on the same unchanged file -> recomputed and linked!
            ingest_jsonl_with_link_config(
                &store,
                src_id,
                harness,
                file_path,
                Some(tool_key),
                &valid_cfg,
            )
            .unwrap();
            let after: Vec<_> = store
                .load_session_facts()
                .unwrap()
                .into_iter()
                .filter(|f| f.source_id == src_id)
                .collect();
            assert_eq!(after.len(), 1);
            assert_ne!(after[0].link_id, "unlinked");
            assert_eq!(after[0].link_id.len(), 64);
            assert_eq!(after[0].unlinked_reason, None);
            assert!(!after[0].header_conflict);
        }

        // 4. Missing org fixed later -> linked (and fallback {harness}-file: reason recomputed)
        let missing_org_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"33".repeat(32),
            None,
            Some("host-01"),
            Some("core"),
            Some("2026-11"),
        );
        let codex_missing_org = dir.join("codex_missing_org.jsonl");
        fs::write(
            &codex_missing_org,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-org-fix-1\"}}}}\n{usage1}"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-org-fix",
            "codex",
            &codex_missing_org,
            Some(tool_key),
            &missing_org_cfg,
        )
        .unwrap();
        let org_before: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-org-fix")
            .collect();
        assert_eq!(org_before.len(), 1);
        assert_eq!(org_before[0].link_id, "unlinked");
        assert_eq!(
            org_before[0].unlinked_reason.as_deref(),
            Some("missing_org")
        );

        ingest_jsonl_with_link_config(
            &store,
            "src-codex-org-fix",
            "codex",
            &codex_missing_org,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        let org_after: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-org-fix")
            .collect();
        assert_eq!(org_after.len(), 1);
        assert_ne!(org_after[0].link_id, "unlinked");
        assert_eq!(org_after[0].unlinked_reason, None);

        // Fallback {harness}-file: row also updates its unlinked_reason when config changes
        let codex_fallback_only = dir.join("codex_fallback_only.jsonl");
        fs::write(&codex_fallback_only, usage1).unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-fallback-only",
            "codex",
            &codex_fallback_only,
            Some(tool_key),
            &missing_org_cfg,
        )
        .unwrap();
        let fb_before: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-fallback-only")
            .collect();
        assert_eq!(fb_before.len(), 1);
        assert_eq!(fb_before[0].link_id, "unlinked");
        assert_eq!(fb_before[0].unlinked_reason.as_deref(), Some("missing_org"));

        ingest_jsonl_with_link_config(
            &store,
            "src-codex-fallback-only",
            "codex",
            &codex_fallback_only,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        let fb_after: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-fallback-only")
            .collect();
        assert_eq!(fb_after.len(), 1);
        assert_eq!(fb_after[0].link_id, "unlinked");
        assert_eq!(
            fb_after[0].unlinked_reason.as_deref(),
            Some("missing_native_session")
        );

        // 5. Partial line-1 first pass (and zero-byte first pass), then the full file ->
        //    the header session is linked and the fallback row is retired!
        let codex_partial = dir.join("codex_partial_line1.jsonl");
        // First pass: unterminated partial line 1
        fs::write(
            &codex_partial,
            "{\"type\":\"session_meta\",\"payload\":{\"id\":\"sess-after-partial\"",
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-partial",
            "codex",
            &codex_partial,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        let partial_pass1: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-partial")
            .collect();
        assert_eq!(partial_pass1.len(), 1);
        assert_eq!(partial_pass1[0].link_id, "unlinked");
        assert_eq!(
            partial_pass1[0].unlinked_reason.as_deref(),
            Some("missing_native_session")
        );
        assert_eq!(
            partial_pass1[0].native_session,
            seal_session(Some(tool_key), "codex", "codex-file:src-codex-partial")
        );

        // Second pass: full line 1 + usage -> fallback row retired, header session linked!
        fs::write(
            &codex_partial,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"sess-after-partial\"}}}}\n{usage1}"
            ),
        )
        .unwrap();
        ingest_jsonl_with_link_config(
            &store,
            "src-codex-partial",
            "codex",
            &codex_partial,
            Some(tool_key),
            &valid_cfg,
        )
        .unwrap();
        let partial_pass2: Vec<_> = store
            .load_session_facts()
            .unwrap()
            .into_iter()
            .filter(|f| f.source_id == "src-codex-partial")
            .collect();
        assert_eq!(
            partial_pass2.len(),
            1,
            "fallback row must be retired when real header session appears"
        );
        assert_eq!(
            partial_pass2[0].native_session,
            seal_session(Some(tool_key), "codex", "sess-after-partial")
        );
        assert_ne!(partial_pass2[0].link_id, "unlinked");
        assert_eq!(partial_pass2[0].unlinked_reason, None);
        assert!(!partial_pass2[0].header_conflict);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn crash_boundary_failpoints_claude_codex_and_export_roll_back_and_replay_identically() {
        use super::tests::{open_test_analytics, AdmittedTestDir};
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4a-crash-boundary");
        let dir = scratch.path();
        let tool_key = b"d4a-crash-boundary-tool-key-0000";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"44".repeat(32),
            Some("acme"),
            Some("host-d4a"),
            Some("core"),
            Some("2026-11"),
        );

        let empty_db = dir.join("empty_seed.duckdb");
        let empty_snap = {
            let store = open_test_analytics(&empty_db);
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        let table_rows = |snap: &[(String, Vec<String>)], name: &str| -> usize {
            snap.iter()
                .find(|(t, _)| t == name)
                .map(|(_, rows)| rows.len())
                .unwrap_or(0)
        };

        // 1. Claude crash-boundary failpoints across every batch write stage.
        let claude_path = dir.join("claude.jsonl");
        let claude_raw = concat!(
            "{\"type\":\"assistant\",\"sessionId\":\"claude-s1\",\"agentId\":\"claude-child-1\",\"isSidechain\":true,\"permissionMode\":\"acceptEdits\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"message\":{\"id\":\"msg-1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"effort\":\"high\",\"usage\":{\"input_tokens\":100,\"output_tokens\":50,\"cache_read_input_tokens\":20,\"cache_creation_input_tokens\":10},\"content\":[{\"type\":\"text\",\"text\":\"hi\"},{\"type\":\"tool_use\",\"id\":\"tu-1\",\"name\":\"Skill\",\"input\":{\"skill\":\"commit\"}},{\"type\":\"tool_use\",\"id\":\"tu-2\",\"name\":\"Bash\",\"input\":{\"command\":\"cargo test\"}}]}}\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-s1\",\"timestamp\":\"2026-10-15T12:00:05Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tu-1\",\"is_error\":false},{\"type\":\"tool_result\",\"tool_use_id\":\"tu-2\",\"is_error\":false}]}}\n",
            "{\"type\":\"mystery_event\",\"sessionId\":\"claude-s1\"}\n"
        );
        fs::write(&claude_path, claude_raw).unwrap();

        let claude_ref_db = dir.join("claude_ref.duckdb");
        fs::copy(&empty_db, &claude_ref_db).unwrap();
        let claude_expected = {
            let store = AnalyticsStore::open_existing(&claude_ref_db, "key").unwrap();
            ingest_jsonl_with_link_config(
                &store,
                "src-claude",
                "claude",
                &claude_path,
                Some(tool_key),
                &link_cfg,
            )
            .unwrap();
            store.checkpoint().unwrap();
            let snap = store.canonical_table_snapshot().unwrap();
            for required in [
                "source_files",
                "file_source_baselines",
                "usage_facts",
                "tool_facts",
                "message_facts",
                "skill_facts",
                "session_edges",
                "security_facts",
                "session_facts",
                "warnings",
            ] {
                assert!(
                    table_rows(&snap, required) > 0,
                    "Claude fixture must populate {required}"
                );
            }
            snap
        };

        let claude_stages = [
            IngestBatchStage::AfterBaseline,
            IngestBatchStage::AfterUsageFacts,
            IngestBatchStage::AfterUsageModels,
            IngestBatchStage::AfterToolFacts,
            IngestBatchStage::AfterToolCategories,
            IngestBatchStage::AfterToolSettlement,
            IngestBatchStage::AfterMessageFacts,
            IngestBatchStage::AfterSkillFacts,
            IngestBatchStage::AfterSessionEdges,
            IngestBatchStage::AfterSecurityFacts,
            IngestBatchStage::AfterSessionFacts,
            IngestBatchStage::AfterWarnings,
            IngestBatchStage::AfterWatermark,
            IngestBatchStage::BeforeReaderReplacement,
            IngestBatchStage::AfterReaderReplacement,
            IngestBatchStage::BeforeSourceSessionUpdate,
            IngestBatchStage::BeforeCommit,
        ];

        for (idx, stage) in claude_stages.into_iter().enumerate() {
            let db_path = dir.join(format!("claude_stage_{idx}.duckdb"));
            fs::copy(&empty_db, &db_path).unwrap();
            {
                let store = AnalyticsStore::open_existing(&db_path, "key").unwrap();
                let mut hit = false;
                let err = with_ingest_failpoint(
                    move |_, at| {
                        if at == stage {
                            anyhow::bail!("claude failpoint at {stage:?}");
                        }
                        Ok(())
                    },
                    || {
                        hit = true;
                        ingest_jsonl_with_link_config(
                            &store,
                            "src-claude",
                            "claude",
                            &claude_path,
                            Some(tool_key),
                            &link_cfg,
                        )
                    },
                )
                .unwrap_err();
                assert!(hit);
                assert!(
                    err.to_string().contains("claude failpoint"),
                    "unexpected error at {stage:?}: {err}"
                );
            }
            let reopened = AnalyticsStore::open_existing(&db_path, "key").unwrap();
            assert_eq!(
                reopened.source_state("src-claude").unwrap(),
                None,
                "Claude watermark must remain None after failure at {stage:?}"
            );
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                empty_snap,
                "Reopened Claude DB must contain nothing after failure at {stage:?}"
            );
            ingest_jsonl_with_link_config(
                &reopened,
                "src-claude",
                "claude",
                &claude_path,
                Some(tool_key),
                &link_cfg,
            )
            .unwrap();
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                claude_expected,
                "Claude replay after failure at {stage:?} must match uninterrupted run"
            );
        }

        // 2. Codex crash-boundary failpoints (including D1 tool scan and D3 session facts).
        let codex_path = dir.join("codex.jsonl");
        let codex_raw = concat!(
            "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"payload\":{\"id\":\"codex-s1\",\"source\":{\"subagent\":{\"thread_spawn\":{\"parent_thread_id\":\"codex-parent-1\"}}}}}\n",
            "{\"type\":\"turn_context\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"payload\":{\"model\":\"gpt-5-codex\",\"effort\":\"high\",\"approval_policy\":\"on-request\",\"sandbox_policy\":{\"type\":\"workspace-write\"}}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:02Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":150,\"cached_input_tokens\":30,\"cache_write_input_tokens\":10,\"output_tokens\":60,\"reasoning_output_tokens\":15}}}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-10-15T12:00:03Z\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"call-1\",\"name\":\"Skill\",\"arguments\":\"{\\\"skill\\\":\\\"review\\\"}\"}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-10-15T12:00:04Z\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"call-1\",\"output\":\"{\\\"status\\\":\\\"completed\\\"}\"}}\n",
            "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:05Z\",\"payload\":{\"type\":\"item_completed\",\"item\":{\"type\":\"CommandExecution\",\"command\":[\"cargo\",\"test\"],\"exit_code\":0}}}\n",
            "{\"type\":\"response_item\",\"timestamp\":\"2026-10-15T12:00:06Z\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"done\"}]}}\n",
            "{\"type\":\"unknown_codex_event\",\"payload\":{}}\n"
        );
        fs::write(&codex_path, codex_raw).unwrap();

        let codex_ref_db = dir.join("codex_ref.duckdb");
        fs::copy(&empty_db, &codex_ref_db).unwrap();
        let codex_expected = {
            let store = AnalyticsStore::open_existing(&codex_ref_db, "key").unwrap();
            let stats = ingest_jsonl_with_link_config(
                &store,
                "src-codex",
                "codex",
                &codex_path,
                Some(tool_key),
                &link_cfg,
            )
            .unwrap();
            assert_eq!(stats.tool_scan.calls, 2);
            assert_eq!(stats.tool_scan.new_calls, 2);
            assert_eq!(stats.tool_scan.results, 1);
            let sf = store.load_session_facts().unwrap();
            assert_eq!(sf.len(), 1);
            assert_eq!(sf[0].link_id.len(), 64);
            assert_ne!(sf[0].link_id, "unlinked");
            store.checkpoint().unwrap();
            let snap = store.canonical_table_snapshot().unwrap();
            for required in [
                "source_files",
                "file_source_baselines",
                "codex_counters",
                "usage_facts",
                "tool_facts",
                "message_facts",
                "skill_facts",
                "session_edges",
                "security_facts",
                "session_facts",
                "warnings",
            ] {
                assert!(
                    table_rows(&snap, required) > 0,
                    "Codex fixture must populate {required}"
                );
            }
            snap
        };

        let codex_stages = [
            IngestBatchStage::AfterBaseline,
            IngestBatchStage::AfterCounters,
            IngestBatchStage::AfterUsageFacts,
            IngestBatchStage::AfterUsageModels,
            IngestBatchStage::AfterToolFacts,
            IngestBatchStage::AfterToolCategories,
            IngestBatchStage::AfterToolSettlement,
            IngestBatchStage::AfterMessageFacts,
            IngestBatchStage::AfterSkillFacts,
            IngestBatchStage::AfterSessionEdges,
            IngestBatchStage::AfterSecurityFacts,
            IngestBatchStage::AfterSessionFacts,
            IngestBatchStage::AfterWarnings,
            IngestBatchStage::AfterWatermark,
            IngestBatchStage::BeforeReaderReplacement,
            IngestBatchStage::AfterReaderReplacement,
            IngestBatchStage::BeforeSourceSessionUpdate,
            IngestBatchStage::BeforeCommit,
        ];

        for (idx, stage) in codex_stages.into_iter().enumerate() {
            let db_path = dir.join(format!("codex_stage_{idx}.duckdb"));
            fs::copy(&empty_db, &db_path).unwrap();
            {
                let store = AnalyticsStore::open_existing(&db_path, "key").unwrap();
                let err = with_ingest_failpoint(
                    move |_, at| {
                        if at == stage {
                            anyhow::bail!("codex failpoint at {stage:?}");
                        }
                        Ok(())
                    },
                    || {
                        ingest_jsonl_with_link_config(
                            &store,
                            "src-codex",
                            "codex",
                            &codex_path,
                            Some(tool_key),
                            &link_cfg,
                        )
                    },
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("codex failpoint"),
                    "unexpected error at {stage:?}: {err}"
                );
            }
            let reopened = AnalyticsStore::open_existing(&db_path, "key").unwrap();
            assert_eq!(
                reopened.source_state("src-codex").unwrap(),
                None,
                "Codex watermark must remain None after failure at {stage:?}"
            );
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                empty_snap,
                "Reopened Codex DB must contain nothing after failure at {stage:?}"
            );
            ingest_jsonl_with_link_config(
                &reopened,
                "src-codex",
                "codex",
                &codex_path,
                Some(tool_key),
                &link_cfg,
            )
            .unwrap();
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                codex_expected,
                "Codex replay after failure at {stage:?} must match uninterrupted run"
            );
        }

        // 3. Export connector (Devin ATIF-v1.7 with usage + tools + warnings + watermark).
        let export_dir = dir.join("devin_exports");
        fs::create_dir_all(&export_dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&export_dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let devin_file = export_dir.join("trajectory.jsonl");
        let devin_raw = "{\"schema_version\":\"ATIF-v1.7\",\"session_id\":\"devin-sess-1\",\"steps\":[{\"step_id\":1,\"source\":\"agent\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"metrics\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"cached_tokens\":0,\"cost\":0.05},\"tool_calls\":[{\"tool_call_id\":\"tc-1\",\"function_name\":\"bash\"}]}]}\n";
        fs::write(&devin_file, devin_raw).unwrap();
        let connector = crate::DevinConnector::new(&export_dir, tool_key.to_vec());

        let devin_ref_db = dir.join("devin_ref.duckdb");
        fs::copy(&empty_db, &devin_ref_db).unwrap();
        let devin_expected = {
            let store = AnalyticsStore::open_existing(&devin_ref_db, "key").unwrap();
            connector.ingest_file(&store, &devin_file).unwrap();
            store.checkpoint().unwrap();
            let snap = store.canonical_table_snapshot().unwrap();
            for required in [
                "source_files",
                "file_source_baselines",
                "usage_facts",
                "tool_facts",
                "warnings",
            ] {
                assert!(
                    table_rows(&snap, required) > 0,
                    "Devin export fixture must populate {required}"
                );
            }
            snap
        };

        let export_stages = [
            IngestBatchStage::AfterBaseline,
            IngestBatchStage::AfterUsageFacts,
            IngestBatchStage::AfterToolFacts,
            IngestBatchStage::AfterWarnings,
            IngestBatchStage::AfterWatermark,
            IngestBatchStage::BeforeReaderReplacement,
            IngestBatchStage::AfterReaderReplacement,
            IngestBatchStage::BeforeSourceSessionUpdate,
            IngestBatchStage::BeforeCommit,
        ];

        for (idx, stage) in export_stages.into_iter().enumerate() {
            let db_path = dir.join(format!("devin_stage_{idx}.duckdb"));
            fs::copy(&empty_db, &db_path).unwrap();
            {
                let store = AnalyticsStore::open_existing(&db_path, "key").unwrap();
                let err = with_ingest_failpoint(
                    move |_, at| {
                        if at == stage {
                            anyhow::bail!("export failpoint at {stage:?}");
                        }
                        Ok(())
                    },
                    || connector.ingest_file(&store, &devin_file),
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("export failpoint"),
                    "unexpected error at {stage:?}: {err}"
                );
            }
            let reopened = AnalyticsStore::open_existing(&db_path, "key").unwrap();
            assert!(
                reopened.load_sources().unwrap().is_empty(),
                "Export watermark must remain absent after failure at {stage:?}"
            );
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                empty_snap,
                "Reopened Export DB must contain nothing after failure at {stage:?}"
            );
            connector.ingest_file(&reopened, &devin_file).unwrap();
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                devin_expected,
                "Export replay after failure at {stage:?} must match uninterrupted run"
            );
        }
    }

    #[test]
    fn two_consecutive_batches_mid_pass_failure_persists_batch1_session_facts_and_converges_on_rerun(
    ) {
        use super::tests::{open_test_analytics, AdmittedTestDir};
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4a-multi-batch");
        let dir = scratch.path();
        let tool_key = b"d4a-multi-batch-tool-key-0000000";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"55".repeat(32),
            Some("acme"),
            Some("host-d4a"),
            Some("core"),
            Some("2026-11"),
        );
        let limits = crate::sdk::ReadLimits {
            encoded_bytes: 1 << 20,
            nesting_depth: 64,
            decoded_records_per_batch: 2,
            line_attempts: None,
        };

        let empty_db = dir.join("empty_seed.duckdb");
        {
            let store = open_test_analytics(&empty_db);
            store.checkpoint().unwrap();
        }

        // Part A: 4-record Codex file spanning 2 batches (2 records per batch).
        // Batch 0 emits an unsettled function_call (c1) and commits the batch-0 session_facts
        // row + native_session; Batch 1 settles c1 and emits token_count usage.
        let codex_multi = dir.join("codex_two_batches.jsonl");
        let line1 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"payload\":{\"id\":\"codex-multi-1\"}}\n";
        let line2 = "{\"type\":\"response_item\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"payload\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"exec_command\",\"arguments\":\"{\\\"cmd\\\":\\\"cargo check\\\"}\"}}\n";
        let line3 = "{\"type\":\"response_item\",\"timestamp\":\"2026-10-15T12:00:02Z\",\"payload\":{\"type\":\"function_call_output\",\"call_id\":\"c1\",\"output\":\"{\\\"exit_code\\\":0}\"}}\n";
        let line4 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:03Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":50,\"cached_input_tokens\":10,\"cache_write_input_tokens\":0,\"output_tokens\":20,\"reasoning_output_tokens\":5}}}}\n";
        fs::write(&codex_multi, format!("{line1}{line2}{line3}{line4}")).unwrap();
        let batch0_bytes = (line1.len() + line2.len()) as i64;
        let expected_codex_sealed = seal_session(Some(tool_key), "codex", "codex-multi-1");

        let multi_ref_db = dir.join("multi_ref.duckdb");
        fs::copy(&empty_db, &multi_ref_db).unwrap();
        let multi_expected = {
            let store = AnalyticsStore::open_existing(&multi_ref_db, "key").unwrap();
            ingest_jsonl_limited_with_link(
                &store,
                "src-multi",
                "codex",
                &codex_multi,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
            )
            .unwrap();
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        let batch2_stages = [
            IngestBatchStage::AfterBaseline,
            IngestBatchStage::AfterCounters,
            IngestBatchStage::AfterUsageFacts,
            IngestBatchStage::AfterToolFacts,
            IngestBatchStage::AfterToolSettlement,
            IngestBatchStage::AfterSessionFacts,
            IngestBatchStage::AfterWatermark,
            IngestBatchStage::BeforeReaderReplacement,
            IngestBatchStage::AfterReaderReplacement,
            IngestBatchStage::BeforeSourceSessionUpdate,
            IngestBatchStage::BeforeCommit,
        ];

        let mut batch0_reference_snap: Option<Vec<(String, Vec<String>)>> = None;
        for (idx, stage) in batch2_stages.into_iter().enumerate() {
            let db_path = dir.join(format!("multi_stage_{idx}.duckdb"));
            fs::copy(&empty_db, &db_path).unwrap();
            {
                let store = AnalyticsStore::open_existing(&db_path, "key").unwrap();
                let err = with_ingest_failpoint(
                    move |batch_idx, at| {
                        if batch_idx == 1 && at == stage {
                            anyhow::bail!("batch-2 failpoint at {stage:?}");
                        }
                        Ok(())
                    },
                    || {
                        ingest_jsonl_limited_with_link(
                            &store,
                            "src-multi",
                            "codex",
                            &codex_multi,
                            Some(tool_key),
                            None,
                            || Ok(()),
                            &limits,
                            &link_cfg,
                        )
                    },
                )
                .unwrap_err();
                assert!(
                    err.to_string().contains("batch-2 failpoint"),
                    "must fail in batch 2 at {stage:?}: {err}"
                );
            }

            // Reopen after mid-pass failure: Batch 1 is committed (including its session_facts
            // and source_files.native_session), and Batch 2 is completely rolled back.
            let reopened = AnalyticsStore::open_existing(&db_path, "key").unwrap();
            let state = reopened.source_state("src-multi").unwrap().unwrap();
            assert_eq!(
                state.1, batch0_bytes,
                "watermark must stay at batch 1 boundary after batch 2 fails at {stage:?}"
            );
            assert_eq!(
                reopened.source_native_session("src-multi").unwrap(),
                Some(expected_codex_sealed.clone()),
                "source_files.native_session must be durable after batch 1 commits ({stage:?})"
            );
            assert!(
                reopened.load_usage().unwrap().is_empty(),
                "batch 2 usage must not persist after failure at {stage:?}"
            );
            let sf_after_b1 = reopened.load_session_facts().unwrap();
            assert_eq!(
                sf_after_b1.len(),
                1,
                "batch 1 must persist session_facts covered by its watermark ({stage:?})"
            );
            assert_eq!(sf_after_b1[0].native_session, expected_codex_sealed);
            assert_ne!(sf_after_b1[0].link_id, "unlinked");
            assert!(!sf_after_b1[0].header_conflict);
            let tools_after_b1 = reopened.load_tools().unwrap();
            assert_eq!(tools_after_b1.len(), 1);
            assert_eq!(
                tools_after_b1[0].failed, None,
                "batch 2 settlement must roll back when batch 2 fails at {stage:?}"
            );
            let snap_after_b1 = reopened.canonical_table_snapshot().unwrap();
            if let Some(expected_b1) = &batch0_reference_snap {
                assert_eq!(
                    &snap_after_b1, expected_b1,
                    "batch 1 prefix state must be identical regardless of where batch 2 failed ({stage:?})"
                );
            } else {
                batch0_reference_snap = Some(snap_after_b1);
            }

            // Re-run from the Batch 1 watermark without failpoint -> converges to uninterrupted result.
            ingest_jsonl_limited_with_link(
                &reopened,
                "src-multi",
                "codex",
                &codex_multi,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
            )
            .unwrap();
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                multi_expected,
                "resuming after batch 2 failure at {stage:?} must converge to uninterrupted result"
            );
        }

        // Part B: Conflicting session_meta header in Batch 2 flips Batch 1's linked row to unlinked
        // via D3 sticky-conflict upsert and converges to the uninterrupted state.
        let codex_conflict = dir.join("codex_conflict_batches.jsonl");
        let c_line1 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"payload\":{\"id\":\"codex-conflict-a\"}}\n";
        let c_line2 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":5,\"reasoning_output_tokens\":0}}}}\n";
        let c_line3 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:02Z\",\"payload\":{\"id\":\"codex-conflict-b\"}}\n";
        let c_line4 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:03Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":20,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":10,\"reasoning_output_tokens\":0}}}}\n";
        fs::write(
            &codex_conflict,
            format!("{c_line1}{c_line2}{c_line3}{c_line4}"),
        )
        .unwrap();

        let conflict_ref_db = dir.join("conflict_ref.duckdb");
        fs::copy(&empty_db, &conflict_ref_db).unwrap();
        let conflict_expected = {
            let store = AnalyticsStore::open_existing(&conflict_ref_db, "key").unwrap();
            ingest_jsonl_limited_with_link(
                &store,
                "src-conflict",
                "codex",
                &codex_conflict,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
            )
            .unwrap();
            let sf = store.load_session_facts().unwrap();
            assert!(!sf.is_empty());
            assert!(sf
                .iter()
                .all(|f| f.header_conflict && f.link_id == "unlinked"));
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        let conflict_test_db = dir.join("conflict_test.duckdb");
        fs::copy(&empty_db, &conflict_test_db).unwrap();
        {
            let store = AnalyticsStore::open_existing(&conflict_test_db, "key").unwrap();
            let err = with_ingest_failpoint(
                move |batch_idx, at| {
                    if batch_idx == 1 && at == IngestBatchStage::BeforeCommit {
                        anyhow::bail!("stop after batch 1 committed");
                    }
                    Ok(())
                },
                || {
                    ingest_jsonl_limited_with_link(
                        &store,
                        "src-conflict",
                        "codex",
                        &codex_conflict,
                        Some(tool_key),
                        None,
                        || Ok(()),
                        &limits,
                        &link_cfg,
                    )
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("stop after batch 1 committed"));
        }
        let reopened_conflict = AnalyticsStore::open_existing(&conflict_test_db, "key").unwrap();
        let sf_b1 = reopened_conflict.load_session_facts().unwrap();
        assert_eq!(sf_b1.len(), 1);
        assert_ne!(
            sf_b1[0].link_id, "unlinked",
            "Batch 1 reflects lines 1..2 before the conflict on line 3"
        );
        assert!(!sf_b1[0].header_conflict);
        ingest_jsonl_limited_with_link(
            &reopened_conflict,
            "src-conflict",
            "codex",
            &codex_conflict,
            Some(tool_key),
            None,
            || Ok(()),
            &limits,
            &link_cfg,
        )
        .unwrap();
        assert_eq!(
            reopened_conflict.canonical_table_snapshot().unwrap(),
            conflict_expected,
            "Conflicting multi-batch file must converge to uninterrupted header_conflict state after mid-pass failure"
        );
    }

    #[test]
    fn claude_multi_batch_session_in_batch1_only_batch2_fails_rerun_keeps_session_fact_without_fallback(
    ) {
        use super::tests::{open_test_analytics, AdmittedTestDir};
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4a-claude-b1-session");
        let dir = scratch.path();
        let tool_key = b"d4a-claude-b1-tool-key-00000000";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"66".repeat(32),
            Some("acme"),
            Some("host-d4a"),
            Some("core"),
            Some("2026-11"),
        );
        let limits = crate::sdk::ReadLimits {
            encoded_bytes: 1 << 20,
            nesting_depth: 64,
            decoded_records_per_batch: 2,
            line_attempts: None,
        };

        let empty_db = dir.join("empty_seed.duckdb");
        {
            let store = open_test_analytics(&empty_db);
            store.checkpoint().unwrap();
        }

        // Case 1(a): sessionId "claude-session-X" appears ONLY in Batch 1 (lines 1-2).
        // Batch 2 (lines 3-4) has valid Claude records with NO sessionId and NO /message/usage.
        let claude_file = dir.join("claude_b1_only.jsonl");
        let l1 = "{\"type\":\"assistant\",\"sessionId\":\"claude-session-X\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"message\":{\"id\":\"m-x1\",\"role\":\"assistant\",\"usage\":{\"input_tokens\":40,\"output_tokens\":10,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0}}}\n";
        let l2 = "{\"type\":\"user\",\"sessionId\":\"claude-session-X\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"message\":{\"role\":\"user\",\"content\":\"hello\"}}\n";
        let l3 = "{\"type\":\"system\",\"timestamp\":\"2026-10-15T12:00:02Z\"}\n";
        let l4 = "{\"type\":\"custom-title\",\"timestamp\":\"2026-10-15T12:00:03Z\"}\n";
        fs::write(&claude_file, format!("{l1}{l2}{l3}{l4}")).unwrap();

        let expected_sealed_x = seal_session(Some(tool_key), "claude", "claude-session-X");
        let (expected_link_x, _) = link_cfg.resolve_session_link(
            Some("claude"),
            Some("claude-session-X"),
            Some("harness"),
        );
        assert_ne!(expected_link_x, "unlinked");

        let ref_db = dir.join("claude_b1_ref.duckdb");
        fs::copy(&empty_db, &ref_db).unwrap();
        let expected_snap = {
            let store = AnalyticsStore::open_existing(&ref_db, "key").unwrap();
            ingest_jsonl_limited_with_link(
                &store,
                "src-claude-b1",
                "claude",
                &claude_file,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
            )
            .unwrap();
            let sf = store.load_session_facts().unwrap();
            assert_eq!(
                sf.len(),
                1,
                "uninterrupted run must have exactly one session_facts row"
            );
            assert_eq!(sf[0].native_session, expected_sealed_x);
            assert_eq!(sf[0].link_id, expected_link_x);
            assert_eq!(
                store.source_native_session("src-claude-b1").unwrap(),
                Some(expected_sealed_x.clone())
            );
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        let test_db = dir.join("claude_b1_test.duckdb");
        fs::copy(&empty_db, &test_db).unwrap();
        {
            let store = AnalyticsStore::open_existing(&test_db, "key").unwrap();
            let err = with_ingest_failpoint(
                move |batch_idx, at| {
                    if batch_idx == 1 && at == IngestBatchStage::AfterWatermark {
                        anyhow::bail!("claude batch-2 failpoint");
                    }
                    Ok(())
                },
                || {
                    ingest_jsonl_limited_with_link(
                        &store,
                        "src-claude-b1",
                        "claude",
                        &claude_file,
                        Some(tool_key),
                        None,
                        || Ok(()),
                        &limits,
                        &link_cfg,
                    )
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("claude batch-2 failpoint"));
        }

        // Right after Batch 2 fails: Batch 1's session_facts row for X and native_session are durable.
        let reopened = AnalyticsStore::open_existing(&test_db, "key").unwrap();
        let sf_after_b1 = reopened.load_session_facts().unwrap();
        assert_eq!(
            sf_after_b1.len(),
            1,
            "X must already have its session_facts row after batch 1 commits"
        );
        assert_eq!(sf_after_b1[0].native_session, expected_sealed_x);
        assert_eq!(sf_after_b1[0].link_id, expected_link_x);
        assert_eq!(
            reopened.source_native_session("src-claude-b1").unwrap(),
            Some(expected_sealed_x.clone())
        );

        // Rerun from Batch 1's watermark -> X keeps its session_facts row, no spurious claude-session
        // fallback is added, and the final state equals the uninterrupted run.
        ingest_jsonl_limited_with_link(
            &reopened,
            "src-claude-b1",
            "claude",
            &claude_file,
            Some(tool_key),
            None,
            || Ok(()),
            &limits,
            &link_cfg,
        )
        .unwrap();
        let sf_final = reopened.load_session_facts().unwrap();
        assert_eq!(
            sf_final.len(),
            1,
            "rerun must not emit a spurious claude-session fallback row"
        );
        assert_eq!(sf_final[0].native_session, expected_sealed_x);
        assert_eq!(sf_final[0].link_id, expected_link_x);
        assert_eq!(
            reopened.canonical_table_snapshot().unwrap(),
            expected_snap,
            "resumed Claude multi-batch state must equal uninterrupted run"
        );

        // Reverse case: Batch 1 has no sessionId and no usage (so Batch 1 persists the temporary
        // claude-session fallback); Batch 2 has sessionId "claude-session-X" and retires the fallback.
        let claude_rev_file = dir.join("claude_b2_only.jsonl");
        fs::write(&claude_rev_file, format!("{l3}{l4}{l1}{l2}")).unwrap();
        let rev_db = dir.join("claude_b2_rev.duckdb");
        fs::copy(&empty_db, &rev_db).unwrap();
        let rev_store = AnalyticsStore::open_existing(&rev_db, "key").unwrap();
        ingest_jsonl_limited_with_link(
            &rev_store,
            "src-claude-b2",
            "claude",
            &claude_rev_file,
            Some(tool_key),
            None,
            || Ok(()),
            &limits,
            &link_cfg,
        )
        .unwrap();
        let sf_rev = rev_store.load_session_facts().unwrap();
        assert_eq!(
            sf_rev.len(),
            1,
            "Batch 2 real sessionId must retire Batch 1's temporary claude-session fallback"
        );
        assert_eq!(sf_rev[0].native_session, expected_sealed_x);
        assert_eq!(sf_rev[0].link_id, expected_link_x);
    }

    #[test]
    fn codex_multi_batch_conflicting_session_meta_in_batch1_batch2_fails_rerun_agrees_with_uninterrupted(
    ) {
        use super::tests::{open_test_analytics, AdmittedTestDir};
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4a-codex-b1-conflict");
        let dir = scratch.path();
        let tool_key = b"d4a-codex-b1-conflict-key-000000";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"77".repeat(32),
            Some("acme"),
            Some("host-d4a"),
            Some("core"),
            Some("2026-11"),
        );
        let limits = crate::sdk::ReadLimits {
            encoded_bytes: 1 << 20,
            nesting_depth: 64,
            decoded_records_per_batch: 2,
            line_attempts: None,
        };

        let empty_db = dir.join("empty_seed.duckdb");
        {
            let store = open_test_analytics(&empty_db);
            store.checkpoint().unwrap();
        }

        // Case 1(b): conflicting session_meta is in Batch 1 (lines 1-2); Batch 2 (lines 3-4) fails.
        let codex_file = dir.join("codex_b1_conflict.jsonl");
        let l1 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"payload\":{\"id\":\"codex-b1-a\"}}\n";
        let l2 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"payload\":{\"id\":\"codex-b1-b\"}}\n";
        let l3 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:02Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":30,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":10,\"reasoning_output_tokens\":0}}}}\n";
        let l4 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:03Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":60,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":20,\"reasoning_output_tokens\":0}}}}\n";
        fs::write(&codex_file, format!("{l1}{l2}{l3}{l4}")).unwrap();

        let ref_db = dir.join("codex_b1_conflict_ref.duckdb");
        fs::copy(&empty_db, &ref_db).unwrap();
        let expected_snap = {
            let store = AnalyticsStore::open_existing(&ref_db, "key").unwrap();
            ingest_jsonl_limited_with_link(
                &store,
                "src-codex-b1-conflict",
                "codex",
                &codex_file,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
            )
            .unwrap();
            let sf = store.load_session_facts().unwrap();
            assert_eq!(sf.len(), 1);
            assert_eq!(sf[0].link_id, "unlinked");
            assert!(sf[0].header_conflict);
            assert_eq!(
                sf[0].unlinked_reason.as_deref(),
                Some("missing_native_session")
            );
            assert!(store
                .warning_reasons()
                .unwrap()
                .contains(&"conflicting session header".to_string()));
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        let test_db = dir.join("codex_b1_conflict_test.duckdb");
        fs::copy(&empty_db, &test_db).unwrap();
        {
            let store = AnalyticsStore::open_existing(&test_db, "key").unwrap();
            let err = with_ingest_failpoint(
                move |batch_idx, at| {
                    if batch_idx == 1 && at == IngestBatchStage::AfterUsageFacts {
                        anyhow::bail!("codex batch-2 failpoint");
                    }
                    Ok(())
                },
                || {
                    ingest_jsonl_limited_with_link(
                        &store,
                        "src-codex-b1-conflict",
                        "codex",
                        &codex_file,
                        Some(tool_key),
                        None,
                        || Ok(()),
                        &limits,
                        &link_cfg,
                    )
                },
            )
            .unwrap_err();
            assert!(err.to_string().contains("codex batch-2 failpoint"));
        }

        // Right after Batch 2 fails: warnings and session_facts already agree on the conflict in Batch 1.
        let reopened = AnalyticsStore::open_existing(&test_db, "key").unwrap();
        let sf_after_b1 = reopened.load_session_facts().unwrap();
        assert_eq!(sf_after_b1.len(), 1);
        assert_eq!(sf_after_b1[0].link_id, "unlinked");
        assert!(
            sf_after_b1[0].header_conflict,
            "Batch 1 must persist header_conflict=true alongside the conflicting-header warning"
        );
        assert_eq!(
            sf_after_b1[0].unlinked_reason.as_deref(),
            Some("missing_native_session")
        );
        assert!(reopened
            .warning_reasons()
            .unwrap()
            .contains(&"conflicting session header".to_string()));

        // Rerun from Batch 1's watermark -> remains unlinked with header_conflict=true,
        // warnings and session_facts agree, and final state equals uninterrupted run.
        ingest_jsonl_limited_with_link(
            &reopened,
            "src-codex-b1-conflict",
            "codex",
            &codex_file,
            Some(tool_key),
            None,
            || Ok(()),
            &limits,
            &link_cfg,
        )
        .unwrap();
        let sf_final = reopened.load_session_facts().unwrap();
        assert_eq!(sf_final.len(), 1);
        assert_eq!(sf_final[0].link_id, "unlinked");
        assert!(sf_final[0].header_conflict);
        assert_eq!(
            reopened.canonical_table_snapshot().unwrap(),
            expected_snap,
            "resumed Codex conflicting-header state must equal uninterrupted run"
        );
    }

    #[test]
    fn appended_multi_batch_run_with_batch2_failing_keeps_native_session_and_reader_marker() {
        use super::tests::{open_test_analytics, AdmittedTestDir};
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4a-appended-native-session");
        let dir = scratch.path();
        let tool_key = b"d4a-append-native-session-key-00";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"88".repeat(32),
            Some("acme"),
            Some("host-d4a"),
            Some("core"),
            Some("2026-11"),
        );
        let limits = crate::sdk::ReadLimits {
            encoded_bytes: 1 << 20,
            nesting_depth: 64,
            decoded_records_per_batch: 2,
            line_attempts: None,
        };

        let db_path = dir.join("append_native.duckdb");
        let store = open_test_analytics(&db_path);
        let codex_file = dir.join("codex_append.jsonl");
        let l1 = "{\"type\":\"session_meta\",\"timestamp\":\"2026-10-15T12:00:00Z\",\"payload\":{\"id\":\"sess-keep-S\"}}\n";
        let l2 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:01Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":10,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":2,\"reasoning_output_tokens\":0}}}}\n";
        fs::write(&codex_file, format!("{l1}{l2}")).unwrap();

        let expected_s = seal_session(Some(tool_key), "codex", "sess-keep-S");
        ingest_jsonl_limited_with_link(
            &store,
            "src-append-s",
            "codex",
            &codex_file,
            Some(tool_key),
            None,
            || Ok(()),
            &limits,
            &link_cfg,
        )
        .unwrap();
        assert_eq!(
            store.source_native_session("src-append-s").unwrap(),
            Some(expected_s.clone())
        );

        // Append 4 more lines (2 batches of 2 lines each) and make Batch 2 of the appended pass fail.
        let l3 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:02Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":20,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":4,\"reasoning_output_tokens\":0}}}}\n";
        let l4 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:03Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":30,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":6,\"reasoning_output_tokens\":0}}}}\n";
        let l5 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:04Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":40,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":8,\"reasoning_output_tokens\":0}}}}\n";
        let l6 = "{\"type\":\"event_msg\",\"timestamp\":\"2026-10-15T12:00:05Z\",\"payload\":{\"type\":\"token_count\",\"info\":{\"total_token_usage\":{\"input_tokens\":50,\"cached_input_tokens\":0,\"cache_write_input_tokens\":0,\"output_tokens\":10,\"reasoning_output_tokens\":0}}}}\n";
        fs::write(&codex_file, format!("{l1}{l2}{l3}{l4}{l5}{l6}")).unwrap();

        let err = with_ingest_failpoint(
            move |batch_idx, at| {
                if batch_idx == 1 && at == IngestBatchStage::BeforeCommit {
                    anyhow::bail!("appended batch-2 failpoint");
                }
                Ok(())
            },
            || {
                ingest_jsonl_limited_with_link(
                    &store,
                    "src-append-s",
                    "codex",
                    &codex_file,
                    Some(tool_key),
                    None,
                    || Ok(()),
                    &limits,
                    &link_cfg,
                )
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("appended batch-2 failpoint"));
        drop(store);

        let reopened = AnalyticsStore::open_existing(&db_path, "key").unwrap();
        assert_eq!(
            reopened.source_native_session("src-append-s").unwrap(),
            Some(expected_s.clone()),
            "appended multi-batch run with batch 2 failing must keep source_files.native_session = S"
        );
        let reader_marker_session: String = reopened
            .with_private_connection(|conn| {
                Ok(conn.query_row(
                    "SELECT native_session FROM tool_facts WHERE starts_with(source_key, 'dendro-internal:reader:') AND source_id = ?",
                    [dendro_core::redact("src-append-s")],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            reader_marker_session, expected_s,
            "reader-marker session in tool_facts must remain S (never '' or NULL) after batch 1 commits and batch 2 fails"
        );
    }
}

#[cfg(test)]
mod d4c_git_bridge_tests {
    use super::tests::{open_test_analytics, AdmittedTestDir};
    use super::*;
    use std::fs;

    fn independent_lp_hmac(key: &[u8], domain: &str, fields: &[&str]) -> String {
        use sha2::{Digest, Sha256};
        let mut key_block = [0u8; 64];
        if key.len() > 64 {
            let hashed = Sha256::digest(key);
            key_block[..32].copy_from_slice(&hashed);
        } else {
            key_block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..64 {
            ipad[i] ^= key_block[i];
            opad[i] ^= key_block[i];
        }
        let mut inner = Sha256::new();
        inner.update(ipad);
        for s in std::iter::once(domain).chain(fields.iter().copied()) {
            let b = s.as_bytes();
            inner.update((b.len() as u32).to_be_bytes());
            inner.update(b);
        }
        let inner_digest = inner.finalize();
        let mut outer = Sha256::new();
        outer.update(opad);
        outer.update(inner_digest);
        let bytes = outer.finalize();
        let mut hex_out = String::with_capacity(64);
        for byte in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex_out, "{byte:02x}");
        }
        hex_out
    }

    #[test]
    fn rev_parse_head_produces_matched_evidence_with_record_observed_at_and_contract_commit_hmac() {
        let scratch = AdmittedTestDir::new("dendro-d4c-rev-parse");
        let dir = scratch.path();
        let db_path = dir.join("rev_parse.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-rev-parse-tool-key-000000000";
        let raw_export_key = b"fact-export-v1-test-key-32-bytes";
        let export_cfg =
            dendro_core::FactExportConfig::from_raw_key(raw_export_key, "kh_customer_v1");

        let sha_a = "a".repeat(40);
        let sha_256 = "d".repeat(64);

        // 1. Claude session with `git rev-parse HEAD` tool_use + tool_result
        let claude_file = dir.join("claude_rev_parse.jsonl");
        let claude_lines = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"claude-s1\",\"timestamp\":\"2026-11-12T10:15:30Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-rp-1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"claude-s1\",\"timestamp\":\"2026-11-12T10:15:31Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp-1\",\"is_error\":false,\"content\":\"{sha_a}\\n\"}}]}}}}\n"
            ),
            sha_a = sha_a
        );
        fs::write(&claude_file, claude_lines).unwrap();

        ingest_jsonl_with_export_config(
            &store,
            "fixture-source-a",
            "claude",
            &claude_file,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        // 2. Codex session with 64-hex SHA-256 commit in `git rev-parse HEAD` after `git rev-parse --show-object-format`
        //    (both records carry their own `cwd` field per S1).
        let codex_file = dir.join("codex_rev_parse.jsonl");
        let codex_lines = format!(
            concat!(
                "{{\"type\":\"session_meta\",\"timestamp\":\"2026-11-12T11:00:00Z\",\"payload\":{{\"id\":\"codex-a\",\"cwd\":\"/repo\"}}}}\n",
                "{{\"type\":\"event_msg\",\"cwd\":\"/repo\",\"timestamp\":\"2026-11-12T11:00:02Z\",\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"id\":\"cmd-0\",\"type\":\"CommandExecution\",\"command\":[\"git\",\"rev-parse\",\"--show-object-format\"],\"exit_code\":0,\"aggregated_output\":\"sha256\\n\"}}}}}}\n",
                "{{\"type\":\"event_msg\",\"cwd\":\"/repo\",\"timestamp\":\"2026-11-12T11:00:05Z\",\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"id\":\"cmd-1\",\"type\":\"CommandExecution\",\"command\":[\"git\",\"rev-parse\",\"HEAD\"],\"exit_code\":0,\"aggregated_output\":\"{sha_256}\\n\"}}}}}}\n"
            ),
            sha_256 = sha_256
        );
        fs::write(&codex_file, codex_lines).unwrap();

        ingest_jsonl_with_export_config(
            &store,
            "fixture-source-b",
            "codex",
            &codex_file,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        // S5: Without a Ready config in the environment, `load_git_evidence()` returns non_exportable:
        let rows_no_env = store.load_git_evidence().unwrap();
        assert_eq!(rows_no_env.len(), 2);
        assert!(rows_no_env
            .iter()
            .all(|r| r.export_status == "non_exportable" && r.commit_hmac.is_none()));

        // With the Ready `export_cfg`, rows with matching `pseudonym_key_id` are exportable:
        let rows = store.load_git_evidence_with_config(&export_cfg).unwrap();
        assert_eq!(rows.len(), 2);

        let claude_row = rows
            .iter()
            .find(|r| r.source_id == "fixture-source-a")
            .unwrap();
        assert_eq!(claude_row.session_match_status, "matched");
        assert_eq!(
            claude_row.native_session.as_deref(),
            Some(
                dendro_core::git_evidence::seal_git_session(tool_key, "claude", "claude-s1")
                    .as_str()
            )
        );
        assert_ne!(claude_row.native_session.as_deref(), Some("claude-s1"));
        assert_eq!(
            claude_row.observed_at,
            Some(
                chrono::DateTime::parse_from_rfc3339("2026-11-12T10:15:31Z")
                    .unwrap()
                    .with_timezone(&chrono::Utc)
            )
        );
        assert_eq!(claude_row.observed_at_status, "observed");
        assert_eq!(claude_row.export_status, "exportable");
        assert_eq!(
            claude_row.pseudonym_key_id.as_deref(),
            Some("kh_customer_v1")
        );

        // Independent LP-HMAC check with 32-byte key
        let independent_commit_a =
            independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_a]);
        assert_eq!(
            claude_row.commit_hmac.as_deref(),
            Some(independent_commit_a.as_str())
        );

        let codex_row = rows
            .iter()
            .find(|r| r.source_id == "fixture-source-b")
            .unwrap();
        assert_eq!(codex_row.session_match_status, "matched");
        let independent_commit_256 =
            independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_256]);
        assert_eq!(
            codex_row.commit_hmac.as_deref(),
            Some(independent_commit_256.as_str())
        );

        let unkeyed = open_test_analytics(&dir.join("unkeyed.duckdb"));
        ingest_jsonl_with_key(&unkeyed, "fixture-source-a", "claude", &claude_file, None).unwrap();
        let unkeyed_rows = unkeyed.load_git_evidence_by_source().unwrap();
        assert_eq!(unkeyed_rows.len(), 1);
        assert_eq!(unkeyed_rows[0].session_match_status, "unmatched");
        assert!(unkeyed_rows[0].native_session.is_none());
    }

    #[test]
    fn git_log_format_parents_merge_single_and_root_commits() {
        let scratch = AdmittedTestDir::new("dendro-d4c-log-parents");
        let dir = scratch.path();
        let db_path = dir.join("log_parents.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-log-parents-tool-key-0000000";
        let raw_export_key = b"fact-export-v1-test-key-32-bytes";
        let export_cfg =
            dendro_core::FactExportConfig::from_raw_key(raw_export_key, "kh_customer_v1");

        let sha_merge = "a".repeat(40);
        let sha_p1 = "b".repeat(40);
        let sha_p2 = "c".repeat(40);
        let sha_single = "d".repeat(40);
        let sha_root = "e".repeat(40);

        let log_out =
            format!("{sha_merge} {sha_p1} {sha_p2}\\n{sha_single} {sha_p1}\\n{sha_root}\\n");
        let claude_file = dir.join("claude_log.jsonl");
        let claude_lines = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"claude-log-s1\",\"timestamp\":\"2026-11-12T12:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-log-1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -n 3 --format='%H %P'\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"claude-log-s1\",\"timestamp\":\"2026-11-12T12:00:02Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-log-1\",\"is_error\":false,\"content\":\"{log_out}\"}}]}}}}\n"
            ),
            log_out = log_out
        );
        fs::write(&claude_file, claude_lines).unwrap();

        ingest_jsonl_with_export_config(
            &store,
            "src-log",
            "claude",
            &claude_file,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        let rows = store.load_git_evidence_with_config(&export_cfg).unwrap();
        assert_eq!(rows.len(), 3);

        let sealed_merge = dendro_core::seal_commit(Some(tool_key), &sha_merge);
        let sealed_single = dendro_core::seal_commit(Some(tool_key), &sha_single);
        let sealed_root = dendro_core::seal_commit(Some(tool_key), &sha_root);

        let exp_p1_hmac = independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_p1]);
        let exp_p2_hmac = independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_p2]);

        // 1. Two parents -> is_merge = Some(true), ordered parent_hmacs
        let r_merge = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_merge)
            .unwrap();
        assert_eq!(r_merge.merge_status, "observed");
        assert_eq!(r_merge.is_merge, Some(true));
        assert_eq!(r_merge.merge_missing_reason, None);
        assert_eq!(r_merge.parent_hmacs, vec![exp_p1_hmac.clone(), exp_p2_hmac]);

        // 2. Single parent -> is_merge = Some(false), 1 parent_hmac
        let r_single = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_single)
            .unwrap();
        assert_eq!(r_single.merge_status, "observed");
        assert_eq!(r_single.is_merge, Some(false));
        assert_eq!(r_single.merge_missing_reason, None);
        assert_eq!(r_single.parent_hmacs, vec![exp_p1_hmac]);

        // 3. Root commit (empty parents in `%H %P`) -> merge_status = "observed", is_merge = Some(false), empty parent_hmacs
        let r_root = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_root)
            .unwrap();
        assert_eq!(r_root.merge_status, "observed");
        assert_eq!(r_root.is_merge, Some(false));
        assert_eq!(r_root.merge_missing_reason, None);
        assert!(r_root.parent_hmacs.is_empty());

        let cov = store.total_git_evidence_coverage().unwrap();
        assert_eq!(cov.observed, 3);
        assert_eq!(cov.missing_parents, 0);
    }

    #[test]
    fn abbreviated_sha_only_emits_no_evidence_row_and_increments_unresolved_counter() {
        let scratch = AdmittedTestDir::new("dendro-d4c-abbrev");
        let dir = scratch.path();
        let db_path = dir.join("abbrev.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-abbrev-tool-key-000000000000";

        let claude_file = dir.join("claude_abbrev.jsonl");
        let claude_lines = concat!(
            "{\"type\":\"assistant\",\"sessionId\":\"claude-ab-1\",\"timestamp\":\"2026-11-12T13:00:00Z\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{\"type\":\"tool_use\",\"id\":\"tu-c-1\",\"name\":\"Bash\",\"input\":{\"command\":\"git commit -m 'feat: test'\"}},{\"type\":\"tool_use\",\"id\":\"tu-log-s\",\"name\":\"Bash\",\"input\":{\"command\":\"git log -1 --format=%H\"}}]}}\n",
            "{\"type\":\"user\",\"sessionId\":\"claude-ab-1\",\"timestamp\":\"2026-11-12T13:00:01Z\",\"message\":{\"role\":\"user\",\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"tu-c-1\",\"is_error\":false,\"content\":\"[main abc1234] feat: test\\n 1 file changed, 2 insertions(+)\\n\"},{\"type\":\"tool_result\",\"tool_use_id\":\"tu-log-s\",\"is_error\":false,\"content\":\"abc1234\\n\"}]}}\n"
        );
        fs::write(&claude_file, claude_lines).unwrap();

        ingest_jsonl_with_key(&store, "src-abbrev", "claude", &claude_file, Some(tool_key))
            .unwrap();

        let rows = store.load_git_evidence().unwrap();
        assert!(
            rows.is_empty(),
            "abbreviated SHAs must never emit a git_evidence_facts row"
        );

        let cov = store.total_git_evidence_coverage().unwrap();
        assert_eq!(cov.observed, 0);
        assert_eq!(
            cov.unresolved_abbreviated, 2,
            "both abbreviated observations must increment unresolved_abbreviated"
        );
    }

    #[test]
    fn same_sha_in_two_sessions_resolves_to_ambiguous_with_null_session() {
        let scratch = AdmittedTestDir::new("dendro-d4c-ambiguous");
        let dir = scratch.path();
        let db_path = dir.join("ambiguous.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-ambiguous-tool-key-000000000";
        let export_cfg = dendro_core::FactExportConfig::from_raw_key(
            b"fact-export-v1-test-key-32-bytes",
            "kh_customer_v1",
        );

        let sha_same_file = "1".repeat(40);
        let sha_cross_file = "2".repeat(40);

        // Case A: Same SHA observed in two sessions inside a single Claude JSONL file
        let file_a = dir.join("claude_two_sessions.jsonl");
        let lines_a = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"sess-A1\",\"timestamp\":\"2026-11-12T14:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"sess-A1\",\"timestamp\":\"2026-11-12T14:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-1\",\"is_error\":false,\"content\":\"{sha_same_file}\\n\"}}]}}}}\n",
                "{{\"type\":\"assistant\",\"sessionId\":\"sess-A2\",\"timestamp\":\"2026-11-12T14:00:02Z\",\"message\":{{\"id\":\"m2\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-2\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"sess-A2\",\"timestamp\":\"2026-11-12T14:00:03Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-2\",\"is_error\":false,\"content\":\"{sha_same_file}\\n\"}}]}}}}\n"
            ),
            sha_same_file = sha_same_file
        );
        fs::write(&file_a, lines_a).unwrap();
        ingest_jsonl_with_export_config(
            &store,
            "src-same-file",
            "claude",
            &file_a,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        // Case B: Same SHA observed across two separate session files ingested into the same store
        let codex_1 = dir.join("codex_s1.jsonl");
        let codex_2 = dir.join("codex_s2.jsonl");
        fs::write(
            &codex_1,
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":\"2026-11-12T14:10:00Z\",\"payload\":{{\"id\":\"codex-sess-1\"}}}}\n",
                    "{{\"type\":\"event_msg\",\"timestamp\":\"2026-11-12T14:10:05Z\",\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"id\":\"cmd-s1\",\"type\":\"CommandExecution\",\"command\":[\"git\",\"rev-parse\",\"HEAD\"],\"exit_code\":0,\"aggregated_output\":\"{sha_cross_file}\\n\"}}}}}}\n"
                ),
                sha_cross_file = sha_cross_file
            ),
        )
        .unwrap();
        fs::write(
            &codex_2,
            format!(
                concat!(
                    "{{\"type\":\"session_meta\",\"timestamp\":\"2026-11-12T14:20:00Z\",\"payload\":{{\"id\":\"codex-sess-2\"}}}}\n",
                    "{{\"type\":\"event_msg\",\"timestamp\":\"2026-11-12T14:20:05Z\",\"payload\":{{\"type\":\"item_completed\",\"item\":{{\"id\":\"cmd-s2\",\"type\":\"CommandExecution\",\"command\":[\"git\",\"rev-parse\",\"HEAD\"],\"exit_code\":0,\"aggregated_output\":\"{sha_cross_file}\\n\"}}}}}}\n"
                ),
                sha_cross_file = sha_cross_file
            ),
        )
        .unwrap();

        ingest_jsonl_with_export_config(
            &store,
            "src-codex-1",
            "codex",
            &codex_1,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();
        ingest_jsonl_with_export_config(
            &store,
            "src-codex-2",
            "codex",
            &codex_2,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        // Per-source rows are stored separately (3 rows: src-same-file, src-codex-1, src-codex-2)
        let raw_rows = store.load_git_evidence_by_source().unwrap();
        assert_eq!(raw_rows.len(), 3);

        // Cross-source read derives session_match_status across all sources (2 distinct commits)
        let rows = store.load_git_evidence_with_config(&export_cfg).unwrap();
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(
                row.session_match_status, "ambiguous",
                "row {} must be marked ambiguous",
                row.source_key
            );
            assert_eq!(
                row.native_session, None,
                "ambiguous commit must have NULL native_session"
            );
        }
    }

    #[test]
    fn no_parents_recorded_and_on_default_branch_always_not_observed_in_mvp() {
        let scratch = AdmittedTestDir::new("dendro-d4c-not-observed");
        let dir = scratch.path();
        let db_path = dir.join("not_observed.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-not-observed-tool-key-000000";

        let sha_no_parents = "3".repeat(40);
        let sha_with_symbolic = "4".repeat(40);

        // File 1: Branch name "main" alone + `git rev-parse HEAD` (no parents recorded)
        let claude_main_only = dir.join("claude_main_only.jsonl");
        let lines_1 = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"sess-m1\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T15:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"sess-m1\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T15:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-1\",\"is_error\":false,\"content\":\"{sha_no_parents}\\n\"}}]}}}}\n"
            ),
            sha_no_parents = sha_no_parents
        );
        fs::write(&claude_main_only, lines_1).unwrap();
        ingest_jsonl_with_key(
            &store,
            "src-main-only",
            "claude",
            &claude_main_only,
            Some(tool_key),
        )
        .unwrap();

        let rows_1 = store.load_git_evidence().unwrap();
        assert_eq!(rows_1.len(), 1);
        assert_eq!(rows_1[0].merge_status, "not_observed");
        assert_eq!(
            rows_1[0].merge_missing_reason.as_deref(),
            Some("parents_not_recorded")
        );
        assert_eq!(rows_1[0].is_merge, None);
        assert_eq!(rows_1[0].default_branch_status, "not_observed");
        assert_eq!(rows_1[0].on_default_branch, None);

        // File 2: S3 — Even if `git symbolic-ref refs/remotes/origin/HEAD` is run on `main`,
        // `on_default_branch` is ALWAYS `not_observed` in the MVP.
        let claude_symbolic = dir.join("claude_symbolic.jsonl");
        let lines_2 = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"sess-m2\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T15:10:00Z\",\"message\":{{\"id\":\"m2\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-sym\",\"name\":\"Bash\",\"input\":{{\"command\":\"git symbolic-ref refs/remotes/origin/HEAD\"}}}},{{\"type\":\"tool_use\",\"id\":\"tu-rp\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"sess-m2\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T15:10:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-sym\",\"is_error\":false,\"content\":\"refs/remotes/origin/main\\n\"}},{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp\",\"is_error\":false,\"content\":\"{sha_with_symbolic}\\n\"}}]}}}}\n"
            ),
            sha_with_symbolic = sha_with_symbolic
        );
        fs::write(&claude_symbolic, lines_2).unwrap();
        ingest_jsonl_with_key(
            &store,
            "src-explicit-def",
            "claude",
            &claude_symbolic,
            Some(tool_key),
        )
        .unwrap();

        let rows_2 = store.load_git_evidence().unwrap();
        let exp_row = rows_2
            .iter()
            .find(|r| r.source_id == "src-explicit-def")
            .unwrap();
        assert_eq!(
            exp_row.default_branch_status, "not_observed",
            "S3: default_branch_status must ALWAYS be not_observed in the MVP"
        );
        assert_eq!(exp_row.on_default_branch, None);
    }

    #[test]
    fn no_key_material_is_non_exportable_and_recomputed_on_next_ingest_once_configured() {
        let scratch = AdmittedTestDir::new("dendro-d4c-recompute-key");
        let dir = scratch.path();
        let db_path = dir.join("recompute.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-recompute-tool-key-000000000";

        let sha_c = "a".repeat(40);
        let sha_p = "b".repeat(40);

        let pi_file = dir.join("pi_session.jsonl");
        let pi_lines = format!(
            concat!(
                "{{\"type\":\"session\",\"id\":\"pi-sess-1\",\"timestamp\":\"2026-11-12T16:00:00Z\"}}\n",
                "{{\"type\":\"message\",\"timestamp\":\"2026-11-12T16:00:01Z\",\"message\":{{\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"toolCall\",\"id\":\"tc-1\",\"name\":\"bash\",\"arguments\":{{\"command\":\"git log -1 --format='%H %P'\"}}}}]}}}}\n",
                "{{\"type\":\"message\",\"timestamp\":\"2026-11-12T16:00:02Z\",\"message\":{{\"role\":\"toolResult\",\"toolCallId\":\"tc-1\",\"isError\":false,\"content\":\"{sha_c} {sha_p}\\n\"}}}}\n"
            ),
            sha_c = sha_c,
            sha_p = sha_p
        );
        fs::write(&pi_file, pi_lines).unwrap();

        // Pass 1: No fact-export key material configured -> non_exportable
        ingest_jsonl_with_export_config(
            &store,
            "fixture-source-a",
            "pi",
            &pi_file,
            Some(tool_key),
            &dendro_core::FactExportConfig::unconfigured(),
        )
        .unwrap();

        let pass1 = store.load_git_evidence().unwrap();
        assert_eq!(pass1.len(), 1);
        assert_eq!(pass1[0].export_status, "non_exportable");
        assert_eq!(pass1[0].pseudonym_key_id, None);
        assert_eq!(pass1[0].commit_hmac, None);
        assert!(pass1[0].parent_hmacs.is_empty());
        assert_eq!(
            pass1[0].commit_sealed,
            dendro_core::seal_commit(Some(tool_key), &sha_c)
        );
        assert_eq!(
            pass1[0].parent_sealed,
            vec![dendro_core::seal_commit(Some(tool_key), &sha_p)]
        );

        // Pass 2: Fact-export key material is now configured; re-ingest the unchanged file
        let raw_export_key = b"fact-export-v1-test-key-32-bytes";
        let export_cfg =
            dendro_core::FactExportConfig::from_raw_key(raw_export_key, "kh_customer_v1");
        ingest_jsonl_with_export_config(
            &store,
            "fixture-source-a",
            "pi",
            &pi_file,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        let pass2 = store.load_git_evidence_with_config(&export_cfg).unwrap();
        assert_eq!(pass2.len(), 1);
        assert_eq!(pass2[0].export_status, "exportable");
        assert_eq!(pass2[0].pseudonym_key_id.as_deref(), Some("kh_customer_v1"));
        let exp_c_hmac = independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_c]);
        let exp_p_hmac = independent_lp_hmac(raw_export_key, "fact-export.v1/commit", &[&sha_p]);
        assert_eq!(pass2[0].commit_hmac.as_deref(), Some(exp_c_hmac.as_str()));
        assert_eq!(pass2[0].parent_hmacs, vec![exp_p_hmac]);
    }

    #[test]
    fn reingest_rewritten_source_preserves_other_sources_and_resolves_cross_source_session_match() {
        let scratch = AdmittedTestDir::new("dendro-d4c-reingest-per-source");
        let dir = scratch.path();
        let db_path = dir.join("reingest.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-reingest-tool-key-0000000000";

        let sha_x = "a".repeat(40);
        let sha_y = "b".repeat(40);

        let file_a = dir.join("claude_a.jsonl");
        let file_b = dir.join("claude_b.jsonl");

        // Initial state: commit X in file A (session S1) and file B (session S2)
        let lines_a_v1 = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"S1\",\"timestamp\":\"2026-11-12T19:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-a1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"S1\",\"timestamp\":\"2026-11-12T19:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-a1\",\"is_error\":false,\"content\":\"{sha_x}\\n\"}}]}}}}\n"
            ),
            sha_x = sha_x
        );
        let lines_b = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"S2\",\"timestamp\":\"2026-11-12T19:05:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-b1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"S2\",\"timestamp\":\"2026-11-12T19:05:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-b1\",\"is_error\":false,\"content\":\"{sha_x}\\n\"}}]}}}}\n"
            ),
            sha_x = sha_x
        );
        fs::write(&file_a, lines_a_v1).unwrap();
        fs::write(&file_b, lines_b).unwrap();

        ingest_jsonl_with_key(&store, "src-A", "claude", &file_a, Some(tool_key)).unwrap();
        ingest_jsonl_with_key(&store, "src-B", "claude", &file_b, Some(tool_key)).unwrap();

        assert_eq!(store.load_git_evidence_by_source().unwrap().len(), 2);
        let resolved_v1 = store.load_git_evidence().unwrap();
        assert_eq!(resolved_v1.len(), 1);
        assert_eq!(resolved_v1[0].session_match_status, "ambiguous");
        assert_eq!(resolved_v1[0].native_session, None);

        // Rewrite file A without X (now observing Y in S1); do not touch file B
        let lines_a_v2 = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"S1\",\"timestamp\":\"2026-11-12T19:10:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-a2\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"S1\",\"timestamp\":\"2026-11-12T19:10:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-a2\",\"is_error\":false,\"content\":\"{sha_y}\\n\"}}]}}}}\n"
            ),
            sha_y = sha_y
        );
        fs::write(&file_a, lines_a_v2).unwrap();
        ingest_jsonl_with_key(&store, "src-A", "claude", &file_a, Some(tool_key)).unwrap();

        let resolved_v2 = store.load_git_evidence().unwrap();
        assert_eq!(resolved_v2.len(), 2);

        let sealed_x = dendro_core::seal_commit(Some(tool_key), &sha_x);
        let row_x = resolved_v2
            .iter()
            .find(|r| r.commit_sealed == sealed_x)
            .expect("B's evidence for commit X must be preserved when A is rewritten");
        assert_eq!(row_x.source_id, "src-B");
        assert_eq!(row_x.session_match_status, "matched");
        assert_eq!(
            row_x.native_session.as_deref(),
            Some(dendro_core::git_evidence::seal_git_session(tool_key, "claude", "S2").as_str())
        );
    }

    #[test]
    fn allowlist_and_object_format_rejections_hold_end_to_end_across_harnesses() {
        let scratch = AdmittedTestDir::new("dendro-d4c-allowlist-e2e");
        let dir = scratch.path();
        let db_path = dir.join("allowlist_e2e.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-allowlist-e2e-tool-key-00000";

        let sha_cat = "a".repeat(40);
        let sha_parent = "b".repeat(40);
        let sha_noise = "c".repeat(40);
        let sha_tree = "d".repeat(40);
        let sha_unverified_256 = "e".repeat(64);
        let sha_verified_256 = "f".repeat(64);

        let mut lines = String::new();
        // 1. Disallowed commands and Agent/MCP calls producing 40-hex or 2-hex lines
        lines.push_str(&format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-a\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T20:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[",
                "{{\"type\":\"tool_use\",\"id\":\"tu-p-only\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format=%P\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-ht\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %T'\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-nonallow\",\"name\":\"Bash\",\"input\":{{\"command\":\"git status\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-upstream\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse --abbrev-ref @{{u}}\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-branch-r\",\"name\":\"Bash\",\"input\":{{\"command\":\"git branch -r\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-sym-other\",\"name\":\"Bash\",\"input\":{{\"command\":\"git symbolic-ref refs/remotes/origin/HEAD\",\"cwd\":\"/repo-b\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-cat-head\",\"name\":\"Bash\",\"input\":{{\"command\":\"git cat-file -p HEAD\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-cat-blob\",\"name\":\"Bash\",\"input\":{{\"command\":\"git cat-file -p {sha_noise}\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-cat-sha\",\"name\":\"Bash\",\"input\":{{\"command\":\"git cat-file -p {sha_cat}\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-rp-cat\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-rp-blob\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD:file.txt\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-rp-tree\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD^{{tree}}\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-hash-obj\",\"name\":\"Bash\",\"input\":{{\"command\":\"git hash-object file.txt\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-write-tree\",\"name\":\"Bash\",\"input\":{{\"command\":\"git write-tree\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-agent\",\"name\":\"Agent\",\"input\":{{\"prompt\":\"inspect repo\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-mcp\",\"name\":\"mcp__git__log\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-unver-256\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}}",
                "]}}}}\n"
            ),
            sha_cat = sha_cat,
            sha_noise = sha_noise
        ));
        let cat_head_body = format!(
            "tree {sha_tree}\\nparent {sha_noise}\\nauthor Dev <d@e> 1700000000 +0000\\ncommitter Dev <d@e> 1700000000 +0000\\n\\nmsg\\n"
        );
        let cat_sha_body = format!(
            "tree {sha_tree}\\nparent {sha_parent}\\nauthor Dev <d@e> 1700000000 +0000\\ncommitter Dev <d@e> 1700000000 +0000\\n\\nmsg\\n"
        );
        lines.push_str(&format!(
            concat!(
                "{{\"type\":\"user\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-a\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T20:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-p-only\",\"is_error\":false,\"content\":\"{sha_noise}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-ht\",\"is_error\":false,\"content\":\"{sha_noise} {sha_tree}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-nonallow\",\"is_error\":false,\"content\":\"{sha_noise} {sha_tree}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-upstream\",\"is_error\":false,\"content\":\"origin/feat-x\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-branch-r\",\"is_error\":false,\"content\":\"  origin/HEAD -> origin/main\\n  origin/main\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-sym-other\",\"is_error\":false,\"content\":\"refs/remotes/origin/main\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-cat-head\",\"is_error\":false,\"content\":\"{cat_head_body}\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-cat-blob\",\"is_error\":false,\"content\":\"{cat_head_body}\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-cat-sha\",\"is_error\":false,\"content\":\"{cat_sha_body}\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp-cat\",\"is_error\":false,\"content\":\"{sha_cat}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp-blob\",\"is_error\":false,\"content\":\"{sha_noise}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp-tree\",\"is_error\":false,\"content\":\"{sha_tree}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-hash-obj\",\"is_error\":false,\"content\":\"{sha_noise}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-write-tree\",\"is_error\":false,\"content\":\"{sha_tree}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-agent\",\"is_error\":false,\"content\":\"{sha_noise}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-mcp\",\"is_error\":false,\"content\":\"{sha_noise}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-unver-256\",\"is_error\":false,\"content\":\"{sha_unverified_256}\\n\"}}",
                "]}}}}\n"
            ),
            sha_noise = sha_noise,
            sha_tree = sha_tree,
            sha_cat = sha_cat,
            cat_head_body = cat_head_body,
            cat_sha_body = cat_sha_body,
            sha_unverified_256 = sha_unverified_256
        ));

        // 2. 600 tool calls followed by `openssl rand -hex 32`
        lines.push_str("{\"type\":\"assistant\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-a\",\"timestamp\":\"2026-11-12T20:00:02Z\",\"message\":{\"id\":\"m-op\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{\"type\":\"tool_use\",\"id\":\"tu-openssl\",\"name\":\"Bash\",\"input\":{\"command\":\"openssl rand -hex 32\"}}]}}\n");
        for idx in 0..600 {
            lines.push_str(&format!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-a\",\"timestamp\":\"2026-11-12T20:00:03Z\",\"message\":{{\"id\":\"m-f-{idx}\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-f-{idx}\",\"name\":\"Read\",\"input\":{{\"file_path\":\"/tmp/f\"}}}}]}}}}\n"
            ));
        }
        lines.push_str(&format!(
            "{{\"type\":\"user\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-a\",\"timestamp\":\"2026-11-12T20:00:04Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-openssl\",\"is_error\":false,\"content\":\"{sha_verified_256}\\n\"}}]}}}}\n"
        ));

        // 3. Verified sha256 in /repo-256 with mixed-length parent dropped
        lines.push_str(&format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-256\",\"timestamp\":\"2026-11-12T20:01:00Z\",\"message\":{{\"id\":\"m-256\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[",
                "{{\"type\":\"tool_use\",\"id\":\"tu-fmt-256\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse --show-object-format\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-log-256\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %P'\"}}}}",
                "]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"s-e2e\",\"cwd\":\"/repo-256\",\"timestamp\":\"2026-11-12T20:01:01Z\",\"message\":{{\"role\":\"user\",\"content\":[",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-fmt-256\",\"is_error\":false,\"content\":\"sha256\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-log-256\",\"is_error\":false,\"content\":\"{sha_verified_256} {sha_parent}\\n\"}}",
                "]}}}}\n"
            ),
            sha_verified_256 = sha_verified_256,
            sha_parent = sha_parent
        ));

        let file = dir.join("claude_allowlist_e2e.jsonl");
        fs::write(&file, lines).unwrap();
        ingest_jsonl_with_key(&store, "src-e2e", "claude", &file, Some(tool_key)).unwrap();

        let rows = store.load_git_evidence().unwrap();
        assert_eq!(
            rows.len(),
            2,
            "only cat-file -p <full> and verified sha256 commit should be observed"
        );

        let sealed_cat = dendro_core::seal_commit(Some(tool_key), &sha_cat);
        let row_cat = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_cat)
            .expect("cat-file -p <full> must produce commit row");
        assert_eq!(row_cat.merge_status, "observed");
        assert_eq!(row_cat.is_merge, Some(false));
        assert_eq!(
            row_cat.parent_sealed,
            vec![dendro_core::seal_commit(Some(tool_key), &sha_parent)]
        );
        assert_eq!(row_cat.default_branch_status, "not_observed");
        assert_eq!(row_cat.on_default_branch, None);

        let sealed_256 = dendro_core::seal_commit(Some(tool_key), &sha_verified_256);
        let row_256 = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_256)
            .expect("verified sha256 commit must be accepted");
        assert_eq!(row_256.merge_status, "not_observed");
        assert_eq!(
            row_256.merge_missing_reason.as_deref(),
            Some("mixed_parent_object_format")
        );
        assert!(row_256.parent_sealed.is_empty());

        let cov = store.total_git_evidence_coverage().unwrap();
        assert_eq!(cov.observed, 2);
        assert_eq!(cov.unverified_object_format, 1);
        assert_eq!(
            cov.cat_file_unconfirmed, 1,
            "crafted-blob cat-file without commit observation must increment cat_file_unconfirmed"
        );
    }

    #[test]
    fn raw_sha_branch_name_and_commit_message_are_never_stored_in_db() {
        let scratch = AdmittedTestDir::new("dendro-d4c-privacy-grep");
        let dir = scratch.path();
        let db_path = dir.join("privacy_grep.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-privacy-grep-tool-key-000000";
        let export_cfg = dendro_core::FactExportConfig::from_raw_key(
            b"fact-export-v1-test-key-32-bytes",
            "kh_customer_v1",
        );

        let raw_commit_sha = "deadbeefcafe0123456789abcdef0123456789ab";
        let raw_parent_sha = "0123456789abcdef0123456789abcdefdeadbeef";
        let raw_branch = "secret-branch-d4c-alpha-999";
        let raw_commit_msg = "super-secret-commit-message-d4c-omega-777";

        let claude_file = dir.join("claude_secret_git.jsonl");
        let lines = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"sess-priv-1\",\"gitBranch\":\"{raw_branch}\",\"timestamp\":\"2026-11-12T17:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[{{\"type\":\"tool_use\",\"id\":\"tu-c\",\"name\":\"Bash\",\"input\":{{\"command\":\"git commit -m '{raw_commit_msg}'\"}}}},{{\"type\":\"tool_use\",\"id\":\"tu-log\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %P'\"}}}}]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"sess-priv-1\",\"gitBranch\":\"{raw_branch}\",\"timestamp\":\"2026-11-12T17:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-c\",\"is_error\":false,\"content\":\"[{raw_branch} {raw_commit_sha}] {raw_commit_msg}\\n\"}},{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-log\",\"is_error\":false,\"content\":\"{raw_commit_sha} {raw_parent_sha}\\n\"}}]}}}}\n"
            ),
            raw_branch = raw_branch,
            raw_commit_msg = raw_commit_msg,
            raw_commit_sha = raw_commit_sha,
            raw_parent_sha = raw_parent_sha,
        );
        fs::write(&claude_file, lines).unwrap();

        ingest_jsonl_with_export_config(
            &store,
            "src-privacy",
            "claude",
            &claude_file,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();
        store.checkpoint().unwrap();

        let rows = store.load_git_evidence().unwrap();
        assert_eq!(rows.len(), 1);

        // 1. Check every table in canonical_table_snapshot()
        let snap = store.canonical_table_snapshot().unwrap();
        for (table, table_rows) in &snap {
            for r in table_rows {
                for forbidden in [raw_commit_sha, raw_parent_sha, raw_branch, raw_commit_msg] {
                    assert!(
                        !r.contains(forbidden),
                        "table {table} leaked forbidden git string {forbidden} in row: {r}"
                    );
                }
            }
        }
        drop(store);

        // 2. Grep the raw DuckDB file bytes on disk
        let db_bytes = fs::read(&db_path).unwrap();
        let db_lossy = String::from_utf8_lossy(&db_bytes);
        for forbidden in [raw_commit_sha, raw_parent_sha, raw_branch, raw_commit_msg] {
            assert!(
                !db_lossy.contains(forbidden),
                "raw DuckDB file on disk leaked forbidden git string: {forbidden}"
            );
        }
    }

    #[test]
    fn s1_to_s5_compound_commands_mvp_default_branch_and_intra_and_cross_source_conflicting_parents_e2e(
    ) {
        let scratch = AdmittedTestDir::new("dendro-d4c-s1-s5-e2e");
        let dir = scratch.path();
        let db_path = dir.join("s1_s5.duckdb");
        let store = open_test_analytics(&db_path);
        let tool_key = b"d4c-s1-s5-e2e-tool-key-000000000";
        let raw_export_key = b"fact-export-v1-test-key-32-bytes";
        let export_cfg =
            dendro_core::FactExportConfig::from_raw_key(raw_export_key, "kh_customer_v1");

        let sha_head = "1".repeat(40);
        let sha_non_head = "2".repeat(40);
        let sha_intra = "6".repeat(40);
        let sha_p1 = "3".repeat(40);
        let sha_p2 = "4".repeat(40);
        let sha_blob = "5".repeat(40);

        // Source A:
        // - compound `git log --format=%H && git hash-object -w README.md` -> skipped + counted in unparsed_compound_git_calls
        // - `GIT_DIR=/other/.git git rev-parse HEAD` -> skipped + counted in unparsed_compound_git_calls
        // - `git log -n 2 --format='%H %P'` -> observes sha_head and sha_non_head with parent sha_p1
        // - `git rev-parse HEAD` -> observes sha_head (on_default_branch is STILL not_observed per S3)
        // - two conflicting `git log -1 --format='%H %P'` observations for `sha_intra` within Source A -> intra-source conflicting_parents (S4)
        let file_a = dir.join("claude_s1_s5_a.jsonl");
        let log_2_out = format!("{sha_head} {sha_p1}\\n{sha_non_head} {sha_p1}\\n");
        let lines_a = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s-r1\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T21:00:00Z\",\"message\":{{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[",
                "{{\"type\":\"tool_use\",\"id\":\"tu-comp1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log --format=%H && git hash-object -w README.md\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-comp2\",\"name\":\"Bash\",\"input\":{{\"command\":\"GIT_DIR=/other/.git git rev-parse HEAD\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-log2\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -n 2 --format='%H %P'\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-rp-head\",\"name\":\"Bash\",\"input\":{{\"command\":\"git rev-parse HEAD\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-intra1\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %P'\"}}}},",
                "{{\"type\":\"tool_use\",\"id\":\"tu-intra2\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %P'\"}}}}",
                "]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"s-r1\",\"cwd\":\"/repo\",\"gitBranch\":\"main\",\"timestamp\":\"2026-11-12T21:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-comp1\",\"is_error\":false,\"content\":\"{sha_blob}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-comp2\",\"is_error\":false,\"content\":\"{sha_blob}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-log2\",\"is_error\":false,\"content\":\"{log_2_out}\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-rp-head\",\"is_error\":false,\"content\":\"{sha_head}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-intra1\",\"is_error\":false,\"content\":\"{sha_intra} {sha_p1}\\n\"}},",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-intra2\",\"is_error\":false,\"content\":\"{sha_intra} {sha_p2}\\n\"}}",
                "]}}}}\n"
            ),
            sha_blob = sha_blob,
            log_2_out = log_2_out,
            sha_head = sha_head,
            sha_intra = sha_intra,
            sha_p1 = sha_p1,
            sha_p2 = sha_p2,
        );
        fs::write(&file_a, lines_a).unwrap();
        ingest_jsonl_with_export_config(
            &store,
            "src-r1-a",
            "claude",
            &file_a,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        // Source B: reports conflicting parents for sha_non_head (sha_p2 instead of sha_p1)
        let file_b = dir.join("claude_s1_s5_b.jsonl");
        let lines_b = format!(
            concat!(
                "{{\"type\":\"assistant\",\"sessionId\":\"s-r1\",\"cwd\":\"/repo\",\"timestamp\":\"2026-11-12T21:05:00Z\",\"message\":{{\"id\":\"m2\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"content\":[",
                "{{\"type\":\"tool_use\",\"id\":\"tu-b-log\",\"name\":\"Bash\",\"input\":{{\"command\":\"git log -1 --format='%H %P'\"}}}}",
                "]}}}}\n",
                "{{\"type\":\"user\",\"sessionId\":\"s-r1\",\"cwd\":\"/repo\",\"timestamp\":\"2026-11-12T21:05:01Z\",\"message\":{{\"role\":\"user\",\"content\":[",
                "{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-b-log\",\"is_error\":false,\"content\":\"{sha_non_head} {sha_p2}\\n\"}}",
                "]}}}}\n"
            ),
            sha_non_head = sha_non_head,
            sha_p2 = sha_p2,
        );
        fs::write(&file_b, lines_b).unwrap();
        ingest_jsonl_with_export_config(
            &store,
            "src-r1-b",
            "claude",
            &file_b,
            Some(tool_key),
            &export_cfg,
        )
        .unwrap();

        let cov = store.total_git_evidence_coverage().unwrap();
        assert_eq!(cov.unparsed_compound_git_calls, 2);

        let rows = store.load_git_evidence_with_config(&export_cfg).unwrap();
        assert_eq!(
            rows.len(),
            3,
            "sha_blob from compound calls must never be ingested"
        );

        let sealed_head = dendro_core::seal_commit(Some(tool_key), &sha_head);
        let row_head = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_head)
            .unwrap();
        assert_eq!(row_head.default_branch_status, "not_observed");
        assert_eq!(row_head.on_default_branch, None);
        assert_eq!(row_head.merge_status, "observed");

        let sealed_non_head = dendro_core::seal_commit(Some(tool_key), &sha_non_head);
        let row_non_head = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_non_head)
            .unwrap();
        assert_eq!(row_non_head.default_branch_status, "not_observed");
        assert_eq!(row_non_head.on_default_branch, None);
        assert_eq!(
            row_non_head.merge_status, "not_observed",
            "conflicting parents across sources must produce merge_status = not_observed"
        );
        assert_eq!(
            row_non_head.merge_missing_reason.as_deref(),
            Some("conflicting_parents")
        );
        assert!(row_non_head.parent_sealed.is_empty());
        assert!(row_non_head.parent_hmacs.is_empty());

        let sealed_intra = dendro_core::seal_commit(Some(tool_key), &sha_intra);
        let row_intra = rows
            .iter()
            .find(|r| r.commit_sealed == sealed_intra)
            .unwrap();
        assert_eq!(
            row_intra.merge_status, "not_observed",
            "S4: conflicting parents within a single source must produce merge_status = not_observed"
        );
        assert_eq!(
            row_intra.merge_missing_reason.as_deref(),
            Some("conflicting_parents")
        );
        assert!(row_intra.parent_sealed.is_empty());
        assert!(row_intra.parent_hmacs.is_empty());
    }

    #[test]
    fn multi_batch_crash_failpoints_preserve_atomicity_and_converge_on_replay() {
        use dendro_core::IngestBatchStage;

        let scratch = AdmittedTestDir::new("dendro-d4c-failpoints");
        let dir = scratch.path();
        let tool_key = b"d4c-failpoints-tool-key-00000000";
        let link_cfg = dendro_core::SessionLinkConfig::from_key_hex(
            &"55".repeat(32),
            Some("acme"),
            Some("host-d4c"),
            Some("core"),
            Some("2026-11"),
        );
        let export_cfg = dendro_core::FactExportConfig::from_raw_key(
            b"fact-export-v1-test-key-32-bytes",
            "kh_customer_v1",
        );
        let limits = crate::sdk::ReadLimits {
            encoded_bytes: 1 << 20,
            nesting_depth: 64,
            decoded_records_per_batch: 2,
            line_attempts: None,
        };

        let sha_b1 = "a".repeat(40);
        let sha_b2 = "b".repeat(40);
        let sha_p = "c".repeat(40);

        // 4 lines -> 2 batches of 2 lines each:
        // Batch 1 (lines 1-2): commit sha_b1 via rev-parse HEAD
        // Batch 2 (lines 3-4): commit sha_b2 with parent sha_p via git log -1 --format='%H %P'
        let claude_file = dir.join("claude_multibatch_git.jsonl");
        let l1 = "{\"type\":\"assistant\",\"sessionId\":\"claude-mb-1\",\"timestamp\":\"2026-11-12T18:00:00Z\",\"message\":{\"id\":\"m1\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":40,\"output_tokens\":10,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0},\"content\":[{\"type\":\"tool_use\",\"id\":\"tu-b1\",\"name\":\"Bash\",\"input\":{\"command\":\"git rev-parse HEAD\"}}]}}\n";
        let l2 = format!(
            "{{\"type\":\"user\",\"sessionId\":\"claude-mb-1\",\"timestamp\":\"2026-11-12T18:00:01Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-b1\",\"is_error\":false,\"content\":\"{sha_b1}\\n\"}}]}}}}\n"
        );
        let l3 = "{\"type\":\"assistant\",\"sessionId\":\"claude-mb-1\",\"timestamp\":\"2026-11-12T18:00:02Z\",\"message\":{\"id\":\"m2\",\"role\":\"assistant\",\"model\":\"claude-sonnet-4-5\",\"usage\":{\"input_tokens\":50,\"output_tokens\":15,\"cache_read_input_tokens\":0,\"cache_creation_input_tokens\":0},\"content\":[{\"type\":\"tool_use\",\"id\":\"tu-b2\",\"name\":\"Bash\",\"input\":{\"command\":\"git log -1 --format='%H %P'\"}}]}}\n";
        let l4 = format!(
            "{{\"type\":\"user\",\"sessionId\":\"claude-mb-1\",\"timestamp\":\"2026-11-12T18:00:03Z\",\"message\":{{\"role\":\"user\",\"content\":[{{\"type\":\"tool_result\",\"tool_use_id\":\"tu-b2\",\"is_error\":false,\"content\":\"{sha_b2} {sha_p}\\n\"}}]}}}}\n"
        );
        fs::write(&claude_file, format!("{l1}{l2}{l3}{l4}")).unwrap();

        let empty_db = dir.join("empty_seed.duckdb");
        {
            let store = open_test_analytics(&empty_db);
            store.checkpoint().unwrap();
        }

        let ref_db = dir.join("uninterrupted.duckdb");
        fs::copy(&empty_db, &ref_db).unwrap();
        let expected_snap = {
            let store = AnalyticsStore::open_existing(&ref_db, "key").unwrap();
            ingest_jsonl_limited_with_configs(
                &store,
                "src-mb-git",
                "claude",
                &claude_file,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
                &export_cfg,
            )
            .unwrap();
            assert_eq!(store.load_git_evidence().unwrap().len(), 2);
            store.checkpoint().unwrap();
            store.canonical_table_snapshot().unwrap()
        };

        for stage in [
            IngestBatchStage::AfterSessionFacts,
            IngestBatchStage::AfterGitEvidence,
            IngestBatchStage::AfterWatermark,
            IngestBatchStage::BeforeCommit,
        ] {
            let test_db = dir.join(format!("fail_b2_{stage:?}.duckdb"));
            fs::copy(&empty_db, &test_db).unwrap();
            {
                let store = AnalyticsStore::open_existing(&test_db, "key").unwrap();
                let err = with_ingest_failpoint(
                    move |batch_idx, at| {
                        if batch_idx == 1 && at == stage {
                            anyhow::bail!("injected batch-2 failpoint at {stage:?}");
                        }
                        Ok(())
                    },
                    || {
                        ingest_jsonl_limited_with_configs(
                            &store,
                            "src-mb-git",
                            "claude",
                            &claude_file,
                            Some(tool_key),
                            None,
                            || Ok(()),
                            &limits,
                            &link_cfg,
                            &export_cfg,
                        )
                    },
                )
                .unwrap_err();
                assert!(err.to_string().contains("injected batch-2 failpoint"));
            }

            // Reopen after Batch 2 crash: Batch 1's 1 git evidence row is durable, Batch 2 rolled back
            let reopened = AnalyticsStore::open_existing(&test_db, "key").unwrap();
            let after_b1 = reopened.load_git_evidence().unwrap();
            assert_eq!(
                after_b1.len(),
                1,
                "Batch 1 git evidence must survive Batch 2 crash at {stage:?}"
            );
            assert_eq!(
                after_b1[0].commit_sealed,
                dendro_core::seal_commit(Some(tool_key), &sha_b1)
            );
            assert_eq!(reopened.total_git_evidence_coverage().unwrap().observed, 1);

            // Replay from Batch 1 watermark -> converges to exact uninterrupted snapshot
            ingest_jsonl_limited_with_configs(
                &reopened,
                "src-mb-git",
                "claude",
                &claude_file,
                Some(tool_key),
                None,
                || Ok(()),
                &limits,
                &link_cfg,
                &export_cfg,
            )
            .unwrap();
            assert_eq!(reopened.load_git_evidence().unwrap().len(), 2);
            assert_eq!(
                reopened.canonical_table_snapshot().unwrap(),
                expected_snap,
                "replay after {stage:?} must converge to exact uninterrupted snapshot"
            );
        }
    }
}
