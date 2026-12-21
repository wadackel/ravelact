//! Lexical reading of GitHub Actions expressions: finding the `${{ ... }}`
//! blocks in a value and the context property accesses inside an expression.
//!
//! No evaluation happens here. The reader knows the literal and operator
//! syntax well enough to tell a context access (`inputs.name`,
//! `needs.build.outputs['url']`, `steps.*.outputs.x`) from a string literal,
//! a function name, or a property of some other context (`github.event.inputs`).
//!
//! Expressions — https://docs.github.com/en/actions/reference/workflows-and-actions/expressions
//! Contexts — https://docs.github.com/en/actions/reference/workflows-and-actions/contexts

/// The bodies of the `${{ ... }}` blocks in `text`, in order. A block that is
/// never closed is dropped. A `}}` inside a single-quoted string literal does
/// not close the block.
pub fn template_expressions(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(rel) = text[i..].find("${{") {
        let start = i + rel + 3;
        let mut j = start;
        let mut close = None;
        while j < bytes.len() {
            match bytes[j] {
                b'\'' => j = skip_string(bytes, j),
                b'}' if bytes.get(j + 1) == Some(&b'}') => {
                    close = Some(j);
                    break;
                }
                _ => j += 1,
            }
        }
        let Some(end) = close else {
            break;
        };
        out.push(&text[start..end]);
        i = end + 2;
    }
    out
}

/// The expressions of an `if:` condition. The whole value is an expression
/// unless it holds `${{ ... }}` blocks, in which case only those are.
///
/// Workflow syntax — https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-syntax#jobsjob_idif
pub fn condition_expressions(text: &str) -> Vec<&str> {
    if text.contains("${{") {
        template_expressions(text)
    } else {
        vec![text]
    }
}

/// One step of a property access after the context name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    /// `.name`, or an index by a string literal: `['name']`.
    Name(String),
    /// The object filter `.*`.
    Star,
    /// An index whose key is not a string literal: `[matrix.key]`, `[0]`.
    Dynamic,
}

/// A read of a context: the context name and the property path after it.
/// `toJSON(needs.build.outputs)` gives root `needs` and path
/// `[Name("build"), Name("outputs")]`. Names keep the case they were
/// written in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextAccess {
    pub root: String,
    pub path: Vec<Segment>,
}

/// Every context access in `expr`, the body of one expression (without
/// `${{ }}`), in order. Accesses inside a dynamic index are listed too:
/// `inputs[matrix.k]` gives `inputs[<dynamic>]` and `matrix.k`.
pub fn context_accesses(expr: &str) -> Vec<ContextAccess> {
    let tokens = tokenize(expr);
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if let Some((access, _)) = access_at(&tokens, i) {
            out.push(access);
        }
    }
    out
}

/// The context access when `expr` is nothing else: `secrets.TOKEN` or
/// `secrets['TOKEN']`, but not `secrets.A || secrets.B` or `format(...)`.
pub fn sole_access(expr: &str) -> Option<ContextAccess> {
    let tokens = tokenize(expr);
    match access_at(&tokens, 0)? {
        (access, end) if end == tokens.len() => Some(access),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Token<'a> {
    Ident(&'a str),
    Str(String),
    Dot,
    Star,
    LBracket,
    RBracket,
    LParen,
    /// Numbers, operators, commas, closing parentheses and anything else.
    Other,
}

fn tokenize(expr: &str) -> Vec<Token<'_>> {
    let bytes = expr.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => i += 1,
            b'\'' => {
                let end = skip_string(bytes, i);
                let inner_end = if end > i + 1 && bytes[end - 1] == b'\'' {
                    end - 1
                } else {
                    end
                };
                out.push(Token::Str(expr[i + 1..inner_end].replace("''", "'")));
                i = end;
            }
            b'.' => {
                out.push(Token::Dot);
                i += 1;
            }
            b'*' => {
                out.push(Token::Star);
                i += 1;
            }
            b'[' => {
                out.push(Token::LBracket);
                i += 1;
            }
            b']' => {
                out.push(Token::RBracket);
                i += 1;
            }
            b'(' => {
                out.push(Token::LParen);
                i += 1;
            }
            _ if b.is_ascii_alphabetic() || b == b'_' => {
                let end = scan_while(bytes, i, |c| {
                    c.is_ascii_alphanumeric() || c == b'_' || c == b'-'
                });
                out.push(Token::Ident(&expr[i..end]));
                i = end;
            }
            _ if b.is_ascii_digit() => {
                // `1.5e+3`, `0xff`: the digits, letters and dots of a number
                // are one token so that `.5` is not read as a dereference.
                let mut end = i;
                while end < bytes.len() {
                    let c = bytes[end];
                    let exponent_sign = (c == b'+' || c == b'-')
                        && matches!(bytes[end - 1], b'e' | b'E')
                        && !expr[i..end].starts_with("0x");
                    if c.is_ascii_alphanumeric() || c == b'.' || exponent_sign {
                        end += 1;
                    } else {
                        break;
                    }
                }
                out.push(Token::Other);
                i = end;
            }
            _ => {
                out.push(Token::Other);
                i += expr[i..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    out
}

/// The index just past the string literal opening at `start` (a `'`), with
/// `''` read as an escaped quote. An unclosed literal runs to the end.
fn skip_string(bytes: &[u8], start: usize) -> usize {
    let mut j = start + 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            if bytes.get(j + 1) == Some(&b'\'') {
                j += 2;
                continue;
            }
            return j + 1;
        }
        j += 1;
    }
    bytes.len()
}

fn scan_while(bytes: &[u8], start: usize, keep: impl Fn(u8) -> bool) -> usize {
    bytes[start..]
        .iter()
        .position(|&c| !keep(c))
        .map_or(bytes.len(), |p| start + p)
}

/// The access starting at token `i` and the index just past it, when the
/// token there names a context: an identifier that is not a property
/// (`x.name`), a function (`name(`), or a literal (`true`, `null`).
fn access_at(tokens: &[Token<'_>], i: usize) -> Option<(ContextAccess, usize)> {
    let Token::Ident(root) = tokens.get(i)? else {
        return None;
    };
    if i > 0 && tokens[i - 1] == Token::Dot {
        return None;
    }
    if tokens.get(i + 1) == Some(&Token::LParen) {
        return None;
    }
    if ["true", "false", "null"]
        .iter()
        .any(|lit| root.eq_ignore_ascii_case(lit))
    {
        return None;
    }
    let mut path = Vec::new();
    let mut j = i + 1;
    loop {
        match (tokens.get(j), tokens.get(j + 1)) {
            (Some(Token::Dot), Some(Token::Ident(name))) => {
                path.push(Segment::Name((*name).to_string()));
                j += 2;
            }
            (Some(Token::Dot), Some(Token::Star)) => {
                path.push(Segment::Star);
                j += 2;
            }
            (Some(Token::LBracket), _) => {
                let Some(close) = matching_bracket(tokens, j) else {
                    path.push(Segment::Dynamic);
                    j = tokens.len();
                    break;
                };
                match &tokens[j + 1..close] {
                    [Token::Str(name)] => path.push(Segment::Name(name.clone())),
                    _ => path.push(Segment::Dynamic),
                }
                j = close + 1;
            }
            _ => break,
        }
    }
    Some((
        ContextAccess {
            root: (*root).to_string(),
            path,
        },
        j,
    ))
}

fn matching_bracket(tokens: &[Token<'_>], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (k, t) in tokens.iter().enumerate().skip(open) {
        match t {
            Token::LBracket => depth += 1,
            Token::RBracket => {
                depth -= 1;
                if depth == 0 {
                    return Some(k);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> Segment {
        Segment::Name(s.to_string())
    }

    fn access(root: &str, path: Vec<Segment>) -> ContextAccess {
        ContextAccess {
            root: root.to_string(),
            path,
        }
    }

    #[test]
    fn template_expressions_finds_each_block() {
        assert_eq!(
            template_expressions("a ${{ inputs.x }} b ${{needs.c.outputs.y}}"),
            vec![" inputs.x ", "needs.c.outputs.y"]
        );
    }

    #[test]
    fn template_expressions_skips_closing_braces_in_string_literals() {
        assert_eq!(
            template_expressions("${{ format('{{0}}}', inputs.x) }} tail"),
            vec![" format('{{0}}}', inputs.x) "]
        );
        assert_eq!(
            template_expressions("${{ 'it''s }}' }}"),
            vec![" 'it''s }}' "]
        );
    }

    #[test]
    fn template_expressions_drops_unclosed_block() {
        assert_eq!(
            template_expressions("${{ inputs.a }} ${{ inputs.b"),
            vec![" inputs.a "]
        );
        assert!(template_expressions("no expressions").is_empty());
    }

    #[test]
    fn condition_expressions_reads_bare_value_as_one_expression() {
        assert_eq!(
            condition_expressions("inputs.flag == 'yes'"),
            vec!["inputs.flag == 'yes'"]
        );
        assert_eq!(
            condition_expressions("${{ inputs.flag }}"),
            vec![" inputs.flag "]
        );
    }

    #[test]
    fn context_accesses_reads_dot_index_and_filter_forms() {
        assert_eq!(
            context_accesses("needs.c.outputs['by_bracket'] || join(needs.*.outputs.x)"),
            vec![
                access(
                    "needs",
                    vec![name("c"), name("outputs"), name("by_bracket")]
                ),
                access("needs", vec![Segment::Star, name("outputs"), name("x")]),
            ]
        );
        assert_eq!(
            context_accesses("toJSON(needs.c.outputs)"),
            vec![access("needs", vec![name("c"), name("outputs")])]
        );
    }

    #[test]
    fn context_accesses_ignores_literals_functions_and_other_contexts() {
        assert_eq!(
            context_accesses("format('inputs.lit') && myinputs.other && true"),
            vec![access("myinputs", vec![name("other")])]
        );
        assert_eq!(
            context_accesses("github.event.inputs.ev"),
            vec![access(
                "github",
                vec![name("event"), name("inputs"), name("ev")]
            )]
        );
    }

    #[test]
    fn context_accesses_lists_accesses_inside_a_dynamic_index() {
        assert_eq!(
            context_accesses("inputs[matrix.key]"),
            vec![
                access("inputs", vec![Segment::Dynamic]),
                access("matrix", vec![name("key")]),
            ]
        );
    }

    #[test]
    fn context_accesses_reads_quote_escape_and_hyphens() {
        assert_eq!(
            context_accesses("steps.my-step.outputs['it''s']"),
            vec![access(
                "steps",
                vec![name("my-step"), name("outputs"), name("it's")]
            )]
        );
    }

    #[test]
    fn context_accesses_does_not_read_numbers_as_properties() {
        assert_eq!(
            context_accesses("inputs.n > 1.5e+3 && needs.a.outputs[0]"),
            vec![
                access("inputs", vec![name("n")]),
                access("needs", vec![name("a"), name("outputs"), Segment::Dynamic]),
            ]
        );
    }

    #[test]
    fn context_accesses_reads_unclosed_index_as_dynamic() {
        assert_eq!(
            context_accesses("inputs['x'"),
            vec![access("inputs", vec![Segment::Dynamic])]
        );
    }

    #[test]
    fn sole_access_accepts_only_a_single_access() {
        assert_eq!(
            sole_access(" secrets['TOKEN'] "),
            Some(access("secrets", vec![name("TOKEN")]))
        );
        assert_eq!(
            sole_access("secrets.TOKEN"),
            Some(access("secrets", vec![name("TOKEN")]))
        );
        assert_eq!(sole_access("secrets.A || secrets.B"), None);
        assert_eq!(sole_access("format('{0}', secrets.A)"), None);
        assert_eq!(sole_access("'literal'"), None);
    }
}
