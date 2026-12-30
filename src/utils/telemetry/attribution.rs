//! Pure, total model-ID and reasoning-effort parsing, privacy-preserving session key hashing,
//! and W3C Trace Context / MCP SEP-414 `_meta` context extraction.
//!
//! Zero fabrication contract (MCP 2026-07-28 statelessness & `OTel` `GenAI` Issue #409):
//! - Never synthesize fallback model names, effort tiers, trace IDs, or session keys.
//! - Always hash raw conversation identifiers before writing them to local telemetry.

#![forbid(unsafe_code)]

use std::borrow::Cow;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::redact::scrub_secrets;

const MAX_MODEL_CHARS: usize = 128;
const MAX_SESSION_ID_BYTES: usize = 256;
const MAX_BAGGAGE_BYTES: usize = 8 * 1024;
const MAX_BAGGAGE_MEMBERS: usize = 64;
const MAX_TRACEPARENT_BYTES: usize = 512;
const SESSION_HASH_DOMAIN: &[u8] = b"agy-fast:session:v1:";

/// Canonical reasoning/thinking effort tier parsed from a model identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    Implicit,
    Unknown,
}

impl ReasoningEffort {
    /// Stable lowercase wire label used in telemetry, ledger tables, and JSON snapshots.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Implicit => "implicit",
            Self::Unknown => "unknown",
        }
    }

    /// Monotonic ordering rank for explicit reasoning tiers (`None` for `Implicit`/`Unknown`).
    #[must_use]
    pub const fn rank(self) -> Option<u8> {
        match self {
            Self::Low => Some(1),
            Self::Medium => Some(2),
            Self::High => Some(3),
            Self::Xhigh => Some(4),
            Self::Max => Some(5),
            Self::Implicit | Self::Unknown => None,
        }
    }

    /// Parse a single canonical or alias effort token.
    #[must_use]
    pub fn parse_token(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "xhigh" | "extra" | "extrahigh" | "extra-high" | "extra_high" | "extra high" => {
                Some(Self::Xhigh)
            }
            "high" => Some(Self::High),
            "medium" | "med" => Some(Self::Medium),
            "low" | "minimal" | "min" => Some(Self::Low),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

/// Decomposed model identifier preserving the raw wire string alongside normalized family and effort.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedModelId {
    pub raw: String,
    pub family: String,
    pub effort: ReasoningEffort,
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    out.truncate(out.trim_end().len());
    out
}

fn is_unknown_model_placeholder(trimmed: &str) -> bool {
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("(unknown)")
}

/// Strip control characters, trim whitespace, bound to `MAX_MODEL_CHARS`, and re-trim any
/// trailing whitespace exposed by truncation. Idempotent across all UTF-8 inputs and
/// zero-allocation when the input has no control characters and fits within `MAX_MODEL_CHARS`.
fn normalize_model_str(raw: &str) -> Cow<'_, str> {
    let fast_trimmed = raw.trim();
    if !fast_trimmed.chars().any(char::is_control)
        && fast_trimmed.chars().count() <= MAX_MODEL_CHARS
    {
        return Cow::Borrowed(fast_trimmed);
    }
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    Cow::Owned(truncate_chars(stripped.trim(), MAX_MODEL_CHARS))
}

/// Sanitize an untrusted model name before storing it in telemetry.
///
/// Strips control characters, runs secret scrubbing, caps length, and returns `None` if empty
/// or redacted.
#[must_use]
pub fn sanitize_model_name(raw: &str) -> Option<String> {
    let cleaned = normalize_model_str(raw);
    if cleaned.is_empty() {
        return None;
    }
    let scrubbed = scrub_secrets(&cleaned);
    let trimmed = scrubbed.trim();
    if trimmed.contains("[REDACTED") || is_unknown_model_placeholder(trimmed) {
        return None;
    }
    Some(truncate_chars(trimmed, MAX_MODEL_CHARS))
}

fn normalize_family(base: &str) -> String {
    let mut out = String::with_capacity(base.len());
    let mut prev_dash = true;
    for ch in base.chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "(unknown)".to_owned()
    } else {
        out
    }
}

fn split_trailing_delimiter(s: &str) -> Option<(&str, &str)> {
    let idx = s.rfind(['-', '_', ' '])?;
    let prefix = s.get(..idx)?.trim_end_matches(['-', '_', ' ']);
    let suffix = s.get(idx + 1..)?.trim();
    if prefix.is_empty() || suffix.is_empty() {
        return None;
    }
    Some((prefix, suffix))
}

/// Canonicalize a model identifier for case-insensitive aggregation and filter matching.
///
/// Control characters are stripped, whitespace is trimmed (including trailing whitespace
/// exposed by `MAX_MODEL_CHARS` truncation), missing/placeholder values (`""`, `"unknown"`,
/// `"(unknown)"`, case-insensitive) map to `"(unknown)"`, and ASCII uppercase letters are
/// lowercased without allocating when the input is already canonical lowercase.
#[must_use]
pub fn canonical_model_label(raw: &str) -> Cow<'_, str> {
    let cleaned = normalize_model_str(raw);
    if is_unknown_model_placeholder(&cleaned) {
        return Cow::Borrowed("(unknown)");
    }
    if cleaned.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(cleaned.to_ascii_lowercase())
    } else {
        cleaned
    }
}

/// Return `true` when `raw` matches an already-canonicalized filter label.
#[must_use]
pub fn model_matches_canonical(raw: &str, canonical_filter: &str) -> bool {
    canonical_model_label(raw) == canonical_filter
}

/// Return `true` when `raw` matches `filter` after canonical model-label normalization.
#[must_use]
pub fn model_matches_filter(raw: &str, filter: &str) -> bool {
    let canonical_filter = canonical_model_label(filter);
    model_matches_canonical(raw, &canonical_filter)
}

/// Total, panic-free parser decomposing any model identifier into `(family, effort)`.
///
/// Handles wire suffixes (`gemini-4-neon-xhigh`, `claude-opus-5-5-medium`, `gemini-3.8-flash-high`),
/// compound suffixes (`-extra-high`), and display parentheticals (`Gemini Neon (XHigh)`), while
/// preserving non-effort qualifiers (`Orchestrator (Neon)` -> `orchestrator-neon`, `Implicit`).
#[must_use]
pub fn parse_model_id(raw: &str) -> ParsedModelId {
    let cleaned = normalize_model_str(raw);
    if is_unknown_model_placeholder(&cleaned) {
        return ParsedModelId {
            raw: "(unknown)".to_owned(),
            family: "(unknown)".to_owned(),
            effort: ReasoningEffort::Unknown,
        };
    }
    let cleaned = cleaned.into_owned();

    // 1. Check trailing parenthesized effort token, e.g. "Gemini Neon (XHigh)".
    if let Some(without_close) = cleaned.strip_suffix(')')
        && let Some(open_idx) = without_close.rfind('(')
    {
        let inner = without_close.get(open_idx + 1..).unwrap_or("").trim();
        let before = without_close.get(..open_idx).unwrap_or("").trim();
        if !before.is_empty()
            && let Some(effort) = ReasoningEffort::parse_token(inner)
        {
            return ParsedModelId {
                raw: cleaned.clone(),
                family: normalize_family(before),
                effort,
            };
        }
    }

    // 2. Check trailing two-token compound suffix, e.g. "gemini-4-neon-extra-high".
    if let Some((prefix1, last1)) = split_trailing_delimiter(&cleaned)
        && let Some((prefix2, last2)) = split_trailing_delimiter(prefix1)
    {
        let compound = format!("{last2}-{last1}");
        if let Some(effort) = ReasoningEffort::parse_token(&compound) {
            return ParsedModelId {
                raw: cleaned.clone(),
                family: normalize_family(prefix2),
                effort,
            };
        }
    }

    // 3. Check trailing single delimiter-separated effort token, e.g. "gemini-4-neon-xhigh".
    if let Some((prefix, suffix)) = split_trailing_delimiter(&cleaned)
        && let Some(effort) = ReasoningEffort::parse_token(suffix)
    {
        return ParsedModelId {
            raw: cleaned.clone(),
            family: normalize_family(prefix),
            effort,
        };
    }

    ParsedModelId {
        family: normalize_family(&cleaned),
        raw: cleaned,
        effort: ReasoningEffort::Implicit,
    }
}

/// Deterministic, non-reversible 16-hex-char session key for correlating events without storing
/// raw conversation UUIDs in telemetry.
#[must_use]
pub fn hash_session_key(raw_id: &str) -> Option<String> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty()
        || trimmed.len() > MAX_SESSION_ID_BYTES
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let mut hasher = Sha256::new();
    hasher.update(SESSION_HASH_DOMAIN);
    hasher.update(trimmed.as_bytes());
    let full = hex::encode(hasher.finalize());
    Some(full.get(..16).unwrap_or(&full).to_owned())
}

fn is_valid_hex_nonzero(s: &str, expected_len: usize) -> bool {
    s.len() == expected_len
        && s.bytes().all(|b| b.is_ascii_hexdigit())
        && s.bytes().any(|b| b != b'0')
}

/// Strict W3C Trace Context `traceparent` parser (`version-trace_id-parent_id-flags`).
///
/// Returns `(trace_id, parent_span_id)` normalized to lowercase hex, or `None` when malformed,
/// oversized, or all-zero per W3C Trace Context §3.2.2. Parses with zero heap allocations for
/// invalid headers so adversarial metadata cannot amplify memory usage on the MCP dispatcher.
#[must_use]
pub fn parse_traceparent(raw: &str) -> Option<(String, String)> {
    if raw.len() > MAX_TRACEPARENT_BYTES {
        return None;
    }
    let mut parts = raw.trim().split('-');
    let version = parts.next()?;
    let trace_id = parts.next()?;
    let parent_id = parts.next()?;
    let flags = parts.next()?;
    if version.eq_ignore_ascii_case("00") && parts.next().is_some() {
        return None;
    }
    if version.len() != 2
        || !version.bytes().all(|b| b.is_ascii_hexdigit())
        || version.eq_ignore_ascii_case("ff")
    {
        return None;
    }
    if flags.len() != 2 || !flags.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    if !is_valid_hex_nonzero(trace_id, 32) || !is_valid_hex_nonzero(parent_id, 16) {
        return None;
    }
    Some((
        trace_id.to_ascii_lowercase(),
        parent_id.to_ascii_lowercase(),
    ))
}

fn percent_decode_bounded(raw: &str, max_bytes: usize) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len().min(max_bytes));
    let mut i = 0usize;
    while i < bytes.len() && out.len() < max_bytes {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// Only an explicit host key can join a call to a hook. JSON-RPC IDs repeat across
// connections and a trace can include several calls to the same tool.
fn request_key(
    session: Option<&str>,
    baggage_id: Option<&str>,
    explicit_id: Option<&Value>,
) -> Option<String> {
    let session = session?;
    let id = match explicit_id {
        Some(value) => value.as_str()?,
        None => baggage_id?,
    };
    if baggage_id.is_some_and(|ambient| ambient != id)
        || id.is_empty()
        || id.len() > MAX_SESSION_ID_BYTES
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
    {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"agy-fast:request:v1:");
    hash.update(session.as_bytes());
    hash.update(id.as_bytes());
    Some(hex::encode(&hash.finalize()[..16]))
}

// Keep ambiguity distinct from absence. A hook may supply missing fields, but
// it cannot resolve contradictory request metadata from the environment.
#[derive(Default)]
struct ParsedTrace {
    context: TraceContext,
    baggage_id: Option<String>,
    ambiguous: bool,
}

impl ParsedTrace {
    fn into_context(mut self, explicit_id: Option<&Value>) -> TraceContext {
        if !self.ambiguous {
            self.context.request_key = request_key(
                self.context.session_key.as_deref(),
                self.baggage_id.as_deref(),
                explicit_id,
            );
        }
        self.context
    }
}

fn parse_baggage_fields(raw: &str) -> ParsedTrace {
    let mut parsed = ParsedTrace::default();
    if raw.len() > MAX_BAGGAGE_BYTES {
        parsed.ambiguous = true;
        return parsed;
    }
    let ctx = &mut parsed.context;
    let mut has_session = false;
    let mut has_root = false;
    for (index, member) in raw.split(',').enumerate() {
        if index == MAX_BAGGAGE_MEMBERS {
            parsed.ambiguous = true;
            break;
        }
        // Strip optional W3C baggage properties (`;prop=val`).
        let kv = member.split(';').next().unwrap_or("").trim();
        let Some((k, v)) = kv.split_once('=') else {
            parsed.ambiguous |= kv == "agy.request_id";
            continue;
        };
        let decode = || percent_decode_bounded(v.trim(), MAX_SESSION_ID_BYTES + 1);
        let (seen, key) = match k.trim() {
            "gen_ai.request.model" | "agy.model" if ctx.model.is_none() => {
                ctx.model = sanitize_model_name(&decode());
                continue;
            }
            "gen_ai.conversation.id" | "agy.conversation_id" => {
                (&mut has_session, &mut ctx.session_key)
            }
            "gen_ai.root_conversation.id" | "agy.root_conversation_id" => {
                (&mut has_root, &mut ctx.root_session_key)
            }
            "agy.request_id" => {
                if parsed.baggage_id.is_some() {
                    parsed.ambiguous = true;
                } else {
                    parsed.baggage_id = Some(decode());
                }
                continue;
            }
            _ => continue,
        };
        *key = if *seen {
            None
        } else {
            hash_session_key(&decode())
        };
        *seen = true;
        parsed.ambiguous |= key.is_none();
    }
    parsed
}

/// Request-scoped trace and optional explicit `GenAI` baggage extracted from MCP SEP-414 `_meta`
/// or CLI `TRACEPARENT` / `BAGGAGE` environment variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceContext {
    pub trace_id: Option<String>,
    pub parent_span_id: Option<String>,
    pub model: Option<String>,
    pub session_key: Option<String>,
    pub root_session_key: Option<String>,
    pub request_key: Option<String>,
}

impl TraceContext {
    /// Returns `true` when no trace or explicit attribution metadata was provided.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.trace_id.is_none()
            && self.parent_span_id.is_none()
            && self.model.is_none()
            && self.session_key.is_none()
            && self.root_session_key.is_none()
            && self.request_key.is_none()
    }

    /// Extract W3C Trace Context and explicit baggage from MCP `params._meta` (SEP-414).
    #[must_use]
    pub fn from_mcp_meta(meta: Option<&Map<String, Value>>) -> Self {
        let Some(meta) = meta else {
            return Self::default();
        };
        let (trace_id, parent_span_id) = meta
            .get("traceparent")
            .and_then(Value::as_str)
            .and_then(parse_traceparent)
            .map_or((None, None), |(t, p)| (Some(t), Some(p)));
        let mut ctx = parse_baggage_fields(
            meta.get("baggage")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
        .into_context(meta.get("agy.request_id"));
        ctx.trace_id = trace_id;
        ctx.parent_span_id = parent_span_id;
        ctx
    }

    /// Extract W3C `TRACEPARENT` and optional `BAGGAGE` from process or explicit environment map.
    #[must_use]
    pub fn from_env_map(env: Option<&HashMap<String, String>>) -> Self {
        Self::parse_env(env).into_context(None)
    }

    fn parse_env(env: Option<&HashMap<String, String>>) -> ParsedTrace {
        let get = |key: &str| -> Option<String> {
            match env {
                Some(map) => map.get(key).cloned(),
                None => std::env::var(key).ok(),
            }
        };
        let (trace_id, parent_span_id) = get("TRACEPARENT")
            .or_else(|| get("traceparent"))
            .as_deref()
            .and_then(parse_traceparent)
            .map_or((None, None), |(t, p)| (Some(t), Some(p)));
        let mut parsed = match (get("BAGGAGE"), get("baggage")) {
            (Some(first), Some(second)) if first != second => ParsedTrace {
                ambiguous: true,
                ..ParsedTrace::default()
            },
            (Some(raw), _) | (_, Some(raw)) => parse_baggage_fields(&raw),
            (None, None) => ParsedTrace::default(),
        };
        parsed.context.trace_id = trace_id;
        parsed.context.parent_span_id = parent_span_id;
        parsed
    }
}

/// Structural attribution fields attached to a [`super::TelemetryEvent`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventAttribution {
    pub model: Option<String>,
    pub session_key: Option<String>,
    pub root_session_key: Option<String>,
    pub request_key: Option<String>,
    pub trace_id: Option<String>,
}

impl EventAttribution {
    /// Build attribution strictly from a validated [`TraceContext`].
    #[must_use]
    pub fn from_trace_context(ctx: &TraceContext) -> Self {
        Self {
            model: ctx.model.clone(),
            session_key: ctx.session_key.clone(),
            root_session_key: ctx.root_session_key.clone(),
            request_key: ctx.request_key.clone(),
            trace_id: ctx.trace_id.clone(),
        }
    }

    /// Build attribution from an Antigravity hook stdin payload (`SessionStart`, `PostToolUse`,
    /// `PreInvocation`, etc.) plus optional ambient `TRACEPARENT` env.
    #[must_use]
    pub fn from_hook_payload(payload: &Value, env: Option<&HashMap<String, String>>) -> Self {
        let parsed = TraceContext::parse_env(env);
        let trace = parsed.context;
        let model = payload
            .get("modelName")
            .or_else(|| payload.get("model_name"))
            .and_then(Value::as_str)
            .and_then(sanitize_model_name)
            .or(trace.model);
        let scope = |camel: &str, snake: &str, ambient: Option<String>| {
            let raw = match (payload.get(camel), payload.get(snake)) {
                (Some(a), Some(b)) if a != b => return (None, true),
                (Some(raw), _) | (_, Some(raw)) => raw,
                (None, None) => return (ambient, false),
            };
            let key = raw.as_str().and_then(hash_session_key);
            let conflict = key.is_none() || (ambient.is_some() && key != ambient);
            (key, conflict)
        };
        let (session_key, session_conflict) =
            scope("conversationId", "conversation_id", trace.session_key);
        let (root_session_key, root_conflict) = scope(
            "rootConversationId",
            "root_conversation_id",
            if session_conflict {
                None
            } else {
                trace.root_session_key
            },
        );
        let request_key = if !parsed.ambiguous
            && !session_conflict
            && !root_conflict
            && payload.get("hookEventName").and_then(Value::as_str) == Some("PostToolUse")
            && let Some(call) = payload.get("toolCall")
            && let Some(id) = call.get("requestId")
            && call.get("request_id").is_none_or(|alias| alias == id)
        {
            request_key(
                session_key.as_deref(),
                parsed.baggage_id.as_deref(),
                Some(id),
            )
        } else {
            None
        };
        Self {
            model,
            session_key,
            root_session_key,
            request_key,
            trace_id: trace.trace_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_all_observed_antigravity_model_ids() {
        let cases = [
            (
                "gemini-4-neon-xhigh",
                "gemini-4-neon",
                ReasoningEffort::Xhigh,
            ),
            ("gemini-4-neon-high", "gemini-4-neon", ReasoningEffort::High),
            (
                "gemini-4-neon-medium",
                "gemini-4-neon",
                ReasoningEffort::Medium,
            ),
            ("gemini-4-neon-low", "gemini-4-neon", ReasoningEffort::Low),
            (
                "gemini-4-hydrogen-tiered-xhigh",
                "gemini-4-hydrogen-tiered",
                ReasoningEffort::Xhigh,
            ),
            (
                "gemini-4-hydrogen-tiered-high",
                "gemini-4-hydrogen-tiered",
                ReasoningEffort::High,
            ),
            (
                "gemini-4-hydrogen-xhigh",
                "gemini-4-hydrogen",
                ReasoningEffort::Xhigh,
            ),
            (
                "gemini-4-hydrogen-high",
                "gemini-4-hydrogen",
                ReasoningEffort::High,
            ),
            (
                "gemini-4-hydrogen-medium",
                "gemini-4-hydrogen",
                ReasoningEffort::Medium,
            ),
            (
                "gemini-4-hydrogen-low",
                "gemini-4-hydrogen",
                ReasoningEffort::Low,
            ),
            (
                "gemini-4-carbon-high",
                "gemini-4-carbon",
                ReasoningEffort::High,
            ),
            (
                "gemini-4-carbon-medium",
                "gemini-4-carbon",
                ReasoningEffort::Medium,
            ),
            (
                "gemini-4-carbon-low",
                "gemini-4-carbon",
                ReasoningEffort::Low,
            ),
            (
                "claude-opus-5-5-high",
                "claude-opus-5-5",
                ReasoningEffort::High,
            ),
            (
                "claude-opus-5-5-medium",
                "claude-opus-5-5",
                ReasoningEffort::Medium,
            ),
            (
                "claude-sonnet-5-5-high",
                "claude-sonnet-5-5",
                ReasoningEffort::High,
            ),
            (
                "gemini-helium-xhigh",
                "gemini-helium",
                ReasoningEffort::Xhigh,
            ),
            ("gemini-helium-high", "gemini-helium", ReasoningEffort::High),
            (
                "gemini-3.8-flash-high",
                "gemini-3.8-flash",
                ReasoningEffort::High,
            ),
            (
                "gemini-3.6-flash-medium",
                "gemini-3.6-flash",
                ReasoningEffort::Medium,
            ),
            ("Gemini Neon (XHigh)", "gemini-neon", ReasoningEffort::Xhigh),
            (
                "Orchestrator (Neon)",
                "orchestrator-neon",
                ReasoningEffort::Implicit,
            ),
            (
                "gemini-pro-orchestrator",
                "gemini-pro-orchestrator",
                ReasoningEffort::Implicit,
            ),
            ("(unknown)", "(unknown)", ReasoningEffort::Unknown),
            ("", "(unknown)", ReasoningEffort::Unknown),
        ];

        for (raw, want_family, want_effort) in cases {
            let parsed = parse_model_id(raw);
            assert_eq!(parsed.family, want_family, "family mismatch for {raw:?}");
            assert_eq!(parsed.effort, want_effort, "effort mismatch for {raw:?}");
        }
    }

    #[test]
    fn parses_valid_and_rejects_invalid_traceparent() {
        let valid = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert_eq!(
            parse_traceparent(valid),
            Some((
                "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
                "00f067aa0ba902b7".to_owned()
            ))
        );
        // All-zero trace ID or span ID must be rejected per W3C Trace Context.
        assert_eq!(
            parse_traceparent("00-00000000000000000000000000000000-00f067aa0ba902b7-01"),
            None
        );
        assert_eq!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01"),
            None
        );
        // Version ff is invalid.
        assert_eq!(
            parse_traceparent("ff-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"),
            None
        );
        // Version 00 forbids extra fields; future versions allow trailing fields.
        assert_eq!(
            parse_traceparent("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra"),
            None
        );
        assert_eq!(
            parse_traceparent("01-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-extra"),
            Some((
                "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
                "00f067aa0ba902b7".to_owned()
            ))
        );
        // Adversarial oversized dash-filled traceparent must be rejected without allocating.
        let padded = format!(
            "{}00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
            " ".repeat(1024 * 1024)
        );
        assert_eq!(parse_traceparent(&padded), None);
        let dashes = "-".repeat(1024 * 1024);
        assert_eq!(parse_traceparent(&dashes), None);
        assert_eq!(parse_traceparent("not-a-traceparent"), None);
    }

    #[test]
    fn extracts_sep_414_meta_and_hashes_baggage_conversation_id() {
        let meta = json!({
            "traceparent": "00-4BF92F3577B34DA6A3CE929D0E0E4736-00F067AA0BA902B7-01",
            "baggage": "gen_ai.request.model=gemini-4-neon-xhigh, gen_ai.conversation.id=12345678-1234-4123-8123-123456789abc"
        });
        let ctx = TraceContext::from_mcp_meta(meta.as_object());
        assert_eq!(
            ctx.trace_id.as_deref(),
            Some("4bf92f3577b34da6a3ce929d0e0e4736")
        );
        assert_eq!(ctx.parent_span_id.as_deref(), Some("00f067aa0ba902b7"));
        assert_eq!(ctx.model.as_deref(), Some("gemini-4-neon-xhigh"));
        assert!(ctx.session_key.is_some());
        assert_ne!(
            ctx.session_key.as_deref(),
            Some("12345678-1234-4123-8123-123456789abc"),
            "raw conversation ID must never be stored unhashed"
        );
        assert_eq!(ctx.session_key.as_deref().map(str::len), Some(16));
    }

    #[test]
    fn hook_payload_never_fabricates_missing_fields() {
        let empty = HashMap::new();
        let attr = EventAttribution::from_hook_payload(&json!({}), Some(&empty));
        assert_eq!(attr, EventAttribution::default());
    }

    #[test]
    fn rejects_unknown_model_and_oversized_baggage_conversation_id() {
        assert_eq!(sanitize_model_name("unknown"), None);
        assert_eq!(sanitize_model_name("(unknown)"), None);
        let oversized = "a".repeat(MAX_SESSION_ID_BYTES + 10);
        let meta = json!({
            "baggage": format!("gen_ai.request.model=unknown, gen_ai.conversation.id={oversized}")
        });
        let ctx = TraceContext::from_mcp_meta(meta.as_object());
        assert_eq!(ctx.model, None);
        assert_eq!(ctx.session_key, None);
    }
}
