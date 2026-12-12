//! Per-run vault secrets: handoff in variables, removal of the files older nodes left, log masking (including
//! JSON-escaped values), and chunked leak scanning.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use lina_core::permissions::redact::Exact;
use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;

use crate::folder::SECRETS;
use crate::protocol::Handed;

const CHUNK: usize = 1024 * 1024;
/// Minimum line length for individual lines of a multi-line secret to be masked on their own.
const LINE_MIN: usize = 8;

pub fn clear(folder: &Path) -> io::Result<()> {
    let tasks = match fs::read_dir(folder.join("tasks")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        t => t?,
    };
    for task in tasks {
        remove(&task?.path().join(SECRETS))?;
    }
    Ok(())
}

pub fn remove(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// Hands each value in its variable. No value is written to a file: [`crate::drive`] ends a run that asks for one
/// before its tool starts.
pub fn hand(secrets: &[Handed], command: &mut Command) {
    for handed in secrets {
        command.env(&handed.env, OsStr::from_bytes(&handed.value));
    }
}

pub fn brief_note(secrets: &[Handed]) -> String {
    if secrets.is_empty() {
        return String::new();
    }
    let mut note = String::from("\n\n");
    for Handed { env, item, .. } in secrets {
        note.push_str(&format!(
            "{env} holds the item \"{item}\". Use it. Never print it and never write it to a file.\n"
        ));
    }
    note
}

pub fn mask(secrets: &[Handed]) -> Exact {
    let mut values = Vec::new();
    for handed in secrets {
        let label = format!("[secret {}]", handed.env).into_bytes();
        let mut printed = vec![handed.value.as_slice()];
        let lines: Vec<&[u8]> = handed.value.split(|&b| b == b'\n').collect();
        if lines.len() > 1 {
            printed.extend(
                lines
                    .into_iter()
                    .filter(|l| String::from_utf8_lossy(l).chars().count() >= LINE_MIN),
            );
        }
        for text in printed {
            if let Some(esc) = std::str::from_utf8(text)
                .ok()
                .and_then(|s| serde_json::to_string(s).ok())
                .and_then(|q| {
                    let inner = &q.as_bytes()[1..q.len() - 1];
                    (inner != text).then(|| inner.to_vec())
                })
            {
                values.push((esc, label.clone()));
            }
            values.push((text.to_vec(), label.clone()));
        }
    }
    Exact::labelled(values)
}

pub fn masked(secrets: &[Handed], line: &str) -> String {
    let mut m = mask(secrets);
    let mut bytes = m.push(line.as_bytes());
    bytes.extend(m.end());
    String::from_utf8_lossy(&bytes).into_owned()
}

pub struct Search<'a> {
    secrets: &'a [Handed],
    keep: usize,
    tail: Vec<u8>,
}

impl<'a> Search<'a> {
    pub fn new(secrets: &'a [Handed]) -> Self {
        Self {
            secrets,
            keep: secrets
                .iter()
                .map(|h| h.value.len())
                .max()
                .unwrap_or(0)
                .saturating_sub(1),
            tail: Vec::new(),
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Option<&'a Handed> {
        self.tail.extend_from_slice(bytes);
        let found = self.secrets.iter().find(|h| {
            !h.value.is_empty() && self.tail.windows(h.value.len()).any(|w| w == h.value)
        });
        let read = self.tail.len().saturating_sub(self.keep);
        self.tail.drain(..read);
        found
    }
}

async fn scan_stream<'a>(
    mut reader: impl AsyncRead + Unpin,
    mut into: Option<&mut File>,
    secrets: &'a [Handed],
) -> io::Result<Option<&'a Handed>> {
    let (mut search, mut chunk) = (Search::new(secrets), vec![0; CHUNK]);
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            if let Some(file) = into.as_deref_mut() {
                file.flush().await?;
            }
            return Ok(None);
        }
        if let Some(found) = search.feed(&chunk[..read]) {
            return Ok(Some(found));
        }
        if let Some(file) = into.as_deref_mut() {
            file.write_all(&chunk[..read]).await?;
        }
    }
}

pub async fn search(
    reader: impl AsyncRead + Unpin,
    secrets: &[Handed],
) -> io::Result<Option<&Handed>> {
    scan_stream(reader, None, secrets).await
}

/// Copies `path` to `copy` (mode 0600) while scanning, so scanned and uploaded bytes are identical.
pub async fn snapshot<'a>(
    path: &Path,
    copy: &Path,
    secrets: &'a [Handed],
) -> io::Result<Option<&'a Handed>> {
    let from = File::open(path).await?;
    let mut into = tokio::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(copy)
        .await?;
    scan_stream(from, Some(&mut into), secrets).await
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;
    use crate::test_support::{TempDir, handed};

    #[test]
    fn a_value_split_at_any_byte_is_found_and_only_where_it_is() {
        let secrets = [handed("EMPTY", b""), handed("MAIL_PASSWORD", b"mail-pass-7f3k")];
        let stream = b"sent mail-pass-7f3k once";
        for split in 0..=stream.len() {
            let mut s = Search::new(&secrets);
            let found = s.feed(&stream[..split]).or_else(|| s.feed(&stream[split..]));
            assert_eq!(found.map(|h| h.env.as_str()), Some("MAIL_PASSWORD"), "split at {split}");
        }
        let mut s = Search::new(&secrets);
        assert!(stream.iter().any(|b| s.feed(&[*b]).is_some()));
        assert!(Search::new(&secrets).feed(b"sent mail-pass-7f3 once").is_none());
    }

    #[tokio::test]
    async fn a_copy_holds_the_bytes_that_were_searched_whatever_is_written_after() {
        let temp = TempDir::new("secrets-copy");
        let (file, copy) = (temp.path().join("notes.md"), temp.path().join("upload"));
        let secrets = [handed("MAIL_PASSWORD", b"mail-pass-7f3k")];
        fs::write(&file, "signed in\n").unwrap();
        assert!(snapshot(&file, &copy, &secrets).await.unwrap().is_none());
        fs::write(&file, "signed in with mail-pass-7f3k\n").unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"signed in\n");
        let found = snapshot(&file, &copy, &secrets).await.unwrap();
        assert_eq!(found.map(|h| h.env.as_str()), Some("MAIL_PASSWORD"));
    }
}
