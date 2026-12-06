//! `CompactCuckooFilter` must give byte-identical results to `CuckooFilter`.
use cuckoofilter::{CompactCuckooFilter, CuckooError, CuckooFilter, ItemHash};
use rand::{RngCore, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::hash_map::DefaultHasher;
use std::panic::{catch_unwind, AssertUnwindSafe};

type Stored = CuckooFilter<DefaultHasher, ChaCha8Rng>;
type Positional = CuckooFilter<DefaultHasher, ()>;
type Compact = CompactCuckooFilter<DefaultHasher>;

const SEED: u64 = 42;

fn rng_at(position: u128) -> ChaCha8Rng {
    let mut rng = ChaCha8Rng::seed_from_u64(SEED);
    rng.set_word_pos(position);
    rng
}

/// The Valkey module's pattern: the configuration and the ChaCha8 word
/// position live outside the filter; the RNG is created only when no
/// candidate slot is free.
struct CompactByPosition {
    filter: Compact,
    bucket_size: usize,
    max_kicks: u32,
    position: u128,
}

impl CompactByPosition {
    fn try_add_hashed(&mut self, h: &ItemHash) -> Result<(), CuckooError> {
        if self.filter.try_add_no_evict_hashed(h, self.bucket_size) {
            return Ok(());
        }
        let mut rng = rng_at(self.position);
        let result =
            self.filter
                .try_add_hashed_with_rng(h, self.bucket_size, self.max_kicks, &mut rng);
        if result.is_ok() {
            self.position = rng.get_word_pos();
        }
        result
    }
}

/// One live RNG passed as `dyn RngCore` to every insertion, without trying a
/// free slot first; rolled back from a copy on failure.
struct CompactByReference {
    filter: Compact,
    rng: ChaCha8Rng,
}

#[test]
fn compact_filter_matches_stored_and_positional_filters() {
    let hashes: Vec<ItemHash> = (0..6000_u64).map(|item| Stored::hash_item(&item)).collect();
    let mut total_evicting_failures = 0;
    for (capacity, bucket_size, max_kicks) in [
        (1, 1, 1),
        (32, 1, 8),
        (64, 2, 3),
        (100, 2, 20),
        (128, 4, 32),
        (256, 4, 1),
        (512, 8, 500),
        (1024, 2, 500),
        (2048, 3, 100),
        (300, 255, 5),
    ] {
        let mut stored =
            Stored::with_config_and_rng(capacity, bucket_size, max_kicks, rng_at(0)).unwrap();
        let mut positional =
            Positional::with_config_and_rng(capacity, bucket_size, max_kicks, ()).unwrap();
        let mut positional_rng = rng_at(0);
        let mut by_position = CompactByPosition {
            filter: Compact::with_config(capacity, bucket_size).unwrap(),
            bucket_size,
            max_kicks,
            position: 0,
        };
        let mut by_reference = CompactByReference {
            filter: Compact::with_config(capacity, bucket_size).unwrap(),
            rng: rng_at(0),
        };
        let (mut evicted, mut evicting_failures, mut failures) = (0, 0, 0);
        let mut accepted = Vec::new();
        for (item, h) in hashes.iter().enumerate() {
            let position = stored.rng().get_word_pos();
            let result = stored.try_add_hashed(h);

            let mut attempt = positional_rng.clone();
            let positional_result = positional.try_add_hashed_with_rng(h, &mut attempt);
            if positional_result.is_ok() {
                positional_rng = attempt;
            }
            let by_position_result = by_position.try_add_hashed(h);
            let previous = by_reference.rng.clone();
            let rng: &mut dyn RngCore = &mut by_reference.rng;
            let by_reference_result =
                by_reference
                    .filter
                    .try_add_hashed_with_rng(h, bucket_size, max_kicks, rng);
            if by_reference_result.is_err() {
                by_reference.rng = previous;
            }

            assert_eq!(result.is_ok(), positional_result.is_ok());
            assert_eq!(result.is_ok(), by_position_result.is_ok());
            assert_eq!(result.is_ok(), by_reference_result.is_ok());
            match result {
                Ok(()) => {
                    accepted.push(item);
                    if stored.rng().get_word_pos() != position {
                        evicted += 1;
                    }
                }
                Err(_) => {
                    failures += 1;
                    // A failure that drew from the RNG tried evictions and
                    // rolled them back.
                    let mut probe = rng_at(position);
                    let mut copy = Positional::from_bytes_with_rng(
                        stored.as_bytes().into(),
                        stored.len(),
                        bucket_size,
                        max_kicks,
                        (),
                    )
                    .unwrap();
                    assert!(copy.try_add_hashed_with_rng(h, &mut probe).is_err());
                    if probe.get_word_pos() != position {
                        evicting_failures += 1;
                    }
                }
            }
            // Delete an accepted item after every seventh insertion so that
            // later insertions find free slots again after failures.
            if item % 7 == 6 {
                if let Some(old) = accepted.get(accepted.len() / 5).copied() {
                    accepted.retain(|&a| a != old);
                    let old = &hashes[old];
                    assert!(stored.delete_hashed(old));
                    assert!(positional.delete_hashed(old));
                    assert!(by_position.filter.delete_hashed(old, bucket_size));
                    assert!(by_reference.filter.delete_hashed(old, bucket_size));
                }
            }
            let step = (capacity, bucket_size, max_kicks, item);
            assert_eq!(stored.as_bytes(), positional.as_bytes(), "{:?}", step);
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
            assert_eq!(stored.len(), positional.len(), "{:?}", step);
            assert_eq!(stored.len(), by_position.filter.len(), "{:?}", step);
            assert_eq!(stored.len(), by_reference.filter.len(), "{:?}", step);
            let word_pos = stored.rng().get_word_pos();
            assert_eq!(word_pos, positional_rng.get_word_pos(), "{:?}", step);
            assert_eq!(word_pos, by_position.position, "{:?}", step);
            assert_eq!(word_pos, by_reference.rng.get_word_pos(), "{:?}", step);
        }
        let config = (capacity, bucket_size, max_kicks);
        assert!(failures > 0, "{:?}", config);
        if capacity > 1 {
            assert!(evicted > 0, "{:?}", config);
        }
        total_evicting_failures += evicting_failures;
        let compact = &by_position.filter;
        assert_eq!(stored.bucket_count(), compact.bucket_count(bucket_size));
        assert_eq!(stored.export().values, compact.export().values);
        for (item, h) in hashes.iter().enumerate() {
            assert_eq!(
                stored.contains_hashed(h),
                compact.contains_hashed(h, bucket_size),
                "{:?}",
                (config, item)
            );
            assert_eq!(
                stored.count_hashed(h),
                compact.count_hashed(h, bucket_size),
                "{:?}",
                (config, item)
            );
        }
        // Deleting every item, including ones that were never inserted,
        // removes the same fingerprints.
        let mut compact = by_position.filter;
        for (item, h) in hashes.iter().enumerate() {
            assert_eq!(
                stored.delete_hashed(h),
                compact.delete_hashed(h, bucket_size),
                "{:?}",
                (config, item)
            );
            assert_eq!(stored.as_bytes(), compact.as_bytes());
            assert_eq!(stored.len(), compact.len());
        }
    }
    // Failed insertions that evicted and rolled back are covered.
    assert!(total_evicting_failures > 0);
}

#[test]
fn compact_filter_construction_and_validation_match() {
    for capacity in [1, 2, 7, 8, 100, 1000, 4097] {
        for bucket_size in [1, 2, 3, 4, 8, 255] {
            let stored = Stored::with_config_and_rng(capacity, bucket_size, 1, rng_at(0)).unwrap();
            let compact = Compact::with_config(capacity, bucket_size).unwrap();
            assert_eq!(stored.as_bytes(), compact.as_bytes());
            assert_eq!(
                Compact::allocation_size(capacity, bucket_size).unwrap(),
                Stored::allocation_size(capacity, bucket_size).unwrap()
            );
            assert_eq!(
                compact.memory_usage(),
                std::mem::size_of::<Compact>() + compact.as_bytes().len()
            );
        }
    }
    for bucket_size in [0, 256] {
        assert!(matches!(
            Compact::with_config(8, bucket_size),
            Err(CuckooError::InvalidConfiguration)
        ));
    }
    assert!(Compact::allocation_size(usize::MAX, 4).is_err());

    let mut values = vec![100_u8; 16];
    values[3] = 7;
    values[9] = 0;
    for (values, length, bucket_size) in [
        (values.clone(), 2, 4),
        (values.clone(), 2, 2),
        (values.clone(), 2, 16),
        (values.clone(), 3, 4),
        (values.clone(), 2, 3),
        (values.clone(), 2, 0),
        (values.clone(), 2, 256),
        (values[..12].to_vec(), 2, 4),
        (Vec::new(), 0, 4),
    ] {
        let expected =
            Positional::from_bytes_with_rng(values.clone().into(), length, bucket_size, 1, ())
                .map(|f| f.as_bytes().to_vec());
        let compact =
            Compact::from_bytes(values.into(), length, bucket_size).map(|f| f.as_bytes().to_vec());
        match (expected, compact) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(CuckooError::InvalidExport), Err(CuckooError::InvalidExport)) => {}
            other => panic!("{:?}", other),
        }
    }
}

#[test]
fn compact_filter_is_smaller_and_supports_raw_storage() {
    assert_eq!(
        std::mem::size_of::<Compact>(),
        3 * std::mem::size_of::<usize>()
    );
    assert!(std::mem::size_of::<Compact>() < std::mem::size_of::<Positional>());

    let mut stored = Stored::with_config_and_rng(32, 2, 8, rng_at(0)).unwrap();
    for item in 0..40_u64 {
        let _ = stored.try_add(&item);
    }
    let exported = stored.export();
    let mut compact = Compact::from_export(exported.clone(), 2).unwrap();
    assert_eq!(compact.len(), stored.len());
    let before = compact.as_bytes().as_ptr();
    compact.realloc_buckets(|bytes| bytes.to_vec().into_boxed_slice());
    assert_ne!(compact.as_bytes().as_ptr(), before);
    assert_eq!(compact.as_bytes(), stored.as_bytes());
    assert_eq!(compact.export().values, exported.values);
    assert_eq!(compact.export().length, exported.length);
    for item in 0..40_u64 {
        assert_eq!(stored.contains(&item), compact.contains(&item, 2));
    }

    // A callback that panics leaves an empty filter of the same size.
    let result = catch_unwind(AssertUnwindSafe(|| {
        compact.realloc_buckets(|_| panic!("relocation failed"))
    }));
    assert!(result.is_err());
    assert!(compact.is_empty());
    assert_eq!(compact.as_bytes(), vec![100_u8; 32].as_slice());

    let mut compact = Compact::from_export(exported, 2).unwrap();
    compact.clear();
    assert!(compact.is_empty());
    assert!(compact.as_bytes().iter().all(|&fp| fp == 100));
}

#[test]
fn compact_filter_rejects_zero_kicks_without_drawing() {
    // Full, so an insertion would have to evict.
    let full = vec![7_u8; 64].into_boxed_slice();
    let mut filter = Compact::from_bytes(full, 64, 4).unwrap();
    let mut rng = rng_at(0);
    let h = Compact::hash_item(&"x");
    assert!(matches!(
        filter.try_add_hashed_with_rng(&h, 4, 0, &mut rng),
        Err(CuckooError::InvalidConfiguration)
    ));
    assert_eq!(rng.get_word_pos(), 0);
    assert!(matches!(
        filter.try_add_hashed_with_rng(&h, 4, 16, &mut rng),
        Err(CuckooError::NotEnoughSpace)
    ));
    assert!(rng.get_word_pos() > 16);
    assert!(filter.as_bytes().iter().all(|&fp| fp == 7));
    assert_eq!(filter.len(), 64);
}

#[test]
fn compact_filter_rejects_unusable_bucket_size_without_drawing() {
    // 16 slots, full, so an insertion would have to evict.
    let full = vec![7_u8; 16].into_boxed_slice();
    let mut filter = Compact::from_bytes(full, 16, 4).unwrap();
    let mut rng = rng_at(0);
    let h = Compact::hash_item(&"x");
    // 0 and anything above the slot count would divide by a zero bucket
    // count; 256 does not fit the u32 offset sampling the constructors allow.
    for bucket_size in [0, 17, 256, usize::MAX] {
        assert!(matches!(
            filter.try_add_hashed_with_rng(&h, bucket_size, 16, &mut rng),
            Err(CuckooError::InvalidConfiguration)
        ));
    }
    assert_eq!(rng.get_word_pos(), 0);
    assert!(filter.as_bytes().iter().all(|&fp| fp == 7));
    assert_eq!(filter.len(), 16);
    // A bucket size equal to the slot count is one bucket and is accepted.
    assert!(matches!(
        filter.try_add_hashed_with_rng(&h, 16, 16, &mut rng),
        Err(CuckooError::NotEnoughSpace)
    ));
    assert!(rng.get_word_pos() > 0);
}
