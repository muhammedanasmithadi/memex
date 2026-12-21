# Data-model decisions (resolved 2026-12-20)

Four open data-model questions from the data-model subagent review. Resolutions,
with the doc grounding:

1. **Confidence on derived (same-claim) rows: keep the row's own confidence.**
   `claim_key` is the claim identity (api.md: "claim identity, NOT unique");
   the same-claim path creates a new row under `<key>~N` with the *same*
   `claim_key` (api.md: "same-claim — old row untouched; new observation under
   `<key>~N` with the *same* `claim_key`"). Nothing in the docs says derived
   rows inherit the parent's confidence, so each row keeps its own
   (`--confidence`, default 0.5/0.6 per CLI default).

2. **claim_key lineage: shared; topic_key stays unique per row.**
   Same-claim rows share the parent's `claim_key`; supersede carries
   `claim_key` forward (api.md: "supersede … `claim_key` carried forward").
   `topic_key` remains the unique human key (derived keys are `<key>~N`).

3. **tx_* semantics: keep tx_from/tx_to; do not drop them for created_at/status.**
   kg-provenance.md: "`tx_from = created_at`"; supersede sets `tx_to` on the
   victim (api.md: "`supersede` — old row closed (`tx_to`, `status='superseded'`)").
   `tx_to` NULL = still current.

4. **derived_from → graph + materialized trust.**
   Keep the `derived_from` column, materialize it as a `fact_links` edge
   (rel='derived_from', from derived row to parent), and have the derived
   row inherit the parent's `trust`.

Implementation (Rust, `src/main.rs`):

- same-claim/supersede with no explicit `--claim-key`: the new row's
  `claim_key` is taken from the existing (victim) row; the victim's
  `claim_key` is backfilled if NULL (write_fact_inner).
- `write_fact_inner`: when `derived_from` is set, the child's `trust`
  becomes the parent's `trust` if the child would otherwise be `self`.

Verified on a DB copy: same-claim shares `custom/claim-1`; supersede carries
it forward; `--derived-from 680` (untrusted parent) produced a child row
with `trust='untrusted'` plus a `derived_from` link edge.
