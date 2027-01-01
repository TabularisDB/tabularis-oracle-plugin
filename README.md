<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/TabularisDB/tabularis/main/.github/assets/banner-dark.png" />
    <img src="https://raw.githubusercontent.com/TabularisDB/tabularis/main/.github/assets/banner-light.png" alt="tabularis — the database client your AI agent can actually use" width="600" />
  </picture>

  <br/>

  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/oracle-banner-dark.png" />
    <img src="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/oracle-banner-light.png" alt="Native Oracle support" width="600" />
  </picture>
</div>

# tabularis-oracle-plugin

<p align="center">

![Release](https://img.shields.io/github/release/TabularisDB/tabularis-oracle-plugin.svg?style=flat)
![Downloads](https://img.shields.io/github/downloads/TabularisDB/tabularis-oracle-plugin/total.svg?style=flat)
![Build & Release](https://github.com/TabularisDB/tabularis-oracle-plugin/workflows/Release/badge.svg)
[![Discord](https://img.shields.io/discord/1502944695808950282?color=5865F2&logo=discord&logoColor=white)](https://discord.com/invite/K2hmhfHRSt)

</p>

An [Oracle Database](https://www.oracle.com/database/) plugin for [Tabularis](https://github.com/TabularisDB/tabularis), the lightweight database management tool.

The plugin connects Tabularis to Oracle Database 11g Release 2 and to Oracle Database 12c and newer, including Oracle Database Free/XE, Autonomous Database and Amazon RDS for Oracle. It provides multi-schema browsing, query execution, row editing, DDL, views, routines, table and column comments and Visual EXPLAIN with runtime statistics through a JSON-RPC 2.0 over stdio interface. It is written in Rust on top of [ODPI-C] via the [`oracle`] crate.

> **Requires Tabularis v0.25.0 or later**, the first release that exposes
> table and column comments from plugins. Raw plugin EXPLAIN output and
> plugin-provided parser bundles, also used by this plugin, arrived in v0.23.0.

**Discord** — [Join our Discord server](https://discord.com/invite/K2hmhfHRSt) and chat with the maintainers.

[ODPI-C]: https://github.com/oracle/odpi
[`oracle`]: https://crates.io/crates/oracle

## Table of Contents

- [Features](#features)
- [Screenshots](#screenshots)
- [Runtime Requirement: Oracle Instant Client](#runtime-requirement-oracle-instant-client)
- [Connection Configuration](#connection-configuration)
- [Visual EXPLAIN](#visual-explain)
- [Installation](#installation)
- [Supported Operations](#supported-operations)
- [Implementation Notes](#implementation-notes)
- [Known Limitations](#known-limitations)
- [Development](#development)
- [Contributing](#contributing)
- [Changelog](#changelog)
- [License](#license)

## Features

- Oracle 11gR2 and 12c+ through ODPI-C: EZConnect, `tcps://` (Autonomous Database), full connect descriptors and TNS aliases
- Multi-schema browsing through the `ALL_*` catalog views: tables, columns, identity columns, primary and foreign keys, indexes, views, functions and procedures
- Table and column comments (`COMMENT ON ...`) surfaced in the schema dialog
- Query execution with pagination, PL/SQL blocks, exact `NUMBER` handling and native `JSON` columns (21c+)
- Insert, update and delete with bound values and composite primary keys
- Table, column, index, foreign-key and view DDL
- Visual EXPLAIN from `PLAN_TABLE`, plus EXPLAIN ANALYZE with per-operation runtime statistics from `V$SQL_PLAN_STATISTICS_ALL`
- Release archives for Linux x86_64 and ARM64, macOS x86_64 and Apple Silicon, and Windows x86_64

## Screenshots

<table>
<tr>
<td><img src="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/screenshots/02-connection-form.png" alt="Oracle connection configuration form" width="400" /><br />Connection configuration</td>
<td><img src="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/screenshots/04-schema-browser.png" alt="Oracle schema browser with tables, views and routines" width="400" /><br />Schema browsing</td>
</tr>
<tr>
<td><img src="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/screenshots/06-table-structure.png" alt="Oracle table structure with column comments" width="400" /><br />Table and column comments</td>
<td><img src="https://raw.githubusercontent.com/TabularisDB/tabularis-oracle-plugin/main/assets/screenshots/08-visual-explain.png" alt="Visual EXPLAIN of an Oracle plan with runtime statistics" width="400" /><br />Visual EXPLAIN with runtime statistics</td>
</tr>
</table>

More screenshots live in [`assets/screenshots/`](assets/screenshots/).

## Runtime Requirement: Oracle Instant Client

Oracle's wire protocol is proprietary, so every driver goes through Oracle's own client library. ODPI-C is compiled into the plugin, so **no Oracle SDK is needed to build**, but the **Oracle Instant Client is required at runtime**.

Install the free [Oracle Instant Client "Basic" or "Basic Light"](https://www.oracle.com/database/technologies/instant-client/downloads.html) package and make it findable in one of two ways:

- **macOS / Windows:** put its directory on the standard library path / `PATH`, **or** set **Oracle Client library directory** in the plugin's settings (Settings → Installed Plugins → Oracle → gear icon) to the Instant Client folder.
- **Linux:** register the directory with the dynamic loader before starting Tabularis, for example:

  ```bash
  echo /opt/oracle/instantclient_23_26 | sudo tee /etc/ld.so.conf.d/oracle-instantclient.conf
  sudo ldconfig
  ```

  or export `LD_LIBRARY_PATH`. The plugin setting alone is not enough on Linux: the loader resolves `libclntsh`'s own dependencies (`libnnz`, ...) only from the system search path. The Instant Client also needs `libaio` (`libaio1t64` on Ubuntu 24.04, plus a `libaio.so.1` symlink).

If the library cannot be found, connections fail with a clear DPI-1047 hint rather than a cryptic loader error.

## Connection Configuration

| Field | Value |
| --- | --- |
| **Host** / **Port** | Listener host and port (default `1521`) |
| **Database** | The **service name**, for example `FREEPDB1`, `XEPDB1` or `ORCLPDB1` |
| **Username / Password** | Credentials (`system` works for local test containers) |
| **SSL mode** `require` | Uses `tcps://`, for example Autonomous Database on port 1522 |

Power-user forms are also accepted in the **Database** field, in which case Host/Port are ignored:

- A full **EZConnect** string: `//db.example.com:1521/ORCLPDB1` or `tcps://adb.region.oraclecloud.com:1522/xxx_high`
- A full **connect descriptor**: `(DESCRIPTION=(ADDRESS=...)...)`
- A **TNS alias** resolved through `tnsnames.ora`

Schemas are first-class: the schema selector lists all users visible to the connection (`ALL_USERS`), and metadata is read through the `ALL_*` catalog views, so you see exactly what your account has rights on.

## Visual EXPLAIN

`explain_query` returns raw `oracle-plan-json` output, which Tabularis hands to the plugin-owned TypeScript parser in [`explain/`](explain/). The same parser ships in the plugin archive as `explain/dist/index.iife.js` and on npm as [`@tabularis/explain-oracle`](explain/README.md).

- **Estimated plans** run `EXPLAIN PLAN SET STATEMENT_ID = ... FOR <query>` and read the rows back from `PLAN_TABLE`: operation, object, cost, cardinality, bytes and access/filter predicates.
- **EXPLAIN ANALYZE** executes the query with `STATISTICS_LEVEL = ALL` and reads the cursor's last-execution statistics from `V$SQL_PLAN_STATISTICS_ALL`: starts, actual rows, elapsed time and buffer gets. It needs `SELECT` on `V$SESSION` and `V$SQL_PLAN_STATISTICS_ALL` (for example through `SELECT_CATALOG_ROLE`) and is only allowed for `SELECT`/`WITH` queries, so a plan request never modifies data.
- The **Raw Output** view shows the `DBMS_XPLAN` rendering (`TYPICAL`, or `ALLSTATS LAST` for analyzed plans).

## Installation

### From Tabularis

Open **Settings → Plugins**, find **Oracle** in the registry and install it. Tabularis downloads the archive for your platform from the GitHub release.

### Manual

Download the archive for your platform from the [releases page](https://github.com/TabularisDB/tabularis-oracle-plugin/releases) and extract it into the Tabularis drivers folder:

- **Linux:** `~/.local/share/tabularis/plugins/drivers/oracle/`
- **macOS:** `~/Library/Application Support/tabularis/plugins/drivers/oracle/`
- **Windows:** `%APPDATA%\tabularis\plugins\drivers\oracle\`

Restart Tabularis (or toggle the plugin in Settings) and **Oracle** appears in the database picker.

## Supported Operations

| Area | Status |
| --- | --- |
| `test_connection`, `ping` (native OCI ping) | ✅ |
| Schemas, tables and columns with comments, primary keys and identity columns (identity columns require 12c+) | ✅ |
| Indexes and foreign keys | ✅ |
| Views: list, definition, columns, create/replace/drop | ✅ |
| Stored procedures and functions: list, parameters, source | ✅ |
| Query execution with pagination (`ROWNUM` on 11gR2, `OFFSET/FETCH` on 12c+) | ✅ |
| PL/SQL blocks (`BEGIN ... END;`, `CREATE PROCEDURE`, ...) | ✅ |
| Insert / update / delete rows (bound parameters, composite keys) | ✅ |
| Schema snapshot and batch columns/foreign keys (ER diagram) | ✅ |
| `CREATE TABLE`, add/modify column, create/drop index, add/drop foreign key | ✅ |
| Visual EXPLAIN and EXPLAIN ANALYZE | ✅ |
| Server sessions: list, terminate, blocking chains; cancel a running query (18c+) | ✅ |
| PL/SQL debugger for procedures and functions (see [Native routine debugging](#native-routine-debugging)) | ✅ |
| Editor Stop and query time limit (Oracle 11gR2 and newer) | ✅ |
| Manual commit in the SQL editor (Tabularis 0.38.0+) | ✅ |
| Triggers (list, inspect, create, replace and drop) | ✅ |
| PL/SQL packages, overloads and routine editing | ✅ |
| Materialized views (list, inspect and refresh) | ✅ |
| Database-enforced read-only connections | Use a restricted Oracle account ([#44](https://github.com/TabularisDB/tabularis-oracle-plugin/issues/44)) |
| Database users | Not planned for now |

Oracle has no `ON UPDATE` action on foreign keys, so the plugin does not offer it.

## Implementation Notes

- Identifiers are quoted ANSI-style (`"NAME"`) exactly as the catalog returns them, so mixed-case objects work.
- `NUMBER` values are fetched as text and re-parsed: integers stay exact (beyond-i64 integers are returned as strings instead of losing precision), decimals become JSON numbers.
- `RAW` and `BLOB` values are returned base64-encoded; `CLOB`/`LONG` as text.
- Native `JSON` columns (21c+) are fetched as text: rust-oracle cannot create fetch buffers for the JSON type, so queries that hit one are transparently retried with the JSON columns wrapped in `JSON_SERIALIZE(... RETURNING CLOB)` (column list discovered server-side through `DBMS_SQL.DESCRIBE_COLUMNS2`).
- The session and its SQL dialect are selected when the plugin connects, then reused across calls (guarded by an OCI ping).
- Materialized views appear in their own section. The table list and schema snapshot omit their generated storage tables. A table registered with `ON PREBUILT TABLE` remains visible as a table. Refresh uses Oracle's configured refresh method through `DBMS_MVIEW.REFRESH` and requires the corresponding privileges.
- Trailing semicolons are stripped from plain SQL (OCI rejects them) but kept for PL/SQL blocks, which need them.

## Known Limitations

- The Oracle Instant Client must be installed separately; its license does not allow bundling it in the plugin archive.
- Oracle 11gR2 support was verified on 11.2.0.3.0 with Oracle Instant Client 19.33 on Linux x86-64. Use a client version compatible with your server. Native identity columns and the routine debugger are unavailable on 11gR2.
- Each editor tab has its own Oracle connection. Requests in a tab run in order. Up to four ordinary requests can run in parallel across tabs and connections. The plugin keeps up to 16 idle connections and closes them after five minutes of inactivity or when the tab is released.
- Editor Stop and the connection's query timeout (`query_timeout_secs`, zero or omitted for no limit) send an OCI break to the running statement. This works independently of the 18c+ server session administration feature. Cancellation depends on Oracle Net delivering the break. With in-band breaks, Oracle can defer cancellation while waiting for a lock. If a proxy or container port forwarder drops urgent TCP data, check the [Oracle Net `DISABLE_OOB` setting](https://docs.oracle.com/en/database/oracle/oracle-database/19/netrf/parameters-for-the-sqlnet.ora.html) on the client and server.
- Auto-commit is the default. In Manual commit, a tab keeps its own connection until Commit, Rollback or release. Closing a tab releases its connection and rolls back pending changes. The plugin checks transaction state with `SYS.DBMS_TRANSACTION.LOCAL_TRANSACTION_ID`, so the account needs access to that package. Oracle commits implicitly around DDL. A `COMMIT` inside PL/SQL also makes the changes permanent.
- A batch runs in order on one connection and stops at the first error. Earlier successful statements remain in the transaction unless Oracle has already committed them.
- Trigger edits use a single CREATE OR REPLACE statement. Oracle can store an invalid trigger and replace the previous definition even when compilation fails. The plugin reports the errors from ALL_ERRORS. An enabled invalid trigger can block the triggering statement until it is fixed or disabled. Reading the edit script requires access through DBMS_METADATA.
- Package members appear as `PACKAGE.MEMBER` under procedures or functions, with a signature for each overload. Viewing a member shows the package specification and body. Editing uses the whole compilation unit because Oracle cannot drop a member independently. Edit scripts require access to `DBMS_METADATA`. Running PL/SQL through the editor requires a host that preserves the final semicolon.
- Generated calls use typed variables for `OUT` and `IN OUT` parameters. Scalar outputs are shown through `DBMS_OUTPUT`. The output marker at the beginning of the generated block requests this behavior. Cursor and complex object outputs require a custom script.
- Database-user management is not implemented yet.
- EXPLAIN ANALYZE requires read access to dynamic performance views.

### Read-only access

The plugin does not advertise `read_only_queries`. On Oracle 11gR2 (11.2.0.3.0) and 19c, `SET TRANSACTION READ ONLY` rejected ordinary DML, `SELECT FOR UPDATE` and writes in a regular PL/SQL block. A `SELECT` calling an autonomous function still committed a write, even after the caller rolled back. DDL and `TRUNCATE` also succeeded, and an explicit `COMMIT` allowed subsequent writes. The transaction setting cannot protect a writable account.

For read-only access, use a dedicated account that owns no application objects. Grant `CREATE SESSION` and `SELECT` only on the tables or views it needs. Review inherited roles, public grants and callable code for write access, including functions reachable through views. For example, for an existing account:

```sql
GRANT CREATE SESSION TO reporting_user;
GRANT SELECT ON app.orders TO reporting_user;
```

## Development

Requires a Rust toolchain, a C compiler (for the bundled ODPI-C), and Node.js 22.18+ with pnpm for the EXPLAIN parser. No Oracle software is needed to build or run the unit tests.

```bash
just build         # EXPLAIN parser bundle + debug build
just test          # cargo test: unit tests for SQL builders, parsing, RPC
just test-explain  # typecheck + test the TypeScript plan parser
just lint          # clippy -D warnings
just dev-install   # build + copy binary, manifest and parser into the Tabularis drivers folder
just repl          # local JSON-RPC REPL over stdio
```

### Live database tests

```bash
just demo-db                          # gvenzl/oracle-free:slim (system / oracle / FREEPDB1)
just live-test /path/to/instantclient # tests/live_db.rs against the container
```

CI runs the same test against an Oracle Free service container with the Linux Instant Client.

### Manual JSON-RPC smoke test

```bash
echo '{"jsonrpc":"2.0","method":"get_tables","params":{"params":{"host":"localhost","port":1521,"database":"FREEPDB1","username":"system","password":"oracle"},"schema":null},"id":1}' \
  | ./target/debug/oracle-plugin
```

### Architecture

```text
src/
├── main.rs              # stdio JSON-RPC loop
├── rpc.rs               # method routing + response helpers
├── dispatch.rs          # per-tab ordering, worker pool and deadlines
├── client.rs            # connect-string building, session cache, query/execute
├── settings.rs          # initialize-time settings (Instant Client location)
├── models.rs            # ConnectionParams
├── error.rs             # PluginError (incl. friendly DPI-1047 hint)
├── handlers/            # metadata / query / explain / crud / ddl
└── utils/               # identifiers, pagination, SQL classification
explain/                 # TypeScript plan parser (plugin IIFE + npm package)
```

## Native routine debugging

The optional `routine_debug: 1` capability implements the host's versioned
debugger RPC. It requires a Tabularis build with routine-debugger support;
older hosts ignore the capability. Normal SQL/query connections are unaffected.

The first supported targets are standalone procedures and functions with scalar
NUMBER/character IN, INOUT, OUT and return values where DBMS_DEBUG is available.
It has been validated on Oracle 23ai and 26ai; DBMS_DEBUG also exists on 19c,
but that version is untested. Packaged overloads, collections, objects, dates
and variable assignments are outside this first implementation and fail with an
explanation during preview. Variable watches accept scalar identifiers only.

The routine must already be valid and compiled with debug information. The
account needs DEBUG CONNECT SESSION, EXECUTE on the target and DEBUG access to
it: it owns the routine, holds the object DEBUG privilege, or has DEBUG ANY
PROCEDURE. Preview refuses targets without DEBUG access, because Oracle would
run them to completion without ever stopping; as a backstop, Start aborts if no
native breakpoint can be armed in the target.
The debugger never grants privileges, compiles routines or installs helpers.
Oracle deprecates [DBMS_DEBUG](https://docs.oracle.com/en/database/oracle/oracle-database/19/arpls/DBMS_DEBUG.html);
deployment policies may disable it. No inbound JDWP port or Java debugger is used.

Start is explicit and stops at the selected routine entry. Dedicated target and
controller connections keep step, breakpoints, stack, scalar watches and stop
separate from the ordinary autocommit cache. Inputs are bound values. Starts are
deduplicated, including failed/uncertain starts; changing source requires a new
preview, and a preview starts at most once. Stop, RPC cancellation of a
start/continue/step, stdin EOF and an abandoned-session lease (120 seconds
while running, 30 minutes while paused at a stop)
interrupt execution and release both connections. Ordinary SQL requests run on
a separate worker pool, so a query blocked on a row lock held by a paused
target never delays Stop. Native target timeouts
use abort-on-timeout, never resume-on-timeout.

Execution, transaction outcome and resource release are reported independently.
Remaining uncommitted work is rolled back during cleanup, but routines can
COMMIT, run DDL/autonomous transactions or cause external effects. The overall
transaction outcome therefore remains conservatively unknown. Numeric values
and OUT/return values are text to preserve precision; missing native information
is reported as unavailable/partial/stale rather than fabricated.

`tests/live_debugger.rs` exercises the real stdio binary against the CI Oracle
Free service, recording database/client versions and checking normal completion,
exceptions, all step modes, breakpoints/watches, OUT/return values, duplicate
start, concurrent stop, EOF, rollback and absence of native target/controller
sessions. Run it against a **disposable database**: the fixture explicitly creates
and removes its own test account, grants and routines using the configured admin.

```bash
ORACLE_TEST_HOST=127.0.0.1 ORACLE_CLIENT_LIB_DIR=/path/to/instantclient \
  cargo test --test live_debugger -- --test-threads=1 --nocapture
```

## Contributing

Pull request titles follow [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, ...), and CI checks them. Add one `prerelease:alpha`, `prerelease:beta`, `prerelease:rc` or `prerelease:stable` label so the version-suggestion job can compute the next tag.

Releases are cut by pushing a `v*` tag whose version matches `.tabularium`, `Cargo.toml` and `explain/package.json`. The release workflow builds all five platforms, publishes the GitHub release with the `.tabularium` manifest as a standalone asset, and publishes `@tabularis/explain-oracle` to npm from the same tag.

## Changelog

See [CHANGELOG.md](CHANGELOG.md).

## License

Apache-2.0

### Recovering npm publication

If desktop assets were published but the npm parser publish failed, first verify
that the package's npm Trusted Publisher authorizes `TabularisDB`, repository
`tabularis-oracle-plugin`, workflow `release.yml`, without an environment name.
Then run:

```bash
gh workflow run release.yml --ref main -f release_tag=v0.1.1
```

The manual run validates and tests the source at that exact tag, then publishes
only the missing parser version. It skips versions already present on npm and
neither rebuilds nor replaces the published desktop assets. Tag-triggered runs
continue to build and publish all platforms and the parser together.
