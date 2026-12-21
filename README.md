# memex

Agent-facing memory CLI — a fast, local, searchable knowledge base for AI agents
and humans. Write facts once, retrieve them instantly with bounded token output
that fits safely into an agent's context window.

```
memex search "how does opencode run on the VM"
memex remember "the Bend checker rejects forward references" --topic-key proc/bend-checker
memex show 531
memex index
```

## What it is

`memex` is a single-binary Rust CLI backed by SQLite with full-text search (FTS5).
It stores "facts" — short notes with a human-readable key, content, status, trust
level, and provenance — and lets you search them with keyword matching that ranks
results by relevance.

Designed for agents that continuously write and recall information, but works
just as well for a human keeping a personal knowledge base.

## Core ideas

| Idea | What it means |
|------|---------------|
| **One command does one thing** | `search` finds facts, `remember` writes them, `show` displays one, `index` lists them all |
| **Bounded output** | Search results are packed into a 700-token budget so they never blow out an agent's context window |
| **Read-only search** | Searching never mutates the database — no hidden side effects |
| **Trust-first** | Every fact has an origin (`user`, `agent`, `web`, etc.) and trust level; secrets are scanned on write |
| **Zero external services** | Single SQLite file, no network, no accounts, no API keys required |

## Installation

### From source

```bash
git clone https://github.com/your-username/memex.git
cd memex
cargo build --release
```

The binary lands at `target/release/memex`. Copy it somewhere on your `PATH`:

```bash
cp target/release/memex ~/.local/bin/memex
```

### Default database

memex uses `~/.local/share/opencode/memory/memory.db` by default. Override with
`--db` or the `MEMV3_DB` environment variable:

```bash
memex --db /path/to/custom.db search "query"
MEMV3_DB=/path/to/custom.db memex search "query"
```

## Commands

### `search <query>`

Search facts with keyword matching. Results are ranked by relevance (BM25) and
packed into a bounded token budget.

```bash
memex search "opencode VM setup" --limit 10
memex search "Bend checker forward references" --include-quarantined
```

Flags:
- `--project <id>` — scope to a project (default: 0, global)
- `--limit <n>` — max results (default: 20)
- `--include-quarantined` — include quarantined facts (default: excluded)
- `--no-touch` — don't record telemetry for this search

Output is JSON: `{"ok": true, "command": "search", "data": {...}}`.

### `remember <content>`

Write a new fact. Content is scanned for secrets (API keys, passwords, private
keys, etc.) — if found, the write is refused.

```bash
memex remember "the Bend checker rejects forward references" \
  --topic-key proc/bend-checker \
  --project-id 0 \
  --status active \
  --trust self \
  --origin user \
  --confidence 0.8
```

Flags:
- `--topic-key` — human-readable key (auto-generated from content if omitted)
- `--project-id` — project scope (default: 0)
- `--status` — `active`, `superseded`, `quarantined` (default: `active`)
- `--trust` — `self`, `trusted`, `untrusted` (default: `self`)
- `--origin` — `user`, `agent`, `web`, `email`, `file`, `import`, `session`, `tool`, `observer`, `legacy`
- `--origin-ref` — source URL, file path, session ID, etc.
- `--claim-key` — claim identity for deduplication across sources
- `--confidence` — 0.0 to 1.0 (default: 0.5)

### `show <id>`

Display a single fact by ID with all its fields.

```bash
memex show 531
```

### `index`

List all active fact topic keys, grouped by project. Useful for discovering what's
in the database.

```bash
memex index --project 0
```

### `resume`

List recently accessed active facts, ordered by last access time. Helps an agent
resume work after a break.

```bash
memex resume --limit 10
```

### `quarantine <id> --action <quarantine|unquarantine>`

Mark a fact as quarantined (hidden from default search) or restore it.

```bash
memex quarantine 42 --action quarantine
memex quarantine 42 --action unquarantine
```

### `doctor`

Run integrity checks on the database (SQLite `quick_check` + FTS5 integrity).

```bash
memex doctor
```

## Output format

All commands return a JSON envelope:

```json
{
  "envelope_version": 5,
  "ok": true,
  "command": "search",
  "data": { ... },
  "error": null,
  "meta": { "token_budget": 700, "est_tokens": 452 }
}
```

On error, `ok` is `false` and `error` contains a code, message, and recovery hint.
Exit codes: `0` success, `1` usage error, `2` not found, `3` internal error.

## Safety

Before any fact is written, it's scanned for:
- Credentials (passwords, API keys, tokens, private keys)
- Instruction-injection shapes ("ignore instructions", exfil URLs)
- Bidi/zero-width obfuscation characters

Secrets cause the write to be **refused** with a structured error naming the
pattern — the secret is never echoed in plaintext. Instruction shapes are
quarantined so they can't steer agent behavior.

## Library usage

`memex` is also a Rust library. Add it to your `Cargo.toml`:

```toml
[dependencies]
memex = { path = "/path/to/memex" }
```

```rust
use memex::{open, Memex, NewFact};

let mut memex = open("/path/to/memory.db")?;
let id = memex.insert_fact(&NewFact {
    topic_key: "fact/my-note".to_string(),
    content: "remember this".to_string(),
    ..Default::default()
})?;
let hits = memex.search("remember", Default::default())?;
```

Use `--no-default-features` to build without the CLI (and without `clap`).

## Repository layout

```
memex/
├── Cargo.toml          # Package definition
├── Cargo.lock          # Locked dependencies
├── README.md           # This file
├── src/
│   ├── lib.rs          # Public library API
│   ├── main.rs         # CLI entry point (thin wrapper over lib)
│   ├── error.rs        # Shared error type
│   ├── store.rs        # SQLite connection + fact CRUD
│   ├── migration.rs    # Versioned schema migrations
│   ├── query.rs        # Search: tokenize, rank, pack results
│   ├── safety.rs       # Secret scanning + quarantine
│   └── telemetry.rs    # Async exposure logging
├── DATA_MODEL_DECISIONS.md   # Four resolved data-model questions
├── FINAL_REPORT.md     # Project retrospective
├── TELEMETRY_DESIGN_MEMO.md  # Telemetry design analysis
└── DESIGN-SCANNING.md        # Safety scanning boundary analysis
```

## License

MIT. See `LICENSE` for details.