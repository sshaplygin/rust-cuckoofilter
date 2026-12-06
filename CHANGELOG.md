# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](http://keepachangelog.com/en/1.0.0/)
and this project adheres to [Semantic Versioning](http://semver.org/spec/v2.0.0.html).

## Unreleased

- Add `try_add_hashed_with_rng`, which inserts a precomputed hash with evictions that draw from a caller-supplied RNG (`G: Rng + ?Sized`) instead of the stored one. On failure it restores buckets and length; rolling back the RNG is left to the caller, who discards the state it reached. It shares one insertion implementation with `add`, `try_add`, `try_add_hashed` and `test_and_add`, so all of them draw the starting-bucket `bool` and then one slot offset per eviction in the same order, and nothing when a candidate bucket has a free slot.
- Remove the `R: RngCore` bound from every method and constructor that does not draw from the stored RNG, and from `From<&CuckooFilter<H, R>> for ExportedCuckooFilter`. A filter can now be built with `()` as its RNG, for example `CuckooFilter::<H, ()>::with_config_and_rng(capacity, bucket_size, max_kicks, ())` or `from_bytes_with_rng(.., ())`, and keep its RNG state elsewhere. With `ChaCha8Rng`, this lets an embedding store a 16-byte word position per filter instead of the 312-byte RNG and create the RNG only for insertions that need evictions.
- `ItemHash::random_index` accepts unsized RNGs (`R: Rng + ?Sized`).
- Add `CompactCuckooFilter<H>`, which stores only the fingerprint buffer and the item count (24 bytes on 64-bit targets; `CuckooFilter<H, ()>` is 40). The caller passes the bucket size to every method that reads or changes buckets, and the bucket size, eviction limit and an RNG to `try_add_hashed_with_rng`. It has `with_config`, `allocation_size`, `from_bytes`, `from_export`, `hash_item`, `contains`, `contains_hashed`, `count_hashed`, `delete`, `delete_hashed`, `try_add_no_evict_hashed`, `try_add_hashed_with_rng`, `as_bytes`, `realloc_buckets`, `bucket_count`, `len`, `is_empty`, `memory_usage`, `clear` and `export`. An eviction limit of 0, or a bucket size outside 1..=255 or larger than the slot count, makes `try_add_hashed_with_rng` return `InvalidConfiguration` without drawing from the RNG; the other methods panic on a bucket size of 0 or above the slot count.
- `CuckooFilter` and `CompactCuckooFilter` share private functions for allocation sizing, buffer validation, lookup, counting, deletion, free-slot insertion, insertion with evictions and bucket reallocation. There is still one insertion implementation.
- Add tests that run a stored-RNG `CuckooFilter`, a `CuckooFilter<H, ()>` with a caller-supplied RNG and two `CompactCuckooFilter` callers in lockstep over 6,000 insertions with deletions in ten configurations (bucket sizes 1 to 255, 1 to 500 kicks), including failed insertions that evicted and rolled back, checking bucket bytes, length and RNG position after every step and lookups, counts and deletions at the end; and tests that `CompactCuckooFilter` construction, allocation sizes, buffer validation, export, reallocation and memory usage match `CuckooFilter`.
- Add tests that compare a stored ChaCha8 RNG with a word position restored for each eviction and with a caller-held `dyn RngCore`, over 4,000 insertions with deletions and failed insertions in eight configurations, checking bucket bytes, length and RNG position after every step; and tests that a failed insertion leaves buckets and length unchanged and that a free-slot insertion draws nothing.

### Compatibility with 0.2.1

- No behavior change. Existing methods consume the stored RNG exactly as before; the snapshot fixture (bucket bytes and RNG word position 34) is unchanged.

## valkey-cuckoo 0.2.1 — 2026-12-05

- Sample eviction slots as `u32` instead of `usize`. rand 0.8 draws a `u64` for a `usize` range on 64-bit targets and a `u32` on 32-bit targets, so 0.2.0 consumed a different number of RNG words and chose different slots depending on the pointer width. Filters with the same seed and operations now reach the same bucket bytes and RNG position on all targets.
- Add a unit test that pins the eviction offsets and RNG word position for a fixed seed, checked against a reference built from raw 32-bit words.

### Compatibility with 0.2.0

- On 64-bit targets, eviction choices and RNG consumption change after the first eviction. Snapshots saved by 0.2.0 still restore, but continuing insertion from them follows the new sequence, so a 0.2.0 and a 0.2.1 replica of the same filter diverge. On 32-bit targets the behavior is unchanged.
- The deterministic snapshot fixture is regenerated: same seed and items, new bucket bytes, RNG word position 34 instead of 291, and item 61 rejected instead of item 63.

## valkey-cuckoo 0.2.0 — 2026-09-19

- Add configurable bucket sizes and eviction limits with contiguous fingerprint storage.
- Add transactional `try_add`, restoring both buckets and independently cloned RNG state on failure.
- Add validated `from_export_with_rng`, RNG access, and allocation-size reporting for snapshot restoration and memory budgeting.
- Store fingerprints in `Box<[u8]>`; add zero-copy `as_bytes`, ownership-based `realloc_buckets`, and validated `from_bytes_with_rng` for persistence and active defragmentation. The exported byte layout is unchanged (100 marks an empty slot).
- Add reusable `ItemHash` and `hash_item`, `contains_hashed`, `count_hashed`, `try_add_hashed`, and `delete_hashed`. Counts include duplicate fingerprints and count coincident candidate buckets once.
- Add `try_add_no_evict_hashed` to fill a free candidate slot without allocation, eviction, or RNG consumption; failure leaves the filter unchanged.
- Add a fixed SipHash-1-3 / ChaCha8 snapshot fixture covering bucket bytes and RNG position, captured before the storage refactor, plus regression tests for the new APIs.
- Update the C wrapper to handle the new error variants explicitly and add a dedicated C ABI check in CI.

### Compatibility with 0.1.0

- `CuckooError` gains `InvalidConfiguration` and `InvalidExport`; exhaustive matches must handle these variants.
- `From<ExportedCuckooFilter>` now requires `H: Hasher + Default` and panics for invalid snapshots. Use the explicit restoration methods to receive a `Result` instead. Valid default-bucket snapshots retain their byte layout.
- The legacy `add` method retains its behavior of dropping an existing fingerprint when insertion fails. Use `try_add` or `try_add_hashed` for rollback, with an RNG whose clone has independent state.
- Exported snapshots still contain only fingerprints and length. Save the configuration and RNG state separately to resume deterministic insertion.

## valkey-cuckoo 0.1.0

- Initial independent fork of `cuckoofilter` 0.5.0, retaining its MIT license and `cuckoofilter` library name.
- Add generic RNG storage, `with_rng`, and `with_hasher_and_rng` for deterministic eviction with caller-supplied RNGs.
- Verify identical bucket states through successful and failed insertions with identically seeded ChaCha8 RNGs.
- Default filters retain `ThreadRng`, which makes them neither `Send` nor `Sync`.
- Export/import retains its existing data format and does not preserve RNG state.

## Upstream history

### [Unreleased]
### Changed
- Serde support is now behind the feature flag `serde_support` and is disabled by default.

## [v0.4.0] - 2018-04-1
### Added
- `ExportedCuckooFilter` adds the ability to serialize the memory map of a `CuckooFilter` via Serde; reducing communication overhead between nodes for example, or the ability to store the current state on disk for retrieval at a later time.
- Added a C interface for embedding this crate into other languages.
  The interface is an additional crate, located in the cabi/ subfolder.
### Changed
- add() now returns Result<(), CuckooError> instead of a bool, and returns a NotEnoughSpaceError instead of panicking
  when insertion fails.
- len() now returns usize instead of u64 to match std's data structures' len() functions.
- with_capacity() now takes an usize instead of an u64 to match std's data structures' with_capacity() functions.

## [v0.3.2]
### Added
- Filters now have a memory_usage() function that return how much bytes a given filter occupies in memory.
  Let's show how little memory the filters need for their capacity!
### Fixed
- Use std::collections::hash_map::DefaultHasher as replacement for std::hah::SipHasher as default hasher, as
  SipHasher is deprecated since Rust 1.13.
- The same part of the item hash was used for generating the fingerprint as well as the index positions. This means that
  equal fingerprints always had the same index positions, resulting in increased rebucketing and less items fitting in
  the filter.

[v0.4.0]: https://github.com/seiflotfy/rust-cuckoofilter/compare/v0.4.0...HEAD
[v0.4.0]: https://github.com/seiflotfy/rust-cuckoofilter/compare/v0.3.2...v0.4.0
[v0.3.2]: https://github.com/seiflotfy/rust-cuckoofilter/compare/v0.3.1...v0.3.2
