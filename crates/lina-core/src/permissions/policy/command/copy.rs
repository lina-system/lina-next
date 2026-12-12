//! Where one `scp` or `rsync` call copies to (lina#574): its last operand, read past each option's value.

use super::options;
use super::send::folded_words;

/// A call of `scp` or `rsync`: its options, each without its value, and its operands.
#[derive(Default)]
struct Call {
    options: Vec<String>,
    operands: Vec<String>,
}

fn read(program: &str, args: &str) -> Call {
    let table = options::of(program);
    let words = folded_words(args);
    // A trial run, a listing or a batch written here copies nothing there.
    if table.only_reports(&words) {
        return Call::default();
    }
    let (mut call, mut options_end) = (Call::default(), false);
    let mut it = words.into_iter();
    while let Some(word) = it.next() {
        if options_end || !word.starts_with('-') || word == "-" {
            call.operands.push(word);
            continue;
        }
        if word == "--" {
            options_end = true;
            continue;
        }
        let takes_value = match word.strip_prefix("--") {
            Some(_) => table.takes_value(&word) == Some(true),
            // The rest of a cluster after a letter that takes a value is that value.
            None => word[1..]
                .char_indices()
                .find(|(_, c)| table.short_values.contains(*c))
                .is_some_and(|(i, c)| i + c.len_utf8() == word.len() - 1),
        };
        if takes_value {
            it.next();
        }
        call.options.push(word);
    }
    call
}

/// The host a call of `program` (`scp` or `rsync`) whose arguments start `args` copies to: its last operand, after a
/// source, is `[user@]host:path`, `host::module` or `rsync://host/...`.
pub(super) fn destination_host(program: &str, args: &str) -> Option<String> {
    match &read(program, args).operands[..] {
        [_, .., last] => host_of(last),
        _ => None,
    }
}

/// Whether the call removes files on the side it copies to: rsync's `--delete` and its kind, and `--del`.
/// `--max-delete=0` does not make it keep them: rsync before 3.0, and the openrsync macOS ships as rsync, read 0 as no
/// limit and delete.
pub(super) fn deletes_there(program: &str, args: &str) -> bool {
    read(program, args)
        .options
        .iter()
        .any(|o| o == "--del" || o.starts_with("--delete"))
}

fn host_of(operand: &str) -> Option<String> {
    let host = match operand.strip_prefix("rsync://") {
        Some(rest) => rest.split(['/', ':']).next()?,
        // A colon before any slash names a host.
        None => operand
            .split_once(':')
            .map(|(h, _)| h)
            .filter(|h| !h.contains('/'))?,
    };
    let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
    (!host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)))
    .then(|| host.to_owned())
}
