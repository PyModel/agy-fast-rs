use super::{Map, NormalizedHunk, Value};

fn resolve_hunk_field_with_aliases<'a>(
    raw_hunk: &'a Map<String, Value>,
    canonical_key: &str,
    alias_keys: &[&str],
) -> Result<Option<&'a Value>, String> {
    let present_aliases: Vec<&str> = alias_keys
        .iter()
        .copied()
        .filter(|k| raw_hunk.contains_key(*k))
        .collect();

    if let Some(canonical_val) = raw_hunk.get(canonical_key) {
        for alias_key in present_aliases {
            if raw_hunk.get(alias_key) != Some(canonical_val) {
                return Err(format!(
                    "conflicting '{canonical_key}' and alias '{alias_key}' (values differ; omit the alias or make them identical)"
                ));
            }
        }
        return Ok(Some(canonical_val));
    }

    let Some(&first_key) = present_aliases.first() else {
        return Ok(None);
    };
    let first_val = raw_hunk.get(first_key);
    for &other_key in present_aliases.iter().skip(1) {
        if raw_hunk.get(other_key) != first_val {
            return Err(format!(
                "conflicting aliases '{first_key}' and '{other_key}' (values differ; use '{canonical_key}')"
            ));
        }
    }
    Ok(first_val)
}

pub(super) fn normalize_edit_hunk(
    raw_hunk: &Map<String, Value>,
) -> Result<NormalizedHunk, Vec<String>> {
    let target_res =
        resolve_hunk_field_with_aliases(raw_hunk, "target", &["oldText", "old_string"]);
    let replacement_res =
        resolve_hunk_field_with_aliases(raw_hunk, "replacement", &["newText", "new_string"]);
    let mut errors = Vec::new();
    let target = match target_res {
        Ok(v) => v.cloned(),
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let replacement = match replacement_res {
        Ok(v) => v.cloned(),
        Err(e) => {
            errors.push(e);
            None
        }
    };
    let replace_all = match raw_hunk.get("replaceAll").filter(|v| !v.is_null()) {
        None => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            errors.push("'replaceAll' must be a boolean".to_string());
            false
        }
    };
    if !errors.is_empty() {
        return Err(errors);
    }
    let start_line = raw_hunk.get("startLine").filter(|v| !v.is_null()).cloned();
    let end_line = raw_hunk.get("endLine").filter(|v| !v.is_null()).cloned();
    Ok(NormalizedHunk {
        target,
        replacement,
        start_line,
        end_line,
        replace_all,
    })
}
