/// Escape plain text for a Markdown table cell.
///
/// Newlines are collapsed so one logical cell cannot split the table row.
pub(crate) fn table_cell(text: &str) -> String {
    escape_plain(&normalize_cell_text(text))
}

/// Render text as an HTML code element that is safe inside a Markdown table cell.
///
/// HTML entities preserve the displayed payload while keeping `|`, `<`, `>`,
/// and `&` from changing the table or HTML structure. CommonMark still parses
/// the text between the tags as Markdown, so backticks, `*`, brackets and
/// backslashes are entity-encoded too.
pub(crate) fn code_cell(text: &str) -> String {
    format!(
        "<code>{}</code>",
        escape_html_code(&normalize_cell_text(text))
    )
}

/// Collapse each run of line breaks to one space so a cell stays on one line.
pub(crate) fn normalize_cell_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_was_space = false;
    for ch in text.chars() {
        match ch {
            '\r' | '\n' => {
                if !last_was_space {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            _ => {
                out.push(ch);
                last_was_space = ch == ' ';
            }
        }
    }
    out
}

fn escape_plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '\\' => out.push_str("\\\\"),
            '|' => out.push_str("\\|"),
            '`' => out.push_str("\\`"),
            '[' | ']' | '*' | '_' | '~' | '!' => {
                out.push('\\');
                out.push(ch);
            }
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_html_code(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (i, &ch) in chars.iter().enumerate() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("&#124;"),
            '`' => out.push_str("&#96;"),
            '*' => out.push_str("&#42;"),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '\\' => out.push_str("&#92;"),
            // Intraword `_` (snake_case) never opens emphasis; one next to
            // punctuation or an edge can, so only that one is encoded.
            '_' => {
                let intraword = i > 0
                    && chars[i - 1].is_alphanumeric()
                    && chars.get(i + 1).is_some_and(|c| c.is_alphanumeric());
                out.push_str(if intraword { "_" } else { "&#95;" });
            }
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{code_cell, table_cell};

    #[test]
    fn table_cell_escapes_row_and_inline_markdown_controls() {
        assert_eq!(
            table_cell("a|b\n`code` [x] <tag> &lt;tag&gt; *em*"),
            "a\\|b \\`code\\` \\[x\\] &lt;tag&gt; &amp;lt;tag&amp;gt; \\*em\\*"
        );
    }

    #[test]
    fn code_cell_preserves_payload_and_protects_table_shape() {
        assert_eq!(
            code_cell(".github/workflows/release_job.yml|`tick` & <tag> *x* [y]\\z _a_"),
            "<code>.github/workflows/release_job.yml&#124;&#96;tick&#96; &amp; &lt;tag&gt; &#42;x&#42; &#91;y&#93;&#92;z &#95;a&#95;</code>"
        );
    }
}
