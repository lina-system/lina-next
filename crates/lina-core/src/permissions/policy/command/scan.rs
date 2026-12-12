//! The quote and escape state machine every detection pass shares, and the passes that need only it:
//! masking quoted text, finding where commands start, reading one shell word.
//!
//! Nothing is expanded or run. Offsets are byte offsets into UTF-8 text; every character the scanner decides on is ASCII.

use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Char,
    Esc,
    Quote,
    Subst,
    OpenSubst,
    Comment,
}

#[derive(Clone, Copy)]
pub(super) struct Step {
    pub(super) kind: Kind,
    pub(super) i: usize,
    pub(super) j: usize,
    pub(super) quote: Option<u8>,
}

const SUBST_UNQ: u8 = 1;
const SUBST_Q: u8 = 2;
const BRACE: u8 = 4;
const STOP_UNTERM: u8 = 8;
/// Close a backtick at the next backtick even if escaped (the prose masker's behaviour).
const NAIVE_BT: u8 = 16;
const COMMENTS: u8 = 32;

pub(super) struct Scan<'a> {
    text: &'a str,
    i: usize,
    end: usize,
    quote: Option<u8>,
    flags: u8,
    done: bool,
}

pub(super) fn scan(text: &str, start: usize, end: usize, flags: u8) -> Scan<'_> {
    Scan {
        text,
        i: start,
        end,
        quote: None,
        flags,
        done: false,
    }
}

impl Iterator for Scan<'_> {
    type Item = Step;

    fn next(&mut self) -> Option<Step> {
        if self.done || self.i >= self.end {
            return None;
        }
        let (text, i, quote, flags) = (self.text, self.i, self.quote, self.flags);
        let ch = text.as_bytes()[i];
        let (mut kind, mut j) = (Kind::Char, next_char(text, i));
        let subst_on = match quote {
            None => flags & SUBST_UNQ != 0,
            Some(b'"') => flags & SUBST_Q != 0,
            Some(_) => false,
        };
        let rest = &text[i..];
        let opens = subst_on
            && (rest.starts_with('`')
                || rest.starts_with("$(")
                || (flags & BRACE != 0 && quote.is_none() && rest.starts_with("${")));
        if flags & COMMENTS != 0 && quote.is_none() && is_comment_start(text, i) {
            kind = Kind::Comment;
            j = text[i..self.end].find('\n').map_or(self.end, |k| i + k);
        } else if quote != Some(b'\'') && ch == b'\\' && i + 1 < self.end {
            kind = Kind::Esc;
            j = next_char(text, i + 1);
        } else if Some(ch) == quote || (quote.is_none() && matches!(ch, b'\'' | b'"')) {
            kind = Kind::Quote;
        } else if opens {
            match subst_close(text, i, flags & NAIVE_BT != 0) {
                Some(close) => (kind, j) = (Kind::Subst, close),
                None if flags & STOP_UNTERM != 0 => {
                    self.done = true;
                    return Some(Step {
                        kind: Kind::OpenSubst,
                        i,
                        j: i,
                        quote,
                    });
                }
                None => {}
            }
        }
        if kind == Kind::Quote {
            self.quote = if quote.is_some() { None } else { Some(ch) };
        }
        self.i = j;
        Some(Step { kind, i, j, quote })
    }
}

fn subst_close(text: &str, i: usize, naive_bt: bool) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes[i] == b'`' {
        if naive_bt {
            return text[i + 1..].find('`').map(|k| i + k + 2);
        }
        // Backticks know no quotes: only a backslash escapes the next character.
        let mut k = i + 1;
        while k < bytes.len() {
            match bytes[k] {
                b'`' => return Some(k + 1),
                b'\\' if k + 1 < bytes.len() => k += 2,
                b'\\' => return None,
                _ => k += 1,
            }
        }
        return None;
    }
    if bytes[i + 1] != b'(' {
        return text[i + 2..].find('}').map(|k| i + k + 3);
    }
    let mut depth = 1;
    for s in scan(text, i + 2, text.len(), 0) {
        if s.kind == Kind::Char && s.quote.is_none() {
            if text[s.i..].starts_with("$(") {
                depth += 1;
            } else if bytes[s.i] == b')' {
                depth -= 1;
            }
            if depth == 0 {
                return Some(s.i + 1);
            }
        }
    }
    None
}

pub(super) const TOP_LEVEL_COMMENTS: u8 = COMMENTS;

/// `text` without its shell comments: from an unquoted `#` that starts a word to the end of its line.
pub(super) fn drop_comments(text: &str) -> String {
    scan(text, 0, text.len(), COMMENTS)
        .filter(|s| s.kind != Kind::Comment)
        .map(|s| &text[s.i..s.j])
        .collect()
}

pub(super) fn next_char(text: &str, i: usize) -> usize {
    i + text[i..].chars().next().map_or(1, char::len_utf8)
}

fn is_comment_start(text: &str, i: usize) -> bool {
    let sep = |c: char| c.is_whitespace() || ";&|()<>".contains(c);
    text.as_bytes()[i] == b'#' && (i == 0 || text[..i].chars().next_back().is_some_and(sep))
}

pub(super) fn skip_space(text: &str, pos: usize) -> usize {
    let rest = text.get(pos..).unwrap_or("");
    pos + rest
        .find(|c: char| !c.is_whitespace())
        .unwrap_or(rest.len())
}

pub(super) fn read_word(text: &str, pos: usize) -> (usize, usize) {
    let start = skip_space(text, pos);
    let mut end = start;
    for s in scan(text, start, text.len(), SUBST_UNQ | BRACE) {
        let sep = s.kind == Kind::Char
            && s.quote.is_none()
            && text[s.i..]
                .chars()
                .next()
                .is_some_and(|c| c.is_whitespace() || ";&|<>()".contains(c));
        if sep {
            break;
        }
        end = s.j;
    }
    (start, end)
}

/// Quote-aware command start offsets (after separators, inside `$(...)`/backticks, and after shell keywords).
pub(super) fn command_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    collect_starts(text, 0, text.len(), &mut starts);
    let (mut found, mut seen, mut k) = (Vec::new(), HashSet::new(), 0);
    while k < starts.len() {
        let start = skip_space(text, starts[k]);
        k += 1;
        if start >= text.len() || is_comment_start(text, start) || !seen.insert(start) {
            continue;
        }
        found.push(start);
        let (ws, we) = read_word(text, start);
        if ["if", "then", "else", "elif", "do", "while", "until", "!"].contains(&&text[ws..we]) {
            starts.push(we);
        }
    }
    found
}

fn collect_starts(text: &str, start: usize, end: usize, starts: &mut Vec<usize>) {
    let (bytes, mut skip) = (text.as_bytes(), None);
    let flags = SUBST_UNQ | SUBST_Q | STOP_UNTERM | COMMENTS;
    for s in scan(text, start, end, flags) {
        let i = s.i;
        match s.kind {
            Kind::Subst | Kind::OpenSubst => {
                let inner = i + if bytes[i] == b'`' { 1 } else { 2 };
                starts.push(inner);
                collect_starts(
                    text,
                    inner,
                    if s.kind == Kind::Subst { s.j - 1 } else { end },
                    starts,
                );
            }
            Kind::Char if s.quote.is_none() && skip != Some(i) => match bytes[i] {
                b'(' | b';' | b'\n' => starts.push(i + 1),
                // `{` opens a group only as its own word so `${IFS}` and `-{delete,print}` stay intact.
                b'{' if i == 0
                    || text[..i]
                        .chars()
                        .next_back()
                        .is_some_and(|c| c.is_whitespace() || "(;&|)".contains(c)) =>
                {
                    starts.push(i + 1);
                }
                c @ (b'&' | b'|') => {
                    let rep = i + 1 < end && bytes[i + 1] == c;
                    if rep {
                        skip = Some(i + 1);
                    }
                    starts.push(i + 1 + usize::from(rep));
                }
                _ => {}
            },
            _ => {}
        }
    }
}

pub(super) fn mark_command_starts(text: &str, marker: &str) -> String {
    let mut offsets: Vec<usize> = command_starts(text)
        .into_iter()
        .filter(|&o| o > 0)
        .collect();
    offsets.sort_unstable();
    let mut out = String::with_capacity(text.len() + offsets.len() * marker.len());
    let mut prev = 0;
    for offset in offsets {
        out.push_str(&text[prev..offset]);
        out.push_str(marker);
        prev = offset;
    }
    out.push_str(&text[prev..]);
    out
}

/// Turn quoted newlines into spaces (data, not command starts); substitutions in double quotes stay code.
pub(super) fn mask_quoted_newlines(text: &str) -> String {
    if !text.contains('\n') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    mask_newlines_span(text, 0, text.len(), SUBST_Q, &mut out);
    out
}

/// [`mask_quoted_newlines`] for the rules that read shell words: a quote in a comment opens nothing, so the newline
/// that ends the comment stays a command start.
pub(super) fn mask_quoted_newlines_past_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    mask_newlines_span(text, 0, text.len(), SUBST_Q | COMMENTS, &mut out);
    out
}

fn mask_newlines_span(text: &str, start: usize, end: usize, flags: u8, out: &mut String) {
    for s in scan(text, start, end, flags) {
        if s.kind == Kind::Subst {
            let body = s.i + if text[s.i..].starts_with("$(") { 2 } else { 1 };
            out.push_str(&text[s.i..body]);
            mask_newlines_span(text, body, s.j - 1, flags, out);
            out.push_str(&text[s.j - 1..s.j]);
        } else if s.quote.is_some() && s.kind == Kind::Char && text.as_bytes()[s.i] == b'\n' {
            out.push(' ');
        } else {
            out.push_str(&text[s.i..s.j]);
        }
    }
}

/// Blank quoted text, keeping quotes and `$(...)`/backticks inside double quotes; unclosed quotes blank to end.
pub(super) fn mask_quoted_prose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for s in scan(text, 0, text.len(), SUBST_Q | NAIVE_BT) {
        let piece = &text[s.i..s.j];
        if s.quote.is_none() || matches!(s.kind, Kind::Quote | Kind::Subst) {
            out.push_str(piece);
        } else {
            out.extend(std::iter::repeat_n(' ', piece.chars().count()));
        }
    }
    out
}

pub(super) fn strip_word_syntax(word: &str) -> String {
    scan(word, 0, word.len(), 0)
        .filter(|s| s.kind != Kind::Quote)
        .map(|s| {
            &word[if s.kind == Kind::Esc {
                next_char(word, s.i)
            } else {
                s.i
            }..s.j]
        })
        .collect()
}

/// `text` without the bodies of its literal here-documents that only `cat` or `tee` reads: a body under a quoted
/// delimiter (`<<'EOF'`, `<<"EOF"`, `<<\EOF`) is data like a quoted string, which those programs write and never run.
/// A body read by any other program, under an unquoted delimiter, or on a line with a pipe or a substitution stays. At
/// the first here-document that does not qualify the rest stays too: this scanner does not know where its body ends,
/// and a quote in it would mislead every line after.
pub(super) fn drop_literal_heredocs(text: &str) -> String {
    let mut out = text.to_owned();
    let mut from = 0;
    while let Some(op) = heredoc_op(&out, from) {
        let Some((body, end)) = literal_body(&out, from, op) else {
            break;
        };
        out.replace_range(body..end, "");
        from = body;
    }
    out
}

/// The offset of the next `<<` at or after `from` that is not part of `<<<`.
fn heredoc_op(text: &str, from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(k) = text[at..].find("<<") {
        let op = at + k;
        if text[op + 2..].starts_with('<') {
            at = op + 3 + text[op + 3..].find(|c| c != '<').unwrap_or(0);
            continue;
        }
        return Some(op);
    }
    None
}

/// Where the body of the here-document at `op` starts and where its closing line ends, when it is literal data for
/// `cat` or `tee` on a line of its own at the top level.
fn literal_body(text: &str, from: usize, op: usize) -> Option<(usize, usize)> {
    let line_start = text[..op].rfind('\n').map_or(0, |k| k + 1).max(from);
    let top = line_start == from
        || scan(text, from, text.len(), SUBST_UNQ | SUBST_Q | COMMENTS)
            .take_while(|s| s.i < line_start)
            .any(|s| s.i == line_start - 1 && s.kind == Kind::Char && s.quote.is_none());
    let line_end = line_start + text[line_start..].find('\n')?;
    let line = &text[line_start..line_end];
    let program = line.split_whitespace().next()?.rsplit('/').next()?;
    let plain = !["|", "`", "$(", "<(", ">("]
        .iter()
        .any(|s| line.contains(s))
        && line.matches("<<").count() == 1
        && line.matches('\'').count().is_multiple_of(2)
        && line.matches('"').count().is_multiple_of(2);
    if !top || !plain || !matches!(program, "cat" | "tee") {
        return None;
    }
    let after = text[op + 2..line_end].strip_prefix('-');
    let tabs = after.is_some();
    let token = after.unwrap_or(&text[op + 2..line_end]).trim_start();
    // The whole quoted word is the delimiter (`'END-OF-FILE'`); in double quotes a `\\`, `$` or backtick would change
    // it, so that one does not count.
    let (delimiter, rest) = match token.chars().next()? {
        q @ ('\'' | '"') => {
            let (inner, rest) = token[1..].split_once(q)?;
            if q == '"' && inner.contains(['\\', '$', '`']) {
                return None;
            }
            (inner, rest)
        }
        '\\' => {
            let word = &token[1..];
            let n = word
                .find(|c: char| c.is_whitespace() || "<>|;&()'\"\\$`".contains(c))
                .unwrap_or(word.len());
            (&word[..n], &word[n..])
        }
        _ => return None,
    };
    if delimiter.is_empty()
        || !rest
            .chars()
            .next()
            .is_none_or(|c| c.is_whitespace() || c == '>')
    {
        return None;
    }
    let body = line_end + 1;
    let mut at = body;
    while at <= text.len() {
        let end = text[at..].find('\n').map_or(text.len(), |k| at + k);
        let closing = &text[at..end];
        if (if tabs {
            closing.trim_start_matches('\t')
        } else {
            closing
        }) == delimiter
        {
            return Some((body, (end + 1).min(text.len())));
        }
        if end == text.len() {
            return None;
        }
        at = end + 1;
    }
    None
}

/// Whether the shell reads the character at `at` as quoted text, where `$(`, a backtick or a newline starts no command:
/// inside `'...'` or `$'...'`, or escaped with a backslash. A comment is skipped, as its quotes open nothing. With a
/// here-document in `text`, whose body this does not read, or after a substitution inside `"..."`, whose quotes nest,
/// it answers no, so the text is read as code.
pub(super) fn literal_at(text: &str, at: usize) -> bool {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Ansi,
        Double,
    }
    if heredoc_op(text, 0).is_some() {
        return false;
    }
    let bytes = text.as_bytes();
    let (mut quote, mut i) = (Quote::None, 0);
    while i < at {
        let c = bytes[i];
        let word_start = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b';' | b'&' | b'|' | b'(' | b')'
            );
        match quote {
            Quote::None if c == b'\\' => i += 1,
            Quote::None if c == b'#' && word_start => {
                i = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(text.len(), |k| i + k);
                continue;
            }
            Quote::None if c == b'\'' => {
                quote = if i > 0 && bytes[i - 1] == b'$' {
                    Quote::Ansi
                } else {
                    Quote::Single
                }
            }
            Quote::None if c == b'"' => quote = Quote::Double,
            Quote::Single if c == b'\'' => quote = Quote::None,
            Quote::Ansi if c == b'\\' => i += 1,
            Quote::Ansi if c == b'\'' => quote = Quote::None,
            Quote::Double if c == b'\\' => i += 1,
            Quote::Double if c == b'"' => quote = Quote::None,
            Quote::Double if c == b'`' || bytes[i..].starts_with(b"$(") => return false,
            _ => {}
        }
        i += 1;
    }
    // A backslash just before `at` escapes it.
    i > at || matches!(quote, Quote::Single | Quote::Ansi)
}
