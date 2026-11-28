# Fuzzing the SQL parser and binder

This crate holds two [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets for
`roomdb-sql`. It is outside the RoomDB workspace (the root `Cargo.toml` lists it in `exclude`, and
this crate has its own empty `[workspace]`), so `cargo test --workspace` does not build it and
`libfuzzer-sys` is declared here, not in the root `[workspace.dependencies]`.

| Target  | Input | Property |
|---------|-------|----------|
| `parse` | arbitrary bytes; non-UTF-8 input is skipped | `roomdb_sql::parse` never panics |
| `bind`  | arbitrary bytes; non-UTF-8 input is skipped | `parse`, then `bind` of each statement against a fixed in-memory catalog, never panics |

The `bind` catalog has `users`, `orders`, `tags` and `events`, with a plain, a unique and a
composite index. It is the same catalog as in `crates/roomdb-sql/tests/parser_fuzz.rs`. The
`Catalog` trait has no foreign key accessor, so foreign keys are exercised only by
`CREATE TABLE ... REFERENCES` input bound against those parents.

## Running

cargo-fuzz needs a nightly toolchain. The repository pins stable in `rust-toolchain.toml`, so name
nightly explicitly. Run from the repository root:

```sh
cargo install cargo-fuzz            # once
cargo +nightly fuzz run parse -- -max_total_time=60
cargo +nightly fuzz run bind -- -max_total_time=60
```

`cargo fuzz` builds with optimizations and AddressSanitizer by default. A crash is written to
`fuzz/artifacts/<target>/`; replay it with `cargo +nightly fuzz run <target> <file>`, then add a
regression test that replays the exact input in `crates/roomdb-sql/tests/parser_fuzz.rs`.

Do not use `--dev` (an unoptimized build) for long runs: in an unoptimized build, about 17
parenthesized tables (`SELECT * FROM ((((...users))))`) or 20 nested derived tables overflow a
2 MB stack inside sqlparser before its recursion limit refuses them. Optimized builds refuse them
with "statement is nested too deeply".

## Corpus

```
fuzz/corpus/parse/   seed corpus for the parse target
fuzz/corpus/bind/    seed corpus for the bind target
```

Each file holds one SQL statement. `<script>-NNN.sql` files are the statements and queries of
`crates/roomdb-sql/tests/slt/<script>.slt`, in order, without duplicates. `seed-NNN.sql` files are
the `SEEDS` list of `parser_fuzz.rs`, which bind against the fixed catalog. libFuzzer adds the
inputs it finds to these directories during a run; commit only the ones worth keeping.

## The stable fuzz test

`crates/roomdb-sql/tests/parser_fuzz.rs` runs the same property under proptest in every
`cargo test`, with no nightly: arbitrary text, token sequences, mutated seed statements, and deep
nesting, 512 cases each. For a longer run:

```sh
PROPTEST_CASES=50000 cargo test -p roomdb-sql --test parser_fuzz
```
