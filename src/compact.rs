//! A filter that stores only its fingerprints and item count.

use crate::bucket::EMPTY_FINGERPRINT;
use crate::util::get_fai;
use crate::{
    allocation_size, contains, count, insert, put_hashed, realloc_buckets, remove_hashed,
    validate_bytes, CuckooError, ExportedCuckooFilter, ItemHash,
};

use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::mem;

use rand::Rng;

/// A cuckoo filter that stores only its fingerprint buffer and item count.
///
/// [`CuckooFilter`](crate::CuckooFilter) also stores the bucket size, the
/// eviction limit and an RNG. This type stores none of them: the caller keeps
/// the bucket size and the eviction limit and passes them to every method that
/// needs them, and passes an RNG to each insertion that can evict. On 64-bit
/// targets it is 24 bytes (a boxed slice and a `usize`), against 40 for a
/// `CuckooFilter<H, ()>`. This suits an embedding that keeps many filters with
/// the same configuration and already stores it once.
///
/// Every operation runs the same code as the matching `CuckooFilter` method.
/// With the same bucket bytes, length, bucket size, eviction limit and RNG
/// state, [`Self::try_add_hashed_with_rng`] gives the same buckets, length
/// and RNG state as [`CuckooFilter::try_add_hashed`](crate::CuckooFilter::try_add_hashed)
/// with a stored RNG, and the lookups, counts and deletions give the same
/// results.
///
/// Always pass the bucket size that the filter was created or restored with.
/// Another value does not break memory safety, but lookups and insertions then
/// use the wrong slots. A bucket size of 0 or larger than the number of slots
/// makes the lookup, count, deletion and insertion methods and
/// [`Self::bucket_count`] panic (division by zero), except
/// [`Self::try_add_hashed_with_rng`], which returns `InvalidConfiguration`.
///
/// ```
/// use cuckoofilter::CompactCuckooFilter;
/// use rand::SeedableRng;
/// use rand_chacha::ChaCha8Rng;
/// use std::collections::hash_map::DefaultHasher;
///
/// type Filter = CompactCuckooFilter<DefaultHasher>;
/// const BUCKET_SIZE: usize = 4;
/// const MAX_KICKS: u32 = 32;
///
/// let mut filter = Filter::with_config(64, BUCKET_SIZE).unwrap();
/// // Keep only the ChaCha8 word position between insertions.
/// let mut position = 0;
/// for item in 0..100_u64 {
///     let h = Filter::hash_item(&item);
///     if filter.try_add_no_evict_hashed(&h, BUCKET_SIZE) {
///         continue;
///     }
///     let mut rng = ChaCha8Rng::seed_from_u64(42);
///     rng.set_word_pos(position);
///     if filter
///         .try_add_hashed_with_rng(&h, BUCKET_SIZE, MAX_KICKS, &mut rng)
///         .is_ok()
///     {
///         position = rng.get_word_pos();
///     }
/// }
/// assert!(filter.contains(&1_u64, BUCKET_SIZE));
/// assert_eq!(std::mem::size_of::<Filter>(), 3 * std::mem::size_of::<usize>());
/// ```
#[derive(Debug, Clone)]
pub struct CompactCuckooFilter<H> {
    buckets: Box<[u8]>,
    len: usize,
    _hasher: PhantomData<H>,
}

impl<H: Hasher + Default> CompactCuckooFilter<H> {
    /// Construct an empty filter with the same number of slots as
    /// [`CuckooFilter::with_config_and_rng`](crate::CuckooFilter::with_config_and_rng)
    /// allocates for `capacity` and `bucket_size`.
    pub fn with_config(capacity: usize, bucket_size: usize) -> Result<Self, CuckooError> {
        let slots = allocation_size(capacity, bucket_size)?;
        Ok(Self {
            buckets: vec![EMPTY_FINGERPRINT; slots].into_boxed_slice(),
            len: 0,
            _hasher: PhantomData,
        })
    }

    /// Number of fingerprint bytes allocated for these parameters. The same
    /// value as [`CuckooFilter::allocation_size`](crate::CuckooFilter::allocation_size).
    pub fn allocation_size(capacity: usize, bucket_size: usize) -> Result<usize, CuckooError> {
        allocation_size(capacity, bucket_size)
    }

    /// Restore an owned fingerprint buffer without copying it.
    ///
    /// Validates the buffer as
    /// [`CuckooFilter::from_bytes_with_rng`](crate::CuckooFilter::from_bytes_with_rng)
    /// does: a bucket size in 1..=255, a power-of-two number of buckets and
    /// `length` occupied slots. Byte 100 marks an empty slot.
    pub fn from_bytes(
        values: Box<[u8]>,
        length: usize,
        bucket_size: usize,
    ) -> Result<Self, CuckooError> {
        validate_bytes(&values, length, bucket_size)?;
        Ok(Self {
            buckets: values,
            len: length,
            _hasher: PhantomData,
        })
    }

    /// Restore exported fingerprints; see [`Self::from_bytes`].
    pub fn from_export(
        exported: ExportedCuckooFilter,
        bucket_size: usize,
    ) -> Result<Self, CuckooError> {
        Self::from_bytes(
            exported.values.into_boxed_slice(),
            exported.length,
            bucket_size,
        )
    }

    /// Hash an item once for use with the `*_hashed` methods. The result is
    /// the same as [`CuckooFilter::hash_item`](crate::CuckooFilter::hash_item)
    /// with the same hasher.
    pub fn hash_item<T: ?Sized + Hash>(data: &T) -> ItemHash {
        get_fai::<T, H>(data)
    }

    /// Checks if `data` is in the filter. False positives are possible.
    pub fn contains<T: ?Sized + Hash>(&self, data: &T, bucket_size: usize) -> bool {
        self.contains_hashed(&Self::hash_item(data), bucket_size)
    }

    /// Check membership using a hash produced with this filter's hasher.
    pub fn contains_hashed(&self, h: &ItemHash, bucket_size: usize) -> bool {
        contains(&self.buckets, bucket_size, h)
    }

    /// Count matching fingerprints in the two candidate buckets, as
    /// [`CuckooFilter::count_hashed`](crate::CuckooFilter::count_hashed) does.
    pub fn count_hashed(&self, h: &ItemHash, bucket_size: usize) -> usize {
        count(&self.buckets, bucket_size, h)
    }

    /// Deletes `data` from the filter. Returns true if `data` existed in the
    /// filter before.
    pub fn delete<T: ?Sized + Hash>(&mut self, data: &T, bucket_size: usize) -> bool {
        self.delete_hashed(&Self::hash_item(data), bucket_size)
    }

    /// Remove one matching fingerprint using a precomputed hash. Only delete
    /// items known to have been inserted.
    pub fn delete_hashed(&mut self, h: &ItemHash, bucket_size: usize) -> bool {
        remove_hashed(&mut self.buckets, bucket_size, &mut self.len, h)
    }

    /// Insert into a free slot in either candidate bucket, without evictions.
    ///
    /// Returns false without changing the filter when neither bucket has
    /// room. Does not draw randomness or allocate.
    pub fn try_add_no_evict_hashed(&mut self, h: &ItemHash, bucket_size: usize) -> bool {
        put_hashed(&mut self.buckets, bucket_size, &mut self.len, h)
    }

    /// Insert a precomputed hash with up to `max_kicks` evictions that draw
    /// from `rng`, including another copy of a matching fingerprint.
    ///
    /// Runs the same insertion code as
    /// [`CuckooFilter::try_add_hashed_with_rng`](crate::CuckooFilter::try_add_hashed_with_rng):
    /// it draws nothing if a candidate bucket has a free slot, otherwise one
    /// `bool` for the starting bucket and one slot offset per eviction. On
    /// failure it restores the buckets and length, but not `rng`.
    ///
    /// Returns `InvalidConfiguration` without drawing or changing the filter
    /// if `max_kicks` is 0 or `bucket_size` is outside 1..=255 or larger than
    /// the number of slots: the values that `CuckooFilter` constructors
    /// reject or that cannot address a bucket.
    pub fn try_add_hashed_with_rng<G: Rng + ?Sized>(
        &mut self,
        h: &ItemHash,
        bucket_size: usize,
        max_kicks: u32,
        rng: &mut G,
    ) -> Result<(), CuckooError> {
        if max_kicks == 0 || !(1..=255).contains(&bucket_size) || bucket_size > self.buckets.len() {
            return Err(CuckooError::InvalidConfiguration);
        }
        insert::<H, G>(
            &mut self.buckets,
            bucket_size,
            max_kicks,
            &mut self.len,
            h,
            true,
            rng,
        )
    }
}

impl<H> CompactCuckooFilter<H> {
    /// Borrow the raw fingerprint bytes without copying, one byte per slot.
    /// Byte 100 marks an empty slot.
    pub fn as_bytes(&self) -> &[u8] {
        &self.buckets
    }

    /// Transfer the bucket allocation to `f` and install the returned
    /// allocation, as [`CuckooFilter::realloc_buckets`](crate::CuckooFilter::realloc_buckets)
    /// does.
    ///
    /// # Panics
    ///
    /// Panics if the returned length changes. If this happens or `f` panics,
    /// the filter is cleared, retaining its capacity.
    pub fn realloc_buckets(&mut self, f: impl FnOnce(Box<[u8]>) -> Box<[u8]>) {
        realloc_buckets(&mut self.buckets, &mut self.len, f);
    }

    /// Number of allocated buckets.
    pub fn bucket_count(&self, bucket_size: usize) -> usize {
        self.buckets.len() / bucket_size
    }

    /// Number of items in the filter.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Check if filter is empty.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of bytes the filter occupies in memory: the struct and one byte
    /// per slot.
    pub fn memory_usage(&self) -> usize {
        mem::size_of_val(self) + self.buckets.len()
    }

    /// Empty all the buckets and reset the number of items.
    pub fn clear(&mut self) {
        if self.is_empty() {
            return;
        }
        self.buckets.fill(EMPTY_FINGERPRINT);
        self.len = 0;
    }

    /// Copy the fingerprints and length for storage.
    pub fn export(&self) -> ExportedCuckooFilter {
        ExportedCuckooFilter {
            values: self.buckets.to_vec(),
            length: self.len,
        }
    }
}
