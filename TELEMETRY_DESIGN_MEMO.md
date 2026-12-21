# Memex telemetry architecture — design memo

**Subject:** Where telemetry (recording which facts an agent has seen) should live: a side effect of reads, an append-only log, an explicit command, or removed entirely.

**Status quo (v4.1):** `cmd_search` (main.rs:759) and `cmd_show` (main.rs:932) run `UPDATE facts SET last_exposed_at=..., exposure_count=exposure_count+1` every time they return rows, unless the caller passes `--no-touch`. `cmd_resume` orders recent facts by `COALESCE(last_exposed_at, updated_at)` (main.rs:990). `confirmed_use_count`, `last_confirmed_use_at`, and `last_verified_at` are inserted as 0/NULL (main.rs:1117) and are never written by any statement; no trigger exists. An append-only `recall.log` already exists (main.rs:146) and is read by `cmd_doctor` (main.rs:1517).

---

## First-principles test

Two rules decide the answer:

1. **A stored column must earn its keep.** If a column never appears in an `ORDER BY`, `WHERE`, or a consumer's decision, it is dead weight and should not be stored. Source: `exposure_count` is projected in `FactView` (main.rs:790) and emitted by `show` (main.rs:916), but no SQL in the binary orders or filters on it. It is display-only.
2. **A read must not mutate state.** `search` and `show` are read operations; making them write to the facts table breaks read/write separation and forces the caller to know about `--no-touch` to get a pure read.

Applied to the existing columns:
- `exposure_count`: fails rule 1 (never changes retrieval). Fails rule 2 (mutated on every read).
- `last_exposed_at`: passes rule 1 only for `resume` ordering; fails rule 2.
- `confirmed_use_count` / `last_confirmed_use_at` / `last_verified_at`: fail rule 1 entirely (never written, never read by logic).

---

## Option analysis

### A) Side effect of search/show (current)

**Read/write separation.** Violated. A "read" command opens a read-write connection and issues an UPDATE. The `--no-touch` flag exists only to let callers opt out of a side effect they did not ask for, which leaks the implementation detail into the CLI.

**Caching / replication / testing.** Read results cannot be safely cached: the same query issued twice produces different database state. Read replicas are unusable because reads require write access to the primary. Tests must reset telemetry state between runs or accept cross-test contamination from counter increments.

**Does it change retrieval?** `exposure_count` does not: `search` ranks by BM25 `raw` only (main.rs:640); `show` has no ordering. Only `last_exposed_at` affects behavior, and only in `resume`. So most of the stored telemetry buys nothing.

**Concurrency.** Every concurrent reader acquires a write lock to increment counters, serializing on SQLite's write path despite `busy_timeout` (main.rs:120). Each `UPDATE ... WHERE id IN (...)` is atomic per row, but read-heavy workloads contend with themselves.

**Simplicity for the caller.** Automatic but hidden. The caller cannot assume `search`/`show` are pure reads and must discover `--no-touch`.

### B) Append-only log (count exposures from recall.log)

**Read/write separation.** Partially restored for the database: reads no longer update `facts`. But `log_recall` is still a side effect of every read, now writing to a file instead of the DB. The append is cheap and non-blocking compared to a DB UPDATE.

**Caching / replication / testing.** DB reads become pure and cacheable; read replicas work. Tests no longer need to reset counter state. The downside is log-file pollution between test runs and the cost of parsing a growing log to derive counts.

**Does it change retrieval?** Same answer as A: `exposure_count` never changes retrieval. The additional problem is that the current log cannot answer "which facts were seen": `search` logs only the query string and row count (main.rs:763), not fact ids. `show` logs a topic key or `#id` (main.rs:939). To count per-fact exposures from the log, the log schema would have to change to record fact ids, and each read would still have to parse the log to materialize a count.

**Concurrency.** File appends are far cheaper than DB write transactions and do not serialize readers on the database lock. Appends from concurrent processes are not atomic without external locking, but contention is minimal.

**Simplicity for the caller.** Automatic and invisible, like A, but telemetry becomes eventually consistent (derived from log parsing) rather than a live column. Callers still cannot assume reads are side-effect free because `log_recall` runs on every search/show.

### C) Explicit separate command (`memex expose <id>`)

**Read/write separation.** Fully preserved. Reads are pure reads; recording exposure is an explicit write the caller initiates.

**Caching / replication / testing.** Best of the write-involving options: reads are cacheable, replicas work, and read-command tests need no telemetry setup. The expose command is tested in isolation.

**Does it change retrieval?** Still no: `exposure_count` never changes retrieval. Making exposure explicit forces the caller to confront that storing it changes nothing about what they get back. If the count is not used to rank or filter, an explicit command to increment it is ceremony without effect.

**Concurrency.** Contention exists only on explicit expose calls, not on every read.

**Simplicity for the caller.** Worse. The caller must remember to run `expose` after reading, and must know which ids to expose. This is the most burdensome option for the agent using the CLI.

### D) Removed entirely (computed on demand, not stored)

**Read/write separation.** Fully preserved. `search` and `show` are pure reads with no hidden mutation. The `--no-touch` flag and its associated UPDATE statements disappear.

**Caching / replication / testing.** Read results are deterministic with respect to database state, so they are cacheable. Read replicas work. Tests are simplest: no telemetry state to reset, no cross-test contamination.

**Does it change retrieval?** `exposure_count`: no effect (never used in logic). `last_exposed_at`: one effect — `resume` ordering (main.rs:990). Replacing it with `updated_at` (already the `COALESCE` fallback) keeps "recently active" semantics with no new column. `confirmed_use_*` / `last_verified_at`: no effect (already dead).

**Concurrency.** No reader takes a write lock; readers never contend with readers. This is the only option that eliminates read-write contention entirely.

**Simplicity for the caller.** Best. `search`/`show` are ordinary reads; no `--no-touch`, no `expose` command, no telemetry fields to interpret.

---

## Recommendation: Option D

Remove stored per-fact telemetry from the `facts` table and stop mutating the database on read. Drop the `exposure_count` and `last_exposed_at` columns (or stop projecting/maintaining them), stop projecting `confirmed_use_count`, `last_confirmed_use_at`, and `last_verified_at`, remove the UPDATE side effects from `cmd_search` and `cmd_show`, and remove the `--no-touch` flag. Order `resume` by `updated_at DESC` alone (the existing `COALESCE` fallback already falls back to `updated_at`).

**Justification.** Option A violates read/write separation and stores `exposure_count` although it never changes retrieval (verified: no ORDER BY/WHERE references it). Option B inherits A's read side effect (the log append still runs on every search/show) and cannot count per-fact exposures from the current log anyway, since `search` logs only the query string and row count. Option C adds caller burden for a count that changes nothing. Option D is the only choice that satisfies both first-principles rules: reads do not mutate, and no column is stored unless it affects behavior.

**Observability is preserved.** The append-only `recall.log` already records every recall with timestamp, query, count, and kind (main.rs:146), and `cmd_doctor` already reports on it (main.rs:1517). That log is the correct place for an audit trail of what the agent has seen; it is out of band from the facts table and does not mutate the DB on read. Keep it. Do not try to derive per-fact `exposure_count` from it — the log does not record fact ids for `search`, and parsing it at query time defeats the purpose.

## Disposition of confirmed_use_count / last_confirmed_use_at / last_verified_at

Remove all three. They are inserted as 0/NULL (main.rs:1117), never updated by any statement, and never consumed by any query. They are stored lies: the schema and `show` output imply they are tracked, but nothing ever writes them and no trigger exists (the task confirms no trigger is defined). If "confirmed use" or "last verified" is ever required, it should be introduced as an explicit, deliberate action with a trigger — not as silent zero columns. Until then, drop the columns and their projections from `FactView` (main.rs:792-794), `fetch_one` (main.rs:832), `fact_view_from_row` (main.rs:821-823), `cmd_show` output (main.rs:918-920), and `insert_fact_sql` (main.rs:1117).

## What changes if adopted (non-code summary)

- `search` and `show` become pure reads; `--no-touch` is removed.
- `resume` orders recent facts by `updated_at DESC` instead of `COALESCE(last_exposed_at, updated_at)`.
- `exposure_count`, `last_exposed_at`, `confirmed_use_count`, `last_confirmed_use_at`, `last_verified_at` are removed from schema and output.
- `recall.log` remains as the append-only audit stream, consumed by `doctor`.
- Callers gain cacheable, replica-safe reads with no hidden write path.
