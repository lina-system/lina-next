//! Whether one `curl` or `wget` call sends content of this machine (lina#574): its arguments read as the shell splits
//! them, so text inside a quoted value is never read as an option.

use std::iter::Peekable;
use std::str::Chars;

use super::options;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Program {
    Curl,
    Wget,
}

/// One shell word up to the end of its command.
#[derive(Clone, Default)]
pub(super) struct Word {
    raw: String,
    /// With its quotes and escapes taken out.
    pub(super) plain: String,
    /// A `$` that starts an expansion or a backtick, outside single quotes: the shell puts something in it.
    expands: bool,
}

/// Whether the call whose arguments start `args` (after the program's name) sends a file or what the shell puts in
/// its data. Data written in the command, `--data-raw` and `--form-string` literals, options of no request body, and a
/// call that only prints help or its version do not count.
pub(super) fn sends(program: Program, args: &str) -> bool {
    let words = words(args);
    let table = options::of(match program {
        Program::Curl => "curl",
        Program::Wget => "wget",
    });
    let (mut at, mut found) = (0, false);
    // The word before may be an option whose value this one is (`--oauth2-bearer --help`).
    let mut may_be_value = false;
    while let Some(word) = words.get(at) {
        at += 1;
        // Quotes do not stop an option: curl gets `'-T'` as `-T`.
        let raw = word.plain.as_str();
        if table.reports_only(raw) && !may_be_value {
            return false;
        }
        // After `--` every word is an operand.
        if raw == "--" && !may_be_value {
            break;
        }
        may_be_value = false;
        if !raw.starts_with('-') || raw.len() < 2 || raw == "--" {
            continue;
        }
        let part = |text: &str| Word {
            raw: text.to_owned(),
            plain: text.to_owned(),
            expands: word.expands,
        };
        let mut next = || {
            let value = words.get(at).cloned().unwrap_or_default();
            at += 1;
            value
        };
        if let Some(long) = raw.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, part(value)),
                None => match table.takes_value(raw) {
                    Some(true) => (long, next()),
                    Some(false) => (long, Word::default()),
                    None => {
                        may_be_value = true;
                        (long, Word::default())
                    }
                },
            };
            found |= asks(program, name, &value);
        } else {
            // The rest of a cluster after a letter that takes a value is that value.
            let letters = &raw[1..];
            if let Some((i, c)) = letters
                .char_indices()
                .find(|(_, c)| table.short_values.contains(*c))
            {
                let rest = &letters[i + c.len_utf8()..];
                let value = if rest.is_empty() { next() } else { part(rest) };
                let name = match (program, c) {
                    (Program::Curl, 'T') => "upload-file",
                    (Program::Curl, 'K') => "config",
                    (Program::Curl, 'd') => "data",
                    (Program::Curl, 'F') => "form",
                    (Program::Curl, 'H') => "header",
                    _ => continue,
                };
                found |= asks(program, name, &value);
            }
        }
    }
    found
}

fn asks(program: Program, name: &str, value: &Word) -> bool {
    let plain = value.plain.as_str();
    // `name=content` is data, and only a value with no `=` names a file (`name@file`, `@file`): curl reads `=` first.
    let file_named = || !plain.contains('=') && plain.contains('@');
    // `--variable`: the name is letters, digits and `_`, and the character after it says which.
    let variable_file = || {
        plain
            .trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
            .starts_with('@')
    };
    match (program, name) {
        (Program::Curl, "upload-file" | "config") | (Program::Wget, "post-file" | "body-file") => {
            true
        }
        (Program::Curl, "data" | "data-binary" | "data-ascii" | "json") => {
            plain.starts_with('@') || value.expands
        }
        (Program::Curl, "data-raw" | "form-string")
        | (Program::Wget, "post-data" | "body-data") => value.expands,
        // `--url-query +text` sends the text as it is (curl(1)).
        (Program::Curl, "url-query") if plain.starts_with('+') => value.expands,
        (Program::Curl, "data-urlencode" | "url-query") => file_named() || value.expands,
        (Program::Curl, "form") => {
            let content = plain.split_once('=').map_or(plain, |(_, c)| c);
            plain.starts_with('@') || content.starts_with(['@', '<']) || value.expands
        }
        (Program::Curl, "header") => plain.starts_with('@'),
        (Program::Curl, "variable") => plain.starts_with('%') || variable_file(),
        _ => false,
    }
}

/// [`words`] as the shell passes them, lowercased but for an option (`-T`, `'-D'`), whose case is its meaning: a tool's
/// name, subcommand or host matches in any case.
pub(super) fn folded_words(text: &str) -> Vec<String> {
    words(text)
        .into_iter()
        .map(|w| {
            if w.plain.starts_with('-') {
                w.plain
            } else {
                w.plain.to_lowercase()
            }
        })
        .collect()
}

/// The shell words of `text` up to the end of its command (`;`, `|`, `&`, a newline or `)` outside quotes, or a
/// comment). A redirect (`>`, `2>&1`, `<<EOF`) and the file or word it names are no words of the program's.
pub(super) fn words(text: &str) -> Vec<Word> {
    let mut out = Vec::new();
    let mut word: Option<Word> = None;
    let mut quote: Option<char> = None;
    let mut redirected = false;
    let mut end_word = |word: &mut Option<Word>, redirected: &mut bool| {
        if let Some(w) = word.take()
            && !std::mem::take(redirected)
        {
            out.push(w);
        }
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quote.is_none() {
            if matches!(c, ';' | '|' | '&' | '\n' | ')') {
                break;
            }
            if c.is_whitespace() {
                end_word(&mut word, &mut redirected);
                continue;
            }
            if matches!(c, '<' | '>') {
                // `2>`: the digits before the operator name a file descriptor.
                if !word
                    .as_ref()
                    .is_some_and(|w| !w.raw.is_empty() && w.raw.chars().all(|d| d.is_ascii_digit()))
                {
                    end_word(&mut word, &mut redirected);
                }
                word = None;
                while chars.next_if(|n| matches!(n, '<' | '>' | '&')).is_some() {}
                chars.next_if_eq(&'|');
                redirected = true;
                continue;
            }
            // A `#` that starts a word starts a comment.
            if c == '#' && word.is_none() {
                break;
            }
        }
        let w = word.get_or_insert_with(Word::default);
        w.raw.push(c);
        match (quote, c) {
            (Some('\'' | '$'), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => w.plain.push(c),
            (None, '$') if chars.peek() == Some(&'\'') => {
                w.raw.extend(chars.next());
                quote = Some('$');
            }
            (Some('$'), '\\') => ansi_c_escape(&mut chars, w),
            (Some('$'), _) => w.plain.push(c),
            (None, '\'' | '"') => quote = Some(c),
            (_, '\\') => {
                if let Some(n) = chars.next() {
                    w.raw.push(n);
                    // In `"..."` a backslash escapes only these; before anything else it stays.
                    if quote == Some('"') && !matches!(n, '$' | '`' | '"' | '\\') {
                        w.plain.push(c);
                    }
                    w.plain.push(n);
                }
            }
            // A `$` before anything that starts no expansion (`5$`, `$ `, `$"`) is literal.
            (_, '$') => {
                w.expands |= chars
                    .peek()
                    .is_some_and(|&n| n.is_alphanumeric() || "_{([@*#?-$!".contains(n));
                w.plain.push(c);
            }
            (_, '`') => {
                w.expands = true;
                w.plain.push(c);
            }
            _ => w.plain.push(c),
        }
    }
    end_word(&mut word, &mut redirected);
    out
}

/// One escape of bash's `$'...'` quoting after its backslash, decoded as bash(1) QUOTING does.
fn ansi_c_escape(chars: &mut Peekable<Chars>, w: &mut Word) {
    let Some(c) = chars.next() else { return };
    w.raw.push(c);
    // `start` then up to `most` more digits of `radix`.
    let mut number = |start: u32, radix: u32, mut most: usize| {
        let mut n = start;
        while let Some(d) = chars
            .peek()
            .and_then(|d| d.to_digit(radix))
            .filter(|_| most > 0)
        {
            w.raw.extend(chars.next());
            n = n * radix + d;
            most -= 1;
        }
        char::from_u32(n)
    };
    let decoded = match c {
        'a' => Some('\x07'),
        'b' => Some('\x08'),
        'e' | 'E' => Some('\x1b'),
        'f' => Some('\x0c'),
        'n' => Some('\n'),
        'r' => Some('\r'),
        't' => Some('\t'),
        'v' => Some('\x0b'),
        '\\' | '\'' | '"' | '?' => Some(c),
        'x' => number(0, 16, 2),
        'u' => number(0, 16, 4),
        'U' => number(0, 16, 8),
        '0'..='7' => number(c.to_digit(8).unwrap_or_default(), 8, 2),
        'c' => chars.next().map(|k| {
            w.raw.push(k);
            char::from_u32(k as u32 & 0x1f).unwrap_or(k)
        }),
        _ => {
            w.plain.push('\\');
            Some(c)
        }
    };
    w.plain.extend(decoded);
}
