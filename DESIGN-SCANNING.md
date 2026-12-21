# Design memo: where safety scanning belongs in memex

Status: proposal. Reviews current scanning in `src/main.rs` (`scan_text`, called from `cmd_remember`) and decides where enforcement lives. No code is written here; this is the behavioral spec for any implementation.

## 1. What secret detection protects (threat model)

memex is a local SQLite memory DB at `~/.local/share/opencode/memory/memory.db` (624 facts in the live DB), unencrypted at rest, with backups, an audit table, and a recall log. Agents write facts autonomously (`--origin agent|tool|web|email|file|import`), and agents read facts back into their own context via `search`/`show`. A secret stored in a fact persists until someone deletes the row, survives backups, travels with the DB file, and can be recalled into an agent prompt that an LLM acts on.

Secret detection therefore protects against **persistence**: credentials, keys, and tokens living in an unencrypted local file that gets backed up, synced, and re-read by agents. It does not protect against memory dumps, swap, keyloggers, the user reading their own DB, or network sniffing. It is a persistence control, not a boundary control, and it only works at the write path — once a secret is in a row, scanning cannot un-write it.

## 2. The options

### A) Embedded in `remember` (current state)

`scan_text()` runs inside `cmd_remember`, before insert. Ten secret patterns cause an immediate refusal (exit code 5, `refused_secret`; the envelope `detail` lists pattern names and byte spans). Four instruction patterns produce warnings only and do not block. The scanned, ANSI-stripped, bidi/zero-width-stripped text is what gets stored. Metadata fields (`topic_key`, `origin_ref`, `source_ref`) are scanned too. Refused secrets are never written; the refusal is audited ("drop") and the user is told to store a keyring pointer instead.

- **User agency:** partial. The error names the matching pattern and span, so the user knows *what* matched, but not *why* the rule exists or how to fix it beyond "use a keyring pointer." Refusal is implicit and automatic — there is no override, no "store anyway," no review queue.
- **Separation of concerns:** weak. The CLI is simultaneously a memory writer and a security enforcement point. The scanning block (~60 lines including pattern lists, one unit test) is coupled to `cmd_remember`; patterns cannot be reused by `handoff`, `import`, or a future API without copying code.
- **False positives:** no appeal path. A fact that mentions "password = hunter2" in a policy document is refused outright; nothing enters the DB, so there is nothing to promote later. The existing `quarantine` command cannot help, because refused rows never exist.
- **Write vs read time:** write-time only, at a single entry point. `handoff` writes facts without scanning; secrets can enter through any future writer. Patterns are evaluated once at write and never re-checked as they evolve.
- **What it protects:** persistence of plaintext secrets through `remember` only — a narrow choke point in an agent-facing tool where most writes may come from agents.

### B) Separate preflight tool (`memex-scan <text>`)

A standalone command that scans text and reports findings (secret hits, instruction shapes, stripped characters) as structured output, exit code 0, no enforcement. `remember` stops calling `scan_text` entirely; the caller decides whether to proceed.

- **User agency:** high. The caller sees every hit and decides.
- **Separation of concerns:** strong on paper — scanning is its own command. But enforcement vanishes: `remember` becomes a pure write tool with no guard, so a careless or compromised caller stores secrets without impediment. For an agent-facing CLI, the caller is often an agent, and agents are the exact actors instruction-injection targets. Advisory-only security is no security.
- **False positives:** best handled — nothing is blocked, so nothing needs an appeal. But the cost is that secrets the caller ignores enter the DB unchecked.
- **Write vs read time:** write-time preflight only.
- **What it protects:** only callers who choose to heed the report. By itself it protects nothing in the DB.

### C) At the ingestion/trust boundary before facts enter the DB

Scanning is centralized in one guard layer that every writer funnels through (`remember`, `handoff`, `import`, any future command). The guard returns a structured verdict — allow, quarantine, or refuse — and the writer persists only what the verdict permits. The trust decision (active vs quarantined vs refused) happens at the boundary, not scattered across commands.

- **User agency:** high with a review path. Refusals name the pattern and are audited; quarantine gives the user something to inspect and promote or reject (`quarantine list/promote/reject` already exists). False positives have an appeal: the row sits in quarantine, not in oblivion.
- **Separation of concerns:** strong. `remember` is a writer; the guard is the security tool; they communicate through a verdict. Adding a writer does not mean adding scanning logic to it.
- **False positives:** appeal via quarantine + promote. A suspicious-but-innocent fact is stored but not active; a human reviews it. Secrets still refuse (plaintext secrets should not persist), with the keyring-pointer hint.
- **Write vs read time:** write-time at insertion, covering every ingestion path. Read time stays pure recall — no redaction or scanning on `search`/`show`, which would be output censorship, a different feature.
- **What it protects:** persistence of secrets across all writers, plus instruction-injection shapes that would otherwise steer agent behavior from stored facts.

### D) Not in the CLI at all (user's responsibility)

No scanning, no refusal, no warnings.

- **User agency:** total — and total responsibility.
- **Separation of concerns:** absolute.
- **False positives:** none; false negatives: all of them.
- **Write vs read time:** n/a.
- **What it protects:** nothing. Credentials persist in backups and agent context indefinitely. Because memex accepts writes from agents and tools autonomously, "the user's responsibility" is not a real option: an agent cannot be responsible, and a user cannot review every agent write in real time.

## 3. Comparison

| Criterion | A (embedded) | B (preflight) | C (boundary) | D (none) |
|---|---|---|---|---|
| User agency | partial; no override | high; nothing blocked | high; quarantine appeal path | total; total risk |
| Separation of concerns | weak | strong, but unenforced | strong and enforced | absolute |
| False positive appeal | none | n/a (nothing blocked) | quarantine + promote | n/a |
| Write vs read time | write, one path | write, advisory | write, all paths | n/a |
| What it protects | secrets via `remember` | nothing by itself | secrets via all writers | nothing |

## 4. Recommendation: C — ingestion/trust boundary

Put scanning at the ingestion boundary, behind a single guard layer that every writer calls. `cmd_remember` (and `cmd_handoff`, and any import path) becomes a thin writer that submits content to the guard and acts on the verdict:

- **Secret hit → refuse.** Do not persist plaintext credentials. Return the structured hit detail (pattern names, spans), log an audit "drop," and tell the caller to store a keyring pointer instead. No override: a plaintext secret in the DB is the failure mode the guard exists to prevent. Exit code 5 stays.
- **Instruction-injection shape → quarantine, not warning.** Store the fact with status `quarantined` and trust `untrusted` so it cannot drive agent behavior until reviewed. `quarantine promote/reject` is the appeal path. This upgrades today's non-blocking warnings into an enforceable trust decision.
- **Everything else → allow**, active or quarantined by origin as today (user/agent/session/observer → active; import/tool/web/email/file/legacy → quarantined).

Keep the verdict structured (JSON in the envelope `detail` or a dedicated scan output) so callers — human or agent — can read *why* a write was refused or quarantined and which pattern matched. Never refuse silently.

Keep scanning write-time only. `search` and `show` return stored content unchanged; redaction at read time is a separate product decision with its own consistency problems (a fact safe at write may become sensitive later, and vice versa, but fixing that at read time rewrites history the caller asked for).

## 5. Bidi and zero-width characters: automatic at scan, never silent at storage

Current behavior strips bidi/zero-width/BOM/control characters from `clean` before scanning and storage, then warns about the count. Two problems:

1. Silent storage transformation changes the user's content. The stored row no longer matches what was typed; `content_hash` (used for dedup) is computed on the altered text, so two identical submissions diverge if one contains an invisible character. RTL readers (Hebrew, Arabic) and legitimate zero-width joiners lose characters without consent.
2. Stripping only at scan time is the right place for *detection*: zero-width and bidi characters are classic obfuscation for secret and injection patterns, so the scanner must see normalized text.

Recommendation: strip automatically for the **scan input only** (detection robustness), store the **original bytes verbatim**, and always disclose in the response metadata when characters were dropped or normalized. Do not add a flag to disable scan-time stripping — that is an evasion hole — but do not mutate stored content silently. If a caller wants verbatim storage with no normalization, that is a separate storage mode, not a scanner option.

## 6. What changes (behavioral spec, no code yet)

- `scan_text` moves out of `cmd_remember` into a guard function called by every writer; `scan_text` returns a verdict, not just a cleaned string.
- `remember` refuses secrets (exit 5, as now) but surfaces pattern names and spans in the envelope `detail`; keeps the keyring-pointer hint.
- Instruction patterns promote content to `quarantined`/`untrusted` instead of warning-and-allow; `quarantine promote/reject` is the review/appeal path.
- Metadata fields keep being scanned at the boundary.
- Bidi/zero-width stripping is scan-time normalization; original content is stored; drops are disclosed in metadata.
- `handoff` and any future writer route through the same guard.

Open questions for the next review: whether `quarantine promote` should require re-scanning (patterns evolve), and whether secrets stored before this change need a one-time sweep of the existing 624 facts.
