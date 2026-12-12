//! Approval-floor and dangerous shell pattern tables.
//!
//! Shared fragments use `%NAME%` substitution and compile with `(?is)`. Because Rust's `regex`
//! has no look-around, patterns that need lookahead use consuming boundary forms (safe because
//! only `is_match` is queried) or explicit matcher logic.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::copy;
use super::options;
use super::scan;
use super::send::{self, Program};

#[rustfmt::skip]
const FRAGMENTS: &[(&str, &str)] = &[
    ("SSH_SENSITIVE_PATH", r"(?:~|\$home|\$\{home\})/\.ssh(?:/|$)"),
    ("LINA_HOME_SPELLINGS", r"(?:(?:~|\$home|\$\{home\})/\.lina/|(?:\$lina_home|\$\{lina_home\})/)"),
    ("LINA_ENV_PATH", r"%LINA_HOME_SPELLINGS%\.env\b"),
    ("LINA_CONFIG_PATH", r"%LINA_HOME_SPELLINGS%(?:config\.yaml|mcp\.json)\b"),
    ("PROJECT_ENV_PATH", r#"(?:(?:/|\.{1,2}/)?(?:[^\s/"\'`]+/)*\.env(?:\.[^/\s"\'`]+)*)"#),
    ("PROJECT_CONFIG_PATH", r#"(?:(?:/|\.{1,2}/)?(?:[^\s/"\'`]+/)*config\.yaml)"#),
    ("SHELL_RC_FILES", r"(?:~|\$home|\$\{home\})/\.(?:bashrc|zshrc|profile|bash_profile|zprofile)\b"),
    ("CREDENTIAL_FILES", r"(?:~|\$home|\$\{home\})/\.(?:netrc|pgpass|npmrc|pypirc)\b"),
    ("HOME_PREFIX", r"(?:~|\$home|\$\{home\})/"),
    // Fixed secret paths without the project-env branch, which adds a trailing boundary where used.
    ("SECRET_FILE_FIXED", r"(?:%SSH_SENSITIVE_PATH%|%LINA_ENV_PATH%|%CREDENTIAL_FILES%|%HOME_PREFIX%\.(?:aws/credentials|git-credentials|config/gh/hosts\.yml|docker/config\.json|kube/config)\b|/etc/(?:shadow|passwd)\b|\bid_(?:rsa|ed25519|ecdsa|dsa)\b)"),
    // `(?![\w-])` after the project env path becomes one consumed character or the end; every use sits at the end of a pattern that is only asked whether it matches.
    ("SECRET_FILE", r"(?:%SECRET_FILE_FIXED%|%PROJECT_ENV_PATH%(?:[^\w\-]|$))"),
    ("SECRET_VAR", r"\$\{?\w*(?:key|token|secret|passwd|password|credential)\w*\}?"),
    // Case-sensitive on purpose: curl -D dumps headers and -f fails, only -d/-F/-T upload.
    ("UPLOAD_FLAG", r"(?:(?-i:-[a-zA-Z]*[dFT])|--data(?:-binary|-raw|-urlencode|-ascii)?|--form(?:-string)?|--upload-file|--json|--post-(?:data|file)|--body-(?:data|file))"),
    ("SYSTEM_CONFIG_PATH", r"(?:/etc/|/private/(?:etc|var|tmp|home)/)"),
    ("SENSITIVE_WRITE_TARGET", r"(?:%SYSTEM_CONFIG_PATH%|/dev/sd|%SSH_SENSITIVE_PATH%|%LINA_ENV_PATH%|%LINA_CONFIG_PATH%|%SHELL_RC_FILES%|%CREDENTIAL_FILES%)"),
    ("USER_SENSITIVE_WRITE_TARGET", r"(?:%SSH_SENSITIVE_PATH%|%SHELL_RC_FILES%|%CREDENTIAL_FILES%)"),
    ("PROJECT_SENSITIVE_WRITE_TARGET", r"(?:%PROJECT_ENV_PATH%|%PROJECT_CONFIG_PATH%)"),
    // cp/mv/install: the sensitive path is a write target only as the last argument.
    ("COMMAND_TAIL", r"(?:\s*(?:&&|\|\||;).*)?$"),
    ("WRITE_TARGET_BOUNDARY", r#"(?:[\s;&|<>"']|$)"#),
    ("SHELLS", r"bash|sh|zsh|ksh|dash"),
    // A command word: start of text, a newline (command starts are marked with one), a backtick or `$(`, then optional sudo/env/exec-style wrappers. Quoted prose never sits here.
    ("CMDPOS", r"(?:^|[\n`]|\$\()\s*(?:sudo\s+(?:-[^\s]+\s+)*)?(?:env\s+(?:\w+=\S*\s+)*)?(?:(?:exec|nohup|setsid|time)\s+)*\s*"),
    // Package-manager global options, each optionally taking one non-dash operand.
    ("PKG_OPTS", r"(?:-[^\s]+(?:\s+[^-\s][^\s]*)?\s+)*"),
    ("RM_FLAG_PREFIX", r"%CMDPOS%rm\s+(-[^\s]*\s+)*"),
    // Paths that collapse to "/" ("/", "//", "/.", "/../..", a trailing glob) or `/ *`.
    ("RM_ROOT", r"/(?:(?:\.\.?)?/)*(?:\.\.?)?\**|/ \*"),
    ("RM_SYSTEM_DIRS", r"/home|/home/\*|/root|/root/\*|/etc|/etc/\*|/usr|/usr/\*|/var|/var/\*|/bin|/bin/\*|/sbin|/sbin/\*|/boot|/boot/\*|/lib|/lib/\*"),
    ("RM_HOME", r"(?:~|\$\{?HOME\}?)(?:/?|/\*)?"),
    ("RM_TAIL", r"(?:\s|$|[)`;|&])"),
];

#[derive(Clone, Copy)]
enum Kind {
    Plain,
    /// Quoted text blanked, so quoted prose cannot trip it.
    QuoteMasked,
    /// As `QuoteMasked`, except when a command word hands its quoted argument to a shell (`sh -c`, `eval`, `source`).
    ProseMasked,
    /// `DELETE FROM` with no `WHERE` later on the same line.
    DeleteWithoutWhere,
    /// An upload flag whose value carries a secret; the row's pattern is the value.
    UploadSecret,
    /// A `curl` or `wget` call that sends content of this machine ([`send::sends`]), on the text with each declared
    /// secret hidden, so a declared secret is not what the shell brings in. The pattern finds the program's name.
    Sends,
    /// A package tool whose subcommand publishes ([`publishes`]), on the text with its shell comments taken out,
    /// unless the call only reports (`Options::only_reports`). The pattern finds the program's name.
    Publish,
    /// An `scp` or `rsync` call whose destination is another machine ([`copy::destination_host`]), on the text with
    /// its shell comments taken out, unless the call only reports (`Options::only_reports`). The pattern finds the program's name.
    RemoteCopy,
    /// A cloud command line tool that deletes ([`deletes_on_cloud`]), on the text with its shell comments taken out,
    /// unless the call only reports (`Options::only_reports`). The pattern finds the program's name.
    CloudDelete,
}

use Kind::{
    CloudDelete, DeleteWithoutWhere, Plain, ProseMasked, Publish, QuoteMasked, RemoteCopy, Sends,
    UploadSecret,
};

#[rustfmt::skip]
const HARDLINE: &[(Kind, &str, &str)] = &[
    (Plain, r#"%RM_FLAG_PREFIX%(?:["\'](?:%RM_ROOT%)["\']|(?:%RM_ROOT%)%RM_TAIL%)"#, "recursive delete of root filesystem"),
    (Plain, r#"%RM_FLAG_PREFIX%(?:["\'](?:%RM_SYSTEM_DIRS%)["\']|(?:%RM_SYSTEM_DIRS%)%RM_TAIL%)"#, "recursive delete of system directory"),
    (Plain, r#"%RM_FLAG_PREFIX%(?:["\'](?:%RM_HOME%)["\']|(?:%RM_HOME%)%RM_TAIL%)"#, "recursive delete of home directory"),
    (Plain, r"%CMDPOS%mkfs(\.[a-z0-9]+)?\b", "format filesystem (mkfs)"),
    (Plain, r"%CMDPOS%dd\b[^\n]*\bof=/dev/(sd|nvme|hd|mmcblk|vd|xvd)[a-z0-9]*", "dd to raw block device"),
    // No command word to anchor on: `>` sits mid-command and the fork bomb is a definition.
    (ProseMasked, r">\s*/dev/(sd|nvme|hd|mmcblk|vd|xvd)[a-z0-9]*\b", "redirect to raw block device"),
    (ProseMasked, r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:", "fork bomb"),
    (Plain, r"%CMDPOS%kill\s+(-[^\s]+\s+)*-1\b", "kill all processes"),
    (Plain, r"%CMDPOS%(shutdown|reboot|halt|poweroff)\b", "system shutdown/reboot"),
    (Plain, r"%CMDPOS%init\s+[06]\b", "init 0/6 (shutdown/reboot)"),
    (Plain, r"%CMDPOS%systemctl\s+(poweroff|reboot|halt|kexec)\b", "systemctl poweroff/reboot"),
    (Plain, r"%CMDPOS%telinit\s+[06]\b", "telinit 0/6 (shutdown/reboot)"),
];

/// The POSIX rows of Python's DANGEROUS_PATTERNS, in its order (first hit wins).
#[rustfmt::skip]
const DANGEROUS: &[(Kind, &str, &str, &str)] = &[
    // Ahead of the `rm` rows: `aws s3 rm --recursive` deletes on a cloud, which no copy here holds (lina#574).
    (CloudDelete, r"%CMDPOS%(?:\S*/)?(aws|gcloud|gsutil|az|doctl)(?:[^\S\n]+|$)", "delete on a cloud service", "cloud_delete"),
    (Plain, r"\brm\s+(-[^\s]*\s+)*/", "delete in root path", "delete_in_root"),
    (Plain, r"\brm\s+-[^\s]*r", "recursive delete", "recursive_delete"),
    (Plain, r"\brm\s+--recursive\b", "recursive delete (long flag)", "recursive_delete"),
    // GNU rm permutes options (`rm build/ -rf`). The operand run is whitespace-separated tokens none of which is a bare `--` (after which `-rf` is a file name) or crosses a quote or separator.
    (Plain, r#"\brm\s+(?:(?:[^\s"';|&\-][^\s"';|&]*|-[^\s"';|&\-][^\s"';|&]*|--[^\s"';|&]+|-)(?:[^\S\n]+(?:[^\s"';|&\-][^\s"';|&]*|-[^\s"';|&\-][^\s"';|&]*|--[^\s"';|&]+|-))*)?[^\S\n]*\s(?:-[a-z]*r[a-z]*\b|--recursive\b)"#, "recursive delete (flags after operands)", "recursive_delete"),
    (Plain, r"\bchmod\s+(-[^\s]*\s+)*(777|666|o\+[rwx]*w|a\+[rwx]*w)\b", "world/other-writable permissions", "world_writable"),
    (Plain, r"\bchmod\s+--recursive\b.*(777|666|o\+[rwx]*w|a\+[rwx]*w)", "recursive world/other-writable (long flag)", "world_writable"),
    (Plain, r"\bchown\s+(-[^\s]*)?R\s+root", "recursive chown to root", "chown_root"),
    (Plain, r"\bchown\s+--recur[a-z]*\b.*root", "recursive chown to root (long flag)", "chown_root"),
    (Plain, r"%CMDPOS%mkfs\b", "format filesystem", "format_filesystem"),
    (Plain, r"%CMDPOS%dd\s+.*if=", "disk copy", "disk_copy"),
    (Plain, r">\s*/dev/sd", "write to block device", "block_device"),
    (Plain, r"\bDROP\s+(TABLE|DATABASE)\b", "SQL DROP", "sql_drop"),
    (DeleteWithoutWhere, r"\bDELETE\s+FROM\b", "SQL DELETE without WHERE", "sql_delete"),
    (Plain, r"\bTRUNCATE\s+(TABLE)?\s*\w", "SQL TRUNCATE", "sql_truncate"),
    (Plain, r">\s*%SYSTEM_CONFIG_PATH%", "overwrite system config", "system_config"),
    (Plain, r"\bsystemctl\s+(-[^\s]+\s+)*(stop|restart|disable|mask)\b", "stop/restart system service", "system_service"),
    (Plain, r"\bkill\s+-9\s+-1\b", "kill all processes", "kill_all"),
    (Plain, r"\bpkill\s+-9\b", "force kill processes", "force_kill"),
    (Plain, r"\bkillall\s+(-[^\s]*\s+)*-(9|KILL|SIGKILL)\b", "force kill processes (killall -KILL)", "force_kill"),
    (Plain, r"\bkillall\s+(-[^\s]*\s+)*-s\s+(KILL|SIGKILL|9)\b", "force kill processes (killall -s KILL)", "force_kill"),
    (Plain, r"\bkillall\s+(-[^\s]*\s+)*-r\b", "kill processes by regex (killall -r)", "kill_by_regex"),
    (Plain, r":\(\)\s*\{\s*:\s*\|\s*:\s*&\s*\}\s*;\s*:", "fork bomb", "fork_bomb"),
    (Plain, r"\b(curl|wget)\b.*\|\s*(?:[/\w]*/)?(?:%SHELLS%)(?:\s|$|-c)", "pipe remote content to shell", "pipe_to_shell"),
    (Plain, r"\b(?:%SHELLS%)\s+<\s*<?\s*\(\s*(curl|wget)\b", "execute remote script via process substitution", "process_substitution"),
    (Plain, r"(?:\beval\b|\bsource\b|\.)\s*(?:\$\(\s*|`\s*)(?:curl|wget)\b", "execute remote content via command substitution", "command_substitution"),
    // The metadata host literals have no other use, so they ask wherever they appear; the edges keep other link-local addresses and longer dotted names out.
    (Plain, r"(?:^|[^\d.])(?:169\.254\.169\.254|100\.100\.100\.200)(?:[^\d.]|$)|(?:^|[^\w.\-])metadata\.google\.internal(?:[^\w.\-]|$)|fd00:ec2::254", "cloud metadata endpoint access (instance credentials)", "cloud_metadata"),
    (Plain, r"\b(base64|base32|base16)\s+(?:-[dD]|--decode)\b.*\|\s*\b(?:%SHELLS%)\b", "pipe decoded content to shell (possible command obfuscation)", "obfuscated_shell"),
    (Plain, r"\bxxd\s+-r\b.*\|\s*\b(?:%SHELLS%)\b", "pipe xxd-decoded content to shell (possible command obfuscation)", "obfuscated_shell"),
    (Plain, r"\becho\b[^|]*\|\s*\btr\b[^|]*\|\s*\b(?:%SHELLS%)\b", "pipe tr-transformed output to shell (possible command obfuscation)", "obfuscated_shell"),
    (Plain, r"\bopenssl\b.*\b(?:base64|enc)\b[^|]*\s+-[dD]\b[^|]*\|\s*\b(?:%SHELLS%)\b", "pipe openssl-decoded content to shell (possible command obfuscation)", "obfuscated_shell"),
    (UploadSecret, r#"^(?:"[^"]*(?:%SECRET_VAR%|%SECRET_FILE%)|'[^']*%SECRET_FILE%|\$\([^)]*%SECRET_FILE%|\S*?(?:%SECRET_VAR%|%SECRET_FILE%))"#, "upload a secret or credential file via curl/wget (possible exfiltration)", "secret_upload"),
    (Plain, r"(?:%SECRET_FILE_FIXED%[^|;&\n]*|%PROJECT_ENV_PATH%(?:[^\w\-|;&\n][^|;&\n]*)?)\|[^;&|\n]*\b(?:curl|wget)\b[^;&|\n]*[^\S\n]%UPLOAD_FLAG%", "pipe a credential file into a curl/wget upload (possible exfiltration)", "secret_upload"),
    // Delivery to an address or another machine (lina#574), after the secret rows so a secret sent keeps its own card.
    // Content of this machine sent out (lina#574): `send::sends` reads the call's arguments as the shell splits them, on
    // the text with each declared secret hidden, so a sign-in with one passes.
    (Sends, r"%CMDPOS%(?:\S*/)?(curl|wget)(?:\s|$)", "send content of this machine to an address", "data_send"),
    // A dry run in the same command only reports what it would publish.
    (Publish, r"%CMDPOS%(?:\S*/)?(npm|pnpm|yarn|bun|cargo|poetry|flit|hatch|twine|gem|docker|podman)(?:[^\S\n]+|$)", "publish a package", "package_publish"),
    // The last operand is on another machine (`host:path`, `rsync://`): a copy there, not a copy from there.
    (RemoteCopy, r"%CMDPOS%(?:\S*/)?(scp|rsync)(?:[^\S\n]+|$)", "copy files to another machine", "remote_copy"),
    (Plain, r"%CMDPOS%(?:\S*/)?(?:sendmail|msmtp|swaks|mutt)\b|%CMDPOS%(?:\S*/)?mailx?(?:\s+(?:-[fu]\s+\S+|-[fu]\S+|-[^\sfu]\S*))*\s+[^\s<>|;&\-]", "send mail", "mail_send"),
    // The approval card must show what runs. A zero-width joiner between emoji is ordinary text.
    (Plain, r"[\x{200b}\x{200c}\x{200e}\x{200f}\x{202a}-\x{202e}\x{2060}-\x{2064}\x{2066}-\x{2069}\x{feff}\x{180e}\x{e0000}-\x{e007f}]|(?:^|[^\x{1F000}-\x{1FAFF}\x{2600}-\x{27BF}\x{fe0f}])\x{200d}|\x{200d}(?:[^\x{1F000}-\x{1FAFF}\x{2600}-\x{27BF}]|$)", "invisible or bidirectional Unicode control character (possible obfuscation)", "hidden_unicode"),
    (Plain, r#"\btee\b.*["\']?%SENSITIVE_WRITE_TARGET%"#, "overwrite system file via tee", "overwrite_system_file"),
    (Plain, r#">>?\s*["\']?%SENSITIVE_WRITE_TARGET%"#, "overwrite system file via redirection", "overwrite_system_file"),
    (Plain, r#"\btee\b.*["\']?%PROJECT_SENSITIVE_WRITE_TARGET%["\']?%WRITE_TARGET_BOUNDARY%"#, "overwrite project env/config via tee", "overwrite_project_config"),
    (Plain, r#">>?\s*["\']?%PROJECT_SENSITIVE_WRITE_TARGET%["\']?%WRITE_TARGET_BOUNDARY%"#, "overwrite project env/config via redirection", "overwrite_project_config"),
    (Plain, r"\bxargs\s+.*\brm\b", "xargs with rm", "xargs_rm"),
    (Plain, r"\bfind\b.*-exec(?:dir)?\s+(/\S*/)?rm\b", "find -exec/-execdir rm", "find_exec_rm"),
    // Unquoted brace/glob words the shell can expand into -delete/-exec at run time.
    (QuoteMasked, r"%CMDPOS%find\s(?:[^;|&\n]*[^\S\n])?-(?:\{[^}\s]*(?:delete|exec(?:dir)?)[^}\s]*\}|(?:del(?:ete?)?|exec(?:dir)?)[*?\[])", "find dynamic shell word may expand to destructive flag", "find_dynamic"),
    (Plain, r"\bfind\b.*-delete\b", "find -delete", "find_delete"),
    (QuoteMasked, r"\b(?:rg|sort|ag|man)\b[^;|&\n]*[^\S\n]--(?:pre|hostname-bin|compress-program|pager|html)(?:\{|[*?\[])", "dynamic shell word may expand to arbitrary program execution flag", "dynamic_exec"),
    (Plain, r"\bkill\b.*\$\(\s*(pgrep|pidof)\b", "kill process via pgrep/pidof expansion (self-termination)", "kill_expansion"),
    (Plain, r"\bkill\b.*`\s*(pgrep|pidof)\b", "kill process via backtick pgrep/pidof expansion (self-termination)", "kill_expansion"),
    (Plain, r"\b(cp|mv|install)\b.*\s%SYSTEM_CONFIG_PATH%", "copy/move file into system config path", "copy_system_config"),
    (Plain, r#"\b(cp|mv|install)\b.*\s["\']?%PROJECT_SENSITIVE_WRITE_TARGET%["\']?%COMMAND_TAIL%"#, "overwrite project env/config file", "overwrite_project_config"),
    (Plain, r#"\b(cp|mv|install)\b.*\s["\']?%SENSITIVE_WRITE_TARGET%[^\s"\']*["\']?%COMMAND_TAIL%"#, "copy/move file into sensitive credential/SSH/shell-rc path", "sensitive_path"),
    (Plain, r#"\bsed\s+-[^\s]*i.*(?:%USER_SENSITIVE_WRITE_TARGET%)[^\s"\']*"#, "in-place edit of sensitive credential/SSH/shell-rc path", "edit_sensitive"),
    (Plain, r#"\bsed\s+--in-place\b.*(?:%USER_SENSITIVE_WRITE_TARGET%)[^\s"\']*"#, "in-place edit of sensitive credential/SSH/shell-rc path (long flag)", "edit_sensitive"),
    (Plain, r#"\b(?:perl|ruby)\b.*(?:^|\s)-[^\s]*i\b.*(?:%USER_SENSITIVE_WRITE_TARGET%)[^\s"\']*"#, "in-place edit of sensitive credential/SSH/shell-rc path (perl/ruby)", "edit_sensitive"),
    (Plain, r"\bsed\s+-[^\s]*i.*\s%SYSTEM_CONFIG_PATH%", "in-place edit of system config", "edit_system_config"),
    (Plain, r"\bsed\s+--in-place\b.*\s%SYSTEM_CONFIG_PATH%", "in-place edit of system config (long flag)", "edit_system_config"),
    (Plain, r"\b(?:%SHELLS%)\s+<<", "shell execution via heredoc", "shell_heredoc"),
    // `--h`, `--ha`, `--har` are unambiguous prefixes of --hard to git.
    (Plain, r"\bgit\s+reset\s+--h(?:a(?:r(?:d)?)?)?\b", "git reset --hard (destroys uncommitted changes)", "git_reset_hard"),
    (Plain, r"\bgit\s+push\b.*--forc[a-z]*\b", "git force push (rewrites remote history)", "git_force_push"),
    (Plain, r"\bgit\s+push\b.*-f\b", "git force push short flag (rewrites remote history)", "git_force_push"),
    // `--delete`, `-d` or a `:ref` refspec deletes the branch or tag on the remote.
    (Plain, r"\bgit\s+push\b[^;|&\n]*?\s(?:(?-i:-d)\b|--delete\b|\+?:[^\s:;|&]+)", "git push deleting a remote branch or tag", "git_remote_delete"),
    (Plain, r"%CMDPOS%gh\s+repo\s+delete\b", "delete a repository", "repo_delete"),
    (Plain, r"\bgit\s+clean\s+-[^\s]*f", "git clean with force (deletes untracked files)", "git_clean"),
    // Only capital -D force-deletes; flag tokens keep their case through lowering.
    (Plain, r"\bgit\s+branch\s+(?-i:-D)\b", "git branch force delete", "git_branch_force"),
    (Plain, r"\bgit\s+branch\b[^;|&\n]*?(?:-d\b|--delete\b)[^;|&\n]*?(?:-f\b|--force\b)", "git branch force delete (long flags)", "git_branch_force"),
    (Plain, r"\bgit\s+branch\b[^;|&\n]*?(?:-f\b|--force\b)[^;|&\n]*?(?:-d\b|--delete\b)", "git branch force delete (long flags, force-first)", "git_branch_force"),
    (Plain, r"\bchmod\s+\+x\b.*[;&|]+\s*\./", "chmod +x followed by immediate execution", "chmod_execute"),
    (Plain, r"\bsudo\b[^;|&\n]*?\s+(?:-s\b|--st[a-z]*\b|-a\b|--a[a-z]*\b)", "sudo with privilege flag (stdin/askpass/shell/list)", "sudo_privilege"),
    (Plain, r"\bsudo\b[^;|&\n]*?\s+-[a-z]*[sa][a-z]*\b", "sudo with combined-flag privilege escalation", "sudo_privilege"),
    (Plain, r"%CMDPOS%npm\s+%PKG_OPTS%(?:uninstall|unlink|remove|rm|r|un)\b", "package manager uninstall", "package_uninstall"),
    (Plain, r"%CMDPOS%pnpm\s+%PKG_OPTS%(?:uninstall|remove|rm|un)\b", "package manager uninstall", "package_uninstall"),
    (Plain, r"%CMDPOS%yarn\s+%PKG_OPTS%(?:global\s+)?(?:uninstall|remove)\b", "package manager uninstall", "package_uninstall"),
    (Plain, r"%CMDPOS%pip(?:3)?\s+%PKG_OPTS%uninstall\b", "package manager uninstall", "package_uninstall"),
    (Plain, r"%CMDPOS%brew\s+%PKG_OPTS%(?:uninstall|remove|rm)\b", "package manager uninstall", "package_uninstall"),
];

/// The verbs gcloud, az and doctl name operations other than a delete with, alone or starting a compound
/// (`get-serial-port-output`, `add-tags`). One ends the command's path: what follows names resources. `help` (`gcloud
/// help compute instances delete`) only shows a command's help. Not `run` or `deploy`, which name gcloud's Cloud Run
/// and Cloud Deploy groups.
#[rustfmt::skip]
const CLOUD_OTHER_VERBS: &[&str] = &[
    "add", "apply", "attach", "call", "cancel", "cat", "check", "connect", "cp", "create", "describe", "detach",
    "disable", "download", "du", "enable", "execute", "export", "generate", "get", "help", "import", "invoke", "list", "logs",
    "ls", "mb", "move", "mv", "print", "query", "read", "reboot", "remove", "rename", "reset", "resize", "restart",
    "restore", "resume", "rsync", "scp", "search", "set", "show", "ssh", "start", "stat", "stop", "suspend", "sync",
    "tail", "update", "upload", "validate", "view", "wait", "watch", "write",
];

/// Whether a call of the cloud tool `program` (`aws`, `gcloud`, `gsutil`, `az`, `doctl`) whose arguments start `args`
/// names a delete (`rm`, `rb`, `delete`, `delete-*`, `destroy`, `purge`) as its operation. aws names a service and
/// then the operation, and gsutil names the operation first, so `aws s3 rm` deletes and `aws s3 ls delete` lists a
/// bucket. aws shows an operation's help when `help` is all that follows it (`aws s3 rm help`). gcloud, az and doctl
/// name groups before the operation, so their path ends at the first operation word.
fn deletes_on_cloud(program: &str, args: &str) -> bool {
    let at = match program {
        "aws" => Some(2),
        "gsutil" => Some(1),
        _ => None,
    };
    let table = options::of(program);
    let words = send::folded_words(args);
    if table.only_reports(&words) {
        return false;
    }
    let (mut place, mut slack, mut value_next, mut maybe_value) = (0, 0, false, false);
    for (k, word) in words.iter().enumerate() {
        if std::mem::take(&mut value_next) {
            continue;
        }
        if word.starts_with('-') {
            let takes = table.takes_value(word);
            value_next = takes == Some(true);
            maybe_value = takes.is_none();
            continue;
        }
        // A word after an option the table does not know may be its value, so the operation may stand one place later.
        let unsure = std::mem::take(&mut maybe_value);
        place += 1;
        slack += usize::from(unsure && at.is_some_and(|n| place <= n));
        let deletes = matches!(word.as_str(), "rm" | "rb" | "delete" | "destroy" | "purge")
            || word.starts_with("delete-");
        match at {
            Some(n) if place > n + slack => return false,
            Some(n) if place >= n && deletes => {
                return !(program == "aws" && words[k + 1..] == ["help"]);
            }
            None if deletes => return true,
            None if !unsure
                && CLOUD_OTHER_VERBS.iter().any(|v| {
                    word.strip_prefix(v)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
                }) =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

/// Whether `program`'s arguments `args` name its publish subcommand: `publish` (`yarn npm publish` too), `twine
/// upload`, `gem push`, `docker push` or `docker image push`. The subcommand is the first word after the tool's own
/// options, so `npm --silent test publish` runs a script and `npm --registry <url> publish` publishes. After an option
/// the table does not know, the next word may be its value, so the word after that is read too.
fn publishes(program: &str, args: &str) -> bool {
    let (verb, group) = match program {
        "twine" => ("upload", None),
        "gem" => ("push", None),
        "docker" | "podman" => ("push", Some("image")),
        "yarn" => ("publish", Some("npm")),
        _ => ("publish", None),
    };
    let words = send::folded_words(args);
    if options::of(program).only_reports(&words) {
        return false;
    }
    let (mut at, mut maybe_value) = (0, false);
    while let Some(word) = words.get(at) {
        at += 1;
        if word.starts_with('-') {
            let takes =
                options::of(program).takes_value_before(word, words.get(at).map(String::as_str));
            at += usize::from(takes == Some(true));
            maybe_value = takes.is_none();
            continue;
        }
        if *word == verb {
            return true;
        }
        if Some(word.as_str()) != group && !std::mem::take(&mut maybe_value) {
            return false;
        }
    }
    false
}

static DELETE_WHERE: LazyLock<Regex> = LazyLock::new(|| compile(r"\bWHERE\b"));
static UPLOAD_FLAG_AT: LazyLock<Regex> = LazyLock::new(|| compile(r"(?:^|\s)%UPLOAD_FLAG%"));
static UPLOAD_LEAD: LazyLock<Regex> = LazyLock::new(|| compile(r"^[\s=]+"));
static SECRET_VAR: LazyLock<Regex> = LazyLock::new(|| compile("%SECRET_VAR%"));

#[rustfmt::skip]
pub(super) static HARDLINE_RULES: LazyLock<Vec<Rule>> =
    LazyLock::new(|| rules(HARDLINE.iter().map(|&(k, p, w)| (k, p, w, None))));
#[rustfmt::skip]
pub(super) static DANGEROUS_RULES: LazyLock<Vec<Rule>> =
    LazyLock::new(|| rules(DANGEROUS.iter().map(|&(k, p, w, c)| (k, p, w, Some(c)))));

/// Dangerous rows whose whole danger is a change to local files (`sudo_privilege` needs `no_new_privs` which the hold sets).
/// Signals, services, databases, the network and file modes are not held, and their rows stay.
#[rustfmt::skip]
pub(super) const HELD: &[&str] = &[
    "delete_in_root", "recursive_delete", "find_delete", "find_exec_rm", "find_dynamic",
    "xargs_rm", "git_reset_hard", "git_clean", "git_branch_force", "overwrite_system_file",
    "overwrite_project_config", "copy_system_config", "system_config", "sensitive_path",
    "edit_sensitive", "edit_system_config", "block_device", "format_filesystem",
    "package_uninstall", "shell_heredoc", "sudo_privilege",
];

#[rustfmt::skip]
pub(super) static UNHELD_RULES: LazyLock<Vec<Rule>> = LazyLock::new(|| {
    let it = DANGEROUS.iter().filter(|r| !HELD.contains(&r.3));
    rules(it.map(|&(k, p, w, c)| (k, p, w, Some(c))))
});

/// One `ssh` call (maybe under `timeout`) to a literal host with a single-quoted remote command, no local command or port/user/hop options.
pub(super) static SSH_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:timeout(?:[ \t]+--?[A-Za-z][\w.=-]*)*[ \t]+\d+[smh]?[ \t]+)?ssh(?:[ \t]+(?:-[46AaCfGgKkMNnqsTtVvXxYy]+|-i[ \t]*[\w.@:%/~-]+|-o[ \t]*(?i:BatchMode|ConnectTimeout|ConnectionAttempts|StrictHostKeyChecking|ServerAliveInterval|ServerAliveCountMax|LogLevel|IdentitiesOnly|UserKnownHostsFile|Compression)[=[ \t]][\w.@:/~%-]+))*[ \t]+(?P<host>[A-Za-z0-9_][\w.@-]*)[ \t]+'[^']*'$",
    )
    .expect("the ssh pattern compiles")
});

/// Command word that hands work past the OS hold (another host, container/VM, multiplexer, scheduler, or `$var` command).
pub(super) static REACHES_PAST_HOLD: LazyLock<Regex> = LazyLock::new(|| {
    compile(
        r#"%CMDPOS%(?:(?:timeout|nice|ionice|stdbuf|xargs|command|builtin|watch|chrt|taskset)(?:\s+(?:-\S+|\d\S*|\{\s*\}|\w+=\S*))*\s+)*(?:\S*/)?(?:ssh|sshpass|scp|sftp|rsync|mosh|docker|podman|nerdctl|kubectl|lxc|incus|multipass|limactl|vagrant|systemd-run|machinectl|nsenter|tmux|crontab|eval|at|batch|screen|ctr)(?:\s|$|[;&|)])|%CMDPOS%["']?\$"#,
    )
});

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Masking {
    None,
    Quotes,
    QuotesUnlessShellCarrier,
}

pub(super) struct Rule {
    kind: Kind,
    regex: Regex,
    pub(super) why: &'static str,
    pub(super) code: Option<&'static str>,
}

#[rustfmt::skip]
impl Rule {
    /// Whether the rule reads the command with `\$` kept escaped, in its own case (`Variants::words` in `command.rs`).
    pub(super) fn reads_expansion_escapes(&self) -> bool {
        matches!(self.kind, Sends)
    }

    /// Whether the rule splits the command into the shell's words (`Variants::words` in `command.rs`) and folds their
    /// case itself ([`send::folded_words`]): an empty argument (`--prefix ''`) must stay one, or the words after it move
    /// into the option values before them, and a quoted option (`'-T'`) must keep its case.
    pub(super) fn reads_shell_words(&self) -> bool {
        matches!(self.kind, CloudDelete | Publish | RemoteCopy)
    }

    pub(super) fn masking(&self) -> Masking {
        match self.kind {
            QuoteMasked => Masking::Quotes,
            ProseMasked => Masking::QuotesUnlessShellCarrier,
            Plain | DeleteWithoutWhere | UploadSecret | Sends | CloudDelete | Publish | RemoteCopy => Masking::None,
        }
    }

    /// Python's `$` also matches before one final newline; Rust's only at the very end, so try once more without it.
    pub(super) fn hits(&self, text: &str, values: &str) -> bool {
        self.hits_exact(text, values)
            || text.strip_suffix('\n').is_some_and(|t| self.hits_exact(t, values.strip_suffix('\n').unwrap_or(values)))
    }

    fn hits_exact(&self, text: &str, values: &str) -> bool {
        match self.kind {
            Plain | QuoteMasked | ProseMasked => self.regex.is_match(text),
            CloudDelete => self.regex.captures_iter(text).filter(|c| starts_code(text, c)).any(|c| {
                c.get(0).is_some_and(|m| deletes_on_cloud(&c[1].to_ascii_lowercase(), &text[m.end()..]))
            }),
            Sends => self.regex.captures_iter(values).filter(|c| starts_code(values, c)).any(|c| {
                let program = if c[1].eq_ignore_ascii_case("wget") { Program::Wget } else { Program::Curl };
                send::sends(program, &values[c.get(0).map_or(0, |m| m.end())..])
            }),
            Publish => self.regex.captures_iter(text).filter(|c| starts_code(text, c)).any(|c| {
                c.get(0).is_some_and(|m| publishes(&c[1].to_ascii_lowercase(), &text[m.end()..]))
            }),
            RemoteCopy => self.regex.captures_iter(text).filter(|c| starts_code(text, c)).any(|c| {
                c.get(0).is_some_and(|m| {
                    copy::destination_host(&c[1].to_ascii_lowercase(), &text[m.end()..]).is_some()
                })
            }),
            DeleteWithoutWhere => self.regex.find_iter(text)
                .any(|m| !DELETE_WHERE.is_match(text[m.end()..].split('\n').next().unwrap_or_default())),
            // Python: `(?<!\S)FLAG(?:[\s=]+|(?=[@"'$]))VALUE`.
            UploadSecret => UPLOAD_FLAG_AT.find_iter(text).any(|m| {
                let rest = &text[m.end()..];
                let val = match UPLOAD_LEAD.find(rest) {
                    Some(lead) => m.end() + lead.end(),
                    None if rest.starts_with(['@', '"', '\'', '$']) => m.end(),
                    None => return false,
                };
                self.regex.is_match(&values[val..])
            }),
        }
    }
}

/// Whether the match `c` of a rule that reads shell words starts at code: a `$(` or backtick in a single-quoted commit
/// message starts no command ([`scan::literal_at`]).
fn starts_code(text: &str, c: &Captures) -> bool {
    c.get(0).is_some_and(|m| !scan::literal_at(text, m.start()))
}

/// Replace `$` on declared secret vars with `%` (1:1 bytes, keeping offsets); non-secret vars like `HOME` stay intact.
#[rustfmt::skip]
pub(super) fn hide_declared<'a>(text: &'a str, declared: &[&str]) -> Cow<'a, str> {
    SECRET_VAR.replace_all(text, |found: &Captures| {
        let r = &found[0];
        let name = r[1..].trim_start_matches('{').trim_end_matches('}');
        if declared.contains(&name) { format!("%{}", &r[1..]) } else { r.to_owned() }
    })
}

#[rustfmt::skip]
fn rules(rows: impl Iterator<Item = (Kind, &'static str, &'static str, Option<&'static str>)>) -> Vec<Rule> {
    rows.map(|(kind, pat, why, code)| Rule { kind, regex: compile(pat), why, code }).collect()
}

#[rustfmt::skip]
fn compile(pattern: &str) -> Regex {
    Regex::new(&format!("(?is){}", expand(pattern))).unwrap_or_else(|e| panic!("danger pattern does not compile: {e}"))
}

#[rustfmt::skip]
fn expand(pattern: &str) -> String {
    pattern.split('%').enumerate().map(|(k, part)| {
        if k % 2 == 0 { return part.to_owned(); }
        let frag = FRAGMENTS.iter().find(|(n, _)| *n == part).map(|(_, p)| *p)
            .unwrap_or_else(|| panic!("unknown danger pattern fragment {part}"));
        expand(frag)
    }).collect()
}
