use super::*;

#[test]
fn scrub_secrets_borrows_clean_text_without_allocating_and_catches_all_classes() {
    let clean = "normal compiler output\nwarning: unused variable `x`\nfn main() { println!(\"hello\"); }\n".repeat(128);
    let scrubbed = scrub_secrets(&clean);
    assert!(
        matches!(scrubbed, Cow::Borrowed(_)),
        "clean payload must return Cow::Borrowed via fast pre-check"
    );
    assert_eq!(scrubbed.as_ptr(), clean.as_ptr());

    // Every single secret class must still trigger the pre-check and redact identically.
    let ghp = format!("ghp_{}", "a1B2".repeat(6));
    let pat = format!("github_pat_{}", "x9_".repeat(8));
    let sk = format!("sk-proj-{}", "Ab12".repeat(6));
    let stripe = format!("rk_live_{}", "9zA1".repeat(5));
    let aws = "AKIA0123456789ABCDEF";
    let gcp = format!("AIza{}", "A1b2_".repeat(7));
    let slack = "xoxb-1234-5678-9012";
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
    for token in [
        ghp.as_str(),
        pat.as_str(),
        sk.as_str(),
        stripe.as_str(),
        aws,
        gcp.as_str(),
        slack,
        jwt,
    ] {
        let out = scrub_secrets(token);
        assert_eq!(out, "[REDACTED]", "token not redacted: {token}");
    }
    assert_eq!(
        scrub_secrets("Authorization: Bearer abcdef1234567890"),
        "Authorization: Bearer [REDACTED]"
    );
    assert_eq!(
        scrub_secrets("Authorization: Basic dXNlcjpwYXNzd29yZA=="),
        "Authorization: Basic [REDACTED]"
    );
    // Edge case: short URL userinfo (`a://:b@`, 7 bytes) expands to `a://[REDACTED]@` (15 bytes)
    // and must still trigger the KV pass for `password=`.
    assert_eq!(scrub_secrets("password=a://:b@"), "password=[REDACTED]");
}

#[test]
fn named_secrets_are_redacted_and_references_are_kept() {
    for (raw, kept) in [
        ("DB_PASSWORD=hunter2hunter2", "DB_PASSWORD="),
        (
            "AWS_SECRET_ACCESS_KEY=abcd/efgh+ijkl",
            "AWS_SECRET_ACCESS_KEY=",
        ),
        (
            "export GITHUB_TOKEN='abcdefgh1234'",
            "export GITHUB_TOKEN='",
        ),
        ("{\"api_key\": \"abcdefgh1234\"}", "{\"api_key\": \""),
        ("db-password: hunter2hunter2", "db-password: "),
        ("PGPASSWORD=abc(def)ghi", "PGPASSWORD="),
        ("dbPassword = 'abcdefgh1234'", "dbPassword = '"),
        ("GITHUB_TOKEN: abcdefgh1234", "GITHUB_TOKEN: "),
        ("password=$2b$12$abcdefgh", "password="),
        ("postgres://app:pw@db/x", "postgres://"),
        ("redis://:pw@host", "redis://"),
        ("postgres://app:p?w#1@db", "postgres://"),
        ("postgres://app:123?secret@db", "postgres://"),
        ("https://app:123?a=secret@host", "https://"),
        ("origin_https://user:pw@host", "origin_https://"),
        // Names without a prefix are always redacted.
        ("password=$ecretWord99", "password="),
        ("password: Tr(ub4dor&3xyz", "password: "),
        ("password = my<Secret>99", "password = "),
        ("auth_token: Token(password=hunter2hunter2)", "auth_token: "),
    ] {
        let scrubbed = scrub_secrets(raw);
        assert!(
            scrubbed.starts_with(&format!("{kept}[REDACTED]")),
            "{raw} -> {scrubbed}"
        );
    }
    for raw in [
        "TOKEN_COUNT=123456789",
        "GH_TOKEN=$GITHUB_TOKEN_VALUE",
        "max_tokens = 200000000",
        "let token = parse_token(input);",
        "test reset_password::tests::sends_mail ... FAILED",
        "pub db_password: Option<String>,",
        "let my_api_key = std::env::var(\"X\");",
        "FAILED test_reset_password: AssertionError",
        "READ_TOKEN: unexpected end",
        "INIT_PWD=/Users/me/project",
        "DB_PASSWORD=$OTHER_VARIABLE",
        "http://localhost:3000/a@b",
        "postgres://db.example:5432?application_name=user@example",
    ] {
        assert_eq!(scrub_secrets(raw), raw);
    }
}

const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
const END: &str = "-----END PRIVATE KEY-----";
const MARK: &str = "[REDACTED_PRIVATE_KEY]";
/// Random bytes in base64, and no real key.
const DATA: &str = "MIIEvQx7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7D\
                    x2VmEo9IqTk0bWnR5zLsYc8JhPfA3uGdKv1XeZi7MtNwB6rSaOyQgHjUlCq4DF+/";

#[test]
fn private_keys_are_redacted_and_the_text_around_them_is_kept() {
    let is = |raw: String, expected: String| assert_eq!(scrub_secrets(&raw), expected, "{raw}");
    is(
        format!("a {BEGIN}\n{DATA}\nQQ==\n{END} b {BEGIN}\r\n{DATA}\r\n{END}\nc"),
        format!("a {MARK} b {MARK}\nc"),
    );
    // A cut key, and a full key after it.
    is(
        format!("a {BEGIN}\n{DATA}\nxy\nb {BEGIN}\n{DATA}\n{END}\nc"),
        format!("a {MARK}{MARK}\nc"),
    );
}

#[test]
fn a_text_that_only_names_the_marker_keeps_what_follows() {
    for after in [
        "FAILED tests: 3",
        "==================== FAILURES ====================",
        "Caused by: java.security.spec.InvalidKeySpecException: bad",
        "raise UnsupportedKeyTypeError(\"RSA2048KeysAreNotSupportedHere\")",
        "at /Users/me/Projects/active/Crypto2/src/KeyParser.rs:42",
        "commit 3a8f5de54c6d0d52ea5065f1553a3853ca103a66",
        "0123456789012345678901234567890123456789",
    ] {
        for name in [
            format!("expected {BEGIN} header"),
            format!("{BEGIN}\\n\" +"),
        ] {
            let raw = format!("{name}\n{after}\nlast line");
            assert_eq!(scrub_secrets(&raw), raw.replace(BEGIN, MARK));
        }
    }
}

/// Cut keys in the formats that logs and tools give them.
#[test]
fn no_part_of_a_cut_key_is_left_in_any_format() {
    type Format = fn(usize, &str) -> String;
    let formats: [Format; 12] = [
        |_, l| l.to_owned(),
        |i, l| format!("{i}: {l}"),
        |i, l| format!("{i:>5}\t{l}"),
        |_, l| format!("+{l}"),
        |_, l| format!("  \"{l}\\n\" +"),
        |i, l| format!("2026-12-23T12:00:{i:02}Z | {l}"),
        |i, l| format!("Dec 23 12:00:{i:02} host app[17]: {l}"),
        |i, l| format!("web_1  | [INFO] key.pem:{i}:{l}"),
        |i, l| format!("{{\"log\":\"{l}\\n\",\"stream\":\"stdout\",\"time\":\"12:{i:02}Z\"}}"),
        |i, l| format!("3a8f5de5 (Some Name 2026-12-23 12:00:00 +0000 {i:>2}) {l}"),
        |i, l| {
            if i % 3 == 0 {
                format!("{l}\n")
            } else {
                l.to_owned()
            }
        },
        |i, l| {
            if i == 0 {
                format!("{l}\nProc-Type: 4,ENCRYPTED\nDEK-Info: AES-128-CBC,0A\n")
            } else {
                l.to_owned()
            }
        },
    ];
    for (n, format) in formats.iter().enumerate() {
        for width in [24, 32, 48, 64, 76, 128] {
            for last in ["QQ==", "aB3dE", "zz"] {
                let mut lines = vec![BEGIN];
                lines.extend(
                    (0..DATA.len())
                        .step_by(width)
                        .map(|at| DATA.get(at..DATA.len().min(at + width)).unwrap_or_default()),
                );
                lines.push(last);
                let raw: Vec<String> = lines
                    .iter()
                    .enumerate()
                    .map(|(i, l)| format(i, l))
                    .collect();
                let raw = format!("before\n{}", raw.join("\n"));
                let expected = format!("{}{MARK}", raw.split(BEGIN).next().unwrap_or_default());
                assert_eq!(
                    scrub_secrets(&raw),
                    expected,
                    "format {n}, width {width}\n{raw}"
                );
            }
        }
    }
}

/// The heads are from keys that OpenSSL and OpenSSH made, and the bytes after them are random.
#[test]
fn a_key_that_was_cut_in_its_first_line_is_redacted() {
    const SECRET: &str = "4LvUNb+Kr/jgEMRB+gDv/jrmMqK2OiBdIlQCCb7mdJQ";
    for head in [
        "MC4CAQAwBQYDK2VwBCIEI",
        "MEcCAQAwBQYDK2VxBDsEO",
        "MHcCAQEEI",
        "MHQCAQEEI",
        "MIGkAgEBBD",
        "MIHcAgEBBEI",
        "MIGHAgEAMBMGByqGSM49",
        "MIGEAgEAMBAGByqGSM49",
        "MIICXAIBAAKB",
        "MIIEpAIBAAKCAQ",
        "MIIG/gIBADANBgkqhkiG9w0BAQE",
        "b3BlbnNzaC1rZXktdjE",
    ] {
        let body = format!("{head}{SECRET}");
        for cut in head.len()..=body.len() {
            let part = &body[..cut];
            for raw in [
                format!("a {BEGIN}\n{part}"),
                format!("a {BEGIN}\n\n\n \n\n\n\n\n\n{part}"),
                format!("a {BEGIN}\\n{part}"),
                format!("a {BEGIN}\n[cut]\nl2\nl3\nl4\nl5\nl6\nl7\nl8: {part}"),
            ] {
                assert_eq!(scrub_secrets(&raw), format!("a {MARK}"), "{raw}");
            }
        }
    }
    // This valid Ed25519 body changes between the character classes too seldom for random text.
    let quiet = "MC4CAQAwBQYDK2VwBCIEIOCu9DW/iq/4BDEQfoA7/465jKitjogXSJUAgm+5nSUV";
    assert!(!has_key_data(quiet));
    assert_eq!(scrub_secrets(&format!("{BEGIN}\n{quiet}")), MARK);
    // Blank lines do not use up the lines near the marker.
    let data = &DATA[24..];
    assert_eq!(
        scrub_secrets(&format!("{BEGIN}{}{data}", "\n".repeat(30))),
        MARK
    );
}

#[test]
fn many_key_headers_without_an_end_take_linear_time() {
    let begin = "-----BEGIN PRIVATE KEY-----";
    let raw = format!(
        "{}{}",
        format!("{begin}\n").repeat(20_000),
        begin.repeat(20_000)
    );
    let started = std::time::Instant::now();
    let scrubbed = scrub_secrets(&raw);
    assert_eq!(scrubbed.matches("[REDACTED_PRIVATE_KEY]").count(), 40_000);
    // The quadratic pattern needed minutes for this text.
    assert!(started.elapsed().as_secs() < 20, "{:?}", started.elapsed());
}

#[test]
fn colour_codes_do_not_hide_a_token() {
    let token = format!("ghp_{}", "a1".repeat(18));
    let coloured = format!("\x1b[32m{token}\x1b[m\n\x1b[01;31m\x1b[K{token}\x1b[0m");
    assert_eq!(scrub_command_output(&coloured), "[REDACTED]\n[REDACTED]");
}

#[test]
fn diagnostic_paths_preserve_quotes_and_remove_legacy_suffixes() {
    for path in [
        "/home/Example User/client-project/key.txt",
        "///home/Example User/Documents/private.txt",
        r"C:\Users\Example User\repo\key.txt",
        "C:/Users/Example User/repo/key.txt",
        r"\\?\C:\Users\Example User\repo\key.txt",
        r"\\file server\private share\key.txt",
        "<path> User/client-project/key.txt",
        r"<path> User\repo\key.txt",
    ] {
        for quote in ['\'', '"', '`'] {
            let raw = format!("Cannot access path {quote}{path}{quote}: denied");
            let expected = format!("Cannot access path {quote}<path>{quote}: denied");
            assert_eq!(sanitize_diagnostic_summary(&raw), expected);
            assert_eq!(sanitize_diagnostic_summary(&expected), expected);
        }
    }
    assert_eq!(
        sanitize_diagnostic_summary(
            r#"open "/home/Example User/repo" failed in 'src/data/test file'"#
        ),
        r#"open "<path>" failed in 'src/data/test file'"#
    );
}

#[test]
fn diagnostic_paths_accept_repeated_slashes_without_matching_urls_or_relative_paths() {
    for slashes in ["//", "///", "////"] {
        let raw = format!("Error: cwd does not exist: {slashes}home/example/private-repo");
        assert_eq!(
            sanitize_diagnostic_summary(&raw),
            "Error: cwd does not exist: <path>"
        );
    }
    for preserved in [
        "see https://home/example/foo",
        "see 'https://example.com//data/one'",
        "see https://example.com/path?ref=/home/example",
        "failed editing src//data/models.rs hunk #2",
        "failed reading 'crates/srv/root/main file.rs'",
        "Error: 'dir'/subdir failed because 'missing'",
        r#"Error: expected "a"/"b" in config"#,
        "Error: 'fn()'/subdir failed because 'missing'",
        r#"Error: expected "arr[0]"/"b" in config"#,
        r#"Error: expected "'a'"/b or "c""#,
        "see http://[::1]/home/example/foo",
        "see https://api.example.com/users/{id}/home/profile",
    ] {
        assert_eq!(sanitize_diagnostic_summary(preserved), preserved);
    }
    for (raw, expected) in [
        (
            "read file://C:/Users/alice/repo/src/lib.rs failed",
            "read file://<path> failed",
        ),
        (
            "read file://localhost/Users/alice/repo/src/lib.rs failed",
            "read file://<path> failed",
        ),
        (
            "read file://fileserver/private-share/key.txt failed",
            "read file://<path> failed",
        ),
        (
            "read file://user:secretpass@localhost/Users/alice/secret.txt failed",
            "read file://<path> failed",
        ),
        (
            "read file://user:secretpass@fileserver/private-share/key.txt failed",
            "read file://<path> failed",
        ),
        (
            "read file://[::1]/private-share/key.txt failed",
            "read file://<path> failed",
        ),
        (
            "read file://[::1]/Users/alice/secret.txt failed",
            "read file://<path> failed",
        ),
        (
            "see <file://localhost/Users/alice/secret.txt>",
            "see <file://<path>>",
        ),
        (
            "{file://localhost/Users/alice/secret.txt}",
            "{file://<path>}",
        ),
        (
            "{https://example.com}file://localhost/Users/alice/secret.txt",
            "{https://example.com}file://<path>",
        ),
        (
            "<https://example.com>file://localhost/Users/alice/secret.txt",
            "<https://example.com>file://<path>",
        ),
        (
            "{https://example.com}/home/alice/private-repo",
            "{https://example.com}<path>",
        ),
        (
            "see https://user:secretpass@example.com/path?ref=/home/example",
            "see https://[REDACTED]@example.com/path?ref=/home/example",
        ),
        (
            r#"open "file://C:/Users/alice/My Repo/secret.txt" failed"#,
            r#"open "<path>" failed"#,
        ),
        (
            r#"open "file://localhost/Users/alice/My Repo/secret.txt" failed"#,
            r#"open "<path>" failed"#,
        ),
        (
            r#"open "file://fileserver/private share/key.txt" failed"#,
            r#"open "<path>" failed"#,
        ),
        (
            r#"{"file://C:/Users/alice/My Repo/secret.txt": 1}"#,
            r#"{"<path>": 1}"#,
        ),
        (
            r#"{"/Users/alice/My Repo/secret.txt": 1}"#,
            r#"{"<path>": 1}"#,
        ),
        (
            r#"open `"file://C:/Users/alice/My Repo/secret.txt"` failed"#,
            r#"open `"<path>"` failed"#,
        ),
        (
            r#"open `"/Users/alice/My Repo/secret.txt"` failed"#,
            r#"open `"<path>"` failed"#,
        ),
        (
            "(https://example.com)/home/alice/private-repo",
            "(https://example.com)<path>",
        ),
        (
            "[https://example.com]/home/alice/private-repo",
            "[https://example.com]<path>",
        ),
        (
            "<https://example.com>/home/alice/private-repo",
            "<https://example.com><path>",
        ),
        (
            "origin=https://example.com,/home/alice/private-repo",
            "origin=https://example.com,<path>",
        ),
        (
            "https://example.com;cwd=/home/alice/private-repo",
            "https://example.com;cwd=<path>",
        ),
    ] {
        let scrubbed = sanitize_diagnostic_summary(raw);
        assert_eq!(scrubbed, expected, "raw={raw}");
        assert_eq!(
            sanitize_diagnostic_summary(&scrubbed),
            expected,
            "not idempotent: {scrubbed}"
        );
    }
}

#[test]
fn sanitize_diagnostic_summary_scrubs_extended_paths_and_is_idempotent() {
    let samples = [
        "read C:/Users/alice/repo/src/lib.rs failed",
        r"read D:\work\secret\file.rs failed",
        r"read \\?\C:\Users\alice\repo\src\lib.rs failed",
        r"read \\.\C:\Users\alice\repo\src\lib.rs failed",
        r"read \\\\?\\C:\\Users\\alice\\repo\\src\\lib.rs failed",
        r"open \\fileserver\private\key.txt failed",
        r"open \\?\UNC\fileserver\private\key.txt failed",
        r"open \\\\fileserver\\private\\key.txt failed",
        "failed in /root/.ssh/id_ed25519",
        "failed in /mnt/c/Users/alice/app.rs",
        "failed in /srv/prod/config.toml",
        "failed in /data/data/com.termux/files/home/app.rs",
        "AGY_FAST_TELEMETRY_DIR=/Users/alice/.gemini/telemetry",
        "file:///Users/alice/report.html",
    ];
    for raw in samples {
        let once = sanitize_diagnostic_summary(raw);
        assert!(
            once.contains("<path>"),
            "path not scrubbed: {raw} -> {once}"
        );
        assert!(!once.contains("alice"), "username leaked: {once}");
        assert!(!once.contains("fileserver"), "UNC host leaked: {once}");
        assert!(!once.contains("termux"), "Termux path leaked: {once}");
        assert_eq!(sanitize_diagnostic_summary(&once), once, "not idempotent");
    }
    for preserved in [
        "see https://github.com/PyModel/agy-fast-rs for details",
        "see https://example.com/data/v1/status for details",
        "failed editing src/data/models.rs hunk #2",
        "failed reading crates/srv/root/main.rs",
    ] {
        assert_eq!(sanitize_diagnostic_summary(preserved), preserved);
    }
}

#[test]
fn scrub_secrets_redacts_url_userinfo_containing_pem_marker() {
    let single_line = "https://alice:-----BEGIN PRIVATE KEY-----@example.com/path";
    assert_eq!(
        scrub_secrets(single_line),
        "https://[REDACTED]@example.com/path"
    );

    let multi_line = "https://alice:-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSj\n-----END PRIVATE KEY-----@example.com/path";
    assert_eq!(
        scrub_secrets(multi_line),
        "https://[REDACTED]@example.com/path"
    );
}

#[test]
fn each_precheck_index_names_the_pattern_of_its_pass() -> Result<(), Box<dyn std::error::Error>> {
    // A sample that only its own pattern matches, so a reordered `SCRUB_PRECHECKS` fails here
    // and cannot skip a redaction pass unnoticed.
    let ghp = format!("ghp_{}", "a1B2".repeat(6));
    let samples = [
        (PRECHECK_TOKENS, ghp.as_str()),
        (PRECHECK_AUTH, "Bearer abcdefghijkl"),
        (PRECHECK_KEYS, "-----BEGIN PRIVATE KEY-----"),
        (PRECHECK_URL, "db://user:pw@host"),
        (PRECHECK_KV_PREFIXED, "password=hunter2hunter2"),
        (PRECHECK_ENV, "GITHUB_TOKEN=abcdefgh"),
    ];
    assert_eq!(samples.len(), SCRUB_PRECHECKS.len());
    let set = SCRUB_PRECHECK_SET.as_ref().ok_or("precheck set")?;
    for (index, sample) in samples {
        let matched: Vec<usize> = set.matches(sample).into_iter().collect();
        assert_eq!(matched, [index], "{sample}");
    }
    Ok(())
}
