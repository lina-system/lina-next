# Install and upgrade

## Install

One command installs a LINA server on one Linux machine (x86_64 or arm64) from the newest release, first run included:

```sh
curl -fsSL https://raw.githubusercontent.com/lina-system/lina/main/services/server/install.sh | bash
```

`main` holds releases, so the script there matches the newest release. You need Docker with its Compose plugin, `git`,
`curl`, a systemd user session, and a Magpie model gateway: its address and a key. LINA requires a Magpie gateway
because it uses Magpie's quota, usage, and account endpoints and `<provider>/<id>` model names, not an arbitrary
OpenAI-compatible gateway. If something is missing, the command names everything missing at once and changes nothing.

### What the command does

It downloads `lina-server-<version>-linux-<arch>.tar.gz` and `SHA256SUMS` from the release, checks the archive against
the sums, checks its build attestation when `gh` is on the machine (and says so when it is not), unpacks it into
`~/lina-server`, and runs the `install.sh` from the archive. That script sets the server up
in steps. Each step looks at what is already there and acts only when it is not:

| Step | What it does | Skipped when |
| --- | --- | --- |
| Settings | Asks for what it lacks and writes `~/lina-server/env` (mode 600) with the listen address, the app token, the store passwords, the gateway address and key, and an empty `LINA_SERVE_FLAGS` line. | `~/lina-server/env` exists. The file is never rewritten. |
| Store | Starts Postgres with pgvector from `store/compose.yaml` (Compose project `lina-server`, volume `lina-server-pgdata`). The first start creates the app's login role, the schemas, and row-level security. | The store's database container is running and healthy. |
| Tables | Runs `lina-core migrate`. | No migration is pending. |
| Agent and person | Creates the agent `lina` with your model and time zone, and you as the person. | The agent `lina` exists, and the person has an agent (`lina-core person show`). Each half is looked at on its own. |
| Service | Installs `~/.config/systemd/user/lina-server.service`, enables and starts it, and turns on lingering so it runs without a login. | The installed unit equals the archive's and is enabled and active. |
| First message | Sends one message to LINA and prints the answer. | The conversation with `lina` already holds an answer. A first message that failed is sent again. |

It ends by saying whether anything changed, then prints the address of the app, where the app token is, how to join
a node ([docs/core/nodes.md](core/nodes.md)), and as its last line how to register your own device (below). It never
asks for a Tailscale sign-in or a device name. A second run on an installed server changes nothing and says so.

The command stops, with one line and no partial work, when the machine is not Linux x86_64 or arm64, when
`~/lina-server` holds another version (see Upgrade below), and when it finds an install this command did not make: a
`lina-server-pgdata` volume without `~/lina-server/env`, or a `~/lina-server/lina-core` with neither `env` nor
`install.sh` beside it. A run cut short is not such an install: run the command again and it goes on from the step it
stopped at.

### Giving the inputs without prompts

On a terminal, the command asks for what it needs. Without one, it stops and names what is missing. Give the inputs
as flags, and the gateway key in the environment (never as a flag, because flags show in the process list):

```sh
export MAGPIE_API_KEY=<key>
curl -fsSL https://raw.githubusercontent.com/lina-system/lina/main/services/server/install.sh \
  | bash -s -- --gateway <gateway url>/v1 --model <provider>/<id> --name <your name>
```

The model is a `<provider>/<id>` name your gateway lists. The time zone is read from the machine. `--from <folder>`
takes the archive and `SHA256SUMS` from a folder you downloaded them to, instead of the release page.

### Where things live

Everything is in `~/lina-server`, which is also `LINA_HOME`:

| Path | What it is |
| --- | --- |
| `env` | The settings the service reads. Keep it private: it holds the app token, the store passwords, and the gateway key. |
| `lina-core`, `lina-node`, `lina-telegram`, `lina-engine` | The binaries of the archive. |
| `app/` | The web app's build, which `lina-core` serves. |
| `skills/`, `store/`, `licenses/` | The library skills, the store's Compose file and first-start script, and the licence files. |
| `repos/` | The bare Git repositories of Forge. The core makes `inbox` as it starts and a Desk area's repository on the first write into it. The Brain's `brain` repository is optional and the core does not make it: run `git init --bare ~/lina-server/repos/brain.git` to turn the Brain on. |

The store's data is in the Docker volume `lina-server-pgdata`.

### The app and its address

`lina-core` serves the web app under `/app/` on its own listener, so no web server is needed. The service listens on
`127.0.0.1:8642`. To change the address, edit `LINA_LISTEN` in `~/lina-server/env`, then run
`systemctl --user restart lina-server`. Open `<address>/app/`; the app asks for `LINA_APP_TOKEN` once.

Changes from the app (settings, answers, to-dos) are taken only from your own devices on a Tailscale network
([docs/core/README.md](core/README.md#owner-client-gate)), so a new install reads and talks and takes no other change
from the app. To name your devices, or to give `lina-core serve` any other flag, put the flags on the
`LINA_SERVE_FLAGS` line of `~/lina-server/env` and restart the service:

```sh
LINA_SERVE_FLAGS=--owner-login <your Tailscale login> --owner-devices <device,device>
```

The install command never rewrites `env`, so the line stays through later runs.

## Upgrade

Manual upgrade steps for `lina-server` ([docs/core/storage.md](core/storage.md),
[docs/core/engine.md](core/engine.md#cut-over-a-database), [docs/core/README.md](core/README.md)). A shipped
upgrade command with automated rollback is tracked in #554.

1. Confirm no worker run or conversation turn is in flight: check registered nodes with
   `GET /api/lina/nodes` (read-only; it lists nodes and active runs, not chat turns), check open goals with
   `GET /api/lina/goals/items`, and wait until any active conversation turn settles. Then stop `lina-server` so no row
   is written during backup and migration.
2. Back up the database and Forge repositories with `LINA_STORE_OWNER_DSN` set, passing the instance's current `--forge`
   URL, and record a pre-upgrade data report (use a fresh filename each time; `data report` refuses to overwrite an
   existing file):

   ```sh
   ./lina-core storage backup <backup folder> --forge "file://$HOME/lina-server/repos/{repo}.git" --store-container lina-server-db-1
   ./lina-core data report before-<version>.json
   ```

   `--store-container` takes the dump with the `pg_dump` inside the store's container, since the store runs in Docker
   and the machine needs no PostgreSQL tools: `lina-server-db-1` is the container of an install made by the install
   command. A store started with `docker run` as the `v0.0.1-alpha.1.1` README did is `lina-server-db`. Leave the flag
   out only when `pg_dump` of the store's major version is on this machine.

   The `lina-core` of `v0.0.1-alpha.1.1` has no `--store-container`. Upgrading from it, take the backup by hand:

   ```sh
   mkdir -p <backup folder> && docker exec lina-server-db pg_dump -U lina -d lina -Fc > <backup folder>/db.dump
   docker exec -i lina-server-db pg_restore --list < <backup folder>/db.dump > /dev/null && echo dump-ok
   tar -C ~/lina-server -cf <backup folder>/repos.tar repos
   ./lina-core data report before-<version>.json
   ```

   If an earlier `dev` install kept its bare repositories in `~/lina-server/forge` with `LINA_HOME=~/lina-server/home`,
   pass `--forge "file://$HOME/lina-server/forge/{repo}.git"` for the backup above first. Copy the current release
   binaries (`lina-core`, `lina-node`, `lina-telegram`, `lina-engine`), `skills/`, and `app/` aside before unpacking
   so you can switch back. Then move the bare repositories from `~/lina-server/forge/` to `~/lina-server/repos/`, move
   persistent state (`agents/`, `mcp.json`, `mcp-tokens/`, `person/`, `artifacts/`, `desk/`) from
   `~/lina-server/home/` into `~/lina-server/`, and update `LINA_HOME=~/lina-server` and
   `--forge "file://$HOME/lina-server/repos/{repo}.git"` in your service unit or environment before restarting
   (`lina-core serve` clears `$LINA_HOME/forge` on startup).
3. Clear `~/lina-server/skills` and `~/lina-server/app`, unpack the new `lina-server` archive into `~/lina-server`,
   apply pending migrations, and backfill session lines for any conversation that has none
   yet (`data lines` skips conversations that already have session lines; see
   [Cut over a database](core/engine.md#cut-over-a-database)):

   ```sh
   rm -rf ~/lina-server/skills ~/lina-server/app
   tar -xzf lina-server-<version>-linux-<arch>.tar.gz -C ~/lina-server --strip-components=1
   ./lina-core migrate
   ./lina-core data lines
   ```

   The one archive holds the web app too, in `~/lina-server/app`. Earlier installs kept it in `~/lina-server/www/app`
   behind their own web server: point that web server at the new folder, or add `--app ~/lina-server/app` to the
   `lina-core serve` command and drop the web server.

4. Compare the database before and after migration and check storage consistency:

   ```sh
   ./lina-core data report after-<version>.json --before before-<version>.json
   ./lina-core data read-back --engine ~/lina-server/lina-engine
   ./lina-core storage check --forge "file://$HOME/lina-server/repos/{repo}.git"
   ```

   `data report --before` exits `0` only on `only additions` (a reviewed drop migration such as `0204` lists its dropped
   tables under `missing`; verify any mismatch against `services/store/migrations/`). A store that `migrate` took past
   `0212` lists `public.events` as `rewritten by a migration`: `0212` renames the source of the goals domain's events
   from `work` to `goals`, and the report accepts exactly the rows that migration wrote, with nothing else changed.
   `data read-back` starts the engine from a folder in `TMPDIR` (`/tmp` when unset); where `/tmp` does not allow
   programs to run (`noexec`), the engine never starts and every agent fails with `no_hello`, so run it with
   `TMPDIR=~/lina-server/tmp` (make the folder first). If a check fails unexpectedly, or
   if the new release does not serve as expected, follow [The way back](core/engine.md#the-way-back): stop
   `lina-core`, drop the database, restore `<backup folder>/<UTC date>/db.dump` with
   `pg_restore --create --dbname postgres <backup>` as the owner role (never pass `--no-owner`), with the store's
   container's own tools when the machine has none:

   ```sh
   docker exec lina-server-db-1 dropdb -U lina --force lina
   docker exec -i lina-server-db-1 pg_restore -U lina --create --dbname postgres < <backup folder>/<UTC date>/db.dump
   ```

   A server upgraded from `v0.0.1-alpha.1.1` with the hand backup above has its store in `lina-server-db` and its dump
   in `<backup folder>/db.dump`:

   ```sh
   docker exec lina-server-db dropdb -U lina --force lina
   docker exec -i lina-server-db pg_restore -U lina --create --dbname postgres < <backup folder>/db.dump
   ```

   Then run `./lina-core storage check --forge "file://$HOME/lina-server/repos/{repo}.git"`, put back the previous
   release binaries, `skills/`, and `app/`, and start the previous build. A dump taken before store migration `0204` names a
   database role that the migration drops: run `CREATE ROLE honcho NOLOGIN` in the database server before restoring it
   ([docs/store.md](store.md)). Otherwise start `lina-server` and upgrade `lina-node` and `lina-engine` on each
   node.

### Upgrading from `v0.0.1-alpha.1`

The release after `v0.0.1-alpha.1` gives the store, the node program, the token header and some routes the names of
[ARCHITECTURE.md](../ARCHITECTURE.md), and nothing answers an old name: the server and its nodes are upgraded together.
[docs/upgrade-domain-names.md](upgrade-domain-names.md) lists what to do once with the steps above: stop the
nodes, back up the store, compare every table's row count before and after, check a live chat, then upgrade each node.

### Moving an older install (`~/lina` and `lina-db`)

Earlier installs (such as `v0.0.1-alpha.1`) used `~/lina` (with `LINA_HOME=~/lina/home` and `~/lina/forge`) and a
database container and volume named `lina-db` (or `lina-store-pgdata` in `services/store/compose.yaml`), whereas new
installs use `~/lina-server` and `lina-server-pgdata`. Switching container or volume names without moving data creates
an empty database. Choose one path:

- **Keep existing paths and volume.** Keep using `~/lina` and attach your existing volume with the same method that
  created it: with `docker run`, keep `-v lina-db:/var/lib/postgresql/data`; if you started the store with
  `services/store/compose.yaml`, set `LINA_STORE_VOLUME=lina-store-pgdata`. Do not point `services/store/compose.yaml`
  at a `lina-db` volume created by `docker run`, because `compose.yaml` sets `PGDATA=/var/lib/postgresql/data/pgdata`
  and will initialize an empty cluster in that subfolder.
- **Move to `~/lina-server` and `lina-server-pgdata`.** Stop the old server, run
  `./lina-core storage backup <backup folder> --forge "file://$HOME/lina/forge/{repo}.git"`, and start the new Postgres
  container on `lina-server-pgdata`. On the new cluster, create the roles an older dump names and the first-start
  script does not make: `lina_refiner` for a dump taken before store migration `0205`, and `honcho` for one taken
  before `0204` ([docs/store.md](store.md)). Then drop the empty `lina` database, and restore `db.dump` as the
  owner role (never `--no-owner`):

  ```sh
  psql "postgres://lina:<owner password>@127.0.0.1:54320/postgres" -c "CREATE ROLE lina_refiner NOLOGIN;" # dumps before migration 0205
  psql "postgres://lina:<owner password>@127.0.0.1:54320/postgres" -c "CREATE ROLE honcho NOLOGIN;" # dumps before migration 0204
  psql "postgres://lina:<owner password>@127.0.0.1:54320/postgres" -c "DROP DATABASE lina;"
  pg_restore --create --dbname "postgres://lina:<owner password>@127.0.0.1:54320/postgres" <backup folder>/<UTC date>/db.dump
  ```

  Move the bare Forge repositories from `~/lina/forge/` into `~/lina-server/repos/`, move persistent state
  (`agents/`, `mcp.json`, `mcp-tokens/`, `person/`, `artifacts/`, `desk/`) from `~/lina/home/` into `~/lina-server/`,
  and run Upgrade steps 2 to 4 (`data report`, unpack into `~/lina-server`, `migrate`, `data lines`,
  `data report --before`, `data read-back`, and `storage check`).

The core's other flags and variables (large files, secrets, push, channels) are in
[docs/core/README.md](core/README.md).
