//! Command text normalization before pattern matching. Detection-only: the command that runs
//! is never rewritten.

use std::sync::LazyLock;

use regex::{Captures, Regex};

/// ECMA-48 escape sequences and 8-bit C1 controls.
static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r"(?s)\x1b(?:\[[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\][\s\S]*?(?:\x07|\x1b\\)|[PX^_][\s\S]*?(?:\x1b\\)|[\x20-\x2f]+[\x30-\x7e]|[\x30-\x7e])|\x9b[\x30-\x3f]*[\x20-\x2f]*[\x40-\x7e]|\x9d[\s\S]*?(?:\x07|\x9c)|[\x80-\x9f]",
    )
});
static CONTINUATION: LazyLock<Regex> = LazyLock::new(|| compile(r"\\\r?\n"));
static ESCAPE: LazyLock<Regex> = LazyLock::new(|| compile(r"\\([^\n])"));
static EMPTY_QUOTES: LazyLock<Regex> = LazyLock::new(|| compile(r#"''|"""#));
/// The characters whose escape changes how the shell splits or expands a word.
const SHELL_SYNTAX: &str = "$`\"'\\#;|&<>() \t";
static IFS: LazyLock<Regex> = LazyLock::new(|| compile(r"\$\{IFS\b[^}]*\}|\$IFS\b"));
/// git's options before its subcommand (git(1) OPTIONS), each with its value, up to the blank before
/// the subcommand. A value is one shell word on the same line.
static GIT_GLOBAL_OPTIONS: LazyLock<Regex> = LazyLock::new(|| {
    let value = r#"(?:"[^"\n]*"|'[^'\n]*'|[^\s"';|&<>()])+"#;
    compile(&format!(
        r"(?i)\b(git)(?:[ \t]+(?:-c[ \t]+{value}|--(?:git-dir|work-tree|namespace|config-env|attr-source|super-prefix)(?:=|[ \t]+){value}|--exec-path(?:={value})?|--list-cmds={value}|-p|--(?:paginate|no-pager|bare|no-replace-objects|no-lazy-fetch|no-optional-locks|no-advice|literal-pathspecs|glob-pathspecs|noglob-pathspecs|icase-pathspecs|html-path|man-path|info-path)))+([ \t])"
    ))
});
/// One regex per spelling of the user's home (`$HOME` and its real path), longest first. HOME is
/// read once: the core's own HOME does not change while it runs.
static HOME_FOLDS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    let home = std::env::var("HOME").unwrap_or_default();
    let real = std::fs::canonicalize(&home)
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());
    let mut paths: Vec<String> = Vec::new();
    for path in [Some(home), real].into_iter().flatten() {
        if !path.is_empty() && !paths.contains(&path) {
            paths.push(path);
        }
    }
    paths.sort_by_key(|p| std::cmp::Reverse(p.chars().count()));
    paths.iter().filter_map(|p| home_fold(p)).collect()
});

fn compile(pattern: &str) -> Regex {
    Regex::new(pattern)
        .unwrap_or_else(|e| panic!("danger normalisation pattern does not compile: {e}"))
}

/// `path` as a directory prefix with at least one more component after it, any separators. `None`
/// for a path of fewer than two components, so a HOME of `/` or `/root` cannot rewrite every path.
fn home_fold(path: &str) -> Option<Regex> {
    let components: Vec<String> = path
        .split(['/', '\\'])
        .filter(|c| !c.is_empty())
        .map(regex::escape)
        .collect();
    (components.len() >= 2).then(|| {
        compile(&format!(
            r#"[/\\]*{}(?P<tail>(?:[/\\][^/\\\s'"`;|&<>()]*)+)"#,
            components.join(r"[/\\]+")
        ))
    })
}

/// Undo the spellings that hide a command from the patterns. The order matters: continuations go
/// before the escape strip, whose `[^\n]` would leave the backslash wedged between two tokens.
pub(super) fn normalize(command: &str) -> String {
    let text = folded(command);
    // `r\m` and `r''m` run as `rm`; `${IFS}` runs as a blank.
    let text = ESCAPE.replace_all(&text, "${1}");
    let text = EMPTY_QUOTES.replace_all(&text, "");
    IFS.replace_all(&text, " ").into_owned()
}

/// As [`normalize`], for a rule that splits a command into the shell's words and asks whether the shell puts something
/// in one (lina#574). Quoted text (`'...'`, `$'...'`, `"..."`) is left as written, since a backslash in it is literal
/// or an escape the word reader decodes. Outside quotes, an escape of a quote, a `$`, a backtick, a blank, a `#` or a
/// separator is kept, and any other escape and empty quotes in a word go, so `c\url` and `c''url` read as `curl`.
/// Empty quotes that make a word alone stay: the shell passes them as an empty argument, which takes an option's
/// value. The other rules read [`normalize`], which an inner shell's escapes must not hide from.
pub(super) fn normalize_keeping_shell_escapes(command: &str) -> String {
    let text = folded(command);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some(e) if SHELL_SYNTAX.contains(e) => out.extend(['\\', e]),
                Some(e) => out.push(e),
                None => out.push(c),
            },
            '\'' | '"' if chars.peek() == Some(&c) => {
                chars.next();
                let ends_word =
                    |x: Option<char>| x.is_none_or(|x| x.is_whitespace() || ";|&<>()".contains(x));
                if ends_word(out.chars().last()) && ends_word(chars.peek().copied()) {
                    out.extend([c, c]);
                }
            }
            '\'' | '"' => {
                out.push(c);
                // In `"..."` and `$'...'` a backslash escapes the next character; in `'...'` it is literal.
                let escapes = c == '"' || out.ends_with("$'");
                while let Some(q) = chars.next() {
                    out.push(q);
                    if q == c {
                        break;
                    }
                    if q == '\\' && escapes {
                        out.extend(chars.next());
                    }
                }
            }
            _ => out.push(c),
        }
    }
    IFS.replace_all(&out, " ").into_owned()
}

/// `command` with terminal escapes, NULs and line continuations taken out, and home paths folded to `~`.
fn folded(command: &str) -> String {
    let mut text = if command
        .chars()
        .any(|c| c == '\x1b' || ('\u{80}'..='\u{9f}').contains(&c))
    {
        ANSI.replace_all(command, "").into_owned()
    } else {
        command.to_owned()
    };
    text.retain(|c| c != '\0');
    text = CONTINUATION.replace_all(&text, "").into_owned();
    // `/home/me/.bashrc` must meet the `~/.bashrc` rules.
    for fold in HOME_FOLDS.iter() {
        text = fold
            .replace_all(&text, |c: &Captures| {
                format!("~{}", c["tail"].replace('\\', "/"))
            })
            .into_owned();
    }
    text
}

/// `text` with git's global options dropped, so `git -C dir push --force` meets the `git push` rules.
/// Matched as an extra variant: the dropped values may hold text other rules need to see.
pub(super) fn drop_git_global_options(text: &str) -> String {
    GIT_GLOBAL_OPTIONS
        .replace_all(text, "${1}${2}")
        .into_owned()
}

/// Lowercase every word except those starting with `-`, so case-sensitive flags (`git branch -D`,
/// `curl -d` against `-D`) keep their case while commands and paths match case-insensitively.
pub(super) fn lower_preserving_flags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let blank = rest
            .find(|c: char| !c.is_whitespace())
            .unwrap_or(rest.len());
        out.push_str(&rest[..blank]);
        rest = &rest[blank..];
        let word_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..word_len];
        if word.starts_with('-') {
            out.push_str(word);
        } else {
            out.push_str(&word.to_lowercase());
        }
        rest = &rest[word_len..];
    }
    out
}
