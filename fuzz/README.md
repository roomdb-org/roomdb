# Fuzzing the SQL parser, binder and storage decoders

This crate holds four [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) targets: two for
`roomdb-sql`, and two for the byte-level decoders in `roomdb-storage`. It is outside the RoomDB
workspace (the root `Cargo.toml` lists it in `exclude`, and this crate has its own empty
`[workspace]`), so `cargo test --workspace` does not build it and `libfuzzer-sys` is declared here,
not in the root `[workspace.dependencies]`.

| Target  | Input | Property |
|---------|-------|----------|
| `parse` | arbitrary bytes; non-UTF-8 input is skipped | `roomdb_sql::parse` never panics |
| `bind`  | arbitrary bytes; non-UTF-8 input is skipped | `parse`, then `bind` of each statement against a fixed in-memory catalog, never panics |
| `page`  | one control byte, then a page (zero-padded to its size) | `Pager`'s page decoder never panics: size check, CRC32C check, then `Node::decode` |
| `wal`   | one control byte, then a log file | recovery's log scan (`Wal::open`) never panics, `read_range` returns the same records it found, and the single-record reads (`Wal::read`, `Wal::record_in`) agree with the scan |

The `bind` catalog has `users`, `orders`, `tags` and `events`, with a plain, a unique and a
composite index. It is the same catalog as in `crates/roomdb-sql/tests/parser_fuzz.rs`. The
`Catalog` trait has no foreign key accessor, so foreign keys are exercised only by
`CREATE TABLE ... REFERENCES` input bound against those parents.

### How the storage targets reach the decoders

The decoders are crate-private. `roomdb-storage` has a `fuzzing` feature that compiles one module,
`src/fuzz_hooks.rs`, with five functions: `decode_page`, `seal_page`, `scan_log`, `seal_log` and
`read_records_singly`.
The feature is off by default, so the public API does not change. This crate enables it. The
functions take bytes and return errors for bad input.

Both targets use a control byte, the first byte of the input, to make the fuzzer reach past the
checksums:

- `page`: the low bits of the control byte pick the page size (4 KiB, 8 KiB, 16 KiB, 32 KiB or 64
  KiB). The top bit makes the target write a valid CRC32C before decoding. Without it, almost every
  input stops at the checksum.
- `wal`: bit 0 makes the target write a valid CRC32C into each complete frame before the scan.
  Without it, the scan stops at the first frame. The single-record reads run on every input, after
  the scan. `read_records_singly` reads the base record with `Wal::record_in`, the path that reads
  a frame with no end-of-log guard, so a damaged length reaches `read_frame_at` even when the scan
  has stopped.

## Running

cargo-fuzz needs a nightly toolchain. The repository pins stable in `rust-toolchain.toml`, so name
nightly explicitly. Run from the repository root:

```sh
cargo install cargo-fuzz            # once
cargo +nightly fuzz run parse -- -max_total_time=60
cargo +nightly fuzz run bind -- -max_total_time=60
cargo +nightly fuzz run page -- -max_total_time=60
cargo +nightly fuzz run wal -- -max_total_time=60
```

`cargo fuzz` builds with optimizations and AddressSanitizer by default. A crash is written to
`fuzz/artifacts/<target>/`; replay it with `cargo +nightly fuzz run <target> <file>`, then add a
regression test that replays the exact input. For `parse` and `bind` the test goes in
`crates/roomdb-sql/tests/parser_fuzz.rs`. For `page` and `wal` it goes in
`crates/roomdb-storage/tests/decode_fuzz.rs`, with the bytes copied in as a constant.

Do not use `--dev` (an unoptimized build) for long runs: in an unoptimized build, about 17
parenthesized tables (`SELECT * FROM ((((...users))))`) or 20 nested derived tables overflow a
2 MB stack inside sqlparser before its recursion limit refuses them. Optimized builds refuse them
with "statement is nested too deeply".

## Corpus

```
fuzz/corpus/parse/   seed corpus for the parse target
fuzz/corpus/bind/    seed corpus for the bind target
fuzz/corpus/page/    seed corpus for the page target
fuzz/corpus/wal/     seed corpus for the wal target
```

Each `parse` and `bind` file holds one SQL statement. `<script>-NNN.sql` files are the statements
and queries of `crates/roomdb-sql/tests/slt/<script>.slt`, in order, without duplicates.
`seed-NNN.sql` files are the `SEEDS` list of `parser_fuzz.rs`, which bind against the fixed
catalog.

The `page` and `wal` seeds are hand-written byte layouts, named `valid-*.bin` and `corrupt-*.bin`.
A valid seed is well formed once its control byte is applied: the `page` seeds are leaf and internal
node pages at 4 KiB, 8 KiB, 16 KiB and 64 KiB, and the `wal` seeds are logs with `Begin`, `Op`,
`Update`, `Checkpoint`, `FullPage`, `Clr`, `Compensate`, `Commit` and `Abort` records. A corrupt seed is
refused or stops the scan: a bad checksum, an unknown node or record type, a count or length past
the end, a bad magic, a bad presence flag, trailing bytes, or a truncated frame. `corrupt-huge-length.bin`
is an unsealed log whose first frame claims 0xFFFF_FFF0 bytes. Its length must be refused against
the bytes left in the log, before the reader allocates.

libFuzzer adds the inputs it finds to these directories during a run. Those files have hash names
and are not seeds. Commit only the ones worth keeping, and only after checking that they add
coverage.

## The stable fuzz tests

Each target has a stable proptest form that runs in every `cargo test`, with no nightly:

- `crates/roomdb-sql/tests/parser_fuzz.rs` covers `parse` and `bind`: arbitrary text, token
  sequences, mutated seed statements, and deep nesting, 512 cases each. For a longer run:

  ```sh
  PROPTEST_CASES=50000 cargo test -p roomdb-sql --test parser_fuzz
  ```

- `crates/roomdb-storage/tests/decode_fuzz.rs` covers `page` and `wal`: arbitrary bytes, node-shaped
  pages, well-formed and damaged log frames, and the base LSN near `u64::MAX`. It also replays the
  input the `wal` target crashed on, and the huge-length seed. The hooks it calls need the `fuzzing` feature, which the
  crate's own dev-dependencies turn on, so a plain `cargo test` runs it.
