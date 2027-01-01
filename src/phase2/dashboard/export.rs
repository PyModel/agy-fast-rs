//! Self-contained offline HTML report exporter with strict `<script>` JSON escaping.

#![forbid(unsafe_code)]

use std::path::Path;
use std::{fs, io};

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

fn existing_export_error(output_path: &Path) -> String {
    if output_path.is_dir() {
        return format!("{} is a folder. Add a file name.", output_path.display());
    }
    format!(
        "{} already exists. Choose another path, or add --force to replace it.",
        output_path.display()
    )
}

/// Fail when `output_path` cannot take the export, before the slow work of a snapshot.
///
/// This only saves time. The commit in [`write_offline_export_file`] makes the decision.
pub(super) fn refuse_existing_export(output_path: &Path, replace: bool) -> Result<(), String> {
    let occupied = if replace {
        output_path.is_dir()
    } else {
        fs::symlink_metadata(output_path).is_ok()
    };
    if occupied {
        return Err(existing_export_error(output_path));
    }
    Ok(())
}

/// Write a new file without an exclusive rename, which exFAT and FAT volumes do not have.
///
/// A crash can leave a part of the report here, but never in place of another file.
fn write_new_file(output_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create_new(output_path)?;
    let written = io::Write::write_all(&mut file, bytes);
    drop(file);
    if written.is_err() {
        let _ = fs::remove_file(output_path);
    }
    written
}

/// Atomically write a self-contained offline HTML dashboard to `output_path`.
///
/// An existing file is replaced only when `replace` is true.
pub fn write_offline_export_file(
    output_path: &Path,
    snapshot: &DashboardSnapshot,
    replace: bool,
) -> Result<usize, String> {
    let html = render_offline_export_html(snapshot)?;
    commit_export(output_path, html.as_bytes(), replace)?;
    Ok(html.len())
}

fn commit_export(output_path: &Path, bytes: &[u8], replace: bool) -> Result<(), String> {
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
    io::Write::write_all(&mut tmp, bytes)
        .map_err(|err| format!("Failed to write export HTML: {err}"))?;
    let committed = if replace {
        tmp.persist(output_path).map(drop).map_err(|err| err.error)
    } else {
        match tmp.persist_noclobber(output_path) {
            Ok(_) => Ok(()),
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Err(err.error),
            Err(_) => write_new_file(output_path, bytes),
        }
    };
    committed.map_err(|err| {
        if !replace && err.kind() == io::ErrorKind::AlreadyExists {
            existing_export_error(output_path)
        } else {
            format!("Failed to finalize export file: {err}")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::commit_export;
    use std::fs;

    /// The commit itself refuses, so a file that appears after the early check is safe too.
    #[test]
    fn the_commit_keeps_a_file_that_appeared_meanwhile() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("report.html");
        fs::write(&target, "newer")?;

        let refused = commit_export(&target, b"report", false);
        assert!(refused.is_err_and(|err| err.contains("--force")));
        assert_eq!(fs::read_to_string(&target)?, "newer");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1, "temporary file left");

        commit_export(&target, b"report", true)?;
        assert_eq!(fs::read_to_string(&target)?, "report");
        Ok(())
    }

    #[test]
    fn the_fallback_writes_only_a_new_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("report.html");
        super::write_new_file(&target, b"first")?;
        let refused = super::write_new_file(&target, b"second");
        assert!(refused.is_err_and(|err| err.kind() == std::io::ErrorKind::AlreadyExists));
        assert_eq!(fs::read_to_string(&target)?, "first");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_link_counts_as_an_existing_file() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let target = dir.path().join("report.html");
        std::os::unix::fs::symlink(dir.path().join("missing"), &target)?;

        assert!(super::refuse_existing_export(&target, false).is_err());
        assert!(commit_export(&target, b"report", false).is_err());
        assert!(fs::symlink_metadata(&target)?.is_symlink());
        Ok(())
    }
}
