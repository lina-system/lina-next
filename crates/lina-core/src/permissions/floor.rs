//! The approval floor (ARCHITECTURE.md principle 7): the acts that ask the person right before they run, every time.
//! Only an answer on the act's own card lets one through; a yes to an agent's question about it does not (lina#610).

use crate::permissions::ask::Question;
use crate::permissions::policy::command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ground {
    /// Direct billed spending: payments, purchases, subscriptions, and pay-per-use calls past an approved budget.
    Money,
    /// Delivery to other people or public channels: mail, messages, public posts, orders, and secrets sent out.
    Delivery,
    /// What a backup cannot undo: a forced push, a deleted remote branch or repository, a delete the core keeps no
    /// copy of, and a database change the core neither backs up nor copies.
    Irreversible,
}

/// The card codes on the floor, by ground. Money has none yet: no tool or command spends money today (#543).
#[rustfmt::skip]
pub const FLOOR: &[(Ground, &[&str])] = &[
    (Ground::Money, &[]),
    (Ground::Delivery, &["mail_send", "secret_upload", "secret_share", "data_send", "package_publish", "remote_copy"]),
    (Ground::Irreversible, &[
        "git_force_push", "git_remote_delete", "repo_delete", "cloud_delete", "secret_delete", "sql_drop", "sql_truncate", "sql_delete",
        "format_filesystem", "block_device", "unkept",
    ]),
];

pub fn ground(code: &str) -> Option<Ground> {
    FLOOR
        .iter()
        .find(|(_, codes)| codes.contains(&code))
        .map(|(g, _)| *g)
}

/// Whether the card a call opens is on the floor: its own code is, or, for a command, any rule the command meets.
pub fn on_floor(question: &Question, command_text: Option<&str>) -> bool {
    let codes = command_text.map(command::asked_codes).unwrap_or_default();
    question
        .asked()
        .code
        .into_iter()
        .chain(codes)
        .any(|c| ground(c).is_some())
}

#[cfg(test)]
#[rustfmt::skip]
mod tests {
    use super::*;

    #[test]
    fn the_floor_holds_delivery_and_what_no_backup_undoes_and_nothing_a_copy_or_reflog_undoes() {
        for (code, g) in [
            ("mail_send", Ground::Delivery), ("secret_upload", Ground::Delivery), ("secret_share", Ground::Delivery),
            ("data_send", Ground::Delivery), ("package_publish", Ground::Delivery), ("remote_copy", Ground::Delivery),
            ("cloud_delete", Ground::Irreversible),
            ("git_force_push", Ground::Irreversible), ("git_remote_delete", Ground::Irreversible), ("repo_delete", Ground::Irreversible),
            ("secret_delete", Ground::Irreversible), ("sql_drop", Ground::Irreversible), ("format_filesystem", Ground::Irreversible),
            ("unkept", Ground::Irreversible),
        ] { assert_eq!(ground(code), Some(g), "{code}"); }
        for code in ["git_branch_force", "recursive_delete", "git_reset_hard", "world_writable", "system_service", "pipe_to_shell"] {
            assert_eq!(ground(code), None, "{code}");
        }
        let known = |c: &str| command::why(c).is_some() || ["secret_share", "secret_delete", "unkept"].contains(&c);
        for (_, codes) in FLOOR { for c in *codes { assert!(known(c), "{c} names no card"); } }
    }

    #[test]
    fn a_command_is_on_the_floor_when_any_rule_it_meets_is() {
        let card = |text: &str| {
            let command::Verdict::Asks(hit) = command::verdict(text, &[]) else { panic!("{text} asks nothing") };
            crate::permissions::policy::command_card(text, hit)
        };
        for text in [
            "mail ops@example.com < note.txt", "git push --force origin main", "git push origin --delete topic",
            "git push origin :topic", "gh repo delete owner/app --yes", "chmod 777 x && sendmail ops@example.com < n",
            "psql -c 'DROP TABLE accounts'",
        ] { assert!(on_floor(&card(text), Some(text)), "{text}"); }
        for text in ["chmod 777 build", "git branch -D topic", "rm -rf build", "systemctl restart web"] {
            assert!(!on_floor(&card(text), Some(text)), "{text}");
        }
    }
}
