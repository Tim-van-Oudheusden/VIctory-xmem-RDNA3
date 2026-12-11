//! Bounded, exclusive-ownership reuse of per-list host-visible upload staging
//! buffers (`HostList::upload` and oversized `HostList::scratch_at` > 4 MiB).
//!
//! Unlike the fixed-chunk [`super::Scratch`] pool (which handles <= 4 MiB
//! scratch chunks), `HostList::upload` and oversized `HostList::scratch_at`
//! previously created a fresh D3D12 committed resource on every call and
//! dropped it on list reset. On RADV/Wine, repeated committed `CreateCommittedResource`,
//! persistent `Map`, and final `Release` roundtrips add substantial kernel and
//! VM churn under dynamic upload traffic.
//!
//! This module caches idle buffers by power-of-two capacity bucket in two
//! separated pools (`Shared` host RAM vs `OversizedScratch` UPLOAD/HVV) behind strict
//! safety invariants:
//! - Buffers larger than [`MAX_POOLED`] (64 MiB) bypass pooling completely.
//! - Best-fit lookup never hands out an oversized buffer (> 2x requested bucket).
//! - Each pool enforces an independent byte cap (`SHARED_SPARE_CAP` /
//!   `OVERSIZED_SCRATCH_SPARE_CAP`) and 10 s low-water trimming, dropping excess
//!   or idle D3D12 resources outside mutex locks.
//! - On list reset (`Deferred::drop`), a buffer is returned to the pool ONLY when
//!   the GPU work referencing it has retired (proven by host-list reset semantics)
//!   AND [`super::references`] proves exclusive ownership (`refcount == 1`). Any
//!   externally retained clone forces immediate non-pooled drop.
//! - `VICTORY_UPLOAD_REUSE=0` disables pooling and preserves baseline allocation.

use std::collections::BTreeMap;
#[cfg(test)]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::*;

const MIN_BUCKET: u64 = 64 << 10;
const MAX_POOLED: u64 = 64 << 20;
const SHARED_SPARE_CAP: u64 = 128 << 20;
const OVERSIZED_SCRATCH_SPARE_CAP: u64 = 64 << 20;
const TRIM_EVERY_MS: u64 = 10_000;

#[cfg(test)]
static TEST_OVERRIDE: AtomicU8 = AtomicU8::new(0);

static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);
static RETURNED: AtomicU64 = AtomicU64::new(0);
static DROPPED_SHARED_REF: AtomicU64 = AtomicU64::new(0);
static SPARE_SHARED_BYTES: AtomicU64 = AtomicU64::new(0);
static SPARE_SCRATCH_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(super) fn enabled() -> bool {
    #[cfg(test)]
    match TEST_OVERRIDE.load(Ordering::Acquire) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UPLOAD_REUSE").is_none_or(|v| v != "0"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadKind {
    Shared,
    OversizedScratch,
}

pub(super) struct HeldUpload {
    pub(super) chunk: Chunk,
    pub(super) capacity: u64,
    pub(super) kind: Option<UploadKind>,
}

// SAFETY: `Chunk` carries a free-threaded `ID3D12Resource` and persistent host
// mapping owned exclusively by the deferred list until drop/reset.
unsafe impl Send for HeldUpload {}

/// Returns the power-of-two capacity bucket (>= 64 KiB) or `None` above 64 MiB.
#[inline]
pub(super) fn rounded_size(size: u64) -> Option<u64> {
    if size > MAX_POOLED {
        return None;
    }
    Some(size.max(MIN_BUCKET).next_power_of_two())
}

pub(super) struct BoundedPool<T> {
    things: Vec<(T, u64)>,
    low: BTreeMap<u64, usize>,
    bytes: u64,
}

impl<T> BoundedPool<T> {
    const fn new() -> Self {
        Self {
            things: Vec::new(),
            low: BTreeMap::new(),
            bytes: 0,
        }
    }

    #[inline]
    fn bytes(&self) -> u64 {
        self.bytes
    }

    fn record_removal(&mut self, cap: u64) {
        self.bytes -= cap;
        let left = self.things.iter().filter(|(_, s)| *s == cap).count();
        if let Some(low) = self.low.get_mut(&cap) {
            *low = (*low).min(left);
        }
    }

    /// Takes the smallest entry whose capacity satisfies `min_size <= cap <= max_cap`,
    /// where `max_cap = min_size.max(MIN_BUCKET).saturating_mul(2)`.
    fn take(&mut self, min_size: u64) -> Option<(T, u64)> {
        let min_req = min_size.max(1);
        let max_cap = min_req.max(MIN_BUCKET).saturating_mul(2);
        let at = self
            .things
            .iter()
            .enumerate()
            .filter(|(_, (_, cap))| *cap >= min_req && *cap <= max_cap)
            .min_by_key(|(_, (_, cap))| *cap)
            .map(|(i, _)| i)?;
        let (thing, cap) = self.things.swap_remove(at);
        self.record_removal(cap);
        Some((thing, cap))
    }

    /// Returns `thing` to the pool while capping total retained bytes to `budget`.
    /// Entries exceeding `budget` (largest first, tie-breaking oldest index) are
    /// returned so callers drop them outside locks.
    fn give(&mut self, thing: T, cap: u64, budget: u64) -> Vec<(T, u64)> {
        if cap > budget {
            return vec![(thing, cap)];
        }
        self.things.push((thing, cap));
        self.bytes += cap;
        let mut over = Vec::new();
        while self.bytes > budget {
            let Some(at) = (0..self.things.len())
                .max_by(|&a, &b| self.things[a].1.cmp(&self.things[b].1).then_with(|| b.cmp(&a)))
            else {
                break;
            };
            let (evicted, ev_cap) = self.things.swap_remove(at);
            self.record_removal(ev_cap);
            over.push((evicted, ev_cap));
        }
        over
    }

    /// Drops entries per bucket that sat unused across the entire previous trim window.
    fn trim(&mut self) -> Vec<(T, u64)> {
        let mut out = Vec::new();
        for (cap, idle) in std::mem::take(&mut self.low) {
            for _ in 0..idle {
                let Some(at) = self.things.iter().position(|(_, s)| *s == cap) else {
                    break;
                };
                let (thing, removed_cap) = self.things.swap_remove(at);
                self.bytes -= removed_cap;
                out.push((thing, removed_cap));
            }
        }
        for (_, cap) in &self.things {
            *self.low.entry(*cap).or_insert(0) += 1;
        }
        out
    }
}

struct PoolSlot {
    pool: Mutex<BoundedPool<Chunk>>,
    last_trim_ms: AtomicU64,
    cap: u64,
    spare_bytes: &'static AtomicU64,
}

static SHARED_POOL: PoolSlot = PoolSlot {
    pool: Mutex::new(BoundedPool::new()),
    last_trim_ms: AtomicU64::new(0),
    cap: SHARED_SPARE_CAP,
    spare_bytes: &SPARE_SHARED_BYTES,
};

static OVERSIZED_SCRATCH_POOL: PoolSlot = PoolSlot {
    pool: Mutex::new(BoundedPool::new()),
    last_trim_ms: AtomicU64::new(0),
    cap: OVERSIZED_SCRATCH_SPARE_CAP,
    spare_bytes: &SPARE_SCRATCH_BYTES,
};

#[inline]
fn slot_for(kind: UploadKind) -> &'static PoolSlot {
    match kind {
        UploadKind::Shared => &SHARED_POOL,
        UploadKind::OversizedScratch => &OVERSIZED_SCRATCH_POOL,
    }
}

fn alloc_uncached(host: &Host, alloc_size: u64, kind: UploadKind, pooled: bool) -> Option<Chunk> {
    let (buffer, data) = match kind {
        UploadKind::Shared => host.shared_buffer(alloc_size)?,
        UploadKind::OversizedScratch => host.upload_buffer(alloc_size)?,
    };
    name(&buffer, || match (kind, pooled) {
        (UploadKind::Shared, true) => format!("list upload pooled {alloc_size:#x}"),
        (UploadKind::Shared, false) => format!("list upload {alloc_size:#x}"),
        (UploadKind::OversizedScratch, true) => format!("list scratch large pooled {alloc_size:#x}"),
        (UploadKind::OversizedScratch, false) => format!("list scratch {alloc_size:#x}"),
    });
    Some(Chunk {
        buffer,
        data: data as usize,
    })
}

/// Acquires an upload buffer for `HostList::upload` or oversized `HostList::scratch_at`.
pub(super) fn take(host: &Host, size: u64, kind: UploadKind) -> Option<HeldUpload> {
    if enabled()
        && let Some(bucket) = rounded_size(size)
    {
        let slot = slot_for(kind);
        let reused = {
            let mut pool = slot.pool.lock().unwrap_or_else(|e| e.into_inner());
            let hit = pool.take(size.max(1));
            slot.spare_bytes.store(pool.bytes(), Ordering::Relaxed);
            hit
        };
        if let Some((chunk, capacity)) = reused {
            HITS.fetch_add(1, Ordering::Relaxed);
            return Some(HeldUpload {
                chunk,
                capacity,
                kind: Some(kind),
            });
        }
        MISSES.fetch_add(1, Ordering::Relaxed);
        let chunk = alloc_uncached(host, bucket, kind, true)?;
        return Some(HeldUpload {
            chunk,
            capacity: bucket,
            kind: Some(kind),
        });
    }

    MISSES.fetch_add(1, Ordering::Relaxed);
    let chunk = alloc_uncached(host, size, kind, false)?;
    Some(HeldUpload {
        chunk,
        capacity: size,
        kind: None,
    })
}

/// Returns upload buffers held by a reset or dropped `Deferred` back to the pool
/// if pooling is enabled, the device is live, and the pool holds the sole reference.
pub(super) fn give_back(uploads: Vec<HeldUpload>) {
    if uploads.is_empty() {
        return;
    }
    if !enabled() {
        drop(uploads);
        return;
    }
    let device_ok = host().is_some_and(|h| unsafe { h.device.GetDeviceRemovedReason().is_ok() });
    if !device_ok {
        drop(uploads);
        return;
    }

    let mut to_drop: Vec<Chunk> = Vec::new();
    let mut grouped: [Vec<(Chunk, u64)>; 2] = [Vec::new(), Vec::new()];
    for held in uploads {
        let Some(kind) = held.kind else {
            to_drop.push(held.chunk);
            continue;
        };
        if crate::host::references(&held.chunk.buffer) != 1 {
            DROPPED_SHARED_REF.fetch_add(1, Ordering::Relaxed);
            to_drop.push(held.chunk);
            continue;
        }
        let idx = match kind {
            UploadKind::Shared => 0,
            UploadKind::OversizedScratch => 1,
        };
        grouped[idx].push((held.chunk, held.capacity));
    }

    let now = now_ms();
    for (slot, items) in [
        (&SHARED_POOL, std::mem::take(&mut grouped[0])),
        (&OVERSIZED_SCRATCH_POOL, std::mem::take(&mut grouped[1])),
    ] {
        if items.is_empty() {
            continue;
        }
        let mut pool = slot.pool.lock().unwrap_or_else(|e| e.into_inner());
        for (chunk, cap) in items {
            RETURNED.fetch_add(1, Ordering::Relaxed);
            for (evicted, _) in pool.give(chunk, cap, slot.cap) {
                to_drop.push(evicted);
            }
        }
        let last = slot.last_trim_ms.load(Ordering::Relaxed);
        if now >= last + TRIM_EVERY_MS
            && slot
                .last_trim_ms
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
        {
            for (idle, _) in pool.trim() {
                to_drop.push(idle);
            }
        }
        slot.spare_bytes.store(pool.bytes(), Ordering::Relaxed);
    }

    // Drop evicted, shared-ref, or trimmed resources outside every mutex.
    drop(to_drop);
}

#[cfg(test)]
pub(crate) fn set_upload_reuse(on: bool) {
    TEST_OVERRIDE.store(if on { 2 } else { 1 }, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn drain_spares() {
    let mut dropped = Vec::new();
    for slot in [&SHARED_POOL, &OVERSIZED_SCRATCH_POOL] {
        let mut pool = slot.pool.lock().unwrap_or_else(|e| e.into_inner());
        dropped.extend(std::mem::take(&mut pool.things).into_iter().map(|(c, _)| c));
        pool.low.clear();
        pool.bytes = 0;
        slot.spare_bytes.store(0, Ordering::Relaxed);
    }
    drop(dropped);
}

#[cfg(test)]
pub(crate) fn test_stats() -> [u64; 5] {
    [
        HITS.load(Ordering::Relaxed),
        MISSES.load(Ordering::Relaxed),
        RETURNED.load(Ordering::Relaxed),
        DROPPED_SHARED_REF.load(Ordering::Relaxed),
        SPARE_SHARED_BYTES.load(Ordering::Relaxed) + SPARE_SCRATCH_BYTES.load(Ordering::Relaxed),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static GPU_TEST_GUARD: Mutex<()> = Mutex::new(());

    #[test]
    fn rounded_size_respects_floor_power_of_two_and_max_cap() {
        assert_eq!(rounded_size(0), Some(MIN_BUCKET));
        assert_eq!(rounded_size(1), Some(MIN_BUCKET));
        assert_eq!(rounded_size(64 << 10), Some(64 << 10));
        assert_eq!(rounded_size((64 << 10) + 1), Some(128 << 10));
        assert_eq!(rounded_size(5 << 20), Some(8 << 20));
        assert_eq!(rounded_size(MAX_POOLED), Some(MAX_POOLED));
        assert_eq!(rounded_size(MAX_POOLED + 1), None);
    }

    #[test]
    fn best_fit_avoids_oversized_fragmentation_and_reuses_within_2x() {
        let mut pool: BoundedPool<&'static str> = BoundedPool::new();
        assert!(pool.give("big", 4 << 20, 32 << 20).is_empty());
        assert!(pool.give("mid", 512 << 10, 32 << 20).is_empty());
        assert!(pool.give("small", 128 << 10, 32 << 20).is_empty());

        // 256 KiB allows up to 512 KiB (2x), so "big" (4 MiB) must not be handed out
        // and "small" (128 KiB) is too small; only "mid" matches.
        assert_eq!(pool.take(256 << 10), Some(("mid", 512 << 10)));
        assert_eq!(pool.take(256 << 10), None);
        // "small" still available for 65 KiB (max_cap = 130 KiB >= 128 KiB).
        assert_eq!(pool.take(65 << 10), Some(("small", 128 << 10)));
        // "big" still remains for 3 MiB.
        assert_eq!(pool.take(3 << 20), Some(("big", 4 << 20)));
        assert_eq!(pool.bytes(), 0);
    }

    #[test]
    fn budget_evicts_largest_and_low_water_trim_reclaims_idle() {
        let mut pool: BoundedPool<u32> = BoundedPool::new();
        assert!(pool.give(1, 2 << 20, 4 << 20).is_empty());
        assert!(pool.give(2, 2 << 20, 4 << 20).is_empty());
        // Adding 1 MiB overflows 4 MiB budget -> largest (2 MiB, oldest index 0 = id 1) evicts.
        let evicted = pool.give(3, 1 << 20, 4 << 20);
        assert_eq!(evicted, vec![(1, 2 << 20)]);
        assert_eq!(pool.bytes(), 3 << 20);

        // First trim arms low-water counts; second trim reclaims untouched buffers.
        assert!(pool.trim().is_empty());
        assert_eq!(pool.take(1 << 20), Some((3, 1 << 20)));
        let trimmed = pool.trim();
        assert_eq!(trimmed, vec![(2, 2 << 20)]);
        assert_eq!(pool.bytes(), 0);
    }

    #[test]
    fn exclusive_refcount_guard_refuses_shared_buffer_reuse() {
        let _guard = GPU_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = host() else { return };
        set_upload_reuse(true);
        drain_spares();
        let before = test_stats();

        // Case A: extra external ID3D12Resource clone survives list.reset() -> must not pool.
        {
            let list = host.new_list().unwrap();
            let (held_extra, _) = list.upload(host, 256 << 10).expect("shared upload");
            list.close();
            host.execute(&[&list]);
            list.reset();
            drop(held_extra);
        }
        let after_shared = test_stats();
        assert!(
            after_shared[3] > before[3],
            "external reference must block pooling: before={before:?} after={after_shared:?}"
        );
        assert_eq!(after_shared[4], 0, "shared-ref buffer must not stay spare");

        // Case B: caller drops buffer handle before list.reset() -> refcount == 1 -> pools & hits.
        let list = host.new_list().unwrap();
        {
            let (_tmp, ptr) = list.upload(host, 256 << 10).expect("first upload");
            unsafe { std::ptr::write_bytes(ptr, 0x33, 256 << 10) };
        }
        list.close();
        host.execute(&[&list]);
        list.reset();
        let mid = test_stats();
        assert!(mid[2] > after_shared[2], "clean buffer must return to pool");
        assert!(mid[4] >= (256 << 10) as u64);

        {
            let (_tmp2, _) = list.upload(host, 200 << 10).expect("reused upload");
        }
        list.close();
        host.execute(&[&list]);
        list.reset();
        let after_hit = test_stats();
        assert!(after_hit[0] > mid[0], "second compatible upload must hit pool");
        assert_eq!(after_hit[1], mid[1], "cache hit must not allocate");
        drain_spares();
    }

    #[test]
    fn two_generations_in_flight_do_not_alias_and_reuse_after_reset() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

        let _guard = GPU_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = host() else { return };
        set_upload_reuse(true);
        drain_spares();

        const BYTES: usize = 256 << 10;
        let pat_a = vec![0xA5u8; BYTES];
        let pat_b = vec![0x5Au8; BYTES];

        let make_rb = |bytes: usize| -> ID3D12Resource {
            let mut rb: Option<ID3D12Resource> = None;
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_READBACK,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: bytes as u64,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut rb,
                    )
                    .expect("readback buffer");
            }
            rb.unwrap()
        };

        let dst_a = host.uav_buffer(BYTES as u64).expect("dst_a");
        let dst_b = host.uav_buffer(BYTES as u64).expect("dst_b");
        let rb_a = make_rb(BYTES);
        let rb_b = make_rb(BYTES);

        // Two distinct lists simultaneously open -> must receive distinct upload buffers.
        let list_a = host.new_list().unwrap();
        let list_b = host.new_list().unwrap();
        {
            let (up_a, ptr_a) = list_a.upload(host, BYTES as u64).expect("upload a");
            let (up_b, ptr_b) = list_b.upload(host, BYTES as u64).expect("upload b");
            assert_ne!(
                unsafe { up_a.GetGPUVirtualAddress() },
                unsafe { up_b.GetGPUVirtualAddress() },
                "in-flight lists must never share the same pooled upload buffer"
            );
            unsafe {
                std::ptr::copy_nonoverlapping(pat_a.as_ptr(), ptr_a, BYTES);
                std::ptr::copy_nonoverlapping(pat_b.as_ptr(), ptr_b, BYTES);
                list_a.list.CopyBufferRegion(&dst_a, 0, &up_a, 0, BYTES as u64);
                list_b.list.CopyBufferRegion(&dst_b, 0, &up_b, 0, BYTES as u64);
                list_a.list.ResourceBarrier(&[transition(
                    &dst_a,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list_b.list.ResourceBarrier(&[transition(
                    &dst_b,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list_a.list.CopyBufferRegion(&rb_a, 0, &dst_a, 0, BYTES as u64);
                list_b.list.CopyBufferRegion(&rb_b, 0, &dst_b, 0, BYTES as u64);
                list_a.list.ResourceBarrier(&[transition(
                    &dst_a,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
                list_b.list.ResourceBarrier(&[transition(
                    &dst_b,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
        }
        list_a.close();
        list_b.close();
        host.execute(&[&list_a, &list_b]);

        for (rb, expected, label) in [(&rb_a, &pat_a, "gen1 a"), (&rb_b, &pat_b, "gen1 b")] {
            unsafe {
                let mut ptr = std::ptr::null_mut();
                rb.Map(0, None, Some(&mut ptr)).unwrap();
                assert_eq!(std::slice::from_raw_parts(ptr.cast::<u8>(), BYTES), expected.as_slice(), "{label}");
                rb.Unmap(0, None);
            }
        }
        list_a.reset();
        list_b.reset();

        // Second generation after reset must reuse both pooled buffers with 0 misses.
        let before_gen2 = test_stats();
        let pat_c = vec![0x3Cu8; BYTES];
        let pat_d = vec![0xC3u8; BYTES];
        {
            let (up_a, ptr_a) = list_a.upload(host, BYTES as u64).expect("upload c");
            let (up_b, ptr_b) = list_b.upload(host, BYTES as u64).expect("upload d");
            unsafe {
                std::ptr::copy_nonoverlapping(pat_c.as_ptr(), ptr_a, BYTES);
                std::ptr::copy_nonoverlapping(pat_d.as_ptr(), ptr_b, BYTES);
                list_a.list.CopyBufferRegion(&dst_a, 0, &up_a, 0, BYTES as u64);
                list_b.list.CopyBufferRegion(&dst_b, 0, &up_b, 0, BYTES as u64);
                list_a.list.ResourceBarrier(&[transition(
                    &dst_a,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list_b.list.ResourceBarrier(&[transition(
                    &dst_b,
                    D3D12_RESOURCE_STATE_COPY_DEST,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                )]);
                list_a.list.CopyBufferRegion(&rb_a, 0, &dst_a, 0, BYTES as u64);
                list_b.list.CopyBufferRegion(&rb_b, 0, &dst_b, 0, BYTES as u64);
                list_a.list.ResourceBarrier(&[transition(
                    &dst_a,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
                list_b.list.ResourceBarrier(&[transition(
                    &dst_b,
                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                    D3D12_RESOURCE_STATE_COMMON,
                )]);
            }
        }
        let after_gen2 = test_stats();
        assert_eq!(after_gen2[1], before_gen2[1], "second wave must have zero misses");
        assert_eq!(after_gen2[0], before_gen2[0] + 2, "second wave must hit twice");

        list_a.close();
        list_b.close();
        host.execute(&[&list_a, &list_b]);
        for (rb, expected, label) in [(&rb_a, &pat_c, "gen2 c"), (&rb_b, &pat_d, "gen2 d")] {
            unsafe {
                let mut ptr = std::ptr::null_mut();
                rb.Map(0, None, Some(&mut ptr)).unwrap();
                assert_eq!(std::slice::from_raw_parts(ptr.cast::<u8>(), BYTES), expected.as_slice(), "{label}");
                rb.Unmap(0, None);
            }
        }
        list_a.reset();
        list_b.reset();
        drain_spares();
    }

    #[ignore]
    #[test]
    fn semantic_gpu_memory_upload_reuse_physical_ab_exact() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

        let _guard = GPU_TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let Some(host) = host() else {
            panic!("host GPU unavailable");
        };

        let make_rb = |bytes: u64| -> ID3D12Resource {
            let mut rb: Option<ID3D12Resource> = None;
            unsafe {
                host.device
                    .CreateCommittedResource(
                        &D3D12_HEAP_PROPERTIES {
                            Type: D3D12_HEAP_TYPE_READBACK,
                            ..Default::default()
                        },
                        D3D12_HEAP_FLAG_NONE,
                        &D3D12_RESOURCE_DESC {
                            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                            Width: bytes,
                            Height: 1,
                            DepthOrArraySize: 1,
                            MipLevels: 1,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                            ..Default::default()
                        },
                        D3D12_RESOURCE_STATE_COPY_DEST,
                        None,
                        &mut rb,
                    )
                    .expect("readback buffer");
            }
            rb.unwrap()
        };

        const SIZES: [u64; 3] = [256 << 10, 1 << 20, 4 << 20];
        const OVERSIZED: u64 = 6 << 20;

        let patterns: Vec<Vec<u8>> = SIZES
            .iter()
            .chain(std::iter::once(&OVERSIZED))
            .enumerate()
            .map(|(k, &sz)| {
                (0..sz as usize)
                    .map(|i| ((i.wrapping_mul(13) ^ (i >> 9) ^ ((k + 1) * 0x5D)) & 0xFF) as u8)
                    .collect()
            })
            .collect();

        let uavs: Vec<ID3D12Resource> = SIZES
            .iter()
            .chain(std::iter::once(&OVERSIZED))
            .map(|&sz| host.uav_buffer(sz).expect("uav dst"))
            .collect();
        let rbs: Vec<ID3D12Resource> = SIZES
            .iter()
            .chain(std::iter::once(&OVERSIZED))
            .map(|&sz| make_rb(sz))
            .collect();

        // 1. Exactness phase on physical hardware: both `list.upload` and oversized `list.scratch_at`.
        let verify_mode = |reuse_on: bool| -> u64 {
            set_upload_reuse(reuse_on);
            drain_spares();
            let list_a = host.new_list().unwrap();
            let list_b = host.new_list().unwrap();

            // Warmup pass so pooled mode fills buckets, followed by timed/measured second pass.
            let mut second_pass_misses = 0u64;
            for pass in 0..2 {
                let s0 = test_stats();
                {
                    for (idx, &sz) in SIZES.iter().enumerate() {
                        let (up, ptr) = list_a.upload(host, sz).expect("shared upload");
                        unsafe {
                            std::ptr::copy_nonoverlapping(patterns[idx].as_ptr(), ptr, sz as usize);
                            list_a.list.CopyBufferRegion(&uavs[idx], 0, &up, 0, sz);
                            list_a.list.ResourceBarrier(&[transition(
                                &uavs[idx],
                                D3D12_RESOURCE_STATE_COPY_DEST,
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                            )]);
                            list_a.list.CopyBufferRegion(&rbs[idx], 0, &uavs[idx], 0, sz);
                            list_a.list.ResourceBarrier(&[transition(
                                &uavs[idx],
                                D3D12_RESOURCE_STATE_COPY_SOURCE,
                                D3D12_RESOURCE_STATE_COMMON,
                            )]);
                        }
                    }
                    let (scr, off, ptr) = list_b.scratch_at(OVERSIZED).expect("oversized scratch");
                    let oidx = SIZES.len();
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            patterns[oidx].as_ptr(),
                            ptr,
                            OVERSIZED as usize,
                        );
                        list_b.list.CopyBufferRegion(&uavs[oidx], 0, &scr, off, OVERSIZED);
                        list_b.list.ResourceBarrier(&[transition(
                            &uavs[oidx],
                            D3D12_RESOURCE_STATE_COPY_DEST,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                        )]);
                        list_b.list.CopyBufferRegion(&rbs[oidx], 0, &uavs[oidx], 0, OVERSIZED);
                        list_b.list.ResourceBarrier(&[transition(
                            &uavs[oidx],
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            D3D12_RESOURCE_STATE_COMMON,
                        )]);
                    }
                }
                let s1 = test_stats();
                if pass == 1 {
                    second_pass_misses = s1[1] - s0[1];
                }
                list_a.close();
                list_b.close();
                host.execute(&[&list_a, &list_b]);
                unsafe { host.device.GetDeviceRemovedReason().unwrap() };

                for (idx, pat) in patterns.iter().enumerate() {
                    unsafe {
                        let mut ptr = std::ptr::null_mut();
                        rbs[idx].Map(0, None, Some(&mut ptr)).unwrap();
                        let got = std::slice::from_raw_parts(ptr.cast::<u8>(), pat.len());
                        assert_eq!(got, pat.as_slice(), "readback mismatch idx={idx} pass={pass} reuse={reuse_on}");
                        rbs[idx].Unmap(0, None);
                    }
                }
                list_a.reset();
                list_b.reset();
            }

            let end = test_stats();
            assert!(
                end[4] <= SHARED_SPARE_CAP + OVERSIZED_SCRATCH_SPARE_CAP,
                "spare budget exceeded: {}",
                end[4]
            );
            drain_spares();
            second_pass_misses
        };

        let base_allocs = verify_mode(false);
        let cand_allocs = verify_mode(true);
        assert!(base_allocs > 0, "baseline must allocate without pooling");
        assert_eq!(cand_allocs, 0, "pooled mode must have zero second-pass allocations");

        // 2. Paired ABBA benchmark on physical hardware.
        let run_primary = |reuse_on: bool| -> u128 {
            set_upload_reuse(reuse_on);
            drain_spares();
            let list = host.new_list().unwrap();
            let exec_round = |fill: u8| {
                {
                    for (idx, &sz) in SIZES.iter().enumerate() {
                        let (up, ptr) = list.upload(host, sz).expect("primary upload");
                        unsafe {
                            std::ptr::write_bytes(ptr, fill.wrapping_add(idx as u8), sz as usize);
                            list.list.CopyBufferRegion(&uavs[idx], 0, &up, 0, sz);
                        }
                    }
                }
                list.close();
                host.execute(&[&list]);
                list.reset();
            };

            // Warm pools and command path outside timing window.
            exec_round(0x11);

            let started = std::time::Instant::now();
            for r in 0..8u8 {
                exec_round(0x20u8.wrapping_add(r));
            }
            let elapsed_ns = started.elapsed().as_nanos();
            drain_spares();
            elapsed_ns
        };

        // Unrelated small-scratch control path (never uses upload_pool).
        let ctrl_dst = host.uav_buffer(64 << 10).expect("ctrl dst");
        let run_control = |reuse_on: bool| -> u128 {
            set_upload_reuse(reuse_on);
            let list = host.new_list().unwrap();
            let exec_ctrl = |fill: u8| {
                {
                    let (scr, off, ptr) = list.scratch_at(64 << 10).expect("ctrl scratch");
                    unsafe {
                        std::ptr::write_bytes(ptr, fill, 64 << 10);
                        list.list.CopyBufferRegion(&ctrl_dst, 0, &scr, off, 64 << 10);
                    }
                }
                list.close();
                host.execute(&[&list]);
                list.reset();
            };
            exec_ctrl(0x41);
            let started = std::time::Instant::now();
            for r in 0..8u8 {
                exec_ctrl(0x50u8.wrapping_add(r));
            }
            started.elapsed().as_nanos()
        };

        for _ in 0..4 {
            let _ = run_primary(false);
            let _ = run_primary(true);
            let _ = run_control(false);
            let _ = run_control(true);
        }

        const BLOCKS: usize = 24;
        let median = |mut v: Vec<f64>| -> f64 {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        };
        let (mut p_base, mut p_cand) = (Vec::with_capacity(BLOCKS), Vec::with_capacity(BLOCKS));
        let (mut c_base, mut c_cand) = (Vec::with_capacity(BLOCKS), Vec::with_capacity(BLOCKS));
        let (mut aa0_a, mut aa0_b) = (Vec::with_capacity(BLOCKS), Vec::with_capacity(BLOCKS));
        let (mut aa1_a, mut aa1_b) = (Vec::with_capacity(BLOCKS), Vec::with_capacity(BLOCKS));

        for b in 0..BLOCKS {
            let order = if b % 2 == 0 {
                [false, true, true, false]
            } else {
                [true, false, false, true]
            };
            let (mut ba, mut ca) = (Vec::with_capacity(2), Vec::with_capacity(2));
            let (mut bc, mut cc) = (Vec::with_capacity(2), Vec::with_capacity(2));
            for on in order {
                let pt = run_primary(on) as f64;
                let ct = run_control(on) as f64;
                if on {
                    ca.push(pt);
                    cc.push(ct);
                } else {
                    ba.push(pt);
                    bc.push(ct);
                }
            }
            p_base.push((ba[0] + ba[1]) * 0.5);
            p_cand.push((ca[0] + ca[1]) * 0.5);
            c_base.push((bc[0] + bc[1]) * 0.5);
            c_cand.push((cc[0] + cc[1]) * 0.5);

            let aa0 = [
                run_primary(false) as f64,
                run_primary(false) as f64,
                run_primary(false) as f64,
                run_primary(false) as f64,
            ];
            aa0_a.push((aa0[0] + aa0[3]) * 0.5);
            aa0_b.push((aa0[1] + aa0[2]) * 0.5);
            let aa1 = [
                run_primary(true) as f64,
                run_primary(true) as f64,
                run_primary(true) as f64,
                run_primary(true) as f64,
            ];
            aa1_a.push((aa1[0] + aa1[3]) * 0.5);
            aa1_b.push((aa1[1] + aa1[2]) * 0.5);
        }

        let p_b_med = median(p_base) / 1e3;
        let p_c_med = median(p_cand) / 1e3;
        let p_delta = (p_c_med - p_b_med) / p_b_med * 100.0;
        let c_b_med = median(c_base) / 1e3;
        let c_c_med = median(c_cand) / 1e3;
        let c_delta = (c_c_med - c_b_med) / c_b_med * 100.0;
        let aa0_b_med = median(aa0_a);
        let aa1_b_med = median(aa1_a);
        let aa0_delta = (median(aa0_b) - aa0_b_med) / aa0_b_med * 100.0;
        let aa1_delta = (median(aa1_b) - aa1_b_med) / aa1_b_med * 100.0;

        println!("SGM_UPLOAD_REUSE_EXACT base_allocs={base_allocs} cand_allocs={cand_allocs} budget_ok=1 exact=1");
        println!(
            "SGM_UPLOAD_REUSE_BENCH primary_base_us={p_b_med:.1} primary_cand_us={p_c_med:.1} primary_delta_pct={p_delta:.2} control_base_us={c_b_med:.1} control_cand_us={c_c_med:.1} control_delta_pct={c_delta:.2} aa0_pct={aa0_delta:.2} aa1_pct={aa1_delta:.2}"
        );
    }
}
