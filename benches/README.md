# Candidate benchmarks

This is the draft candidate list of benchmarks for Salsa (issue #494). It is a
list of candidate workloads, not an automatic benchmark runner; the runner is
the CodSpeed job in `.github/workflows/test.yml` using `codspeed-divan-compat`
(Divan). Benchmarks are registered in `Cargo.toml` and live under `benches/`.

Status values: `done` means a benchmark exists today, `candidate` means a
proposed workload we may want next.

## Microbenchmarks

| Candidate | What it measures | Status |
| --- | --- | --- |
| `input_create_many` | Creating many input structs across several batch sizes (page-size effects) | done (`creation.rs`) |
| `intern_distinct_many` / `intern_same_many` | Interning distinct vs repeated values inside a query | done (`creation.rs`) |
| `tracked_create_many` / `tracked_create_repeated` | Creating tracked structs with distinct vs identical identity fields | done (`creation.rs`) |
| `tracked_reuse_many` / `tracked_reuse_repeated` / `tracked_reuse_few` | Reusing tracked structs, including eviction pressure when only a few are reused | done (`creation.rs`) |
| `input_field_read_many`, `interned_field_read_many`, `tracked_field_read_many`, `untracked_field_read_many` | Reading a single field across many values of each Salsa struct kind | done (`field_access.rs`) |
| `cached_same_revision`, `cached_same_revision_supertype` | Cache hits on a memoized query, including supertype keys | done (`query_fetch.rs`) |
| `cold_execute` | First execution of a query with no memo | done (`query_fetch.rs`) |
| `deep_verify_memo`, `deep_verify_then_execute` | Deep validation of a memoized dependency chain, with and without downstream recomputation | done (`query_fetch.rs`) |
| `validate_high_durability` | Skipping validation when no input of a higher durability changed | done (`query_fetch.rs`) |
| `interleaved_query_and_field_reads_same_revision` | Mixed query fetches and field reads sharing a revision and dependency graph | done (`mixed_reads.rs`) |
| `accumulator` | Pushing and collecting values through an accumulator | done (`accumulator.rs`) |
| `fast_path`, `disabled_eviction`, `fast_path_and_sweep`, `fill_and_evict` | Per-hit cost, disabled-policy branch, capacity enforcement, and victim eviction across policies | done (`eviction.rs`) |
| `converge_diverge`, `converge_diverge_nested`, `acyclic_fixpoint_chain`, `infer_cycle`, `verify_cycle` | Cycle recovery and fixpoint iteration on a small dataflow analysis | done (`dataflow.rs`) |
| Tracked struct field mutation and re-read | `Setter` updates on tracked fields, plus the cost of validating the mutated struct in the next revision | candidate |
| Input mutation and durability downgrade | Changing an input, changing its durability, and the resulting validation and re-execution cost | candidate |
| Return-value representation | Comparing `returns(clone)` vs `returns(ref)` (and `#[returns(...)]` on fields) for large values | candidate |
| Parallel contention on one query | Multiple threads fetching the same cold or invalidated query key concurrently | candidate |
| Wide and deep invalidation | One input change invalidating a broad fan-out vs a long dependency chain | candidate |
| Database setup and storage growth | Creating a database, growing ingredient tables, and tearing the database down | candidate |
| Persistence round-trip | Serializing and deserializing a populated database behind the `persistence` feature | candidate |

## Larger benchmarks

| Candidate | What it measures | Status |
| --- | --- | --- |
| Tutorial `calc` compile and incremental recompile | End-to-end parse and type check of a `calc` program (`examples/calc`, `book/src/tutorial`), followed by single-line edits to a function body, adding a function, and introducing a type error; measures memo reuse and diagnostic recomputation | candidate |
| Dataflow fixpoint iteration | Simplified dataflow analysis with cyclic definitions, nested cycles, and acyclic chains | done (`dataflow.rs`) |
| `project_check_then_incremental` | Large initial working set followed by small incremental revisions; approximates checking a project and then editing a few files | done (`eviction_walltime.rs`) |
| `scan_resistance`, `one_hit_wonders`, `mixed_access`, `phase_change` | Eviction policy behavior under scans, one-shot keys, skewed popularity, and shifting popular sets across revisions | done (`eviction_walltime.rs`) |
| `parallel_fast_path` | Contention on the hot query-hit path with four synchronized workers | done (`eviction_walltime.rs`) |
| Workspace edit workload | Editing files across a simulated multi-crate workspace and recomputing only affected queries | candidate |
| Dependency graph and revision churn | Maintaining a changing dependency graph across many revisions with mixed insertions, deletions, and lookups | candidate |

## Running

Run individual targets with `cargo bench --bench <name>` (for example
`cargo bench --bench creation`). `eviction_walltime` requires the `rayon`
feature and `accumulator` requires the `accumulator` feature; both are enabled
by default. CodSpeed builds and runs the targets listed in
`.github/workflows/test.yml` in simulation, memory, and walltime modes.
