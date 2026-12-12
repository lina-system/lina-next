# Secrets and redaction

> Architecture: [Core domain rules](../../ARCHITECTURE.md#core-domain-rules)

Secrets are managed solely by the `permissions` domain (`crates/lina-core/src/permissions/{secrets,redact}.rs`, [ARCHITECTURE.md](../../ARCHITECTURE.md#core-domain-rules)). Startup requires `--secrets <vault>` and `LINA_SECRETS_TOKEN` (under `test-tools`, `LINA_CORE_STAND_IN` selects `StandIn`). When unconfigured, secrets operations refuse cleanly.

## Vault invariants and `op` backend

1. **Name-only references.** Models, briefs, tasks, cards, DB rows, and events hold only item titles and field labels. The `Secret` wrapper cannot be formatted, logged, or serialized.
2. **Cleared child environment.** `Op` runs `op` (`>= 2.23.0`, 30s timeout) with only `PATH`, `HOME`, and `OP_SERVICE_ACCOUNT_TOKEN`, passing JSON payloads over stdin with no disk or memory caching. Mutations (`add`, `change`, `archive`, `delete`) serialize behind an in-process write lock, never retry on timeout, and omit `stderr` on writes. `lina-engine` children launch with `env_clear()` ([engine.md](engine.md#process-isolation-and-lina-entry)), so `LINA_SECRETS_TOKEN` and `OP_*` never enter engine shells.
3. **Unique item titles.** Every operation (`list`, `use`, `add`, `change`, `archive`, `delete`, `share`) requires a unique title match in the single configured vault; duplicates refuse without mutating.
4. **Minimum length.** `use` refuses values shorter than 8 characters because short literals cannot be masked reliably.
5. **Audit trail.** Every vault operation logs titles/labels (never values or hashes) to `permissions.secret_uses`; `permissions.connections` records the last real vault check per item.

Tool actions (`secrets`): `list`, `add`, `change`, `archive` (no card; records a decision and notice in goal sessions), `delete` (`secret_delete` approval card), and `share` (`secret_share` approval card, `--view-once`). Field sources are `generate` (32 alnum), `file` (from conversation `$TMPDIR`, deleted after write), or `text`.

Verify live vault access before deployment without touching the database:

```sh
lina-core secrets check --secrets <vault>
```

## Redaction (`permissions/redact.rs`)

Before model requests, tool outputs, logs, or persisted records leave `lina-core`, `redact` masks sensitive values as `«redacted-secret»` or `«redacted:<prefix>…»`:
- `file_content`: masks known token prefixes (`sk-`, `ghp_`), URL credentials, `Authorization` and API-key headers (`x-api-key`, `x-goog-api-key`, `api-key`, `apikey`, `x-api-token`, `x-auth-token`, `x-access-token`), Telegram bot tokens, `eyJ` JWTs, private key blocks, shell rc assignments (`API_KEY=…`), and secret-named JSON/quoted/form/colon fields while sparing benign names (`token_count`, `password_policy`, `keyboard`, `tokenizer`), prose, paths, and `$` refs. A name that always means a secret (`password`, `pw`, `pin`, `token`, `api_key`, and Korean `비밀번호`, `비번`, `암호`, `핀 번호`, `API 키`) masks any value. A name that also heads plain text (`key`, `secret`, `pass`, `auth`, Korean `키`, `토큰`) masks the value only when it looks like a secret: eight or more characters mixing letters and digits, or sixteen or more with random case. `url_credentials` applies the same test to the values of `key`, `code`, `session` and `auth`.
- `exact` / `Exact`: replaces exact bytes of held core secrets.
- `Held`: the lines of a file's private key blocks. An engine result names the files it came from, and the core reads each (up to 1 MiB) before masking it, so a line of a key block shows as `[REDACTED PRIVATE KEY]` in a range or a search that has neither marker line. A shell rc file sets secrets in more forms than masking can tell (`readonly`, `declare -x`), so the engine's read and search of one stay refused.

## Worker runs and current limits

Tasks declare `secrets: [{item, field, env, file?}]`. On claim (20s timeout outside the DB lock), `lina-core` resolves values into base64 `Given.secrets`, logs `permissions.secret_uses`, and `lina-node` injects them as env vars. No value is written to a file: a task that asks for one as a file (`file: true`) ends `unverified` at claim with `cause: secrets: "<item>" is asked for as a file in <ENV>, ...`, before the vault is read and before a node gets the run, and a node given `file: true` by an older core starts no tool and ends the run with the same line. A program that takes a key only from a file path is not supported in worker runs. `Given.secrets[].file` stays on the wire, always `false`, for nodes that read it; a node removes the `tasks/<id>/secrets/` folders older nodes left when it starts. `lina-node` masks `log.txt` as `[secret <ENV>]` and scans outgoing `git rev-list` commits, trees, and blobs (`GIT_NO_REPLACE_OBJECTS=1`), `RESULT.md`, and staged uploads, aborting as `unverified` (`cause: secrets: ...`) on any match.

**Current limits (worker runs).** Today, worker runs execute external coding tools directly on the host without the node outbound network gate (#163, #111). LINA never puts secret values into its own model requests, and masking plus pre-egress scans catch literal values in logs, commits, and uploads, but a value transformed, encoded, or sent directly over the network by an external tool bypasses string checks. The single vault and the service-account token's permissions bound exposure.

**Current limits (conversations).** In conversation shell commands, the model writes the command sent to `lina-engine`. A command that transforms a secret before printing or writing it can evade string masking. Fixed per-service recipes where the model names a service without writing raw commands are not built yet.
