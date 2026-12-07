# 097 — Phase and long-section INFO announcements

## Goal

Make the `tracing::info!` stream announce the start and completion of every meaningful phase and
substep. Long filesystem / compression / hashing work must not leave a silent gap.

Outer phases announce only `starting …` / `… done`. Numeric progress belongs inside substeps.
In particular, `place` and `placement_prologue` keep their counters in the substep that does the
work; the outer phase does not carry total / processing / pending.

## Conventions

- Start: `starting {label}: total {total}, processing {processing}, pending {pending} {unit}`.
- Done: `{label} done: total {total}, done now {done_now}, done previously {done_previous}, {errors} error(s) {unit} in {elapsed}`.
- Keep units explicit (`entries`, `bytes`, `out_tree rows`, `directory rows`, `parent rows`).
- Where a phase has no truthful “done previously” counter, use `0` rather than inventing one.
- Do not add log-string tests. Validation is compile + existing test suites + one small manual run.
- No new abstraction unless variable routing becomes noisy. Counters stay local to the substep.

## Archive phases

- `inventory`: keep source-count start; done counts entries (`processed`, `count_entries`).
- `hash`: add done on `pending == 0`; done reports `completed` and `already_hashed`.
- `filter`: shared completion in `common/filter.rs` becomes `filter done`; fast path included.
- `dedup`: add done on no-groups / no-work early returns; report phase position as previous.
- `sparsify`: add start/done for disabled and pending-zero paths.
- `stage`: add start/done for the default DB-only path; use workload/pending.
- `archive`: announce before the initial manifest write; add queue-ready line; final done reports
  bytes done now vs previously.
- `bypass archive`: mirror the archive start/done and finalization steps.

## Extract phases

- `filter`: add start; shared `filter done` line.
- `rehash`: add done on pending-zero.
- `placement_prologue`: outer start/done only; substeps carry counts:
  - `populate_new_names`
  - `populate_out_tree_abs`
  - `populate_out_tree_rel`
  - `ensure_parent`
  - `strip_common_prefix`
  - `prepare_hardlink_canonicals`
- `place`: outer start/done only; remove the outer status-count helper. Substeps carry counts:
  - clearing the extraction target
  - `prepare_extraction_dir`
  - `copy_canonicals_to_source`
  - `materialize_link_tree`
  - `materialize_files` / `materialize_hardlinks` / `materialize_others` (via `materialize_loop`)
  - `cleanup_stage`
- `permissions`: add start; fix done now / done previously (current pending-as-processed bug).
- `cleanup`: add start/done in `common/cleanup.rs`; also for `reset_workdir`.

## Archive finalization and footer

- `end_session`: drop `Finishing up session...`; add session-finalization and compression-stream
  start/done.
- `append_snapshot`: start/done with total bytes.
- Pre-footer checkpoint: start/done.
- `archive_footer::write_footer`: announce DB snapshot read, xz compression, archive hash, DB hash,
  trailer write, and final sync.
- `archive_footer::read_footer`: announce catalog extraction and decompression.
- `archive_footer::has_valid_footer`: announce the presence check (behavior unchanged).
- `archive_footer::verify_archive_integrity`: announce archive-content hash start/done.
- `archive_footer::verify_footer`: announce the `check` command’s two hash passes and verdict.

## Integrity checks

Both `verify_after_phase` functions (archive and extract) announce:

- `starting integrity checks after `{phase}`: {n} checks`
- `integrity checks after `{phase}` done: {n} checks in {elapsed}`

On interrupt/error, log a stopped line instead of a done line.

## Other long sections

- `unarchive::ensure_bypass_catalog`: announce work-DB materialization.
- Bypass scan: announce start before walking the product directory.
- Tar scan: capture the pre-pass extracted count and report done-now vs done-previously.

## Validation

- `cargo check --workspace`
- `cargo test -p tar-dedup-lib --lib`
- `cargo test -p tar-dedup`
- Small manual archive/extract with `RUST_LOG=info --progress-mode none` to inspect ordering.
- `graphify update .`
