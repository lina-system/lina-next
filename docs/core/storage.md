# Storage, backups, and consistency checks

> Architecture: [Storage layout](../../ARCHITECTURE.md#storage-layout), [Work, knowledge, and client contract](../../ARCHITECTURE.md#work-knowledge-and-client-contract)

`lina-core` owns placement across three stores ([ARCHITECTURE.md](../../ARCHITECTURE.md#storage-layout)): the PostgreSQL database ([docs/store.md](../store.md)), the Forge, and the large-file store. Local `LINA_HOME` folders (`artifacts/`, `desk/inbox/`, `forge/`, `scratch/`, `tool-results/`, `work/`) are caches and staging only, never source of truth. The one exception is `large-files/`, which holds the built-in large-file store.

## Addresses at startup

`lina-core serve` reads the database address from its environment and the other two addresses from command-line flags. Moving a store changes its address. Pointers and run records stay the same.

| Store | Setting | What `serve` reports today if omitted |
| --- | --- | --- |
| PostgreSQL | `LINA_STORE_DSN` | `LINA_STORE_DSN must be set`. Startup stops. |
| Forge | `--forge <git url with {repo}>` | `no --forge: the files of runs stay staged and the Desk answers 502 forge_error`. Startup continues. |
| Large files | `--large-files <S3 endpoint>/<bucket>` | `no --large-files: large files are kept in <LINA_HOME>/large-files`. Startup continues with the built-in store. |

A core with no `--large-files` keeps large files on its own disk and needs no storage credentials. With S3 enabled, only the core holds the key. It reads `LINA_LARGE_FILES_KEY_ID` and `LINA_LARGE_FILES_SECRET` from the environment. A missing or empty required variable stops startup with `<name> must be set`. `--large-files-region` defaults to `us-east-1`.

The core signs path-style S3 URLs for nodes. If the app cannot reach the primary endpoint or needs HTTPS, set `--large-files-app <url>/<bucket>` to a reachable HTTPS address for the same store. The core signs the app's uploads and downloads for that address. Without the override it signs for the primary address.

The same pointer and size rules apply to both backends. The built-in store ignores `--large-files-app` and `--large-files-region`, because its addresses are paths on the core.

## Current storage layout

- **Forge (`--forge <git url with {repo}>`).** The Forge is the Git repositories the core keeps and the pull requests it holds on them: one repository per Desk area, `inbox` (unsorted Desk intake), and `brain` (Brain markdown knowledge). `lina-core` runs it with `git` and the database and needs no other service. [Pointers and transfers](#pointers-and-transfers) says which files are Git blobs and which are pointers. Direct edits and restores on Desk and Brain are taken only from the owner's devices ([README.md](README.md#owner-client-gate)). A file's version is its git blob id: Desk and Brain reads return it as `ETag`, and a direct edit replaces a file only while it is still the version its writer read ([README.md](README.md)). Core code that writes one file for a person or a tool uses the same check (`Git::replace`, `Git::read_version` in `crates/lina-core/src/forge.rs`).
- **When a repository is made.** The core makes `inbox` with `git init --bare` as it starts, and a Desk area's repository on the first write into it (a save, a restore, a large file, or a run's files committed for a goal in that area). It does so only when `--forge` is on the core's own machine (a `file://` URL or an absolute path). On any other Forge a missing repository stays missing: the write answers `502 missing_repository`, naming the repository, and an administrator creates it on the Forge. A repository the Forge refuses to make answers the same. Reads never make a repository, and the Desk skips an area whose repository is absent. `brain` stays optional and the core never makes it: create it on the Forge to turn the Brain on.
- **Branches, pull requests, checks, and reviews (`crates/lina-core/src/forge/pulls.rs`).** A code task whose repository is an area repository of the Forge ends as a pull request. The node pushes the task's branch, `lina/<task id>`, and reports the pushed commit when the run ends. The core then opens the task's pull request from that branch into the task's base branch, or into the repository's default branch when the task names none. A branch has one pull request: a later run on the same branch moves its head, and a branch of another name opens another pull request and leaves the earlier one as it was. The core runs its check hooks on the pushed commit, in this order, and stops at the first that fails:
  - `pushed`: the branch on the Forge is at the commit the run reported.
  - `changes`: the commit holds at least one commit the base does not.
  - `merges`: the commit merges into the base without a conflict.

  Each result is kept with the run and the full commit id it checked (`goals.pull_request_checks`), so no result is read for another run or another commit. A run that passes all three is `unverified` and waits for the goal session's verdict: the checks say the branch is there and merges, not that the task's done condition is met. A failed check rejects it with `required check red: <name>`, and the goal follows up as on any rejection by the core ([goals.md](goals.md#run-verification-resultmd)). What the run reported comes first: a run with no readable `RESULT.md`, an unclean exit, or a non-zero exit code is `unverified` whatever its checks say, and its checks are kept all the same. A run whose reported head is not a full lowercase commit id has no pull request and stays `checking`. The checks read the repository in its own object format, so a SHA-1 and a SHA-256 repository are checked alike. These verdicts are the pull request's reviews: each names its run, the commit, who gave it (the core or an agent), and the reason. The core records a result only while the run still waits in `checking` on the commit it checked. A result worked out for a run that was stopped or ended again meanwhile is dropped whole. `goals.runs.pull_request` holds the path `/forge/pulls/<id>`, and `GET /api/lina/forge/pulls/{id}` and `GET /api/lina/forge/repos/{repo}/branches` read the pull request and a repository's branches ([goals.yaml](../api/goals.yaml)). The core reads a task's branch and never writes to it, and it does not merge a pull request. A code task in a repository outside the Forge stays `checking`, and a task that hands in files has no branch: the core commits its verified files itself, and `pull_request` stays `null`.
- **Copy to an outside Git host (`crates/lina-core/src/forge/sync.rs`).** Off by default. `--forge-sync <outside git url with {repo}>` with `--forge-sync-repos <a,b>` turns it on for the named repositories only, and `serve` stops at start when one is given without the other, without `--forge`, or without `{repo}` in the address. With neither, `serve` says `no --forge-sync: the Forge is copied to no outside host`. On each commit pass the core pushes the branches of a named repository that moved since its last copy. The copy goes one way: nothing outside is read back, and the Forge stays the original. The push is never forced, so a branch the outside host moved by itself stays as it is there. The core does not make the outside repository. The outside repository must use the same object format as the Forge's, because git copies nothing between a SHA-1 and a SHA-256 repository. A copy that fails is logged once for each cause, in the core's own words, and tried again after five minutes.
- **Large-file store.** The object key is the SHA-256 of the bytes. Desk, runs, and talk share one bucket. Brain uses a second bucket so forgetting a Brain file cannot remove an identical Desk file. On S3 the buckets are `<bucket>` and `<bucket>-brain`. In the built-in store they are the folders `LINA_HOME/large-files/files/` and `LINA_HOME/large-files/brain/`, with one file per hash. A third folder, `partial/`, holds the bytes of an upload until the core has checked them. [Pointers and transfers](#pointers-and-transfers) use the same hash across stores.
- **Staging and caches.** `LINA_HOME/artifacts/` caps at 4 GiB (`507 staging_full`). The core clears temporary `forge/` clones on startup. The daily sweep (`crates/lina-core/src/removal.rs`) prunes rejected staging files after 7 days, `scratch/`, `tool-results/`, and `work/` after 30 days, and `engine/sessions/` files one day after their last write (`ENGINE_SESSIONS_FOR`). It logs each removal. The [local folder list](README.md#storage) also covers the Desk and status caches and the separate 20 GiB limit on undo copies.
- **A commit that fails (`crates/lina-core/src/forge.rs`).** The commit pass leaves the run's files staged and tries again on the next pass. Each failed pass is kept in `goals.commit_failures`, so it can be read after the log has rolled: a run's rows in order, passes in a row with one cause in one row (`passes`, `first_at`, `last_at`), a changed cause in the next row, and `saved_at` on the last row once a later commit saved the files. `cause` is the core's own words (`git push: no space left on device`, `git push: push refused`, `git clone: timed out`); what git printed, which can name a URL with its sign-in, goes to standard error alone. On the third failed pass in a row the goal's agent gets one `desk_failing` notice naming the work and the cause, and the commit that saves the files marks that notice read. A goal's end is not told while a commit is owed ([goals.md](goals.md)).

## Pointers and transfers

Size alone determines placement on a new upload. Desk and run uploads through the core each have an 8 MiB inline limit. Larger files up to 5 GiB use signed transfers. The core refuses larger uploads with `413 too_large`. The database records the hash and byte count. Git stores a LINA pointer because the core already verifies objects and issues URLs without a Git LFS server or client filters.

For example, 9,000,000 zero bytes produce this Git blob.

```text
lina-large-file 1
sha256 177ffe9ef4bc54e6880afccabfbdb0273a15b89c0e663eabeeb8e9cda211f21f
size 9000000
```

Each line ends in LF, including the last. The digest has 64 lowercase hex digits. The size is unsigned decimal bytes without leading zeros. Only the core writes this format. It rejects a literal pointer submitted as file content.

A core released before the built-in store took files of up to 64 MiB into Git when it had no `--large-files`. Those blobs and their commit IDs stay intact. Reads recognize pointers by the exact format, regardless of the current threshold. An old 12 MiB blob still reads as bytes. Restoring that version copies the blob into a new commit. Uploading a new 12 MiB version writes a pointer and leaves the old commit readable.

### External transfers

1. The caller sends the hash and size to the core. If the object is missing, `202` supplies a signed `PUT` URL, required headers, and expiry. Signed `PUT` and `GET` URLs last one hour.
2. The caller uploads directly to S3 with `x-amz-checksum-sha256` and repeats the request to the core. For an existing object the caller skips the upload.
3. The core checks `Content-Length` and the SHA-256 checksum with `HEAD` and `x-amz-checksum-mode: ENABLED`. Only a match allows the reference. The core never downloads the payload to verify it.

### Built-in transfers

The caller makes the same two requests as for an external store. Only the address differs.

1. The caller sends the hash and size to the core. If the object is missing, `202` supplies a signed `PUT` address, an empty header list, and the expiry.
2. The address is a path on the core: `/api/lina/large-files/<files|brain>/<sha256>?expires=<unix seconds>&size=<bytes>&signature=<hex>`. The caller sends the bytes to that path on the core that it already uses, then repeats the first request. `lina-node` and `lina-telegram` follow a path only when it starts with `/api/lina/large-files/`. They treat any other address as a full URL.
3. The core streams the body into `partial/` and computes the SHA-256 as the bytes arrive. Only a body with the signed size and hash is renamed into its bucket. The core syncs the file and the folders that name it to disk before it answers `204`, and again before it records a reference to an object it already holds, so an acknowledged upload and a recorded reference survive a power loss. Any other body gets `422 hash_mismatch`. A connection that drops leaves no object. In both cases the core removes the partial bytes, and the same address accepts a retry until it expires.
4. A reference requires the object under its hash with the requested size. Because the store keeps only bytes that the core hashed, the core does not read the object again.

A download address has the same shape, with `type=<media type>` in place of `size`. The core answers a `GET` with the bytes and that media type, and it answers one `Range: bytes=` request with `206`. The response carries `X-Content-Type-Options: nosniff` and `Content-Security-Policy: sandbox`, so a browser that opens the address runs nothing from the file.

The signature is an HMAC-SHA-256 over the method, the bucket, the hash, and the rest of the query. It is the only credential. The paths sit outside the session-token and node-token checks, and a client sends no core token to them or to an external store. The core answers `403 address_refused` to an address that it did not sign for that request, such as a `GET` address used for a `PUT`, or a changed bucket, hash, size, type, or expiry. It answers `403 address_expired` after one hour. The core creates the signing key at each start and stores it nowhere, so an address from before a restart is refused. The caller asks again for a new address.

At each start the core empties `partial/`. `LINA_HOME` must be on persistent storage for the objects to survive a restart.

### Transfer paths

Paths below are relative to `/api/lina/node` for nodes and `/api/lina` for the app.

| Caller | Upload result | Download |
| --- | --- | --- |
| [Node](../api/platform-node.yaml) | `POST /runs/{run}/large-artifacts/{name}` returns `204` for a recorded artifact under the current claim. | `GET /large-files/{sha256}` returns a signed URL and expiry for the files bucket. |
| [App](../api/goals.yaml) | `POST /desk/large-file` checks the file version and returns `200` with the commit. | `GET /desk/file` and `GET /runs/{run}/artifacts/{name}` return `application/vnd.lina.large-file+json` with `sha256`, `size`, `url`, and `expires_at`. |

[Talk](../api/talk.yaml) uses `POST /talk/files` (`202` then `204`, or `204` on reuse). The core checks the object again on message admission and protects it until the row commits. `native.input.parts` holds the name, media type, size, and hash. The message queues for a new turn. The model sees only the name, media type, and size.

### Run ownership and cleanup

The node hands in files to the core. Only the core commits [verified run results](goals.md), including their pointers. A [node](nodes.md) can reuse its task clone and fetched files within `--disk` (50 GiB by default). It drops the oldest unused downloads first, then the oldest idle task folders. Active tasks and their linked files stay in use.

A disconnected node can finish locally and submit when it reconnects during the hold. After the lease expires, the core waits for the longer of `--hold` (default 1,800 seconds) and the time from the run's start to lease expiry. It caps that wait at 12 hours before another eligible node can take over. On reassignment the old run shows `lost` in its history. Its late upload gets `409 stale_claim`. Only the replacement run can supply the result.

The daily sweep protects reachable Forge pointers, pending runs, and message pointers from `talk.stored_files()`. If only rejected or cancelled runs refer to an object, deletion waits seven days after both the last modification and the last such run's end. An abandoned upload with no references becomes eligible seven days after its last modification. Incomplete reference lists block deletion in the affected bucket. Incomplete Forge scans also block staging cleanup.

## Reads from another address

The core owns writes. A future read can use a database replica or Forge mirror. A reference identifies a row, repository and commit, or bucket and hash independently of the endpoint. If a replica lacks a requested version, the core must check the primary before reporting it missing. Verification and cleanup require authoritative reads. This design adds no replica or mirror.

## Recovery and forgetting design

A recovery point pairs the database dump and Forge bundles with the matching large-file snapshot. The core will include the built-in store in that set under the install's schedule and retention policy (#587). `storage backup` does not copy the built-in store. Until #587, copy `LINA_HOME/large-files/files/` and `LINA_HOME/large-files/brain/` with the core stopped, and keep the copy with the dump and bundles of the same point. For external storage, use a daily whole-store snapshot retained for 30 days. Pause writes and cleanup across the snapshot, dump, and bundles. Record the snapshot name and time with the set. Off-site copies are outside this design.

External storage needs only per-key permissions. The design works without object versioning, object lock, tags, or bucket policies. Lifecycle rules can expire objects and abort incomplete multipart uploads. Never expire live objects by age alone.

Restore with the core stopped. Restore the large-file snapshot first, then the Forge repositories, then the database and matching staged files. Before resuming writes, run [`storage check`](#lina-core-storage-check) with the restored addresses and `--snapshot <name>`. The command records the supplied name in its report. It neither selects the snapshot nor repairs mismatches. Resolve missing commits or objects before reopening the stores.

Forgetting removes the database references and the file's reachable Brain history (#95). The core must record the affected bucket and hashes before removing the references. It checks for remaining references in that bucket while protecting concurrent reuse. It keeps shared objects and immediately deletes each unreferenced object, skipping the seven-day wait. If enumeration or deletion fails, the request stays pending for retry. An already absent object needs no further deletion.

The same 30-day deadline covers the forgotten file in database dumps, Brain bundles, built-in backups, and external snapshots. Count from forgetting, with no extra cleanup interval. Keep these copies out of longer retention tiers. For that window, retain only the identifiers needed to replay deletions outside the set being restored. Reapply deletions since the snapshot before reopening reads.

## Implementation dependencies

The table lists technical prerequisites. Large-file deletion needs a separate implementation.

| Work | Depends on |
| --- | --- |
| External transfer APIs, the built-in store and its signed streaming paths, node cache and hold, and read-only restore check | Already in place. [Core storage settings](README.md#storage) and [node files](nodes.md) describe the current configuration. |
| Desk file browsing and uploads in the app (#36, #37) | Existing Desk API and version checks. External transfers can use these today. |
| Configurable size threshold (#761) | None. Publish the effective value to clients and nodes for both backends. |
| Consistent backup and restore (#587) | The built-in store's folders are the local payloads. A fresh database needs the restored grants in #470. The existing `storage check` verifies the set. |
| Forget large-file objects and expire backup copies | Reference removal in #95 for live objects, and retention in #587 for backups. Verify the same deadline on both backends. |

## `lina-core storage backup`

```sh
lina-core storage backup <folder> --forge <git url with {repo}> [--keep <days>] [--store-container <name>]
```

Uses `LINA_STORE_OWNER_DSN` (`PGPASSWORD` via env, never argv) to write `<folder>/<UTC date>.partial/` atomically before renaming to `<UTC date>`:
1. `db.dump` (`pg_dump` custom format) written before Git bundles so commits match rows. With `--store-container <name>`
   the dump is taken by `docker exec <name> pg_dump` over the container's own socket, for a store that runs in Docker
   on a machine with no PostgreSQL tools ([install.md](../install.md#upgrade)). Without the flag and with no `pg_dump`
   on `PATH`, the backup stops and names the flag.
2. `<repo>.bundle` for every ref in each Desk area repo, `inbox`, and `brain` (missing area or `inbox` fails).

Cleans leftover `*.partial` folders, folders older than `--keep` (default `30` days), and `db.dump` / `brain.bundle` older than `30` days. Nothing runs `storage backup` on a schedule yet; owner-configured backup schedules are tracked in #587.

## `lina-core storage check`

```sh
lina-core storage check --forge <git url with {repo}> [--large-files <S3 endpoint url>/<bucket>]
                        [--large-files-region <name>] [--snapshot <name>]
```

Read-only post-restore check using `LINA_STORE_DSN`, `LINA_HOME` (clones repos temporarily under `LINA_HOME/forge/`), and S3 credentials when `--large-files` is set. Without `--large-files` the check lists the built-in store's folders under `LINA_HOME/large-files/` and writes nothing there. Prints tab-separated UTC RFC 3339 sections: `snapshot`, `db`, `head` per repo, `rows whose commit the forge lacks`, `pointers whose object the store lacks`, `pull request commits the forge's history lacks`, and `objects no pointer names`. A pointer in a talk message counts like a Forge pointer: it is listed (as `talk` and the sha256, never the message or its agent) when the store lacks its object, and its object is not listed as unnamed. A store that cannot answer `talk.stored_files()` fails the check with no result. The pull request section lists, as repository and full commit id, each commit that passed a pull request's `pushed` check and is in no ref's history of that repository now. A branch that was merged and then deleted lists nothing. A branch deleted before it was merged reads the same as a commit lost in a restore, so the section is listed only and does not change the exit status. Exits `0` only when the first two anomaly sections are empty (`1` otherwise).
