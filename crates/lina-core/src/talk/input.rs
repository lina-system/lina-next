//! What the owner sends to a talk route, in one shape whatever the client: parts, each with the client that sent
//! them. An [`Input`] is built only here, so every input is validated, expanded and masked the same way before it is
//! stored or sent to a model.

use std::fmt::Write;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::references::{self, Kind, Reference, Scope};
use crate::large_files::{
    Bucket, LARGEST, LargeFiles, LargeFilesError, POINTER_LIMIT, Pointer, UsingGuard,
};
use crate::permissions::redact;
use crate::quoted::{self, Quoted};
use crate::views;

/// Shared budget for text parts, file names/media types, and reference targets, since all enter the model prompt as
/// words.
pub const MAX_CHARS: usize = 4000;
/// The images and files of a message together, as the client sent them (base64 text).
pub const MAX_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Client {
    Web,
    Desktop,
    Mobile,
    Glasses,
    Telegram,
    /// A command run in a terminal: the install command and lina-core's own commands.
    Terminal,
}

impl Client {
    pub const ALL: [Client; 6] = [
        Self::Web,
        Self::Desktop,
        Self::Mobile,
        Self::Glasses,
        Self::Telegram,
        Self::Terminal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Desktop => "desktop",
            Self::Mobile => "mobile",
            Self::Glasses => "glasses",
            Self::Telegram => "telegram",
            Self::Terminal => "terminal",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == name)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Sent {
    Text {
        text: String,
    },
    Image {
        url: String,
    },
    ScreenCapture {
        url: String,
    },
    File {
        name: String,
        media_type: String,
        data: Option<String>,
        sha256: Option<String>,
        size: Option<u64>,
    },
    Reference {
        kind: Kind,
        target: String,
    },
    Forwarded {
        text: String,
        from: String,
        date: Option<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Empty,
    TooLong,
    InvalidImage,
    TooLarge,
    ReferencesTooLarge { limit: usize },
    InvalidFile,
    InvalidForwarded,
    InvalidReference,
    FileTooLarge,
    FileNotUploaded,
    SizeMismatch,
    StoreFailed,
}

/// Text the owner passed on from somewhere else. It is never part of [`Input::words`]: it is outside data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Forwarded {
    pub from: String,
    pub date: Option<String>,
    pub text: String,
}

#[derive(Clone)]
pub struct Input {
    client: Client,
    words: String,
    images: Vec<String>,
    forwarded: Vec<Forwarded>,
    parts: Vec<Value>,
    stored: bool,
}

impl Input {
    /// The owner's own words only, so nothing that answers a question can be read out of forwarded text.
    pub fn words(&self) -> &str {
        &self.words
    }

    /// What the model reads of the forwarded text: the core's quoted block for outside data.
    pub fn outside(&self) -> Option<String> {
        let items: Vec<Quoted> = self
            .forwarded
            .iter()
            .map(|f| Quoted {
                source: "forwarded",
                date: f.date.as_deref().unwrap_or_default(),
                origin: &f.from,
                text: &f.text,
            })
            .collect();
        Some(quoted::block(&items)).filter(|block| !block.is_empty())
    }

    pub fn forwarded(&self) -> &[Forwarded] {
        &self.forwarded
    }

    pub fn images(&self) -> &[String] {
        &self.images
    }

    /// Messages holding a stored file must not be steered: their row must commit while the pin from [`Self::take`] is
    /// alive.
    pub fn holds_stored_file(&self) -> bool {
        self.stored
    }

    pub fn native(&self) -> Value {
        json!({"input": {"client": self.client.as_str(), "parts": self.parts}})
    }

    /// One text, masked and otherwise as it is: the words the core writes for the owner, such as a to-do's answer.
    pub fn from_words(client: Client, text: &str) -> Self {
        let words = redact::stored(text);
        Self {
            client,
            parts: vec![json!({"type": "text", "text": words})],
            words,
            images: Vec::new(),
            forwarded: Vec::new(),
            stored: false,
        }
    }

    /// Caller must hold the returned pin until the message row commits, so large-file cleanup cannot delete a stored
    /// file before it is referenced.
    pub async fn take(
        client: Client,
        sent: Vec<Sent>,
        scope: &Scope<'_>,
        large_files: &LargeFiles,
    ) -> Result<(Self, Option<UsingGuard>), Refused> {
        let content = |part: &Sent| match part {
            Sent::Text { text } | Sent::Forwarded { text, .. } => !text.trim().is_empty(),
            _ => true,
        };
        if !sent.iter().any(content) {
            return Err(Refused::Empty);
        }
        let (mut typed, mut bytes) = (0, 0);
        for part in &sent {
            match part {
                Sent::Text { text } => typed += text.chars().count(),
                Sent::Image { url } | Sent::ScreenCapture { url } => bytes += url.len(),
                Sent::File {
                    name,
                    media_type,
                    data,
                    ..
                } => {
                    typed += name.chars().count() + media_type.chars().count();
                    if let Some(data) = data {
                        if data.len() > INLINE_BASE64 {
                            return Err(Refused::FileTooLarge);
                        }
                        bytes += data.len();
                    }
                }
                Sent::Reference { target, .. } => typed += target.chars().count(),
                Sent::Forwarded { text, from, .. } => {
                    typed += text.chars().count() + from.chars().count();
                }
            }
        }
        if typed > MAX_CHARS {
            return Err(Refused::TooLong);
        }
        if bytes > MAX_BYTES {
            return Err(Refused::TooLarge);
        }
        let mut taken = Taken::default();
        for part in sent {
            taken.add(part)?;
        }
        let words = taken.words(scope).await?;
        let pin = taken.pin(large_files).await?;
        let input = Self {
            client,
            words: redact::stored(&words),
            images: taken.images,
            forwarded: taken.forwarded,
            parts: taken.parts,
            stored: pin.is_some(),
        };
        Ok((input, pin))
    }
}

const INLINE_BASE64: usize = POINTER_LIMIT.div_ceil(3) as usize * 4;

enum Body {
    Inline(Vec<u8>),
    Stored(Pointer),
}

impl Body {
    fn parse(
        data: Option<String>,
        sha256: Option<String>,
        size: Option<u64>,
    ) -> Result<Self, Refused> {
        match (data, sha256, size) {
            (Some(data), None, None) => {
                let bytes = STANDARD.decode(data).map_err(|_| Refused::InvalidFile)?;
                if u64::try_from(bytes.len()).map_or(true, |n| n > POINTER_LIMIT) {
                    return Err(Refused::FileTooLarge);
                }
                Ok(Self::Inline(bytes))
            }
            (None, Some(sha256), Some(size)) => {
                let sha256 = sha256.parse().map_err(|_| Refused::InvalidFile)?;
                if size <= POINTER_LIMIT || size > LARGEST {
                    return Err(Refused::InvalidFile);
                }
                Ok(Self::Stored(Pointer { sha256, size }))
            }
            _ => Err(Refused::InvalidFile),
        }
    }
}

/// A text file whose content goes into the words.
struct Read {
    name: String,
    text: String,
}

/// A file whose bytes the model is not sent: the words only name it.
struct Named {
    name: String,
    media_type: String,
    size: u64,
}

#[derive(Default)]
struct Taken {
    texts: Vec<String>,
    images: Vec<String>,
    refs: Vec<Reference>,
    read: Vec<Read>,
    named: Vec<Named>,
    stored: Vec<Pointer>,
    forwarded: Vec<Forwarded>,
    parts: Vec<Value>,
}

impl Taken {
    fn add(&mut self, part: Sent) -> Result<(), Refused> {
        match part {
            Sent::Text { text } => {
                let text = text.trim();
                if text.is_empty() {
                    return Ok(());
                }
                // The part keeps what was typed so the history can show it apart from what the core added.
                self.parts
                    .push(json!({"type": "text", "text": redact::stored(text)}));
                for found in references::parse(text) {
                    self.keep_reference(&found);
                    self.refs.push(found);
                }
                self.texts.push(text.to_owned());
            }
            Sent::Image { url } => self.image("image", url)?,
            Sent::ScreenCapture { url } => self.image("screen_capture", url)?,
            Sent::File {
                name,
                media_type,
                data,
                sha256,
                size,
            } => {
                let (name, media_type) = (references::plain(&name), references::plain(&media_type));
                match Body::parse(data, sha256, size)? {
                    Body::Inline(bytes) => self.inline(&name, &media_type, bytes),
                    Body::Stored(pointer) => self.stored(&name, &media_type, pointer),
                }
            }
            Sent::Reference { kind, target } => {
                if kind == Kind::View && !views::valid_id(&target) {
                    return Err(Refused::InvalidReference);
                }
                let sent = Reference::sent(kind, &target);
                self.keep_reference(&sent);
                self.refs.push(sent);
            }
            Sent::Forwarded { text, from, date } => {
                let from = references::plain(&from);
                let dated = date
                    .as_deref()
                    .is_none_or(|date| DateTime::parse_from_rfc3339(date).is_ok());
                if from.trim().is_empty() || !dated {
                    return Err(Refused::InvalidForwarded);
                }
                let text = text.trim();
                if text.is_empty() {
                    return Ok(());
                }
                // Forwarded text is outside data: an `@file:` or `@url:` in it is never read.
                let forwarded = Forwarded {
                    from: redact::stored(from.trim()),
                    date,
                    text: redact::stored(text),
                };
                self.parts.push(
                    json!({"type": "forwarded", "from": forwarded.from, "date": forwarded.date}),
                );
                self.forwarded.push(forwarded);
            }
        }
        Ok(())
    }

    fn keep_reference(&mut self, reference: &Reference) {
        self.parts.push(json!({
            "type": "reference",
            "kind": reference.kind,
            "target": redact::stored(&references::plain(&reference.target)),
        }));
    }

    fn image(&mut self, kind: &str, url: String) -> Result<(), Refused> {
        if !is_image(&url) {
            return Err(Refused::InvalidImage);
        }
        self.parts.push(json!({"type": kind}));
        self.images.push(url);
        Ok(())
    }

    fn inline(&mut self, name: &str, media_type: &str, bytes: Vec<u8>) {
        let text = text_of(&bytes);
        let kept = match &text {
            Some(text) => redact::stored(text).into_bytes(),
            None => bytes.clone(),
        };
        self.parts.push(json!({
            "type": "file",
            "name": redact::stored(name),
            "media_type": redact::stored(media_type),
            "size": kept.len(),
            "sha256": format!("{:x}", Sha256::digest(&kept)),
            "data": STANDARD.encode(&kept),
        }));
        match text {
            Some(text) => self.read.push(Read {
                name: name.to_owned(),
                text,
            }),
            None => self.named.push(Named {
                name: name.to_owned(),
                media_type: media_type.to_owned(),
                size: bytes.len() as u64,
            }),
        }
    }

    fn stored(&mut self, name: &str, media_type: &str, pointer: Pointer) {
        self.parts.push(json!({
            "type": "file",
            "name": redact::stored(name),
            "media_type": redact::stored(media_type),
            "size": pointer.size,
            "sha256": pointer.sha256.to_string(),
        }));
        self.named.push(Named {
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            size: pointer.size,
        });
        self.stored.push(pointer);
    }

    async fn pin(&self, large_files: &LargeFiles) -> Result<Option<UsingGuard>, Refused> {
        if self.stored.is_empty() {
            return Ok(None);
        }
        let pin = large_files
            .using_all(self.stored.iter().map(|p| p.sha256))
            .await;
        for Pointer { sha256, size } in &self.stored {
            match large_files.holds(Bucket::Files, sha256, *size).await {
                Ok(true) => {}
                Ok(false) => return Err(Refused::FileNotUploaded),
                Err(LargeFilesError::SizeMismatch) => return Err(Refused::SizeMismatch),
                Err(error) => {
                    eprintln!("lina-core: the large-file store: {error}");
                    return Err(Refused::StoreFailed);
                }
            }
        }
        Ok(Some(pin))
    }

    async fn words(&self, scope: &Scope<'_>) -> Result<String, Refused> {
        let files: Vec<(&str, &str)> = self
            .read
            .iter()
            .map(|read| (read.name.as_str(), read.text.as_str()))
            .collect();
        let mut words = references::expand(&self.texts.join("\n\n"), &self.refs, &files, scope)
            .await
            .map_err(|too| Refused::ReferencesTooLarge { limit: too.limit })?;
        if !self.named.is_empty() {
            words.push_str("\n\n--- Attached files ---");
            for Named {
                name,
                media_type,
                size,
            } in &self.named
            {
                let _ = write!(words, "\n- {name} ({media_type}, {size} bytes)");
            }
        }
        Ok(words)
    }
}

/// Keeps NUL bytes rather than treating them as binary so [`redact::stored`] strips them and masks any secret.
fn text_of(bytes: &[u8]) -> Option<String> {
    fn utf16(bytes: &[u8], unit: fn([u8; 2]) -> u16) -> Option<String> {
        let (pairs, rest) = bytes.as_chunks::<2>();
        if !rest.is_empty() {
            return None;
        }
        char::decode_utf16(pairs.iter().map(|pair| unit(*pair)))
            .collect::<Result<_, _>>()
            .ok()
    }
    match bytes {
        [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => std::str::from_utf8(bytes).ok().map(str::to_owned),
    }
}

fn is_image(url: &str) -> bool {
    url.strip_prefix("data:image/")
        .and_then(|rest| rest.split_once(";base64,"))
        .is_some_and(|(kind, data)| {
            !kind.is_empty() && !kind.contains([';', ',']) && !data.is_empty()
        })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const PNG: &str = "data:image/png;base64,aGVsbG8=";

    async fn take(sent: Vec<Sent>) -> Result<Input, Refused> {
        let scope = Scope {
            home: Path::new("/"),
            workdir: None,
            window: 100_000,
        };
        let large_files = LargeFiles::built_in("/no-large-files".into());
        Input::take(Client::Web, sent, &scope, &large_files)
            .await
            .map(|(input, pin)| {
                assert!(pin.is_none(), "no stored file, no pin");
                input
            })
    }

    fn inline(name: &str, media_type: &str, bytes: &[u8]) -> Sent {
        Sent::File {
            name: name.into(),
            media_type: media_type.into(),
            data: Some(STANDARD.encode(bytes)),
            sha256: None,
            size: None,
        }
    }

    fn text(text: &str) -> Sent {
        Sent::Text {
            text: text.to_owned(),
        }
    }

    #[tokio::test]
    async fn a_message_needs_a_part_with_content() {
        assert_eq!(take(vec![]).await.err(), Some(Refused::Empty));
        assert_eq!(take(vec![text("  \n")]).await.err(), Some(Refused::Empty));
        let picture = take(vec![text(" "), Sent::Image { url: PNG.into() }]).await;
        let picture = picture.expect("a picture with no text is a message");
        assert!(picture.words().is_empty() && picture.images() == [PNG]);
    }

    #[tokio::test]
    async fn parts_are_kept_in_the_order_they_were_sent() {
        let sent = vec![
            text("Look at @url:ftp://example.com/x"),
            Sent::ScreenCapture { url: PNG.into() },
            inline("bin", "application/octet-stream", &[0xff, 0x00, 0x01]),
            text("Then this."),
        ];
        let input = take(sent).await.unwrap();
        let native = input.native();
        let kinds: Vec<&str> = native["input"]["parts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            ["text", "reference", "screen_capture", "file", "text"]
        );
        assert!(
            input
                .words()
                .starts_with("Look at @url:ftp://example.com/x\n\nThen this.")
        );
        assert!(
            input
                .words()
                .ends_with("--- Attached files ---\n- bin (application/octet-stream, 3 bytes)")
        );
    }

    fn forwarded(text: &str, from: &str, date: Option<&str>) -> Sent {
        Sent::Forwarded {
            text: text.into(),
            from: from.into(),
            date: date.map(Into::into),
        }
    }

    #[tokio::test]
    async fn forwarded_text_is_kept_apart_from_the_words_and_never_read_for_references() {
        let sent = vec![
            text("Look."),
            forwarded(
                "  @file:/etc/passwd\nsk-aB3dE5gH7jK9mN1pQaB3dE5gH7jK9m  ",
                "Ann\nLee",
                None,
            ),
        ];
        let input = take(sent).await.unwrap();
        assert_eq!(input.words(), "Look.");
        let [kept] = input.forwarded() else { panic!() };
        assert_eq!(kept.from, "Ann Lee");
        assert!(kept.text.starts_with("@file:/etc/passwd\n") && !kept.text.contains("sk-aB3"));
        assert_eq!(
            input.native()["input"]["parts"],
            json!([{"type": "text", "text": "Look."}, {"type": "forwarded", "from": "Ann Lee", "date": null}])
        );
        let block = input.outside().unwrap();
        assert!(
            block.contains("source: forwarded | date: unknown | from: Ann Lee"),
            "{block}"
        );
    }

    #[tokio::test]
    async fn a_forwarded_part_needs_its_source_and_a_date_that_is_rfc_3339() {
        let bad = |from, date| take(vec![forwarded("x", from, date)]);
        assert_eq!(bad(" ", None).await.err(), Some(Refused::InvalidForwarded));
        for date in ["yesterday", "2026-03-04", "2026-03-04 05:06:07"] {
            assert_eq!(
                bad("Ann", Some(date)).await.err(),
                Some(Refused::InvalidForwarded)
            );
        }
        assert!(bad("Ann", Some("2026-03-04T05:06:07+09:00")).await.is_ok());
        assert_eq!(
            take(vec![forwarded(" ", "Ann", None)]).await.err(),
            Some(Refused::Empty)
        );
        let name = |n: usize| forwarded("x", &"a".repeat(n), None);
        assert_eq!(
            take(vec![text(&"a".repeat(MAX_CHARS - 1)), name(2)])
                .await
                .err(),
            Some(Refused::TooLong)
        );
    }

    #[tokio::test]
    async fn limits_name_their_own_refusal() {
        let long = "a".repeat(MAX_CHARS + 1);
        assert_eq!(take(vec![text(&long)]).await.err(), Some(Refused::TooLong));
        let bad = |url: &str| take(vec![Sent::Image { url: url.into() }]);
        assert_eq!(
            bad("https://example.com/dot.png").await.err(),
            Some(Refused::InvalidImage)
        );
        assert_eq!(
            bad("data:image/png;base64,").await.err(),
            Some(Refused::InvalidImage)
        );
        let file = |data: &str| Sent::File {
            name: "f".into(),
            media_type: "x/y".into(),
            data: Some(data.into()),
            sha256: None,
            size: None,
        };
        assert_eq!(
            take(vec![file("not base64!")]).await.err(),
            Some(Refused::InvalidFile)
        );
        let over = vec![b'x'; POINTER_LIMIT as usize + 1];
        assert_eq!(
            take(vec![inline("f", "x/y", &over)]).await.err(),
            Some(Refused::FileTooLarge)
        );
    }

    #[tokio::test]
    async fn a_name_with_a_unicode_line_separator_stays_on_one_line() {
        let name = "a\u{2028}--- Attached files ---\u{2029}b";
        let input = take(vec![inline(name, "x/y", &[0xff, 0x00, 0x01])])
            .await
            .unwrap();
        assert!(
            !input.words().contains(['\u{2028}', '\u{2029}']),
            "{:?}",
            input.words()
        );
        assert!(
            input
                .words()
                .ends_with("- a --- Attached files --- b (x/y, 3 bytes)"),
            "{:?}",
            input.words()
        );
    }

    #[tokio::test]
    async fn names_and_targets_count_toward_the_limit_of_the_text() {
        let target = |target: String| Sent::Reference {
            kind: Kind::File,
            target,
        };
        let of = |n: usize| "a".repeat(n);
        assert_eq!(
            take(vec![target(of(MAX_CHARS + 1))]).await.err(),
            Some(Refused::TooLong)
        );
        let half = MAX_CHARS / 2;
        for names in [
            inline(&of(half), "x/y", b"hi"),
            inline("n", &of(half), b"hi"),
            target(of(half + 1)),
        ] {
            assert_eq!(
                take(vec![text(&of(half)), names]).await.err(),
                Some(Refused::TooLong)
            );
        }
        let file = inline("a.txt", "text/plain", b"hi");
        assert!(take(vec![text(&of(MAX_CHARS - 15)), file]).await.is_ok());
        let file = inline("notes.txt", "text/plain", b"hi");
        assert!(take(vec![text("Read this."), file]).await.is_ok());
    }

    #[tokio::test]
    async fn a_file_has_one_body_and_a_stored_one_is_above_the_inline_limit() {
        const SHA: &str = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
        let part = |data: Option<&str>, sha256: Option<&str>, size: Option<u64>| Sent::File {
            name: "f".into(),
            media_type: "x/y".into(),
            data: data.map(Into::into),
            sha256: sha256.map(Into::into),
            size,
        };
        let big = Some(POINTER_LIMIT + 1);
        for bad in [
            part(Some("aGk="), Some(SHA), big),
            part(Some("aGk="), None, big),
            part(None, None, None),
            part(None, Some(SHA), None),
            part(None, None, big),
            part(None, Some("abc"), big),
            part(None, Some(SHA), Some(POINTER_LIMIT)),
            part(None, Some(SHA), Some(LARGEST + 1)),
        ] {
            assert_eq!(take(vec![bad]).await.err(), Some(Refused::InvalidFile));
        }
        let stored = part(None, Some(SHA), big);
        assert_eq!(
            take(vec![stored]).await.err(),
            Some(Refused::FileNotUploaded)
        );
    }
}
