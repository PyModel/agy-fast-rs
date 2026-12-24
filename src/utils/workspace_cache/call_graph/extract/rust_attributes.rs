//! Rust outer attributes on comment- and string-stripped lines.

use std::collections::HashSet;

/// Remove attributes before outlining, including ones sharing the declaration line.
/// Keep their test status until the next item, across blank lines and stacked attributes.
pub(super) fn strip_outer_attributes(lines: &mut [String]) -> HashSet<usize> {
    let mut test_lines = HashSet::new();
    let mut pending_test = false;
    let mut depth = 0usize;
    let mut attribute = String::new();
    for (idx, line) in lines.iter_mut().enumerate() {
        let mut rest = line.as_str();
        loop {
            if depth == 0 {
                let Some(body) = rest
                    .trim_start()
                    .strip_prefix('#')
                    .and_then(|s| s.trim_start().strip_prefix('['))
                else {
                    break;
                };
                depth = 1;
                rest = body;
            }
            let mut end = rest.len();
            for (offset, ch) in rest.char_indices() {
                match ch {
                    '[' => depth += 1,
                    ']' => {
                        depth -= 1;
                        if depth == 0 {
                            end = offset;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            attribute.push_str(&rest[..end]);
            if depth > 0 {
                attribute.push(' ');
                rest = "";
                break;
            }
            let path = attribute.split('(').next().unwrap_or_default().trim();
            pending_test |= path
                .rsplit("::")
                .next()
                .is_some_and(|name| name.trim() == "test");
            attribute.clear();
            rest = &rest[end + 1..];
        }
        if !rest.trim().is_empty() && std::mem::take(&mut pending_test) {
            test_lines.insert(idx + 1);
        }
        let consumed = line.len() - rest.len();
        if consumed > 0 {
            line.drain(..consumed);
        }
    }
    test_lines
}
