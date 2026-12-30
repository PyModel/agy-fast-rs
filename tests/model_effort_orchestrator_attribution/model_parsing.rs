use proptest::prelude::*;

use agy_fast::utils::telemetry::{
    ReasoningEffort, hash_session_key, parse_model_id, parse_traceparent,
};

#[test]
fn parses_all_observed_antigravity_models_and_effort_levels() {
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
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen",
            ReasoningEffort::High,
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
            "gemini-4-helium-xhigh",
            "gemini-4-helium",
            ReasoningEffort::Xhigh,
        ),
        (
            "claude-sonnet-4-6-medium",
            "claude-sonnet-4-6",
            ReasoningEffort::Medium,
        ),
        (
            "claude-opus-4-6-thinking-max",
            "claude-opus-4-6-thinking",
            ReasoningEffort::Max,
        ),
        ("gpt-5.4-extra-high", "gpt-5.4", ReasoningEffort::Xhigh),
        ("Gemini Neon (XHigh)", "gemini-neon", ReasoningEffort::Xhigh),
        (
            "Orchestrator (Neon)",
            "orchestrator-neon",
            ReasoningEffort::Implicit,
        ),
        ("gemini-pro", "gemini-pro", ReasoningEffort::Implicit),
        ("(unknown)", "(unknown)", ReasoningEffort::Unknown),
        ("", "(unknown)", ReasoningEffort::Unknown),
    ];

    for (raw, want_family, want_effort) in cases {
        let parsed = parse_model_id(raw);
        assert_eq!(parsed.family, want_family, "family mismatch for {raw:?}");
        assert_eq!(parsed.effort, want_effort, "effort mismatch for {raw:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_parse_model_id_is_total_and_never_panics(raw in "\\PC{0,160}") {
        let parsed = parse_model_id(&raw);
        prop_assert!(!parsed.family.is_empty());
        prop_assert!(!parsed.effort.as_str().is_empty());
    }

    #[test]
    fn prop_traceparent_accepts_valid_and_rejects_zero_or_ff(
        trace_id in "[0-9a-f]{32}",
        span_id in "[0-9a-f]{16}",
        flags in "[0-9a-f]{2}",
    ) {
        let valid = format!("00-{trace_id}-{span_id}-{flags}");
        let res = parse_traceparent(&valid);
        let all_zero_trace = trace_id.bytes().all(|b| b == b'0');
        let all_zero_span = span_id.bytes().all(|b| b == b'0');
        if all_zero_trace || all_zero_span {
            prop_assert!(res.is_none());
        } else {
            prop_assert_eq!(res, Some((trace_id.clone(), span_id.clone())));
        }
        let invalid_version = format!("ff-{trace_id}-{span_id}-{flags}");
        prop_assert!(parse_traceparent(&invalid_version).is_none());
    }

    #[test]
    fn prop_hash_session_key_is_16_hex_and_never_echoes_uuid(
        a in "[0-9a-f]{8}",
        b in "[0-9a-f]{4}",
        c in "[0-9a-f]{4}",
        d in "[0-9a-f]{4}",
        e in "[0-9a-f]{12}",
    ) {
        let uuid = format!("{a}-{b}-{c}-{d}-{e}");
        let key = hash_session_key(&uuid).ok_or_else(|| TestCaseError::fail("expected hash"))?;
        prop_assert_eq!(key.len(), 16);
        prop_assert!(key.bytes().all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
        prop_assert_ne!(key.as_str(), uuid.as_str());
        prop_assert!(!key.contains(&e));
    }
}
