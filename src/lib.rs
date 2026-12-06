//! Cuckoo filter probabilistic data structure for membership testing and cardinality counting.
//!
//! # Usage
//!
//! This fork is [on crates.io](https://crates.io/crates/valkey-cuckoo) and can be
//! used under the `cuckoofilter` dependency name in your project's `Cargo.toml`.
//!
//! ```toml
//! [dependencies]
//! cuckoofilter = { package = "valkey-cuckoo", version = "0.2.1" }
//! ```
//!
//! And this in your crate root:
//!
//! ```rust
//! extern crate cuckoofilter;
//! ```

mod bucket;
mod compact;
mod util;

use crate::bucket::{Fingerprint, BUCKET_SIZE, EMPTY_FINGERPRINT};
use crate::util::{get_alt_index, get_fai};

pub use crate::compact::CompactCuckooFilter;
pub use crate::util::ItemHash;

use std::collections::hash_map::DefaultHasher;
use std::error::Error as StdError;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;
use std::mem;

use rand::Rng;
#[cfg(feature = "serde_support")]
use serde_derive::{Deserialize, Serialize};

/// If insertion fails, we will retry this many times.
pub const MAX_REBUCKET: u32 = 500;

/// The default number of buckets.
pub const DEFAULT_CAPACITY: usize = (1 << 20) - 1;

#[derive(Debug)]
pub enum CuckooError {
    NotEnoughSpace,
    InvalidConfiguration,
    InvalidExport,
}

impl fmt::Display for CuckooError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl StdError for CuckooError {
    fn description(&self) -> &str {
        "Not enough space to store this item, rebucketing failed."
    }
}

/// A cuckoo filter class exposes a Bloomier filter interface,
/// providing methods of add, delete, contains.
///
/// The default RNG is `ThreadRng`, which makes the filter neither `Send` nor
/// `Sync`. Use a custom RNG with the required traits when sharing filters
/// between threads.
///
/// `R` can also be a type that is not an RNG, such as `()`, when the caller
/// keeps the RNG state itself. Such a filter supports every operation except
/// the ones that draw from the stored RNG (`add`, `try_add`, `try_add_hashed`
/// and `test_and_add`); insert with [`Self::try_add_hashed_with_rng`] instead.
///
/// # Examples
///
/// ```
/// extern crate cuckoofilter;
///
/// let words = vec!["foo", "bar", "xylophone", "milagro"];
/// let mut cf = cuckoofilter::CuckooFilter::new();
///
/// let mut insertions = 0;
/// for s in &words {
///     if cf.test_and_add(s).unwrap() {
///         insertions += 1;
///     }
/// }
///
/// assert_eq!(insertions, words.len());
/// assert_eq!(cf.len(), words.len());
///
/// // Re-add the first element.
/// cf.add(words[0]);
///
/// assert_eq!(cf.len(), words.len() + 1);
///
/// for s in &words {
///     cf.delete(s);
/// }
///
/// assert_eq!(cf.len(), 1);
/// assert!(!cf.is_empty());
///
/// cf.delete(words[0]);
///
/// assert_eq!(cf.len(), 0);
/// assert!(cf.is_empty());
///
/// for s in &words {
///     if cf.test_and_add(s).unwrap() {
///         insertions += 1;
///     }
/// }
///
/// cf.clear();
///
/// assert!(cf.is_empty());
///
/// ```
#[derive(Debug, Clone)]
pub struct CuckooFilter<H, R = rand::rngs::ThreadRng> {
    buckets: Box<[u8]>,
    bucket_size: usize,
    max_kicks: u32,
    len: usize,
    rng: R,
    _hasher: std::marker::PhantomData<H>,
}

impl Default for CuckooFilter<DefaultHasher> {
    fn default() -> Self {
        Self::new()
    }
}

impl CuckooFilter<DefaultHasher> {
    /// Construct a CuckooFilter with default capacity and hasher.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

impl<R> CuckooFilter<DefaultHasher, R> {
    /// Constructs a filter with the given capacity and RNG, using `DefaultHasher`.
    ///
    /// Identical RNG states and insertion sequences produce identical evictions
    /// when hashing produces identical results. Cross-platform or cross-version
    /// replication also requires stable hashing of the input values.
    ///
    /// ```
    /// use cuckoofilter::CuckooFilter;
    /// use rand::SeedableRng;
    /// use rand_chacha::ChaCha8Rng;
    ///
    /// let filter = CuckooFilter::with_rng(100, ChaCha8Rng::seed_from_u64(42));
    /// ```
    pub fn with_rng(capacity: usize, rng: R) -> Self {
        Self::with_hasher_and_rng(capacity, DefaultHasher::default(), rng)
    }
}

impl<H: Hasher + Default, R> CuckooFilter<H, R> {
    /// Constructs a filter with the given capacity, hasher type, and RNG.
    ///
    /// The supplied hasher selects the type `H`; its state is not retained.
    /// The filter creates `H::default()` for each hash operation.
    /// The RNG is stored without consuming any random values. Pass `()` to
    /// store no RNG and supply one to [`Self::try_add_hashed_with_rng`].
    ///
    /// ```
    /// use cuckoofilter::CuckooFilter;
    /// use fnv::FnvHasher;
    /// use rand::SeedableRng;
    /// use rand_chacha::ChaCha8Rng;
    ///
    /// let filter = CuckooFilter::with_hasher_and_rng(
    ///     100,
    ///     FnvHasher::default(),
    ///     ChaCha8Rng::seed_from_u64(42),
    /// );
    /// ```
    pub fn with_hasher_and_rng(capacity: usize, _hasher: H, rng: R) -> Self {
        Self::with_config_and_rng(capacity, BUCKET_SIZE, MAX_REBUCKET, rng)
            .expect("invalid filter capacity")
    }

    /// Construct a filter with a runtime bucket size and eviction limit.
    pub fn with_config_and_rng(
        capacity: usize,
        bucket_size: usize,
        max_kicks: u32,
        rng: R,
    ) -> Result<Self, CuckooError> {
        let slots = Self::allocation_size(capacity, bucket_size)?;
        if max_kicks == 0 {
            return Err(CuckooError::InvalidConfiguration);
        }
        Ok(Self {
            buckets: vec![EMPTY_FINGERPRINT; slots].into_boxed_slice(),
            bucket_size,
            max_kicks,
            len: 0,
            rng,
            _hasher: PhantomData,
        })
    }

    /// Number of fingerprint bytes allocated for these parameters.
    pub fn allocation_size(capacity: usize, bucket_size: usize) -> Result<usize, CuckooError> {
        allocation_size(capacity, bucket_size)
    }

    /// Restore raw buckets with an explicitly supplied RNG state and configuration.
    pub fn from_export_with_rng(
        exported: ExportedCuckooFilter,
        bucket_size: usize,
        max_kicks: u32,
        rng: R,
    ) -> Result<Self, CuckooError> {
        Self::from_bytes_with_rng(
            exported.values.into_boxed_slice(),
            exported.length,
            bucket_size,
            max_kicks,
            rng,
        )
    }

    /// Restore an owned fingerprint buffer without copying it.
    ///
    /// Validates the configuration, buffer size, and number of occupied slots.
    /// Byte 100 marks an empty slot; all other values are fingerprints.
    /// The caller must supply the original hasher type, bucket size, eviction
    /// limit, and RNG state to continue the same insertion sequence.
    pub fn from_bytes_with_rng(
        values: Box<[u8]>,
        length: usize,
        bucket_size: usize,
        max_kicks: u32,
        rng: R,
    ) -> Result<Self, CuckooError> {
        if max_kicks == 0 {
            return Err(CuckooError::InvalidExport);
        }
        validate_bytes(&values, length, bucket_size)?;
        Ok(Self {
            buckets: values,
            bucket_size,
            max_kicks,
            len: length,
            rng,
            _hasher: PhantomData,
        })
    }

    /// Borrow the raw fingerprint bytes without copying, one byte per slot.
    /// Byte 100 marks an empty slot; the layout matches [`Self::export`].
    pub fn as_bytes(&self) -> &[u8] {
        &self.buckets
    }

    /// Transfer the bucket allocation to `f` and install the returned allocation.
    ///
    /// The callback must preserve every byte and the allocation's length. This
    /// supports relocating storage during defragmentation without copying here.
    ///
    /// # Panics
    ///
    /// Panics if the returned length changes. If this happens or `f` panics,
    /// the filter is cleared, retaining its capacity and RNG state.
    pub fn realloc_buckets(&mut self, f: impl FnOnce(Box<[u8]>) -> Box<[u8]>) {
        realloc_buckets(&mut self.buckets, &mut self.len, f);
    }

    /// Access the RNG for saving its state alongside exported fingerprints.
    pub fn rng(&self) -> &R {
        &self.rng
    }

    /// Number of allocated buckets.
    pub fn bucket_count(&self) -> usize {
        self.buckets.len() / self.bucket_size
    }

    /// Hash an item once for use with the `*_hashed` methods.
    /// The result can be reused across filters with the same hasher, regardless
    /// of capacity, bucket size, or eviction limit.
    pub fn hash_item<T: ?Sized + Hash>(data: &T) -> ItemHash {
        get_fai::<T, H>(data)
    }

    /// Checks if `data` is in the filter. False positives are possible.
    pub fn contains<T: ?Sized + Hash>(&self, data: &T) -> bool {
        self.contains_hashed(&Self::hash_item(data))
    }

    /// Check membership using a hash produced with this filter's hasher.
    pub fn contains_hashed(&self, h: &ItemHash) -> bool {
        contains(&self.buckets, self.bucket_size, h)
    }

    /// Count matching fingerprints in the two candidate buckets.
    ///
    /// Counts duplicate insertions, but collisions can overestimate the number
    /// of copies of an item. A bucket shared by both indices is counted once.
    /// The hash must have been produced with this filter's hasher.
    pub fn count_hashed(&self, h: &ItemHash) -> usize {
        count(&self.buckets, self.bucket_size, h)
    }

    /// Insert into a free slot in either candidate bucket, without evictions.
    ///
    /// Inserts another fingerprint even if one already matches. Returns false
    /// without changing buckets, length, or RNG when neither bucket has room.
    /// Takes O(bucket_size) time and does not consume randomness or allocate.
    /// The hash must have been produced with this filter's hasher.
    pub fn try_add_no_evict_hashed(&mut self, h: &ItemHash) -> bool {
        put_hashed(&mut self.buckets, self.bucket_size, &mut self.len, h)
    }

    /// Insert a precomputed hash with evictions that draw from `rng` instead of
    /// the stored RNG, including another copy of a matching fingerprint.
    ///
    /// Draws from `rng` in the same order as [`Self::try_add_hashed`] does from
    /// the stored RNG: nothing if a candidate bucket has a free slot, otherwise
    /// one `bool` for the starting bucket and one slot offset per eviction. A
    /// caller that saves and restores the RNG state between calls therefore
    /// gets the same buckets and RNG state as a filter that stores the RNG.
    ///
    /// On failure restores buckets and length, but not `rng`: to roll back the
    /// RNG, discard the state it reached. The hash must have been produced with
    /// this filter's hasher. The stored RNG, if any, is not used.
    ///
    /// ```
    /// use cuckoofilter::CuckooFilter;
    /// use rand::SeedableRng;
    /// use rand_chacha::ChaCha8Rng;
    /// use std::collections::hash_map::DefaultHasher;
    ///
    /// // Keep only the ChaCha8 word position between insertions.
    /// let mut filter =
    ///     CuckooFilter::<DefaultHasher, ()>::with_config_and_rng(64, 4, 32, ()).unwrap();
    /// let mut position = 0;
    /// for item in 0..100_u64 {
    ///     let h = CuckooFilter::<DefaultHasher, ()>::hash_item(&item);
    ///     if filter.try_add_no_evict_hashed(&h) {
    ///         continue;
    ///     }
    ///     let mut rng = ChaCha8Rng::seed_from_u64(42);
    ///     rng.set_word_pos(position);
    ///     if filter.try_add_hashed_with_rng(&h, &mut rng).is_ok() {
    ///         position = rng.get_word_pos();
    ///     }
    /// }
    /// ```
    pub fn try_add_hashed_with_rng<G: Rng + ?Sized>(
        &mut self,
        h: &ItemHash,
        rng: &mut G,
    ) -> Result<(), CuckooError> {
        let CuckooFilter {
            buckets,
            bucket_size,
            max_kicks,
            len,
            ..
        } = self;
        insert::<H, G>(buckets, *bucket_size, *max_kicks, len, h, true, rng)
    }

    /// Number of items in the filter.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Exports fingerprints in all buckets, along with the filter's length for storage.
    /// The filter can be recovered by passing the `ExportedCuckooFilter` struct to the
    /// `from` method of `CuckooFilter`.
    /// RNG state is not exported; importing a filter initializes a new `ThreadRng`.
    pub fn export(&self) -> ExportedCuckooFilter {
        self.into()
    }

    /// Number of bytes the filter occupies in memory
    pub fn memory_usage(&self) -> usize {
        mem::size_of_val(self) + self.buckets.len()
    }

    /// Check if filter is empty
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Deletes `data` from the filter. Returns true if `data` existed in the
    /// filter before.
    pub fn delete<T: ?Sized + Hash>(&mut self, data: &T) -> bool {
        self.delete_hashed(&Self::hash_item(data))
    }

    /// Remove one matching fingerprint using a precomputed hash.
    ///
    /// Only delete items known to have been inserted: false positives can cause
    /// deletion of a different item. The hash must use this filter's hasher.
    pub fn delete_hashed(&mut self, h: &ItemHash) -> bool {
        remove_hashed(&mut self.buckets, self.bucket_size, &mut self.len, h)
    }

    /// Empty all the buckets in a filter and reset the number of items.
    pub fn clear(&mut self) {
        if self.is_empty() {
            return;
        }

        self.buckets.fill(EMPTY_FINGERPRINT);
        self.len = 0;
    }

    /// Extracts fingerprint values from all buckets, used for exporting the filters data.
    fn values(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }
}

impl<H: Hasher + Default, R: rand::RngCore> CuckooFilter<H, R> {
    /// Adds `data` to the filter. Returns `Ok` if the insertion was successful,
    /// but could fail with a `NotEnoughSpace` error, especially when the filter
    /// is nearing its capacity.
    /// Note that while you can put any hashable type in the same filter, beware
    /// for side effects like that the same number can have diferent hashes
    /// depending on the type.
    /// So for the filter, 4711i64 isn't the same as 4711u64.
    ///
    /// **Note:** When this returns `NotEnoughSpace`, the element given was
    /// actually added to the filter, but some random *other* element was
    /// removed. This might improve in the future.
    pub fn add<T: ?Sized + Hash>(&mut self, data: &T) -> Result<(), CuckooError> {
        self.insert(&Self::hash_item(data), false)
    }

    /// Insert without dropping existing fingerprints on failure.
    /// The RNG must clone into an independent state to roll back its stream too.
    pub fn try_add<T: ?Sized + Hash>(&mut self, data: &T) -> Result<(), CuckooError>
    where
        R: Clone,
    {
        self.try_add_hashed(&Self::hash_item(data))
    }

    /// Insert a precomputed hash, including another copy of a matching fingerprint.
    ///
    /// On failure restores buckets, length, and RNG state. The hash must have
    /// been produced with this filter's hasher, and the RNG's clone must have
    /// independent state for its stream to be rolled back.
    pub fn try_add_hashed(&mut self, h: &ItemHash) -> Result<(), CuckooError>
    where
        R: Clone,
    {
        let previous_rng = self.rng.clone();
        let result = self.insert(h, true);
        if result.is_err() {
            self.rng = previous_rng;
        }
        result
    }

    fn insert(&mut self, h: &ItemHash, rollback: bool) -> Result<(), CuckooError> {
        let CuckooFilter {
            buckets,
            bucket_size,
            max_kicks,
            len,
            rng,
            ..
        } = self;
        insert::<H, R>(buckets, *bucket_size, *max_kicks, len, h, rollback, rng)
    }

    /// Adds `data` to the filter if it does not exist in the filter yet.
    /// Returns `Ok(true)` if `data` was not yet present in the filter and added
    /// successfully.
    pub fn test_and_add<T: ?Sized + Hash>(&mut self, data: &T) -> Result<bool, CuckooError> {
        let h = Self::hash_item(data);
        if self.contains_hashed(&h) {
            Ok(false)
        } else {
            self.insert(&h, false).map(|_| true)
        }
    }
}

impl<H: Hasher + Default> CuckooFilter<H> {
    /// Construct a filter with default bucket size, eviction limit, and thread RNG.
    pub fn with_capacity(capacity: usize) -> Self {
        Self::with_config_and_rng(capacity, BUCKET_SIZE, MAX_REBUCKET, rand::thread_rng())
            .expect("invalid filter capacity")
    }
}

// Storage operations shared by `CuckooFilter` and `CompactCuckooFilter`. Both
// types call these functions with the bucket size and eviction limit they hold
// or receive, so their lookups, deletions and insertions are the same code.
// The lookup and slot helpers are not generic, so they need `#[inline]` to be
// inlined into a dependent crate as the former methods of the generic
// `CuckooFilter` were; without it a lookup through `CompactCuckooFilter` from
// another crate was measured about 10 ns slower.

/// Number of fingerprint bytes allocated for `capacity` slots of `bucket_size`.
fn allocation_size(capacity: usize, bucket_size: usize) -> Result<usize, CuckooError> {
    if !(1..=255).contains(&bucket_size) {
        return Err(CuckooError::InvalidConfiguration);
    }
    let count = capacity
        .max(1)
        .checked_add(bucket_size - 1)
        .and_then(|n| (n / bucket_size).checked_next_power_of_two())
        .and_then(|n| n.checked_mul(bucket_size))
        .filter(|n| *n <= isize::MAX as usize)
        .ok_or(CuckooError::InvalidConfiguration)?;
    Ok(count)
}

/// Check a restored fingerprint buffer: bucket size, power-of-two bucket count
/// and the number of occupied slots.
fn validate_bytes(values: &[u8], length: usize, bucket_size: usize) -> Result<(), CuckooError> {
    if !(1..=255).contains(&bucket_size)
        || values.is_empty()
        || !values.len().is_multiple_of(bucket_size)
        || !(values.len() / bucket_size).is_power_of_two()
        || values.iter().filter(|&&fp| fp != EMPTY_FINGERPRINT).count() != length
    {
        return Err(CuckooError::InvalidExport);
    }
    Ok(())
}

/// The slots of the bucket at `index`, wrapped to the bucket count.
#[inline]
fn bucket(buckets: &[u8], bucket_size: usize, index: usize) -> &[u8] {
    let start = (index % (buckets.len() / bucket_size)) * bucket_size;
    &buckets[start..start + bucket_size]
}

#[inline]
fn contains(buckets: &[u8], bucket_size: usize, h: &ItemHash) -> bool {
    bucket(buckets, bucket_size, h.i1).contains(&h.fp.data[0])
        || bucket(buckets, bucket_size, h.i2).contains(&h.fp.data[0])
}

#[inline]
fn count(buckets: &[u8], bucket_size: usize, h: &ItemHash) -> usize {
    let count = |index| {
        bucket(buckets, bucket_size, index)
            .iter()
            .filter(|&&fp| fp == h.fp.data[0])
            .count()
    };
    let bucket_count = buckets.len() / bucket_size;
    let first = count(h.i1);
    if h.i1 % bucket_count == h.i2 % bucket_count {
        first
    } else {
        first + count(h.i2)
    }
}

/// Clear the first slot holding `fp` in the bucket at `index`, if any.
#[inline]
fn remove(buckets: &mut [u8], bucket_size: usize, len: &mut usize, fp: u8, index: usize) -> bool {
    let start = (index % (buckets.len() / bucket_size)) * bucket_size;
    if let Some(slot) = buckets[start..start + bucket_size]
        .iter_mut()
        .find(|f| **f == fp)
    {
        *slot = EMPTY_FINGERPRINT;
        *len -= 1;
        return true;
    }
    false
}

#[inline]
fn remove_hashed(buckets: &mut [u8], bucket_size: usize, len: &mut usize, h: &ItemHash) -> bool {
    remove(buckets, bucket_size, len, h.fp.data[0], h.i1)
        || remove(buckets, bucket_size, len, h.fp.data[0], h.i2)
}

/// Store `fp` in the first free slot of the bucket at `index`, if any.
#[inline]
fn put(buckets: &mut [u8], bucket_size: usize, len: &mut usize, fp: u8, index: usize) -> bool {
    let start = (index % (buckets.len() / bucket_size)) * bucket_size;
    if let Some(slot) = buckets[start..start + bucket_size]
        .iter_mut()
        .find(|f| **f == EMPTY_FINGERPRINT)
    {
        *slot = fp;
        *len += 1;
        return true;
    }
    false
}

/// Store `h` in a free slot of its first, then its second candidate bucket.
#[inline]
fn put_hashed(buckets: &mut [u8], bucket_size: usize, len: &mut usize, h: &ItemHash) -> bool {
    put(buckets, bucket_size, len, h.fp.data[0], h.i1)
        || put(buckets, bucket_size, len, h.fp.data[0], h.i2)
}

/// Pass the bucket allocation to `f` and install the allocation it returns.
///
/// Panics if the returned length differs. If that happens or `f` panics, the
/// buffer is replaced by an empty one of the original length and `len` is set
/// to zero.
fn realloc_buckets(
    buckets: &mut Box<[u8]>,
    len: &mut usize,
    f: impl FnOnce(Box<[u8]>) -> Box<[u8]>,
) {
    // Ownership cannot be recovered if the callback unwinds. Keep the filter
    // usable if the caller catches that panic; allocate only on this path.
    struct RestoreOnPanic<'a> {
        buckets: &'a mut Box<[u8]>,
        len: &'a mut usize,
        slots: usize,
    }
    impl Drop for RestoreOnPanic<'_> {
        fn drop(&mut self) {
            if self.buckets.is_empty() {
                *self.buckets = vec![EMPTY_FINGERPRINT; self.slots].into_boxed_slice();
                *self.len = 0;
            }
        }
    }
    let slots = buckets.len();
    let guard = RestoreOnPanic {
        buckets,
        len,
        slots,
    };
    let buckets = f(mem::take(guard.buckets));
    assert_eq!(buckets.len(), slots, "bucket allocation length changed");
    *guard.buckets = buckets;
}

/// Insert `h`, evicting fingerprints with randomness drawn from `rng`.
///
/// The only insertion implementation, shared by the stored-RNG methods,
/// [`CuckooFilter::try_add_hashed_with_rng`] and
/// [`CompactCuckooFilter::try_add_hashed_with_rng`] so that all consume the RNG in
/// the same order: nothing when a candidate bucket has a free slot, otherwise
/// one `bool` for the starting bucket, then one slot offset per eviction. With
/// `rollback`, a failure restores every displaced fingerprint; `len` changes
/// only on success. The RNG is never rolled back here.
fn insert<H: Hasher + Default, G: Rng + ?Sized>(
    buckets: &mut [u8],
    bucket_size: usize,
    max_kicks: u32,
    len: &mut usize,
    h: &ItemHash,
    rollback: bool,
    rng: &mut G,
) -> Result<(), CuckooError> {
    if put_hashed(buckets, bucket_size, len, h) {
        return Ok(());
    }
    let mut fp = h.fp.data[0];
    let bucket_count = buckets.len() / bucket_size;
    let mut index = h.random_index(rng);
    let mut changes = Vec::new();
    for _ in 0..max_kicks {
        let slot = (index % bucket_count) * bucket_size + eviction_offset(rng, bucket_size);
        let displaced = buckets[slot];
        if rollback {
            changes.push((slot, displaced));
        }
        buckets[slot] = fp;
        index = get_alt_index::<H>(Fingerprint { data: [displaced] }, index);
        if put(buckets, bucket_size, len, displaced, index) {
            return Ok(());
        }
        fp = displaced;
    }
    if rollback {
        for (slot, previous) in changes.into_iter().rev() {
            buckets[slot] = previous;
        }
    }
    Err(CuckooError::NotEnoughSpace)
}

/// Choose the slot to evict within a bucket of `bucket_size` slots.
///
/// Samples a `u32` so that the RNG consumption and the chosen slot do not
/// depend on the target's pointer width. In rand 0.8, sampling a `usize` range
/// draws a `u64` on 64-bit targets and a `u32` on 32-bit targets, which makes
/// two filters with the same RNG state diverge after the first eviction.
/// Constructors limit `bucket_size` to 1..=255, so the conversion is lossless.
fn eviction_offset<R: Rng + ?Sized>(rng: &mut R, bucket_size: usize) -> usize {
    debug_assert!((1..=255).contains(&bucket_size));
    rng.gen_range(0..bucket_size as u32) as usize
}

/// A minimal representation of the CuckooFilter which can be transfered or stored, then recovered at a later stage.
#[derive(Debug, Clone, Default)]
#[cfg_attr(feature = "serde_support", derive(Deserialize, Serialize))]
pub struct ExportedCuckooFilter {
    #[cfg_attr(feature = "serde_support", serde(with = "serde_bytes"))]
    pub values: Vec<u8>,
    pub length: usize,
}

impl<H: Hasher + Default> From<ExportedCuckooFilter> for CuckooFilter<H> {
    fn from(exported: ExportedCuckooFilter) -> Self {
        Self::from_export_with_rng(exported, BUCKET_SIZE, MAX_REBUCKET, rand::thread_rng())
            .expect("invalid exported filter")
    }
}

impl<H, R> From<&CuckooFilter<H, R>> for ExportedCuckooFilter
where
    H: Hasher + Default,
{
    /// Converts a `CuckooFilter` into a simplified version which can be serialized and stored
    /// for later use.
    fn from(cuckoo: &CuckooFilter<H, R>) -> Self {
        Self {
            values: cuckoo.values(),
            length: cuckoo.len(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{RngCore, SeedableRng};
    use rand_chacha::ChaCha8Rng;

    // rand 0.8 `u32` range sampling, written against raw 32-bit words so that
    // it cannot depend on the pointer width: multiply into 64 bits, keep the
    // high half, and reject low halves above the zone.
    fn reference_offset(rng: &mut ChaCha8Rng, bucket_size: u32) -> usize {
        let zone = (bucket_size << bucket_size.leading_zeros()).wrapping_sub(1);
        loop {
            let product = u64::from(rng.next_u32()) * u64::from(bucket_size);
            if product as u32 <= zone {
                return (product >> 32) as usize;
            }
        }
    }

    #[test]
    fn eviction_offsets_use_fixed_width_sampling() {
        // Pinned on aarch64 and checked on wasm32. Sampling `usize` draws
        // 64-bit words on 64-bit targets and changes both values.
        const EXPECTED: [usize; 16] = [3, 1, 1, 1, 1, 3, 3, 3, 2, 2, 2, 3, 2, 1, 2, 0];
        let mut rng = ChaCha8Rng::seed_from_u64(42);
        let offsets: Vec<usize> = (0..16).map(|_| eviction_offset(&mut rng, 4)).collect();
        assert_eq!(offsets, EXPECTED);
        // One 32-bit word per attempt; rand 0.8 rejects about half of the
        // words for a bucket size of 4, so 16 draws consume 35 words.
        assert_eq!(rng.get_word_pos(), 35);

        for bucket_size in [1, 2, 3, 4, 5, 7, 8, 100, 255] {
            let mut rng = ChaCha8Rng::seed_from_u64(7);
            let mut reference = rng.clone();
            for _ in 0..1000 {
                assert_eq!(
                    eviction_offset(&mut rng, bucket_size),
                    reference_offset(&mut reference, bucket_size as u32),
                    "bucket size {bucket_size}"
                );
                assert_eq!(rng.get_word_pos(), reference.get_word_pos());
            }
        }
    }

    #[test]
    fn test_deterministic_eviction() {
        let mut filter1 = CuckooFilter::with_rng(100, ChaCha8Rng::seed_from_u64(42));
        let mut filter2 = CuckooFilter::with_rng(100, ChaCha8Rng::seed_from_u64(42));
        let mut failures = 0;

        // Capacity rounds up to 128 slots, so 150 insertions force eviction
        // and exercise the failure path after the filter fills up.
        for item in 0..150_u64 {
            let result1 = filter1.add(&item);
            let result2 = filter2.add(&item);
            assert_eq!(result1.is_ok(), result2.is_ok(), "item {item}");
            if result1.is_err() {
                failures += 1;
            }

            let state1 = filter1.export();
            let state2 = filter2.export();
            assert_eq!(state1.values, state2.values, "item {item}");
            assert_eq!(state1.length, state2.length, "item {item}");
        }

        assert!(failures > 0);
        // Check that eviction actually consumed the injected RNG.
        assert!(filter1.rng.get_word_pos() > 0);
        assert_eq!(filter1.rng.get_word_pos(), filter2.rng.get_word_pos());
    }
    #[test]
    fn transactional_insert_and_snapshot_resume() {
        let mut filter = CuckooFilter::<DefaultHasher, _>::with_config_and_rng(
            32,
            2,
            3,
            ChaCha8Rng::seed_from_u64(42),
        )
        .unwrap();
        let mut successes = Vec::new();
        let mut failures = 0;
        for item in 0..100_u64 {
            let before = filter.export();
            let position = filter.rng().get_word_pos();
            if filter.try_add(&item).is_ok() {
                successes.push(item);
            } else {
                failures += 1;
                assert_eq!(filter.export().values, before.values);
                assert_eq!(filter.len(), before.length);
                assert_eq!(filter.rng().get_word_pos(), position);
            }
            for value in &successes {
                assert!(filter.contains(value));
            }
        }
        assert!(failures > 0);
        let mut restored = CuckooFilter::<DefaultHasher, _>::from_export_with_rng(
            filter.export(),
            2,
            3,
            filter.rng().clone(),
        )
        .unwrap();
        for item in 100..200_u64 {
            assert_eq!(
                filter.try_add(&item).is_ok(),
                restored.try_add(&item).is_ok()
            );
            assert_eq!(filter.export().values, restored.export().values);
            assert_eq!(filter.rng().get_word_pos(), restored.rng().get_word_pos());
        }
    }

    #[test]
    fn configurable_buckets_and_invalid_snapshots() {
        for size in [1, 2, 4, 8, 255] {
            let filter = CuckooFilter::<DefaultHasher, _>::with_config_and_rng(
                100,
                size,
                10,
                ChaCha8Rng::seed_from_u64(42),
            )
            .unwrap();
            assert!(filter.bucket_count().is_power_of_two());
            assert_eq!(filter.export().values.len(), filter.bucket_count() * size);
            assert!(filter.export().values.len() >= 100);
            let mut invalid = filter.export();
            invalid.length = 1;
            assert!(CuckooFilter::<DefaultHasher, _>::from_export_with_rng(
                invalid,
                size,
                10,
                ChaCha8Rng::seed_from_u64(42),
            )
            .is_err());
        }
        assert!(CuckooFilter::<DefaultHasher>::allocation_size(usize::MAX, 4).is_err());
    }
}
