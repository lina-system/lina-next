//! Which options of a command line tool take their value as the next word, per tool (lina#574). Each table follows
//! the tool's own definitions: npm 11.21's config definitions; the `--help` of curl 8.7, cargo 1.100, bun 1.4 and
//! pnpm 12.28; scp's usage; and the reference of the tools not installed where the tables were made (GNU wget 1.25,
//! GNU rsync 3, docker, podman, yarn 4, poetry, the AWS CLI 2, gcloud, az, doctl, gsutil). curl's names newer
//! releases add are in too. An option a table does not name may take the next word or not, and a reader treats that
//! word as either.

pub(super) struct Options {
    pub(super) long_values: &'static [&'static str],
    pub(super) long_flags: &'static [&'static str],
    pub(super) short_values: &'static str,
    pub(super) short_flags: &'static str,
    /// Long options that take the next word only when it names one of their settings (npm's and pnpm's `--color`,
    /// "always" or Boolean), and are a flag alone otherwise.
    pub(super) settings: &'static [(&'static str, &'static [&'static str])],
    /// Options after which the call only reports (help, version, a trial run) and changes or sends nothing.
    pub(super) no_action_long: &'static [&'static str],
    pub(super) no_action_short: &'static str,
}

impl Options {
    /// Whether the option `word` makes the call only report. `--dry-run=false` does not. In a cluster of one-letter
    /// options (`-an`, `-vn`) any letter may, when the others are flags.
    pub(super) fn reports_only(&self, word: &str) -> bool {
        if let Some(long) = word.strip_prefix("--") {
            let (name, value) = long
                .split_once('=')
                .map_or((long, None), |(n, v)| (n, Some(v)));
            return self.no_action_long.contains(&name) && value.is_none_or(|v| v != "false");
        }
        // Up to the letter that takes a value, whose rest of the cluster is that value.
        let letters = word.strip_prefix('-').unwrap_or_default();
        let options = letters
            .find(|c| self.short_values.contains(c))
            .map_or(letters, |i| &letters[..i]);
        options.chars().any(|c| self.no_action_short.contains(c))
            && options
                .chars()
                .all(|c| self.short_flags.contains(c) || self.no_action_short.contains(c))
    }

    /// Whether a call whose arguments are `words` only reports ([`Self::reports_only`]). Such an option counts where it
    /// stands as an option: not as the value of the option before it, and not after `--`. After an option this table
    /// does not know, the next word may be its value, so it does not count.
    pub(super) fn only_reports(&self, words: &[String]) -> bool {
        let (mut value_next, mut unsure) = (false, false);
        for (k, word) in words.iter().enumerate() {
            if std::mem::take(&mut value_next) {
                continue;
            }
            if word == "--" {
                return false;
            }
            if !word.starts_with('-') || word == "-" {
                unsure = false;
                continue;
            }
            if !std::mem::take(&mut unsure) && self.reports_only(word) {
                return true;
            }
            match self.takes_value_before(word, words.get(k + 1).map(String::as_str)) {
                Some(true) => value_next = true,
                Some(false) => {}
                None => unsure = true,
            }
        }
        false
    }

    /// Whether the option `word` takes the next word as its value: `None` when the table does not know it. `--name=value`
    /// takes none, and neither does a `--no-name` the table does not name, which turns a flag off. A cluster of one-letter options (`-vv`, `-rC`)
    /// is read letter by letter: flags, up to a letter that takes a value, which takes the rest of the cluster or else
    /// the next word.
    pub(super) fn takes_value(&self, word: &str) -> Option<bool> {
        if let Some(long) = word.strip_prefix("--") {
            return if long.contains('=') {
                Some(false)
            } else if self.long_values.contains(&long) {
                Some(true)
            } else {
                (self.long_flags.contains(&long) || long.starts_with("no-")).then_some(false)
            };
        }
        let letters = word.strip_prefix('-')?;
        let mut chars = letters.chars().peekable();
        while let Some(c) = chars.next() {
            if self.short_values.contains(c) {
                // The rest of the cluster, if any, is the value (`-C/tmp/project`).
                return Some(chars.peek().is_none());
            }
            if !self.short_flags.contains(c) {
                return None;
            }
        }
        Some(false)
    }

    /// [`Self::takes_value`], knowing the word `next` after `word`: an option with settings takes it only when it
    /// names one.
    pub(super) fn takes_value_before(&self, word: &str, next: Option<&str>) -> Option<bool> {
        let settings = word
            .strip_prefix("--")
            .and_then(|long| self.settings.iter().find(|(name, _)| *name == long));
        match settings {
            Some((_, values)) => Some(next.is_some_and(|v| values.contains(&v))),
            None => self.takes_value(word),
        }
    }
}

/// The table of `program`, or one that knows no option.
pub(super) fn of(program: &str) -> &'static Options {
    match program {
        "curl" => &CURL,
        "wget" => &WGET,
        "rsync" => &RSYNC,
        "scp" => &SCP,
        "npm" => &NPM,
        "pnpm" => &PNPM,
        "yarn" => &YARN,
        "bun" => &BUN,
        "cargo" => &CARGO,
        "poetry" => &POETRY,
        "docker" => &DOCKER,
        "podman" => &PODMAN,
        "gem" => &GEM,
        "twine" => &TWINE,
        "flit" => &FLIT,
        "hatch" => &HATCH,
        "aws" => &AWS,
        "gcloud" => &GCLOUD,
        "az" => &AZ,
        "doctl" => &DOCTL,
        "gsutil" => &GSUTIL,
        _ => &NONE,
    }
}

static NONE: Options = Options {
    long_values: &[],
    long_flags: &[],
    short_values: "",
    short_flags: "",
    settings: &[],
    no_action_long: &[],
    no_action_short: "",
};

#[rustfmt::skip]
static CURL: Options = Options {
    long_values: &[
        "abstract-unix-socket", "alt-svc", "aws-sigv4", "cacert", "capath", "cert", "cert-type", "ciphers", "config",
        "connect-timeout", "connect-to", "continue-at", "cookie", "cookie-jar", "create-file-mode", "crlfile",
        "curves", "data", "data-ascii", "data-binary", "data-raw", "data-urlencode", "delegation", "dns-interface",
        "dns-ipv4-addr", "dns-ipv6-addr", "dns-servers", "doh-url", "dump-header", "ech", "egd-file", "engine",
        "etag-compare", "etag-save", "expect100-timeout", "form", "form-string", "ftp-account",
        "ftp-alternative-to-user", "ftp-method", "ftp-port", "ftp-ssl-ccc-mode", "happy-eyeballs-timeout-ms",
        "haproxy-clientip", "header", "hostpubmd5", "hostpubsha256", "hsts", "interface", "ip-tos", "ipfs-gateway",
        "json", "keepalive-time", "key", "key-type", "knownhosts", "krb", "libcurl", "limit-rate", "local-port",
        "login-options", "mail-auth", "mail-from", "mail-rcpt", "max-filesize", "max-redirs", "max-time", "netrc-file",
        "noproxy", "oauth2-bearer", "output", "output-dir", "parallel-max", "pass", "pinnedpubkey", "preproxy",
        "proto", "proto-default", "proto-redir", "proxy", "proxy-cacert", "proxy-capath", "proxy-cert",
        "proxy-cert-type", "proxy-ciphers", "proxy-crlfile", "proxy-header", "proxy-key", "proxy-key-type",
        "proxy-pass", "proxy-pinnedpubkey", "proxy-service-name", "proxy-tls13-ciphers", "proxy-tlsauthtype",
        "proxy-tlspassword", "proxy-tlsuser", "proxy-user", "proxy1.0", "pubkey", "quote", "random-file", "range",
        "rate", "referer", "request", "request-target", "resolve", "retry", "retry-delay", "retry-max-time",
        "sasl-authzid", "service-name", "sigalgs", "socks4", "socks4a", "socks5", "socks5-gssapi-service",
        "socks5-hostname", "speed-limit", "speed-time", "ssl-sessions", "stderr", "telnet-option", "tftp-blksize",
        "time-cond", "tls-max", "tls13-ciphers", "tlsauthtype", "tlspassword", "tlsuser", "trace", "trace-ascii",
        "trace-config", "unix-socket", "upload-file", "upload-flags", "url", "url-query", "user", "user-agent",
        "variable", "vlan-priority", "write-out",
    ],
    long_flags: &[
        "anyauth", "append", "basic", "ca-native", "cert-status", "compressed", "compressed-ssh", "create-dirs",
        "crlf", "digest", "disable", "disable-eprt", "disable-epsv", "disallow-username-in-url", "doh-cert-status",
        "doh-insecure", "fail", "fail-early", "fail-with-body", "false-start", "form-escape", "ftp-create-dirs",
        "ftp-pasv", "ftp-pret", "ftp-skip-pasv-ip", "ftp-ssl-ccc", "ftp-ssl-control", "get", "globoff",
        "haproxy-protocol", "head", "help", "http0.9", "http1.0", "http1.1", "http2", "http2-prior-knowledge", "http3",
        "http3-only", "ignore-content-length", "include", "insecure", "ipv4", "ipv6", "junk-session-cookies",
        "list-only", "location", "location-trusted", "mail-rcpt-allowfails", "manual", "metalink", "negotiate",
        "netrc", "netrc-optional", "next", "no-alpn", "no-buffer", "no-clobber", "no-keepalive", "no-npn",
        "no-progress-meter", "no-sessionid", "ntlm", "ntlm-wb", "parallel", "parallel-immediate", "path-as-is",
        "post301", "post302", "post303", "progress-bar", "proxy-anyauth", "proxy-basic", "proxy-ca-native",
        "proxy-digest", "proxy-http2", "proxy-insecure", "proxy-negotiate", "proxy-ntlm", "proxy-ssl-allow-beast",
        "proxy-ssl-auto-client-cert", "proxy-tlsv1", "proxytunnel", "raw", "remote-header-name", "remote-name",
        "remote-name-all", "remote-time", "remove-on-error", "retry-all-errors", "retry-connrefused", "sasl-ir",
        "show-error", "silent", "socks5-basic", "socks5-gssapi", "socks5-gssapi-nec", "ssl", "ssl-allow-beast",
        "ssl-auto-client-cert", "ssl-no-revoke", "ssl-reqd", "ssl-revoke-best-effort", "sslv2", "sslv3",
        "styled-output", "suppress-connect-headers", "tcp-fastopen", "tcp-nodelay", "tftp-no-options", "tlsv1",
        "tlsv1.0", "tlsv1.1", "tlsv1.2", "tlsv1.3", "tr-encoding", "trace-ids", "trace-time", "use-ascii", "verbose",
        "version", "xattr",
    ],
    short_values: "ACDEFHKPQTUXYbcdemortuwxyz",
    short_flags: "#012346:BGIJLMNORSVZafghijklnpqsv",
    settings: &[],
    no_action_long: &["help", "manual", "version"],
    no_action_short: "hMV",
};

#[rustfmt::skip]
static WGET: Options = Options {
    long_values: &[
        "accept", "accept-regex", "append-output", "base", "bind-address", "bind-dns-address", "body-data",
        "body-file", "ca-certificate", "ca-directory", "certificate", "certificate-type", "ciphers", "compression",
        "config", "connect-timeout", "crl-file", "cut-dirs", "default-page", "directory-prefix", "dns-servers",
        "dns-timeout", "domains", "egd-file", "exclude-directories", "exclude-domains", "execute", "follow-tags",
        "ftp-password", "ftp-user", "header", "hsts-file", "http-password", "http-user", "ignore-tags",
        "include-directories", "input-file", "input-metalink", "level", "limit-rate", "load-cookies", "local-encoding",
        "max-redirect", "metalink-index", "method", "output-document", "output-file", "password", "pinnedpubkey",
        "post-data", "post-file", "prefer-family", "preferred-location", "private-key", "private-key-type", "progress",
        "proxy-password", "proxy-user", "quota", "random-file", "read-timeout", "referer", "regex-type", "reject",
        "reject-regex", "rejected-log", "remote-encoding", "retry-on-http-error", "save-cookies", "secure-protocol",
        "start-pos", "timeout", "tries", "use-askpass", "user", "user-agent", "wait", "waitretry", "warc-dedup",
        "warc-file", "warc-header", "warc-max-size", "warc-tempdir",
    ],
    long_flags: &[
        "adjust-extension", "ask-password", "auth-no-challenge", "background", "backup-converted", "backups",
        "content-disposition", "content-on-error", "continue", "convert-file-only", "convert-links", "debug",
        "delete-after", "follow-ftp", "force-directories", "force-html", "ftps-clear-data-connection",
        "ftps-fallback-to-ftp", "ftps-implicit", "help", "html-extension", "https-only", "ignore-case",
        "ignore-length", "inet4-only", "inet6-only", "keep-badhash", "keep-session-cookies", "metalink-over-http",
        "mirror", "no-cache", "no-check-certificate", "no-clobber", "no-config", "no-cookies", "no-directories",
        "no-dns-cache", "no-ftps-resume-ssl", "no-glob", "no-host-directories", "no-hsts", "no-http-keep-alive",
        "no-if-modified-since", "no-iri", "no-netrc", "no-parent", "no-passive-ftp", "no-proxy", "no-remove-listing",
        "no-use-server-timestamps", "no-verbose", "no-warc-compression", "no-warc-digests", "no-warc-keep-log",
        "page-requisites", "preserve-permissions", "protocol-directories", "quiet", "random-wait", "recursive",
        "relative", "report-speed", "restrict-file-names", "retr-symlinks", "retry-connrefused", "retry-on-host-error",
        "save-headers", "server-response", "show-progress", "span-hosts", "spider", "strict-comments", "timestamping",
        "trust-server-names", "unlink", "verbose", "version", "warc-cdx", "xattr",
    ],
    short_values: "ABDIOPQRTUXaeilnotw",
    short_flags: "46EFHKLNSVbcdhkmpqrvx",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "hV",
};

#[rustfmt::skip]
static RSYNC: Options = Options {
    long_values: &[
        "address", "backup-dir", "block-size", "bwlimit", "cc", "checksum-choice", "checksum-seed", "chmod", "chown",
        "compare-dest", "compress-choice", "compress-level", "compress-threads", "config", "confine-root",
        "contimeout", "copy-as", "copy-dest", "debug", "dparam", "early-input", "exclude", "exclude-from",
        "files-from", "filter", "groupmap", "iconv", "include", "include-from", "info", "link-dest", "log-file",
        "log-file-format", "max-alloc", "max-delete", "max-size", "min-size", "modify-window", "nice",
        "only-write-batch", "out-format", "outbuf", "partial-dir", "password-file", "port", "protocol", "read-batch",
        "remote-option", "rsh", "rsync-path", "skip-compress", "sockopts", "stderr", "stop-after", "stop-at", "suffix",
        "temp-dir", "time-limit", "timeout", "usermap", "write-batch", "zc", "zl", "zt",
    ],
    long_flags: &[
        "8-bit-output", "acls", "append", "append-verify", "archive", "atimes", "backup", "blocking-io", "checksum",
        "compress", "copy-devices", "copy-dirlinks", "copy-links", "copy-unsafe-links", "crtimes", "cvs-exclude",
        "daemon", "del", "delay-symlinks", "delay-updates", "delete", "delete-after", "delete-before", "delete-delay",
        "delete-during", "delete-excluded", "delete-missing-args", "devices", "dirs", "dry-run", "executability",
        "existing", "fake-super", "force", "from0", "fsync", "fuzzy", "group", "hard-links", "help", "human-readable",
        "ignore-errors", "ignore-existing", "ignore-missing-args", "ignore-non-existing", "ignore-times",
        "inc-recursive", "inplace", "insecure-links", "ipv4", "ipv6", "itemize-changes", "keep-dirlinks", "links",
        "list-only", "mkpath", "msgs2stderr", "munge-links", "no-detach", "no-implied-dirs", "no-inc-recursive",
        "no-motd", "numeric-ids", "old-args", "old-dirs", "omit-dir-times", "omit-link-times", "one-file-system",
        "open-noatime", "owner", "partial", "perms", "preallocate", "progress", "protect-args", "prune-empty-dirs",
        "quiet", "recursive", "relative", "remove-source-files", "safe-links", "secluded-args", "size-only", "sparse",
        "specials", "stats", "super", "times", "trust-sender", "update", "verbose", "version", "whole-file",
        "write-devices", "xattrs",
    ],
    short_values: "@BMTef",
    short_flags: "0468ACDEFHIJKLNOPRSUVWXabcdghiklmnopqrstuvxyz",
    settings: &[],
    no_action_long: &["dry-run", "list-only", "only-write-batch", "help", "version"],
    no_action_short: "nV",
};

#[rustfmt::skip]
static SCP: Options = Options {
    long_values: &[

    ],
    long_flags: &[

    ],
    short_values: "DFJPSXcilo",
    short_flags: "346ABCORTpqrsv",
    settings: &[],
    no_action_long: &[],
    no_action_short: "",
};

#[rustfmt::skip]
static NPM: Options = Options {
    long_values: &[
        "_auth", "access", "allow-directory", "allow-file", "allow-git", "allow-remote", "allow-scripts", "also",
        "audit-level", "auth-type", "before", "ca", "cache", "cache-max", "cache-min", "cafile", "call", "cert",
        "cidr", "cpu", "depth", "diff", "diff-dst-prefix", "diff-src-prefix", "diff-unified", "editor", "enjoy-by",
        "expect-result-count", "expires", "fetch-retries", "fetch-retry-factor", "fetch-retry-maxtimeout",
        "fetch-retry-mintimeout", "fetch-timeout", "git", "globalconfig", "heading", "https-proxy", "include",
        "init-author-email", "init-author-name", "init-author-url", "init-license", "init-module", "init-type",
        "init-version", "init.author.email", "init.author.name", "init.author.url", "init.license", "init.module",
        "init.version", "install-strategy", "key", "libc", "local-address", "location", "lockfile-version", "loglevel",
        "logs-dir", "logs-max", "maxsockets", "message", "min-release-age", "min-release-age-exclude", "name",
        "node-gyp", "node-options", "noproxy", "omit", "only", "orgs", "orgs-permission", "os", "otp",
        "pack-destination", "package", "packages", "packages-and-scopes-permission", "password", "prefix", "preid",
        "provenance-file", "proxy", "reg", "registry", "replace-registry-host", "save-prefix", "sbom-format",
        "sbom-type", "scope", "scopes", "script-shell", "searchexclude", "searchlimit", "searchopts",
        "searchstaleness", "shell", "tag", "tag-version-prefix", "token-description", "umask", "user-agent",
        "userconfig", "viewer", "which", "workspace",
    ],
    long_flags: &[
        "all", "allow-same-version", "allow-scripts-pending", "allow-scripts-pin", "audit", "bin-links", "bypass-2fa",
        "commit-hooks", "dangerously-allow-all-scripts", "dd", "ddd", "desc", "description", "dev",
        "diff-ignore-all-space", "diff-name-only", "diff-no-prefix", "diff-text", "dry-run", "engine-strict",
        "expect-results", "force", "foreground-scripts", "format-package-lock", "fund", "git-tag-version", "global",
        "global-style", "help", "if-present", "ignore-scripts", "include-attestations", "include-staged",
        "include-workspace-root", "init-private", "install-links", "iwr", "json", "legacy-bundling",
        "legacy-peer-deps", "link", "local", "long", "no", "offline", "omit-lockfile-registry-resolved", "optional",
        "package-lock", "package-lock-only", "packages-all", "parseable", "porcelain", "prefer-dedupe",
        "prefer-offline", "prefer-online", "production", "progress", "provenance", "quiet", "read-only", "readonly",
        "rebuild-bundle", "save", "save-bundle", "save-dev", "save-exact", "save-optional", "save-peer", "save-prod",
        "shrinkwrap", "sign-git-commit", "sign-git-tag", "silent", "strict-allow-scripts", "strict-peer-deps",
        "strict-ssl", "timing", "unicode", "update-notifier", "usage", "verbose", "version", "versions", "workspaces",
        "workspaces-update", "ws", "yes",
    ],
    short_values: "CLcmw",
    short_flags: "?BDEHOPSadfghlnpqsvy",
    settings: &[("color", &["always", "auto", "never", "true", "false"])],
    no_action_long: &["dry-run", "help", "usage", "version"],
    no_action_short: "?Hhv",
};

#[rustfmt::skip]
static PNPM: Options = Options {
    long_values: &[
        "_auth", "access", "allow-directory", "allow-file", "allow-git", "allow-remote", "allow-scripts", "also",
        "audit-level", "auth-type", "before", "ca", "cache", "cache-max", "cache-min", "cafile", "call", "cert",
        "changed-files-ignore-pattern", "cidr", "cpu", "depth", "diff", "diff-dst-prefix", "diff-src-prefix",
        "diff-unified", "dir", "editor", "enjoy-by", "env-file", "expect-result-count", "expires", "fetch-retries",
        "fetch-retry-factor", "fetch-retry-maxtimeout", "fetch-retry-mintimeout", "fetch-timeout", "filter",
        "filter-prod", "git", "globalconfig", "heading", "http-proxy", "https-proxy", "include", "init-author-email",
        "init-author-name", "init-author-url", "init-license", "init-module", "init-type", "init-version",
        "init.author.email", "init.author.name", "init.author.url", "init.license", "init.module", "init.version",
        "install-strategy", "key", "libc", "local-address", "location", "lockfile-version", "loglevel", "logs-dir",
        "logs-max", "maxsockets", "message", "min-release-age", "min-release-age-exclude", "name", "no-proxy",
        "node-gyp", "node-options", "noproxy", "npmrc-auth-file", "omit", "only", "orgs", "orgs-permission", "os",
        "otp", "pack-destination", "package", "packages", "packages-and-scopes-permission", "password", "prefix",
        "preid", "provenance-file", "proxy", "reg", "registry", "replace-registry-host", "reporter", "save-prefix",
        "sbom-format", "sbom-type", "scope", "scopes", "script-shell", "searchexclude", "searchlimit", "searchopts",
        "searchstaleness", "shell", "state-dir", "store-dir", "tag", "tag-version-prefix", "test-pattern",
        "token-description", "umask", "user-agent", "userconfig", "viewer", "which", "workspace",
        "workspace-concurrency", "workspace-packages",
    ],
    long_flags: &[
        "aggregate-output", "all", "allow-same-version", "allow-scripts-pending", "allow-scripts-pin", "audit",
        "bin-links", "bypass-2fa", "commit-hooks", "dangerously-allow-all-scripts", "dd", "ddd", "desc", "description",
        "dev", "diff-ignore-all-space", "diff-name-only", "diff-no-prefix", "diff-text", "dry-run", "engine-strict",
        "expect-results", "fail-if-no-match", "force", "foreground-scripts", "format-package-lock", "fund",
        "git-tag-version", "global", "global-style", "help", "if-present", "ignore-scripts", "ignore-workspace",
        "include-attestations", "include-staged", "include-workspace-root", "init-private", "install-links", "iwr",
        "json", "legacy-bundling", "legacy-peer-deps", "link", "local", "long", "no", "no-fail-if-no-match",
        "no-include-workspace-root", "no-progress", "no-sort", "offline", "omit-lockfile-registry-resolved",
        "optional", "package-lock", "package-lock-only", "packages-all", "parallel", "parseable", "porcelain",
        "prefer-dedupe", "prefer-offline", "prefer-online", "production", "progress", "provenance", "quiet",
        "read-only", "readonly", "rebuild-bundle", "recursive", "reverse", "save", "save-bundle", "save-dev",
        "save-exact", "save-optional", "save-peer", "save-prod", "shrinkwrap", "sign-git-commit", "sign-git-tag",
        "silent", "sort", "stream", "strict-allow-scripts", "strict-peer-deps", "strict-ssl", "timing", "unicode",
        "update-notifier", "usage", "use-stderr", "verbose", "version", "versions", "workspace-root", "workspaces",
        "workspaces-update", "ws", "yes",
    ],
    short_values: "CF",
    short_flags: "hrvwy",
    settings: &[("color", &["always", "auto", "never", "true", "false"])],
    no_action_long: &["dry-run", "help", "version"],
    no_action_short: "hv",
};

#[rustfmt::skip]
static YARN: Options = Options {
    long_values: &[
        "cwd",
    ],
    long_flags: &[
        "help", "version",
    ],
    short_values: "",
    short_flags: "hv",
    settings: &[],
    no_action_long: &["dry-run", "help", "version"],
    no_action_short: "hv",
};

#[rustfmt::skip]
static BUN: Options = Options {
    long_values: &[
        "conditions", "config", "console-depth", "cpu-prof-dir", "cpu-prof-interval", "cpu-prof-name", "cron-period",
        "cron-title", "cwd", "define", "disable-warning", "dns-result-order", "drop", "elide-lines", "env-file",
        "eval", "extension-order", "feature", "fetch-preconnect", "filter", "heap-prof-dir", "heap-prof-interval",
        "heap-prof-name", "import", "install", "jsx-factory", "jsx-fragment", "jsx-import-source", "jsx-runtime",
        "loader", "main-fields", "max-http-header-size", "port", "preload", "print", "redirect-warnings", "require",
        "shell", "title", "tsconfig-override", "unhandled-rejections", "user-agent", "watch-kill-signal",
    ],
    long_flags: &[
        "bun", "check", "cpu-prof", "cpu-prof-md", "experimental-http2-fetch", "experimental-http3-fetch",
        "experimental-stream-iter", "expose-gc", "heap-prof", "heap-prof-md", "help", "hot", "if-present",
        "ignore-dce-annotations", "insecure-http-parser", "inspect", "inspect-brk", "inspect-wait", "interactive",
        "jsx-side-effects", "no-addons", "no-clear-screen", "no-deprecation", "no-env-file", "no-exit-on-error",
        "no-ffi-cc", "no-install", "no-macros", "no-orphans", "no-warnings", "parallel", "pending-deprecation",
        "prefer-latest", "prefer-offline", "preserve-symlinks", "preserve-symlinks-main", "redis-preconnect",
        "revision", "sequential", "silent", "smol", "sql-preconnect", "throw-deprecation", "tls-max-v1.2",
        "tls-max-v1.3", "tls-min-v1.0", "tls-min-v1.1", "tls-min-v1.2", "tls-min-v1.3", "trace-deprecation",
        "trace-warnings", "use-bundled-ca", "use-openssl-ca", "use-system-ca", "version", "watch", "workspaces",
        "zero-fill-buffers",
    ],
    short_values: "Fcdelpr",
    short_flags: "bhiv",
    settings: &[],
    no_action_long: &["dry-run", "help", "version"],
    no_action_short: "hv",
};

#[rustfmt::skip]
static CARGO: Options = Options {
    long_values: &[
        "color", "config", "explain",
    ],
    long_flags: &[
        "frozen", "help", "list", "locked", "offline", "quiet", "verbose", "version",
    ],
    short_values: "CZ",
    short_flags: "Vhqv",
    settings: &[],
    no_action_long: &["dry-run", "help", "version", "list"],
    no_action_short: "hnV",
};

#[rustfmt::skip]
static POETRY: Options = Options {
    long_values: &[
        "directory", "project",
    ],
    long_flags: &[
        "ansi", "help", "no-ansi", "no-cache", "no-interaction", "no-plugins", "quiet", "verbose", "version",
    ],
    short_values: "CP",
    short_flags: "Vhnqv",
    settings: &[],
    no_action_long: &["dry-run", "help", "version"],
    no_action_short: "hV",
};

#[rustfmt::skip]
static DOCKER: Options = Options {
    long_values: &[
        "config", "context", "host", "log-level", "tlscacert", "tlscert", "tlskey",
    ],
    long_flags: &[
        "debug", "help", "tls", "tlsverify", "version",
    ],
    short_values: "Hcl",
    short_flags: "Dhv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "hv",
};

#[rustfmt::skip]
static PODMAN: Options = Options {
    long_values: &[
        "cdi-spec-dir", "cgroup-manager", "config", "conmon", "connection", "context", "events-backend", "hooks-dir",
        "host", "identity", "imagestore", "log-level", "module", "network-config-dir", "out", "root", "runroot",
        "runtime", "runtime-flag", "ssh", "storage-driver", "storage-opt", "tls-ca", "tls-cert", "tls-details",
        "tls-key", "tmpdir", "url", "volumepath",
    ],
    long_flags: &[
        "debug", "help", "remote", "syslog", "transient-store", "version",
    ],
    short_values: "Hc",
    short_flags: "Dhrv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "hv",
};

#[rustfmt::skip]
static GEM: Options = Options {
    long_values: &[
        "config-file", "host", "key", "otp",
    ],
    long_flags: &[
        "backtrace", "debug", "help", "norc", "quiet", "silent", "verbose", "version",
    ],
    short_values: "k",
    short_flags: "Vhqv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "h",
};

#[rustfmt::skip]
static TWINE: Options = Options {
    long_values: &[
        "cert", "client-cert", "comment", "config-file", "identity", "password", "repository", "repository-url",
        "sign-with", "username",
    ],
    long_flags: &[
        "attestations", "disable-progress-bar", "help", "no-color", "non-interactive", "sign", "skip-existing",
        "verbose", "version",
    ],
    short_values: "cipru",
    short_flags: "hsv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "h",
};

#[rustfmt::skip]
static FLIT: Options = Options {
    long_values: &[
        "format", "ini-file", "pypirc", "repository",
    ],
    long_flags: &[
        "debug", "help", "logo", "no-setup-py", "no-use-vcs", "setup-py", "use-vcs", "version",
    ],
    short_values: "f",
    short_flags: "h",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "h",
};

#[rustfmt::skip]
static HATCH: Options = Options {
    long_values: &[
        "auth", "ca-cert", "cache-dir", "client-cert", "client-key", "config", "data-dir", "env", "option", "project",
        "publisher", "repo", "user",
    ],
    long_flags: &[
        "color", "help", "initialize-auth", "interactive", "no-color", "no-interactive", "no-prompt", "quiet",
        "verbose", "version", "yes",
    ],
    short_values: "aeopru",
    short_flags: "nqvy",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "",
};

#[rustfmt::skip]
static AWS: Options = Options {
    long_values: &[
        "ca-bundle", "cli-binary-format", "cli-connect-timeout", "cli-error-format", "cli-read-timeout", "color",
        "endpoint-url", "output", "profile", "query", "region",
    ],
    long_flags: &[
        "cli-auto-prompt", "debug", "help", "no-cli-auto-prompt", "no-cli-pager", "no-paginate", "no-sign-request",
        "no-verify-ssl", "version",
    ],
    short_values: "",
    short_flags: "",
    settings: &[],
    no_action_long: &["dryrun", "dry-run", "generate-cli-skeleton", "help", "version"],
    no_action_short: "",
};

#[rustfmt::skip]
static GCLOUD: Options = Options {
    long_values: &[
        "access-token-file", "account", "billing-project", "configuration", "flags-file", "flatten", "format",
        "impersonate-service-account", "project", "trace-token", "verbosity",
    ],
    long_flags: &[
        "help", "log-http", "no-user-output-enabled", "quiet", "user-output-enabled", "version",
    ],
    short_values: "",
    short_flags: "hqv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "h",
};

#[rustfmt::skip]
static AZ: Options = Options {
    long_values: &[
        "output", "query", "subscription",
    ],
    long_flags: &[
        "debug", "help", "only-show-errors", "verbose",
    ],
    short_values: "o",
    short_flags: "h",
    settings: &[],
    no_action_long: &["help"],
    no_action_short: "h",
};

#[rustfmt::skip]
static DOCTL: Options = Options {
    long_values: &[
        "access-token", "api-url", "config", "context", "http-retry-max", "http-retry-wait-max", "http-retry-wait-min",
        "output",
    ],
    long_flags: &[
        "help", "interactive", "trace", "verbose",
    ],
    short_values: "cotu",
    short_flags: "hv",
    settings: &[],
    no_action_long: &["help"],
    no_action_short: "h",
};

#[rustfmt::skip]
static GSUTIL: Options = Options {
    long_values: &[
        "impersonate-service-account", "perf-trace-token", "trace-token",
    ],
    long_flags: &[
        "debug", "detailedDebug", "help", "multithreaded", "quiet", "testexceptiontraces", "version",
    ],
    short_values: "hiou",
    short_flags: "?Ddmqv",
    settings: &[],
    no_action_long: &["help", "version"],
    no_action_short: "",
};
