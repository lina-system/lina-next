//! Vault secrets interface (`Secret`, `Secrets`, `Vault`, and test `StandIn`).

use std::time::Duration;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::goals::RunId;
use crate::store::{StoreError, Transaction};

mod op;

pub use op::Op;

const CONN_PUT: &str = "INSERT INTO permissions.connections (vault, title, read_at, error)
    SELECT DISTINCT $1::text, title, now(), $3::text FROM unnest($2::text[]) AS title
    ON CONFLICT (vault, title) DO UPDATE SET read_at = excluded.read_at, error = excluded.error
    WHERE permissions.connections.read_at <= excluded.read_at";
const SECRET_USE_ADD: &str = "INSERT INTO permissions.secret_uses
        (agent, action, title, item, field, vault, shared_with, run_id, conversation_id, call_id)
    SELECT coalesce(
        (SELECT g.agent FROM goals.runs r JOIN goals.tasks t USING (task_id) JOIN goals.goals g USING (goal_id)
         WHERE r.run_id = $7),
        (SELECT c.agent_id FROM talk.tool_calls c WHERE c.conversation_id = $8 AND c.call_id = $9)),
        $1, $2, $3, $4, $5, $6, $7, $8, $9";

/// Records one vault read of `titles`; item-specific failures mark only that item.
pub async fn connection_read(
    transaction: &Transaction<'_>,
    vault: &str,
    titles: &[&str],
    outcome: Result<(), &SecretsError>,
) -> Result<(), StoreError> {
    let (named, error) = match outcome {
        Ok(()) => (None, None),
        Err(error) => (error.names_item(), Some(error.to_string())),
    };
    let titles: Vec<&str> = named.map_or_else(|| titles.to_vec(), |t| vec![t]);
    transaction
        .execute(CONN_PUT, &[&vault, &titles, &error])
        .await?;
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub enum SecretAction<'a> {
    Use(&'a str),
    Add(&'a str),
    Change(&'a str),
    Archive,
    Delete,
    Share(&'a [String]),
}

#[derive(Clone, Copy, Debug)]
pub enum SecretBy<'a> {
    Run(RunId),
    Call { conversation: Uuid, call: &'a str },
}

#[derive(Clone, Copy, Debug)]
pub struct SecretUse<'a> {
    pub action: SecretAction<'a>,
    pub title: &'a str,
    pub item: &'a str,
    pub vault: &'a str,
    pub by: SecretBy<'a>,
}

/// Records one secret use/write without storing values; unknown run or call errors so no value leaks unrecorded.
pub async fn secret_use(
    transaction: &Transaction<'_>,
    row: SecretUse<'_>,
) -> Result<(), StoreError> {
    let (action, field, shared_with) = match row.action {
        SecretAction::Use(f) => ("use", Some(f), None),
        SecretAction::Add(f) => ("add", Some(f), None),
        SecretAction::Change(f) => ("change", Some(f), None),
        SecretAction::Archive => ("archive", None, None),
        SecretAction::Delete => ("delete", None, None),
        SecretAction::Share(addrs) => ("share", None, Some(addrs)),
    };
    let (run, conversation, call) = match row.by {
        SecretBy::Run(run) => (Some(run.0), None, None),
        SecretBy::Call { conversation, call } => (None, Some(conversation), Some(call)),
    };
    transaction
        .execute(
            SECRET_USE_ADD,
            &[
                &action,
                &row.title,
                &row.item,
                &field,
                &row.vault,
                &shared_with,
                &run,
                &conversation,
                &call,
            ],
        )
        .await?;
    Ok(())
}

/// Vault value with no `Debug`/`Display`/`Clone`/`PartialEq`/`Serialize` so it cannot leak into logs or JSON.
pub struct Secret(String);

impl Secret {
    pub(crate) fn open(&self) -> &str {
        &self.0
    }
}
impl From<String> for Secret {
    fn from(value: String) -> Self {
        Secret(value)
    }
}

pub struct Account {
    pub vault: String,
    pub token: Secret,
}
pub struct Used {
    pub item: String,
    pub value: Secret,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub item: String,
    pub field: String,
    pub env: String,
    #[serde(default)]
    pub file: bool,
}

/// Why a run whose task asks for an item as a file does not start: a run is given values only in variables,
/// and a path variable must never be handed the value itself.
pub fn in_a_file(item: &str, env: &str) -> String {
    format!(
        "secrets: \"{item}\" is asked for as a file in {env}, and a run is given values only in variables; it did not start"
    )
}

pub struct Field {
    pub label: String,
    pub value: Secret,
    pub concealed: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum SecretsError {
    #[error(
        "Secrets are off on this install. The operator starts the core with --secrets and LINA_SECRETS_TOKEN."
    )]
    Off,
    #[error("No item is titled \"{0}\" in this install's vault.")]
    Missing(String),
    #[error("\"{title}\" has no field \"{label}\"")]
    NoField { title: String, label: String },
    #[error("An item is already titled \"{0}\" in this install's vault.")]
    Taken(String),
    #[error("The value of \"{0}\" is too short to be used")]
    TooShort(String),
    #[error("{count} items are titled \"{title}\"")]
    Doubled { count: usize, title: String },
    #[error("The secrets backend did not answer: {0}. Nothing was read.")]
    Away(String),
    /// Backend output is omitted because it may echo a value in an unmasked spelling.
    #[error("The write to \"{title}\" failed: {why}.")]
    NotWritten { title: String, why: String },
    #[error(
        "The secrets backend did not answer. \"{0}\" may or may not have been changed. List the vault to see."
    )]
    Unanswered(String),
}

impl SecretsError {
    pub(crate) fn names_item(&self) -> Option<&str> {
        match self {
            Self::Missing(t)
            | Self::TooShort(t)
            | Self::NoField { title: t, .. }
            | Self::Doubled { title: t, .. } => Some(t),
            Self::Off
            | Self::Taken(_)
            | Self::Away(_)
            | Self::NotWritten { .. }
            | Self::Unanswered(_) => None,
        }
    }
}

pub trait Secrets: Sync {
    fn list(
        &self,
        title: Option<&str>,
    ) -> impl Future<Output = Result<Vec<String>, SecretsError>> + Send;
    fn r#use(
        &self,
        pairs: &[(&str, &str)],
    ) -> impl Future<Output = Result<Vec<Used>, SecretsError>> + Send;
    fn add(
        &self,
        title: &str,
        fields: Vec<Field>,
    ) -> impl Future<Output = Result<String, SecretsError>> + Send;
    fn change(
        &self,
        title: &str,
        field: Field,
    ) -> impl Future<Output = Result<String, SecretsError>> + Send;
    fn archive(&self, title: &str) -> impl Future<Output = Result<String, SecretsError>> + Send;
    fn delete(&self, title: &str) -> impl Future<Output = Result<String, SecretsError>> + Send;
    fn share(
        &self,
        title: &str,
        addresses: &[String],
        expires: Duration,
        once: bool,
    ) -> impl Future<Output = Result<(String, String), SecretsError>> + Send;
}

pub enum Vault {
    Op(Op),
    #[cfg(any(test, feature = "test-tools"))]
    StandIn {
        name: String,
        items: StandIn,
    },
}

impl Vault {
    pub fn name(&self) -> &str {
        match self {
            Vault::Op(op) => op.vault(),
            #[cfg(any(test, feature = "test-tools"))]
            Vault::StandIn { name, .. } => name,
        }
    }
}

/// Minimum value length eligible for masking; shorter strings cannot be distinguished from normal text.
pub const SHORTEST: usize = 8;

macro_rules! dispatch {
    ($self:expr, $method:ident ($($arg:expr),* $(,)?)) => {
        match $self {
            Vault::Op(op) => op.$method($($arg),*).await,
            #[cfg(any(test, feature = "test-tools"))]
            Vault::StandIn { items, .. } => items.$method($($arg),*).await,
        }
    };
}

impl Secrets for Vault {
    async fn list(&self, title: Option<&str>) -> Result<Vec<String>, SecretsError> {
        dispatch!(self, list(title))
    }
    async fn r#use(&self, pairs: &[(&str, &str)]) -> Result<Vec<Used>, SecretsError> {
        let used = dispatch!(self, r#use(pairs))?;
        match pairs
            .iter()
            .zip(&used)
            .find(|(_, u)| u.value.0.chars().count() < SHORTEST)
        {
            Some(((title, _), _)) => Err(SecretsError::TooShort((*title).to_owned())),
            None => Ok(used),
        }
    }
    async fn add(&self, title: &str, fields: Vec<Field>) -> Result<String, SecretsError> {
        dispatch!(self, add(title, fields))
    }
    async fn change(&self, title: &str, field: Field) -> Result<String, SecretsError> {
        dispatch!(self, change(title, field))
    }
    async fn archive(&self, title: &str) -> Result<String, SecretsError> {
        dispatch!(self, archive(title))
    }
    async fn delete(&self, title: &str) -> Result<String, SecretsError> {
        dispatch!(self, delete(title))
    }
    async fn share(
        &self,
        title: &str,
        addresses: &[String],
        expires: Duration,
        once: bool,
    ) -> Result<(String, String), SecretsError> {
        dispatch!(self, share(title, addresses, expires, once))
    }
}

#[cfg(any(test, feature = "test-tools"))]
pub use stand_in::StandIn;

#[cfg(any(test, feature = "test-tools"))]
mod stand_in {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use std::{fs, io};

    use super::{Field, Secret, Secrets, SecretsError, Used};

    struct Item {
        id: String,
        fields: Vec<Field>,
        archived: bool,
    }

    #[derive(Default)]
    pub struct StandIn {
        items: Mutex<BTreeMap<String, Item>>,
        adds: AtomicUsize,
        away: Mutex<Option<String>>,
        open: tokio::sync::Mutex<()>,
    }

    impl StandIn {
        pub fn away(&self, line: Option<&str>) {
            *self.away.lock().unwrap() = line.map(str::to_owned);
        }
        pub async fn hold(&self) -> tokio::sync::MutexGuard<'_, ()> {
            self.open.lock().await
        }

        fn answers(&self) -> Result<(), SecretsError> {
            match &*self.away.lock().unwrap() {
                Some(line) => Err(SecretsError::Away(line.clone())),
                None => Ok(()),
            }
        }

        pub fn read(path: &Path) -> io::Result<StandIn> {
            let titles: BTreeMap<String, BTreeMap<String, String>> =
                serde_json::from_slice(&fs::read(path)?)?;
            let stand_in = StandIn::default();
            for (title, fields) in titles {
                let fields = fields
                    .into_iter()
                    .map(|(label, value)| Field {
                        label,
                        value: Secret(value),
                        concealed: true,
                    })
                    .collect();
                stand_in
                    .put(&title, fields)
                    .expect("a JSON object has each title once");
            }
            Ok(stand_in)
        }

        fn put(&self, title: &str, fields: Vec<Field>) -> Result<String, SecretsError> {
            let mut items = self.items.lock().unwrap();
            if items.contains_key(title) {
                return Err(SecretsError::Taken(title.to_owned()));
            }
            let n = self.adds.fetch_add(1, Ordering::Relaxed) + 1;
            let id = format!("stand-in-{n}");
            items.insert(
                title.to_owned(),
                Item {
                    id: id.clone(),
                    fields,
                    archived: false,
                },
            );
            Ok(id)
        }

        fn with<T>(
            &self,
            title: &str,
            then: impl FnOnce(&mut Item) -> Result<T, SecretsError>,
        ) -> Result<T, SecretsError> {
            let mut items = self.items.lock().unwrap();
            match items.get_mut(title) {
                Some(item) if !item.archived => then(item),
                _ => Err(SecretsError::Missing(title.to_owned())),
            }
        }
    }

    impl Secrets for StandIn {
        async fn list(&self, title: Option<&str>) -> Result<Vec<String>, SecretsError> {
            self.answers()?;
            match title {
                Some(t) => self.with(t, |i| {
                    Ok(i.fields.iter().map(|f| f.label.clone()).collect())
                }),
                None => Ok(self
                    .items
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(_, i)| !i.archived)
                    .map(|(t, _)| t.clone())
                    .collect()),
            }
        }

        async fn r#use(&self, pairs: &[(&str, &str)]) -> Result<Vec<Used>, SecretsError> {
            drop(self.open.lock().await);
            self.answers()?;
            pairs
                .iter()
                .map(|&(title, label)| {
                    self.with(title, |item| {
                        let field =
                            item.fields
                                .iter()
                                .find(|f| f.label == label)
                                .ok_or_else(|| SecretsError::NoField {
                                    title: title.to_owned(),
                                    label: label.to_owned(),
                                })?;
                        Ok(Used {
                            item: item.id.clone(),
                            value: Secret(field.value.0.clone()),
                        })
                    })
                })
                .collect()
        }

        async fn add(&self, title: &str, fields: Vec<Field>) -> Result<String, SecretsError> {
            self.put(title, fields)
        }

        async fn change(&self, title: &str, field: Field) -> Result<String, SecretsError> {
            self.with(title, |item| {
                item.fields.retain(|kept| kept.label != field.label);
                item.fields.push(field);
                Ok(item.id.clone())
            })
        }

        async fn archive(&self, title: &str) -> Result<String, SecretsError> {
            self.with(title, |item| {
                item.archived = true;
                Ok(item.id.clone())
            })
        }

        async fn delete(&self, title: &str) -> Result<String, SecretsError> {
            let id = self.with(title, |item| Ok(item.id.clone()))?;
            self.items.lock().unwrap().remove(title);
            Ok(id)
        }

        async fn share(
            &self,
            title: &str,
            _addresses: &[String],
            _expires: Duration,
            _once: bool,
        ) -> Result<(String, String), SecretsError> {
            self.with(title, |item| {
                Ok((item.id.clone(), format!("https://share.invalid/{title}")))
            })
        }
    }
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use std::time::Duration;

    use super::{Field, Secret, Secrets, SecretsError, StandIn, Used, Vault};

    fn field(label: &str, value: &str) -> Field {
        Field { label: label.to_owned(), value: Secret(value.to_owned()), concealed: true }
    }
    fn values(used: Vec<Used>) -> Vec<(String, String)> {
        used.into_iter().map(|u| (u.item, u.value.0)).collect()
    }

    #[tokio::test]
    async fn stand_in_and_vault_lifecycle() {
        let vault = StandIn::default();
        let fields = vec![
            Field { label: "username".into(), value: Secret("person@example.com".into()), concealed: false },
            field("password", "first-password-value"),
        ];
        let id = vault.add("mail", fields).await.unwrap();
        assert!(!id.is_empty());
        assert!(matches!(vault.add("mail", Vec::new()).await, Err(SecretsError::Taken(t)) if t == "mail"));
        assert_eq!(vault.list(None).await.unwrap(), ["mail"]);
        assert_eq!(vault.list(Some("mail")).await.unwrap(), ["username", "password"]);

        assert_eq!(vault.change("mail", field("password", "second-password-value")).await.unwrap(), id);
        let used = vault.r#use(&[("mail", "password"), ("mail", "username")]).await.unwrap();
        assert_eq!(values(used), [("stand-in-1".into(), "second-password-value".into()), ("stand-in-1".into(), "person@example.com".into())]);
        assert!(matches!(vault.r#use(&[("mail", "token")]).await, Err(SecretsError::NoField { title, label }) if title == "mail" && label == "token"));

        let (item, link) = vault.share("mail", &["friend@example.com".to_owned()], Duration::from_secs(3600), false).await.unwrap();
        assert!(item == id && link.contains("mail"));
        assert_eq!(vault.archive("mail").await.unwrap(), id);
        assert!(vault.list(None).await.unwrap().is_empty());
        assert!(matches!(vault.r#use(&[("mail", "password")]).await, Err(SecretsError::Missing(t)) if t == "mail"));
        assert!(matches!(vault.add("mail", Vec::new()).await, Err(SecretsError::Taken(_))));
        assert!(matches!(vault.delete("mail").await, Err(SecretsError::Missing(_))));

        let key_id = vault.add("key", vec![field("credential", "a-key-of-some-length")]).await.unwrap();
        assert_eq!(vault.delete("key").await.unwrap(), key_id);
        assert!(vault.list(None).await.unwrap().is_empty() && vault.add("key", Vec::new()).await.is_ok());

        let items = StandIn::default();
        items.add("key", vec![field("credential", "a-key-of-some-length")]).await.unwrap();
        items.add("pin", vec![field("code", "1234567")]).await.unwrap();
        let wrapped = Vault::StandIn { name: "tests".to_owned(), items };
        assert_eq!(wrapped.name(), "tests");
        assert_eq!(values(wrapped.r#use(&[("key", "credential")]).await.unwrap()), [("stand-in-1".into(), "a-key-of-some-length".into())]);
        assert_eq!(wrapped.r#use(&[("key", "credential"), ("pin", "code")]).await.err().unwrap().to_string(), "The value of \"pin\" is too short to be used");
    }
}
