//! Self-contained offline HTML report exporter with strict `<script>` JSON escaping.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;

use super::{
    DashboardSnapshot, EMBED_APP_JS, EMBED_INDEX_HTML, EMBED_STYLE_CSS, serialize_snapshot_compact,
};

const OFFLINE_CSP_META: &str = r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data:; connect-src 'none'; base-uri 'none'; form-action 'none'">"#;

fn escape_json_for_inline_script(raw_json: &str) -> String {
    let mut out = String::with_capacity(raw_json.len());
    for ch in raw_json.chars() {
        match ch {
            '<' => out.push_str(r"\u003c"),
            '>' => out.push_str(r"\u003e"),
            '&' => out.push_str(r"\u0026"),
            '\u{2028}' => out.push_str(r"\u2028"),
            '\u{2029}' => out.push_str(r"\u2029"),
            other => out.push(other),
        }
    }
    out
}

/// Render a fully self-contained offline HTML dashboard containing an embedded snapshot.
pub fn render_offline_export_html(snapshot: &DashboardSnapshot) -> Result<String, String> {
    let raw_json = serialize_snapshot_compact(snapshot)?;
    let safe_json = escape_json_for_inline_script(&raw_json);

    let style_tag = format!("<style>\n{EMBED_STYLE_CSS}\n  </style>");
    let script_tags = format!(
        "<script id=\"agy-fast-snapshot\" type=\"application/json\">{safe_json}</script>\n  <script>\n{EMBED_APP_JS}\n  </script>"
    );

    let doc_with_csp = EMBED_INDEX_HTML
        .replace(
            "<link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\">",
            "",
        )
        .replace(
            "<meta charset=\"utf-8\">",
            &format!("<meta charset=\"utf-8\">\n  {OFFLINE_CSP_META}"),
        );
    let doc_with_style =
        doc_with_csp.replace(r#"<link rel="stylesheet" href="/app.css">"#, &style_tag);
    let html = doc_with_style.replace(r#"<script src="/app.js"></script>"#, &script_tags);

    if html.contains(r#"href="/app.css""#) || html.contains(r#"src="/app.js""#) {
        return Err("Offline HTML template substitution failed".to_owned());
    }
    Ok(html)
}

/// Atomically write a self-contained offline HTML dashboard to `output_path`.
pub fn write_offline_export_file(
    output_path: &Path,
    snapshot: &DashboardSnapshot,
) -> Result<usize, String> {
    let html = render_offline_export_html(snapshot)?;
    let bytes = html.as_bytes();
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create export directory: {err}"))?;
    }
    let tmp_dir = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(tmp_dir)
        .map_err(|err| format!("Failed to create temporary export file: {err}"))?;
    std::io::Write::write_all(&mut tmp, bytes)
        .map_err(|err| format!("Failed to write export HTML: {err}"))?;
    tmp.persist(output_path)
        .map_err(|err| format!("Failed to finalize export file: {}", err.error))?;
    Ok(bytes.len())
}
