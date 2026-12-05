use cuckoofilter::{CuckooError, CuckooFilter, ItemHash};
use rand::{RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::hash_map::DefaultHasher;

type Stored = CuckooFilter<DefaultHasher, ChaCha8Rng>;
type Positional = CuckooFilter<DefaultHasher, ()>;

const SEED: u64 = 42;

fn rng_at(position: u128) -> ChaCha8Rng {
    let mut rng = ChaCha8Rng::seed_from_u64(SEED);
    rng.set_word_pos(position);
    rng
}

/// A filter that stores only the ChaCha8 word position and creates the RNG
/// only when an insertion needs evictions, the way an embedding that keeps
/// many small filters would.
struct ByPosition {
    filter: Positional,
    position: u128,
    materialized: usize,
}

impl ByPosition {
    fn new(capacity: usize, bucket_size: usize, max_kicks: u32) -> Self {
        Self {
            filter: Positional::with_config_and_rng(capacity, bucket_size, max_kicks, ()).unwrap(),
            position: 0,
            materialized: 0,
        }
    }

    fn try_add_hashed(&mut self, h: &ItemHash) -> Result<(), CuckooError> {
        if self.filter.try_add_no_evict_hashed(h) {
            return Ok(());
        }
        self.materialized += 1;
        let mut rng = rng_at(self.position);
        let result = self.filter.try_add_hashed_with_rng(h, &mut rng);
        if result.is_ok() {
            self.position = rng.get_word_pos();
        }
        result
    }
}

/// A filter that keeps one live RNG outside the filter and passes it to every
/// insertion, through `dyn RngCore` to cover unsized RNGs. On failure the RNG
/// is restored from a copy, as `try_add_hashed` does for a stored RNG.
struct ByReference {
    filter: Positional,
    rng: ChaCha8Rng,
}

impl ByReference {
    fn try_add_hashed(&mut self, h: &ItemHash) -> Result<(), CuckooError> {
        let previous = self.rng.clone();
        let rng: &mut dyn RngCore = &mut self.rng;
        let result = self.filter.try_add_hashed_with_rng(h, rng);
        if result.is_err() {
            self.rng = previous;
        }
        result
    }
}

#[test]
fn external_rng_matches_stored_rng_through_evictions_and_failures() {
    let hashes: Vec<ItemHash> = (0..4000_u64).map(|item| Stored::hash_item(&item)).collect();
    for (capacity, bucket_size, max_kicks) in [
        (1, 1, 1),
        (32, 1, 8),
        (64, 2, 3),
        (100, 2, 20),
        (128, 4, 32),
        (256, 4, 1),
        (512, 8, 500),
        (300, 255, 5),
    ] {
        let mut stored =
            Stored::with_config_and_rng(capacity, bucket_size, max_kicks, rng_at(0)).unwrap();
        let mut by_position = ByPosition::new(capacity, bucket_size, max_kicks);
        let mut by_reference = ByReference {
            filter: Positional::with_config_and_rng(capacity, bucket_size, max_kicks, ()).unwrap(),
            rng: rng_at(0),
        };
        let (mut evicted, mut failures) = (0, 0);
        let mut accepted = Vec::new();
        for (item, h) in hashes.iter().enumerate() {
            let position = stored.rng().get_word_pos();
            let result = stored.try_add_hashed(h);
            assert_eq!(result.is_ok(), by_position.try_add_hashed(h).is_ok());
            assert_eq!(result.is_ok(), by_reference.try_add_hashed(h).is_ok());
            match result {
                Ok(()) => accepted.push(item),
                Err(_) => failures += 1,
            }
            if result.is_ok() && stored.rng().get_word_pos() != position {
                evicted += 1;
            }
            // Delete an accepted item after every seventh insertion so that
            // later insertions find free slots again after failures.
            if item % 7 == 6 {
                if let Some(old) = accepted.get(accepted.len() / 5).copied() {
                    accepted.retain(|&a| a != old);
                    assert!(stored.delete_hashed(&hashes[old]));
                    assert!(by_position.filter.delete_hashed(&hashes[old]));
                    assert!(by_reference.filter.delete_hashed(&hashes[old]));
                }
            }
            let step = (capacity, bucket_size, max_kicks, item);
            assert_eq!(
                stored.as_bytes(),
                by_position.filter.as_bytes(),
                "{:?}",
                step
            );
            assert_eq!(
                stored.as_bytes(),
                by_reference.filter.as_bytes(),
                "{:?}",
                step
            );
            assert_eq!(stored.len(), by_position.filter.len(), "{:?}", step);
            assert_eq!(stored.len(), by_reference.filter.len(), "{:?}", step);
            assert_eq!(
                stored.rng().get_word_pos(),
                by_position.position,
                "{:?}",
                step
            );
            assert_eq!(
                stored.rng().get_word_pos(),
                by_reference.rng.get_word_pos(),
                "{:?}",
                step
            );
        }
        let config = (capacity, bucket_size, max_kicks);
        assert!(failures > 0, "{:?}", config);
        // A one-slot filter can never relocate a fingerprint; every other
        // configuration succeeded through evictions. The position-only filter
        // created RNGs only for insertions that found no free slot.
        if capacity > 1 {
            assert!(evicted > 0, "{:?}", config);
        }
        assert!(by_position.materialized >= evicted);
        assert!(by_position.materialized <= evicted + failures);
        for (item, h) in hashes.iter().enumerate() {
            assert_eq!(
                stored.contains_hashed(h),
                by_position.filter.contains_hashed(h),
                "{:?}",
                (config, item)
            );
            assert_eq!(stored.count_hashed(h), by_position.filter.count_hashed(h));
        }
    }
}

#[test]
fn failed_external_insertion_leaves_buckets_and_length() {
    let mut filter = Positional::with_config_and_rng(64, 4, 16, ()).unwrap();
    let mut rng = rng_at(0);
    let mut item = 0_u64;
    let mut failures = 0;
    while failures < 20 {
        let h = Positional::hash_item(&item);
        let before = filter.as_bytes().to_vec();
        let len = filter.len();
        let position = rng.get_word_pos();
        let mut attempt = rng.clone();
        match filter.try_add_hashed_with_rng(&h, &mut attempt) {
            Ok(()) => rng = attempt,
            Err(error) => {
                failures += 1;
                assert!(matches!(error, CuckooError::NotEnoughSpace));
                assert_eq!(filter.as_bytes(), before.as_slice(), "item {}", item);
                assert_eq!(filter.len(), len, "item {}", item);
                // The caller's RNG did advance: rolling it back is the
                // caller's job, done here by dropping `attempt`.
                assert!(attempt.get_word_pos() > position, "item {}", item);
            }
        }
        item += 1;
    }
    assert!(filter.len() < filter.as_bytes().len());
    // A completely full filter fails the same way.
    let full = vec![7_u8; 64].into_boxed_slice();
    let mut full = Positional::from_bytes_with_rng(full, 64, 4, 16, ()).unwrap();
    let mut attempt = rng_at(0);
    assert!(full
        .try_add_hashed_with_rng(&Positional::hash_item(&"x"), &mut attempt)
        .is_err());
    assert!(full.as_bytes().iter().all(|&fp| fp == 7));
    assert_eq!(full.len(), 64);
    // One word for the starting bucket and at least one per eviction.
    assert!(attempt.get_word_pos() > 16);
}

#[test]
fn free_slot_insertion_draws_nothing_from_external_rng() {
    let mut filter = Positional::with_config_and_rng(1024, 4, 32, ()).unwrap();
    let mut rng = rng_at(0);
    for item in 0..100_u64 {
        filter
            .try_add_hashed_with_rng(&Positional::hash_item(&item), &mut rng)
            .unwrap();
    }
    assert_eq!(filter.len(), 100);
    assert_eq!(rng.get_word_pos(), 0);
}

#[test]
fn filter_without_rng_is_smaller_and_supports_raw_storage() {
    assert!(std::mem::size_of::<Positional>() < std::mem::size_of::<Stored>());
    let mut stored = Stored::with_config_and_rng(32, 2, 8, rng_at(0)).unwrap();
    for item in 0..40_u64 {
        let _ = stored.try_add(&item);
    }
    let exported = stored.export();
    let mut positional = Positional::from_export_with_rng(exported.clone(), 2, 8, ()).unwrap();
    positional.realloc_buckets(|bytes| bytes.to_vec().into_boxed_slice());
    assert_eq!(positional.as_bytes(), stored.as_bytes());
    assert_eq!(positional.export().values, exported.values);
    assert_eq!(
        positional.memory_usage(),
        std::mem::size_of::<Positional>() + 32
    );
    positional.clear();
    assert!(positional.is_empty());
}
