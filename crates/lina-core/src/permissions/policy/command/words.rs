//! Shell command-word spans and `sh -c` payload extraction for command detection.

use super::scan::{self, Kind};

const SHELLS: &[&str] = &["bash", "sh", "zsh", "ksh", "dash"];
const SHELL_CARRIERS: &[&str] = &["eval", "sh", "bash", "zsh", "ksh", "dash", "source", "."];
#[rustfmt::skip]
const WRAPPERS: &[&str] = &[
    "sudo", "env", "exec", "nohup", "setsid", "time", "command", "builtin",
    "nice", "timeout", "stdbuf", "ionice", "chrt", "taskset", "chroot",
];
const BASH_OPTIONS_WITH_ARG: &[&str] = &["-O", "+O", "-o", "+o", "--init-file", "--rcfile"];
const BASH_SHORT_OPTION_LETTERS: &str = "ilrsDcabefhkmnptuvxBCEHPTOo";

#[rustfmt::skip]
fn options_with_arg(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "chroot" => &["--groups", "--userspec"],
        "sudo" => &["-c", "--close-from", "-g", "--group", "-h", "--host", "-p", "--prompt", "-u", "--user"],
        "env" => &["-a", "--argv0", "-C", "--chdir", "-S", "--split-string", "-u", "--unset"],
        "exec" => &["-a"],
        "nice" => &["-n", "--adjustment"],
        "time" => &["-f", "--format", "-o", "--output"],
        "timeout" => &["-k", "--kill-after", "-s", "--signal"],
        "stdbuf" => &["-e", "--error", "-i", "--input", "-o", "--output"],
        "ionice" => &["-c", "--class", "-n", "--classdata"],
        _ => &[],
    }
}

fn non_executing_options(wrapper: &str) -> &'static [&'static str] {
    match wrapper {
        "command" => &["-v", "-V"],
        "chrt" | "taskset" => &["-p", "--pid"],
        "ionice" => &["-p", "--pid", "--pgid", "--uid"],
        _ => &[],
    }
}

fn command_name(word: &str) -> String {
    unquote(word)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_lowercase()
}

fn unquote(word: &str) -> String {
    let once = scan::strip_word_syntax(word);
    if once == word {
        once
    } else {
        scan::strip_word_syntax(&once)
    }
}

fn is_assignment(word: &str) -> bool {
    let len = word
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
        .count();
    len > 0
        && !word.as_bytes()[0].is_ascii_digit()
        && word.as_bytes().get(len) == Some(&b'=')
        && !word[len..].contains('\n')
}

pub(super) fn redirection_len(text: &str) -> Option<usize> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &text[digits..];
    let op = [">>", "<<", "<>", ">&", "<&", ">|"]
        .iter()
        .find(|o| rest.starts_with(**o));
    let len = op
        .map(|o| o.len())
        .or_else(|| rest.starts_with(['<', '>']).then_some(1))?;
    Some(digits + len)
}

/// Spans of executable words, past wrapper options, `NAME=value` assignments, and redirections.
pub(super) fn command_words(text: &str) -> Vec<(usize, usize)> {
    let mut words = Vec::new();
    for start in scan::command_starts(text) {
        let (mut walk, mut pos) = (WrapperWalk::default(), start);
        while pos < text.len() {
            let at = scan::skip_space(text, pos);
            if let Some(len) = redirection_len(&text[at..]) {
                pos = scan::read_word(text, at + len).1;
                continue;
            }
            let (ws, we) = scan::read_word(text, pos);
            if ws == we {
                break;
            }
            pos = we;
            match walk.step(&text[ws..we]) {
                Some(false) => {}
                None => break,
                Some(true) => {
                    words.push((ws, we));
                    if walk.wrapper.is_none() {
                        break;
                    }
                }
            }
        }
    }
    words
}

#[derive(Default)]
struct WrapperWalk {
    wrapper: Option<String>,
    positionals: usize,
    options_done: bool,
    skip_arg: bool,
}

impl WrapperWalk {
    fn step(&mut self, word: &str) -> Option<bool> {
        let plain = unquote(word);
        if std::mem::take(&mut self.skip_arg) {
            return Some(false);
        }
        if let Some(wrapper) = self.wrapper.as_deref().filter(|_| !self.options_done) {
            if plain == "--" {
                self.options_done = true;
                return Some(false);
            }
            if plain.starts_with('-') {
                let opt = plain.split('=').next().unwrap_or_default();
                // env -S splits its string into one command of its own; the rest is not a new executable.
                let stop = (wrapper == "env"
                    && (opt == "--split-string" || plain.starts_with("-S")))
                    || non_executing_options(wrapper).contains(&opt)
                    || (wrapper == "command"
                        && !opt.starts_with("--")
                        && opt[1..].contains(['v', 'V']));
                if stop {
                    return None;
                }
                self.skip_arg = !plain.contains('=') && options_with_arg(wrapper).contains(&opt);
                return Some(false);
            }
        }
        if self.positionals > 0 {
            self.positionals -= 1;
            return Some(false);
        }
        if is_assignment(word) {
            return Some(false);
        }
        let name = command_name(word);
        if !WRAPPERS.contains(&name.as_str()) {
            self.wrapper = None;
            return Some(true);
        }
        self.positionals = usize::from(matches!(
            name.as_str(),
            "chroot" | "chrt" | "taskset" | "timeout"
        ));
        self.wrapper = Some(name);
        self.options_done = false;
        Some(true)
    }
}

pub(super) fn has_shell_carrier(text: &str) -> bool {
    command_words(text)
        .into_iter()
        .any(|(s, e)| SHELL_CARRIERS.contains(&command_name(&text[s..e]).as_str()))
}

pub(super) fn shell_payloads(text: &str) -> Vec<String> {
    let mut payloads = Vec::new();
    for seg in top_level_segments(text) {
        for (s, e) in command_words(seg) {
            if SHELLS.contains(&command_name(&seg[s..e]).as_str())
                && let Some(tokens) = shlex_split(&seg[s..])
                && let Some(payload) = tokens.get(1..).and_then(bash_payload)
            {
                payloads.push(payload.to_owned());
            }
        }
    }
    payloads
}

fn top_level_segments(text: &str) -> Vec<&str> {
    let (mut segs, mut start) = (Vec::new(), 0);
    for s in scan::scan(text, 0, text.len(), scan::TOP_LEVEL_COMMENTS) {
        let sep = s.kind == Kind::Char
            && s.quote.is_none()
            && matches!(text.as_bytes()[s.i], b';' | b'&' | b'|' | b'\n');
        if s.kind == Kind::Comment || sep {
            if start < s.i {
                segs.push(&text[start..s.i]);
            }
            start = s.j;
        }
    }
    if start < text.len() {
        segs.push(&text[start..]);
    }
    segs
}

/// `-o`/`-O` consume the next argument even in option bundles (`-oc`); only documented option letters bundle.
fn bash_payload(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while let Some(tok) = args.get(i) {
        if tok == "--" || !tok.starts_with(['-', '+']) {
            break;
        }
        if BASH_OPTIONS_WITH_ARG.contains(&tok.as_str()) {
            i += 2;
            continue;
        }
        let letters = &tok[1..];
        let short = !tok.starts_with("--")
            && letters
                .chars()
                .all(|c| BASH_SHORT_OPTION_LETTERS.contains(c));
        if !short {
            i += 1;
            continue;
        }
        let arg = usize::from(letters.contains(['O', 'o']));
        if letters.contains('c') {
            return args.get(i + 1 + arg).map(String::as_str);
        }
        i += 1 + arg;
    }
    None
}

#[derive(Clone, Copy, PartialEq)]
enum Lex {
    Space,
    Word,
    Redirect,
    Quoted(char),
    Escaped(Option<char>),
}

/// Python `shlex.shlex(text, posix=True, punctuation_chars="<>")` with `whitespace_split`.
fn shlex_split(text: &str) -> Option<Vec<String>> {
    let (mut tokens, mut tok, mut quoted, mut st) = (Vec::new(), String::new(), false, Lex::Space);
    let mut chars = text.chars().peekable();
    while let Some(&c) = chars.peek() {
        match st {
            Lex::Quoted(q) => {
                quoted = true;
                st = if c == q {
                    Lex::Word
                } else if c == '\\' && q == '"' {
                    Lex::Escaped(Some('"'))
                } else {
                    tok.push(c);
                    st
                };
            }
            Lex::Escaped(back) => {
                // Inside double quotes only `\"`, `\\`, `\$` and `\`` are escapes (bash(1) QUOTING); elsewhere the
                // backslash stays.
                if back.is_some() && !matches!(c, '\\' | '$' | '`') && Some(c) != back {
                    tok.push('\\');
                }
                tok.push(c);
                st = back.map_or(Lex::Word, Lex::Quoted);
            }
            _ => {
                let redir = c == '<' || c == '>';
                let ws = matches!(c, ' ' | '\t' | '\r' | '\n');
                if ws || (st == Lex::Redirect && !redir) || (st == Lex::Word && redir) {
                    if !tok.is_empty() || std::mem::take(&mut quoted) {
                        tokens.push(std::mem::take(&mut tok));
                    }
                    st = Lex::Space;
                    if !ws {
                        continue;
                    }
                } else if matches!(c, '\'' | '"') {
                    st = Lex::Quoted(c);
                } else if c == '\\' {
                    st = Lex::Escaped(None);
                } else {
                    tok.push(c);
                    st = if redir { Lex::Redirect } else { Lex::Word };
                }
            }
        }
        chars.next();
    }
    if matches!(st, Lex::Quoted(_) | Lex::Escaped(_)) {
        return None;
    }
    if !tok.is_empty() || quoted {
        tokens.push(tok);
    }
    Some(tokens)
}
