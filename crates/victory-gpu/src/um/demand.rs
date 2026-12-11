use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use super::*;

/// Chunk granularity for contiguous committed demand pools (`1w`): matches
/// RDNA 3's 2 MiB `pte_fragment_size` so promoted chunks keep 2 MiB huge-page
/// PTEs while keeping every CPU `mmap` at exact BO offset 0.
pub(super) const CHUNK_2M: usize = 2 << 20;

/// Only pools at least this large use demand-promoted VRAM; tiny
/// write-combined allocations (< 4 MiB) stay monolithic VRAM.
pub(super) const MIN_POOL_BYTES: u64 = 4 << 20;

/// VRAM headroom reserved below `card_room` for dynamic paged pools (`7`+`15`)
/// on >=16 GiB cards (`room >= 4 GiB`).
const DEMAND_HEADROOM: u64 = 1 << 30;

/// Effective demand-promotion headroom below `room`. Identical to
/// [`DEMAND_HEADROOM`] (1 GiB) whenever `room >= 4 GiB` (all >=16 GiB cards);
/// scales as `room / 4` on smaller rooms so 8-12 GiB cards keep ~1.0-1.4 GiB
/// usable promotion space above baseline live VRAM without risking overflow.
pub(super) fn demand_headroom(room: u64) -> u64 {
    (room / 4).min(DEMAND_HEADROOM)
}

fn chunk_fits(live: u64, planned_bytes: u64, bytes: u64, room: u64) -> bool {
    live.saturating_add(planned_bytes)
        .saturating_add(bytes)
        .saturating_add(demand_headroom(room))
        <= room
}

/// Maximum bytes / chunks promoted in one CP DMA submit batch (`16 MiB`, or
/// up to `64` 64 KiB chunks = `4 MiB` for `5w`).
const MAX_BATCH_BYTES: u64 = 16 << 20;
const MAX_BATCH_CHUNKS: usize = 64;

/// Chunk residency states.
const COLD: u8 = 0;
const WANTED: u8 = 1;
const ON_CARD: u8 = 2;
const DEMOTE: u8 = 3;
const STREAMING: u8 = 4;

/// Per-chunk CPU-write / GPU-demand provenance in [`DemandPool::writes`]:
/// - bits `0..=1`: post-GPU-demand CPU write generations (`0..=3`)
/// - bit `2`: chunk has been requested by the GPU (`demand::want`) since open
///   or last CPU write generation.
const WRITES_MASK: u8 = 0x03;
const SEEN_GPU: u8 = 0x04;

#[cfg(test)]
static ADAPTIVE_WC_ON: AtomicBool = AtomicBool::new(true);

#[inline]
fn adaptive_wc_on() -> bool {
    #[cfg(test)]
    {
        ADAPTIVE_WC_ON.load(Ordering::Acquire)
    }
    #[cfg(not(test))]
    {
        true
    }
}

#[cfg(test)]
pub(super) fn set_adaptive_wc(on: bool) {
    ADAPTIVE_WC_ON.store(on, Ordering::Release);
}

#[cfg(test)]
pub(super) fn test_stats() -> [u64; 5] {
    [
        PROMOTED_CHUNKS.load(Ordering::Relaxed),
        DEMOTED_CHUNKS.load(Ordering::Relaxed),
        SETTLED_RAM_CHUNKS.load(Ordering::Relaxed),
        LIVE_VRAM.load(Ordering::Relaxed),
        MOVE_US.load(Ordering::Relaxed),
    ]
}

/// `DemandPool::holds` high bit: chunk is currently being moved to VRAM.
const MOVING: u32 = 1 << 31;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        static_vram_on() && std::env::var_os("VICTORY_DEMAND_VRAM").is_none_or(|v| v != "0")
    })
}

/// Small-or-set collection of virtual 64 KiB page addresses mapped into one
/// demand chunk, avoiding linear scans when a chunk is heavily aliased.
#[derive(Clone)]
enum ChunkViews {
    Small(Vec<usize>),
    Many(std::collections::HashSet<usize>),
}

impl Default for ChunkViews {
    fn default() -> Self {
        Self::Small(Vec::new())
    }
}

impl ChunkViews {
    const SMALL_LIMIT: usize = 16;

    fn insert(&mut self, page_at: usize) {
        match self {
            Self::Small(v) => {
                if v.contains(&page_at) {
                    return;
                }
                if v.len() < Self::SMALL_LIMIT {
                    v.push(page_at);
                } else {
                    let mut set = std::collections::HashSet::with_capacity(v.len() * 2);
                    set.extend(v.drain(..));
                    set.insert(page_at);
                    *self = Self::Many(set);
                }
            }
            Self::Many(s) => {
                s.insert(page_at);
            }
        }
    }

    fn remove(&mut self, page_at: usize) {
        match self {
            Self::Small(v) => {
                if let Some(pos) = v.iter().position(|&v| v == page_at) {
                    v.swap_remove(pos);
                }
            }
            Self::Many(s) => {
                s.remove(&page_at);
            }
        }
    }

    fn to_vec(&self) -> Vec<usize> {
        match self {
            Self::Small(v) => v.clone(),
            Self::Many(s) => s.iter().copied().collect(),
        }
    }

    fn for_each(&self, mut f: impl FnMut(usize)) {
        match self {
            Self::Small(v) => {
                for &x in v {
                    f(x);
                }
            }
            Self::Many(s) => {
                for &x in s {
                    f(x);
                }
            }
        }
    }
}

struct DemandPool {
    id: usize,
    window: usize,
    bytes: u64,
    grain: usize,
    grain_shift: u32,
    chunks: usize,
    state: Box<[AtomicU8]>,
    /// Per chunk: CPU write / GPU demand provenance (`WRITES_MASK` + `SEEN_GPU`)
    /// so streaming WC buffers stay in RAM while static WC buffers promote.
    writes: Box<[AtomicU8]>,
    /// Per chunk: `MOVING` while a promotion copy is under way, and
    /// below that how many [`WindowHold`]s currently access the pool window.
    holds: Box<[AtomicU32]>,
    /// Per chunk: title 64 KiB page base addresses currently mapped
    /// into this chunk (maintained on `shown`/`hidden`, read once on promotion).
    views: Mutex<Vec<ChunkViews>>,
}

impl DemandPool {
    fn chunk_bytes(&self, chunk: usize) -> u64 {
        (self.bytes - (chunk as u64 * self.grain as u64)).min(self.grain as u64)
    }

    fn card_bytes(&self) -> u64 {
        let mut total = 0u64;
        for c in 0..self.chunks {
            let st = self.state[c].load(Ordering::Relaxed);
            if st == ON_CARD || st == DEMOTE {
                total += self.chunk_bytes(c);
            }
        }
        total
    }
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static POOLS: RwLock<Vec<Option<Arc<DemandPool>>>> = RwLock::new(Vec::new());

/// Serializes promotion passes against pool teardown (`closed`) so a pool's
/// `window` is never passed to `um.place_runs` after `paged_gone`.
static PROMOTING: Mutex<()> = Mutex::new(());

/// Per title 64 KiB page: `0` if not backed by a demand pool, otherwise
/// `((pool_id + 1) << 24) | chunk_index`.
static FORWARD: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];

/// Lock-free dedup bitmap: set on first `want()` for a title 64 KiB page,
/// cleared on `shown()`/`hidden()`. Keeps repeated `want()` calls at ~1 ns.
static ASKED: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];

static WAKE: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();

static PROMOTED_CHUNKS: AtomicU64 = AtomicU64::new(0);
static PROMOTED_BYTES: AtomicU64 = AtomicU64::new(0);
static DEMOTED_CHUNKS: AtomicU64 = AtomicU64::new(0);
static DEMOTED_BYTES: AtomicU64 = AtomicU64::new(0);
static SETTLED_RAM_CHUNKS: AtomicU64 = AtomicU64::new(0);
static DEFERRED_WATCH: AtomicU64 = AtomicU64::new(0);
static DEFERRED_HOLD: AtomicU64 = AtomicU64::new(0);
static FAILED_MOVES: AtomicU64 = AtomicU64::new(0);
static MOVE_US: AtomicU64 = AtomicU64::new(0);

fn wake_pair() -> &'static (Mutex<bool>, Condvar) {
    WAKE.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn wake() {
    let (lock, cvar) = wake_pair();
    let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
    *pending = true;
    cvar.notify_one();
}

fn start_promoter() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("um-demand".into())
            .spawn(|| {
                let (lock, cvar) = wake_pair();
                loop {
                    let deferred = promote_pass();
                    let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !*pending {
                        if deferred {
                            let (guard, _) = cvar
                                .wait_timeout(pending, Duration::from_millis(50))
                                .unwrap_or_else(|e| e.into_inner());
                            pending = guard;
                        } else {
                            pending = cvar.wait(pending).unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    *pending = false;
                }
            });
    });
}

pub(super) struct WindowHold {
    pool: Option<Arc<DemandPool>>,
    chunks: std::ops::Range<usize>,
}

impl Drop for WindowHold {
    fn drop(&mut self) {
        let Some(pool) = &self.pool else {
            return;
        };
        std::sync::atomic::fence(Ordering::SeqCst);
        for chunk in self.chunks.clone() {
            pool.holds[chunk].fetch_sub(1, Ordering::Release);
        }
    }
}

pub(super) fn hold_window(at: usize, len: usize) -> WindowHold {
    if !ACTIVE.load(Ordering::Relaxed) {
        return WindowHold {
            pool: None,
            chunks: 0..0,
        };
    }
    let found = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flatten()
        .find(|p| (p.window..p.window + p.bytes as usize).contains(&at))
        .cloned();
    let Some(pool) = found else {
        return WindowHold {
            pool: None,
            chunks: 0..0,
        };
    };
    let first = (at - pool.window) >> pool.grain_shift;
    let end = (at + len.max(1) - pool.window)
        .div_ceil(pool.grain)
        .min(pool.chunks);
    for chunk in first..end {
        let hold = &pool.holds[chunk];
        loop {
            let seen = hold.load(Ordering::Acquire);
            if seen & MOVING != 0 {
                residency::wait_word(hold, seen, "a read or write through a demand pool window");
            } else if hold
                .compare_exchange(seen, seen + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }
    WindowHold {
        pool: Some(pool),
        chunks: first..end,
    }
}

pub(super) fn window_on_card(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 {
        return false;
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = pools
        .iter()
        .flatten()
        .find(|p| (p.window..p.window + p.bytes as usize).contains(&at))
    else {
        return false;
    };
    window_range_on_card(&pool.state, pool.grain, pool.grain_shift, at - pool.window, len)
}

// The caller holds a window when a stable classification is needed.
fn window_range_on_card(
    state: &[AtomicU8],
    grain: usize,
    grain_shift: u32,
    offset: usize,
    len: usize,
) -> bool {
    if len == 0 {
        return false;
    }
    let first = offset >> grain_shift;
    let end = offset.saturating_add(len).div_ceil(grain).min(state.len());
    (first..end).any(|c| {
        let st = state[c].load(Ordering::Acquire);
        st == ON_CARD || st == DEMOTE
    })
}

pub(super) fn opened(id: usize, window: usize, bytes: u64, grain: usize) {
    if id >= 255 || bytes == 0 || !grain.is_power_of_two() || grain < K64 {
        return;
    }
    let chunks = bytes.div_ceil(grain as u64) as usize;
    if chunks > 0x00ff_ffff {
        return;
    }
    let pool = Arc::new(DemandPool {
        id,
        window,
        bytes,
        grain,
        grain_shift: grain.trailing_zeros(),
        chunks,
        state: (0..chunks).map(|_| AtomicU8::new(COLD)).collect(),
        writes: (0..chunks).map(|_| AtomicU8::new(0)).collect(),
        holds: (0..chunks).map(|_| AtomicU32::new(0)).collect(),
        views: Mutex::new(vec![ChunkViews::default(); chunks]),
    });
    let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
    if pools.len() <= id {
        pools.resize(id + 1, None);
    }
    pools[id] = Some(pool);
    drop(pools);
    ACTIVE.store(true, Ordering::Release);
    start_promoter();
}

pub(super) fn closed(id: usize) -> u64 {
    let pool = {
        let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
        pools.get_mut(id).and_then(Option::take)
    };
    // Wait for any in-flight promotion pass to finish before caller frees window.
    let _guard = PROMOTING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pool) = pool else {
        return 0;
    };
    let views = pool.views.lock().unwrap_or_else(|e| e.into_inner());
    let prefix = ((id as u32) + 1) << 24;
    for list in views.iter() {
        list.for_each(|v| {
            let page = v >> 16;
            if page < PAGES {
                let cur = FORWARD[page].load(Ordering::Relaxed);
                if cur & 0xff00_0000 == prefix {
                    FORWARD[page].store(0, Ordering::Release);
                    ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
                }
            }
        });
    }
    pool.card_bytes()
}

pub(super) fn shown(id: usize, offset: u64, len: usize, at: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || !inside(at, len) {
        return;
    }
    let pool = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(|p| p.as_ref().cloned());
    let Some(pool) = pool else {
        return;
    };
    let prefix = ((id as u32) + 1) << 24;
    let mut views = pool.views.lock().unwrap_or_else(|e| e.into_inner());
    let pages = len >> 16;
    for k in 0..pages {
        let page_at = at + k * K64;
        let off = offset + (k * K64) as u64;
        let chunk = (off >> pool.grain_shift) as usize;
        if chunk >= pool.chunks {
            break;
        }
        let page = page_at >> 16;
        if page >= PAGES {
            break;
        }
        views[chunk].insert(page_at);
        let tag = prefix | (chunk as u32);
        FORWARD[page].store(tag, Ordering::Release);
        let st = pool.state[chunk].load(Ordering::Acquire);
        if st == ON_CARD || st == DEMOTE {
            ASKED[page / 64].fetch_or(1 << (page % 64), Ordering::Relaxed);
            mark_vram(page_at, K64, true);
            mark(&CARD, page_at, K64, true);
        } else if st == STREAMING {
            ASKED[page / 64].fetch_or(1 << (page % 64), Ordering::Relaxed);
        } else {
            ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
        }
    }
}

pub(super) fn hidden(id: usize, offset: u64, len: usize, at: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || !inside(at, len) {
        return;
    }
    let pool = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(|p| p.as_ref().cloned());
    let Some(pool) = pool else {
        return;
    };
    let prefix = ((id as u32) + 1) << 24;
    let mut views = pool.views.lock().unwrap_or_else(|e| e.into_inner());
    let pages = len >> 16;
    for k in 0..pages {
        let page_at = at + k * K64;
        let off = offset + (k * K64) as u64;
        let chunk = (off >> pool.grain_shift) as usize;
        if chunk >= pool.chunks {
            break;
        }
        let page = page_at >> 16;
        if page >= PAGES {
            break;
        }
        views[chunk].remove(page_at);
        let cur = FORWARD[page].load(Ordering::Relaxed);
        if cur & 0xff00_0000 == prefix {
            FORWARD[page].store(0, Ordering::Release);
        }
        ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
        mark_vram(page_at, K64, false);
        mark(&CARD, page_at, K64, false);
    }
}

fn clear_asked_for_chunk(pool: &DemandPool, chunk: usize) {
    if chunk >= pool.chunks {
        return;
    }
    let expected = (((pool.id as u32) + 1) << 24) | (chunk as u32);
    let views = pool.views.lock().unwrap_or_else(|e| e.into_inner())[chunk].to_vec();
    for v in views {
        let page = v >> 16;
        if page < PAGES && FORWARD[page].load(Ordering::Acquire) == expected {
            ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
        }
    }
}

fn note_cpu_write(pool: &DemandPool, chunk: usize) {
    if !adaptive_wc_on() || chunk >= pool.chunks {
        return;
    }
    let st = pool.state[chunk].load(Ordering::Acquire);
    if st == STREAMING || st == DEMOTE {
        return;
    }
    if st == COLD || st == WANTED {
        let cur = pool.writes[chunk].load(Ordering::Acquire);
        if cur & SEEN_GPU != 0 {
            if pool.state[chunk]
                .compare_exchange(st, STREAMING, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                SETTLED_RAM_CHUNKS.fetch_add(1, Ordering::Relaxed);
            }
        } else if cur & WRITES_MASK == 0 {
            let _ = pool.writes[chunk].compare_exchange(
                cur,
                cur | 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
        return;
    }
    if st != ON_CARD {
        return;
    }
    let acc = &pool.writes[chunk];
    let mut cur = acc.load(Ordering::Acquire);
    loop {
        if cur & SEEN_GPU == 0 {
            return;
        }
        let n = (cur & WRITES_MASK).saturating_add(1).min(3);
        let next = n;
        match acc.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                if n >= 2 {
                    if pool.state[chunk]
                        .compare_exchange(ON_CARD, DEMOTE, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        wake();
                    }
                } else {
                    clear_asked_for_chunk(pool, chunk);
                }
                return;
            }
            Err(observed) => cur = observed,
        }
    }
}

pub(super) fn window_written(window: usize, len: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || !adaptive_wc_on() {
        return;
    }
    let pool = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flatten()
        .find(|p| (p.window..p.window + p.bytes as usize).contains(&window))
        .cloned();
    let Some(pool) = pool else {
        return;
    };
    let first = (window - pool.window) >> pool.grain_shift;
    let end = (window + len.max(1) - pool.window)
        .div_ceil(pool.grain)
        .min(pool.chunks);
    for c in first..end {
        note_cpu_write(&pool, c);
    }
}

pub(super) fn cpu_touched(at: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || !adaptive_wc_on() || at >= SPACE.1 {
        return;
    }
    let tag = FORWARD[at >> 16].load(Ordering::Acquire);
    if tag == 0 {
        return;
    }
    let id = ((tag >> 24) as usize).wrapping_sub(1);
    let chunk = (tag & 0x00ff_ffff) as usize;
    let pool = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .and_then(|p| p.as_ref().cloned());
    if let Some(pool) = pool {
        note_cpu_write(&pool, chunk);
    }
}

/// Marks every demand-pool 2 MiB chunk overlapping `[at, at + len)` for
/// one-time promotion from GTT to 2 MiB-aligned VRAM. Lock-free on repeated
/// calls (~1 ns when already requested or outside `1w`/`5w`).
pub(crate) fn want(at: usize, len: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 || at >= SPACE.1 {
        return;
    }
    let first = at >> 16;
    let last = (at.saturating_add(len).min(SPACE.1) - 1) >> 16;
    let mut woke = false;
    let mut cached: Option<(usize, Arc<DemandPool>)> = None;
    for page in first..=last {
        let tag = FORWARD[page].load(Ordering::Relaxed);
        if tag == 0 {
            continue;
        }
        let bit = 1u64 << (page % 64);
        if ASKED[page / 64].load(Ordering::Relaxed) & bit != 0 {
            continue;
        }
        ASKED[page / 64].fetch_or(bit, Ordering::Relaxed);
        let id = ((tag >> 24) as usize).wrapping_sub(1);
        let chunk = (tag & 0x00ff_ffff) as usize;
        let pool = match &cached {
            Some((cid, p)) if *cid == id => p,
            _ => {
                let got = POOLS
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(id)
                    .and_then(|p| p.as_ref().cloned());
                let Some(p) = got else {
                    continue;
                };
                cached = Some((id, p));
                &cached.as_ref().unwrap().1
            }
        };
        if chunk < pool.chunks {
            let st = pool.state[chunk].load(Ordering::Acquire);
            if st == STREAMING {
                continue;
            }
            if adaptive_wc_on() {
                pool.writes[chunk].fetch_or(SEEN_GPU, Ordering::AcqRel);
            }
            if st == COLD
                && pool.state[chunk]
                    .compare_exchange(COLD, WANTED, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                woke = true;
            }
        }
    }
    if woke {
        wake();
    }
}

/// Like [`want`], for unbounded root-view pointers (`lazy::want_onward`):
/// checks lock-free `FORWARD` + `ASKED` first (~1 ns) and only on the first
/// hit looks up the exact enclosing title buffer in `shadow::in_buffer` so
/// root views promote their real buffer without smearing 64 MiB onto adjacent
/// render-target backing.
pub(crate) fn want_bounded(at: usize) {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 {
        return;
    }
    let page = at >> 16;
    if FORWARD[page].load(Ordering::Relaxed) == 0 {
        return;
    }
    let bit = 1u64 << (page % 64);
    if ASKED[page / 64].load(Ordering::Relaxed) & bit != 0 {
        return;
    }
    let len = crate::shadow::in_buffer(at as u64, 1)
        .map_or(K64, |(start, len)| {
            (start.saturating_add(len))
                .saturating_sub(at as u64)
                .max(K64 as u64) as usize
        });
    want(at, len);
}

fn prepare_chunk_batch(
    pools: &[Arc<DemandPool>],
    target_state: u8,
    check_room: bool,
    room: u64,
    any_deferred: &mut bool,
) -> (Vec<(Arc<DemandPool>, usize, u64, Vec<usize>, Vec<usize>)>, Vec<[u64; 3]>, bool) {
    let mut ready: Vec<(Arc<DemandPool>, usize, u64, Vec<usize>, Vec<usize>)> = Vec::new();
    let mut planned_bytes = 0u64;
    let mut more = false;

    'collect: for pool in pools {
        for c in 0..pool.chunks {
            if pool.state[c].load(Ordering::Acquire) != target_state {
                continue;
            }
            if ready.len() >= MAX_BATCH_CHUNKS || planned_bytes >= MAX_BATCH_BYTES {
                more = true;
                break 'collect;
            }
            let bytes = pool.chunk_bytes(c);
            if check_room && !chunk_fits(LIVE_VRAM.load(Ordering::Relaxed), planned_bytes, bytes, room)
            {
                *any_deferred = true;
                continue;
            }
            // Claim the chunk against concurrent `WindowHold`s.
            if pool.holds[c]
                .compare_exchange(0, MOVING, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                DEFERRED_HOLD.fetch_add(1, Ordering::Relaxed);
                *any_deferred = true;
                continue;
            }
            let mut views: Vec<usize> =
                pool.views.lock().unwrap_or_else(|e| e.into_inner())[c].to_vec();
            for &v in &views {
                let _ = crate::watch::retire_guarded(v);
            }
            let mut begun = Vec::with_capacity(views.len());
            let mut ok = true;
            let chunk_pages = (bytes as usize) >> 16;
            if pool.grain > K64 && !views.is_empty() {
                views.sort_unstable();
                let first_at = views[0];
                let contiguous = views.len() == chunk_pages
                    && views.last() == Some(&(first_at + (chunk_pages - 1) * K64));
                if contiguous {
                    match lazy::moving_begin_chunk(first_at, chunk_pages, pool.id) {
                        lazy::Begin::Begun => begun.extend_from_slice(&views),
                        lazy::Begin::NotBound => {}
                        lazy::Begin::Busy => ok = false,
                    }
                } else {
                    for &v in &views {
                        match lazy::moving_begin_for(v, pool.id) {
                            lazy::Begin::Begun => begun.push(v),
                            lazy::Begin::NotBound => {}
                            lazy::Begin::Busy => {
                                ok = false;
                                break;
                            }
                        }
                    }
                }
            } else {
                for &v in &views {
                    match lazy::moving_begin_for(v, pool.id) {
                        lazy::Begin::Begun => begun.push(v),
                        lazy::Begin::NotBound => {}
                        lazy::Begin::Busy => {
                            ok = false;
                            break;
                        }
                    }
                }
            }
            if !ok {
                for v in begun {
                    lazy::moving_end(v);
                }
                release_hold(pool, c);
                DEFERRED_WATCH.fetch_add(1, Ordering::Relaxed);
                *any_deferred = true;
                continue;
            }
            planned_bytes += bytes;
            ready.push((pool.clone(), c, bytes, views, begun));
        }
    }

    let mut runs: Vec<[u64; 3]> = Vec::with_capacity(ready.len());
    for (pool, c, bytes, _, _) in &ready {
        let win = pool.window as u64;
        let off = (*c as u64) * pool.grain as u64;
        if let Some(last) = runs.last_mut()
            && last[0] == win
            && last[1] + last[2] == off
        {
            last[2] += *bytes;
        } else {
            runs.push([win, off, *bytes]);
        }
    }
    (ready, runs, more)
}

/// Promotes queued `WANTED` 2 MiB chunks to 2 MiB-aligned VRAM (and first
/// demotes any `DEMOTE` streaming WC chunks back to system RAM) in bounded
/// batches. Returns `true` if any chunks remain deferred.
fn promote_pass() -> bool {
    let _guard = PROMOTING.lock().unwrap_or_else(|e| e.into_inner());
    let Some(um) = get() else {
        return false;
    };
    let Some((_, room)) = um.vram else {
        return false;
    };
    let mut any_deferred = false;
    loop {
        let pools: Vec<Arc<DemandPool>> = POOLS
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flatten()
            .cloned()
            .collect();
        if pools.is_empty() {
            return false;
        }

        // Phase 1: demote proven streaming WC chunks back to RAM before
        // checking VRAM headroom for newly wanted static chunks.
        let (demote_ready, demote_runs, more_demote) =
            prepare_chunk_batch(&pools, DEMOTE, false, room, &mut any_deferred);
        if !demote_ready.is_empty() {
            let started = Instant::now();
            let moved = um.place_runs(&demote_runs, false, true) && um.settle();
            MOVE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
            if moved {
                for (pool, c, bytes, views, begun) in demote_ready {
                    pool.state[c].store(STREAMING, Ordering::Release);
                    LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
                    DEMOTED_CHUNKS.fetch_add(1, Ordering::Relaxed);
                    DEMOTED_BYTES.fetch_add(bytes, Ordering::Relaxed);
                    let expected = (((pool.id as u32) + 1) << 24) | (c as u32);
                    for v in views {
                        if FORWARD[v >> 16].load(Ordering::Acquire) == expected {
                            mark_vram(v, K64, false);
                            mark(&CARD, v, K64, false);
                        }
                    }
                    for v in begun {
                        lazy::moving_end(v);
                    }
                    release_hold(&pool, c);
                }
            } else {
                FAILED_MOVES.fetch_add(demote_ready.len() as u64, Ordering::Relaxed);
                for (pool, c, _, _, begun) in demote_ready {
                    for v in begun {
                        lazy::moving_end(v);
                    }
                    release_hold(&pool, c);
                }
                return true;
            }
            if more_demote {
                continue;
            }
        }

        // Phase 2: promote queued WANTED chunks to 2 MiB VRAM.
        let (ready, runs, more_wanted) =
            prepare_chunk_batch(&pools, WANTED, true, room, &mut any_deferred);
        if ready.is_empty() {
            return any_deferred;
        }

        let started = Instant::now();
        let moved = um.place_runs(&runs, true, true) && um.settle();
        MOVE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);

        if moved {
            for (pool, c, bytes, views, begun) in ready {
                let _ = pool.state[c].compare_exchange(
                    WANTED,
                    ON_CARD,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
                PROMOTED_CHUNKS.fetch_add(1, Ordering::Relaxed);
                PROMOTED_BYTES.fetch_add(bytes, Ordering::Relaxed);
                let expected = (((pool.id as u32) + 1) << 24) | (c as u32);
                for v in views {
                    if FORWARD[v >> 16].load(Ordering::Acquire) == expected {
                        mark_vram(v, K64, true);
                        mark(&CARD, v, K64, true);
                    }
                }
                for v in begun {
                    lazy::moving_end(v);
                }
                release_hold(&pool, c);
            }
        } else {
            FAILED_MOVES.fetch_add(ready.len() as u64, Ordering::Relaxed);
            for (pool, c, _, _, begun) in ready {
                for v in begun {
                    lazy::moving_end(v);
                }
                release_hold(&pool, c);
            }
            return true;
        }

        if !more_wanted {
            return any_deferred;
        }
    }
}

fn release_hold(pool: &DemandPool, chunk: usize) {
    use windows_sys::Win32::System::Threading::WakeByAddressAll;
    pool.holds[chunk].store(0, Ordering::Release);
    // SAFETY: address of an atomic inside an Arc held by caller.
    unsafe { WakeByAddressAll(pool.holds[chunk].as_ptr().cast()) };
}

/// Synchronously drains all currently `WANTED` chunks (used by card tests).
#[cfg(test)]
pub(super) fn flush() {
    let _ = promote_pass();
}

pub(super) fn line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let (mut on_bytes, mut all_bytes) = (0u64, 0u64);
    let mut detail = String::new();
    for pool in pools.iter().flatten() {
        let on = pool.card_bytes();
        on_bytes += on;
        all_bytes += pool.bytes;
        let g = if pool.grain >= (1 << 20) {
            format!("{}M", pool.grain >> 20)
        } else {
            format!("{}K", pool.grain >> 10)
        };
        let _ = write!(detail, " {}w({g}):{}/{}", pool.id, on >> 20, pool.bytes >> 20);
    }
    if all_bytes == 0 {
        return None;
    }
    let saved = all_bytes.saturating_sub(on_bytes);
    Some(format!(
        "demand VRAM pools: {} MB of {} MB on card ({} MB saved vs static); pools (on/all MB):{detail}; {} chunks promoted, {} demoted ({} MB), {} streaming RAM ({:.2} s moving, {} deferred watch, {} deferred hold, {} failed)",
        on_bytes >> 20,
        all_bytes >> 20,
        saved >> 20,
        PROMOTED_CHUNKS.load(Ordering::Relaxed),
        DEMOTED_CHUNKS.load(Ordering::Relaxed),
        DEMOTED_BYTES.load(Ordering::Relaxed) >> 20,
        SETTLED_RAM_CHUNKS.load(Ordering::Relaxed),
        MOVE_US.load(Ordering::Relaxed) as f64 / 1e6,
        DEFERRED_WATCH.load(Ordering::Relaxed),
        DEFERRED_HOLD.load(Ordering::Relaxed),
        FAILED_MOVES.load(Ordering::Relaxed),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demand_window_detects_any_card_chunk() {
        for grain in [64usize << 10, 2usize << 20] {
            for mask in 0..81usize {
                let mut n = mask;
                let values: Vec<u8> = (0..4)
                    .map(|_| {
                        let state = [COLD, WANTED, ON_CARD][n % 3];
                        n /= 3;
                        state
                    })
                    .collect();
                let state: Vec<AtomicU8> = values.iter().copied().map(AtomicU8::new).collect();
                let boundaries = [
                    0,
                    1,
                    grain - 1,
                    grain,
                    grain + 1,
                    2 * grain - 1,
                    2 * grain,
                    3 * grain,
                    4 * grain - 1,
                    4 * grain,
                ];
                for &start in &boundaries {
                    for &end in &boundaries {
                        if end < start {
                            continue;
                        }
                        let want = (0..4).any(|chunk| {
                            end > start
                                && values[chunk] == ON_CARD
                                && start < (chunk + 1) * grain
                                && end > chunk * grain
                        });
                        assert_eq!(
                            window_range_on_card(
                                &state,
                                grain,
                                grain.trailing_zeros(),
                                start,
                                end - start
                            ),
                            want,
                            "grain={grain} state={values:?} range={start}..{end}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn demand_headroom_keeps_large_cards_unchanged_and_enables_8gb() {
        const MIB: u64 = 1 << 20;
        const GIB: u64 = 1 << 30;
        // >=16 GiB cards (room >= 4 GiB) stay bit-for-bit identical at 1 GiB.
        assert_eq!(demand_headroom(4 * GIB), DEMAND_HEADROOM);
        assert_eq!(demand_headroom(8 * GIB), DEMAND_HEADROOM);
        assert_eq!(demand_headroom(12 * GIB), DEMAND_HEADROOM);
        assert!(chunk_fits(501 * MIB, 0, CHUNK_2M as u64, 8 * GIB));

        // 8 GB card (8,176 MiB reachable -> 2,555 MiB room) gets ~638 MiB
        // headroom, leaving ~1.38 GiB usable above 501 MiB baseline live VRAM
        // (and ~1.01 GiB even alongside 384 MiB of static geometry).
        let room_8gb = title_vram_room(8_176 * MIB, None);
        let headroom = demand_headroom(room_8gb);
        let usable_above_501 = room_8gb.saturating_sub(headroom).saturating_sub(501 * MIB);
        assert!(usable_above_501 >= GIB, "usable={usable_above_501}");
        assert!(usable_above_501 <= 1_536 * MIB, "usable={usable_above_501}");
        assert!(chunk_fits(501 * MIB, 0, CHUNK_2M as u64, room_8gb));
        assert!(chunk_fits(501 * MIB, GIB, CHUNK_2M as u64, room_8gb));
        assert!(!chunk_fits(501 * MIB, 1_536 * MIB, CHUNK_2M as u64, room_8gb));
    }

    struct DemandUnitFixture {
        _guard: std::sync::MutexGuard<'static, ()>,
        id: usize,
        base_page: usize,
        chunks: usize,
        was_active: bool,
        was_adaptive: bool,
        pool: Arc<DemandPool>,
    }

    static DEMAND_UNIT_LOCK: Mutex<()> = Mutex::new(());

    impl DemandUnitFixture {
        fn new(chunks: usize) -> Self {
            let guard = DEMAND_UNIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let was_adaptive = adaptive_wc_on();
            set_adaptive_wc(true);
            let was_active = ACTIVE.swap(true, Ordering::AcqRel);
            let id = 250usize;
            let grain = CHUNK_2M;
            let base_page = (PAGES - 64) - chunks * (grain / K64);
            let pool = Arc::new(DemandPool {
                id,
                window: 0x7100_0000_0000usize,
                bytes: (chunks * grain) as u64,
                grain,
                grain_shift: grain.trailing_zeros(),
                chunks,
                state: (0..chunks).map(|_| AtomicU8::new(COLD)).collect(),
                writes: (0..chunks).map(|_| AtomicU8::new(0)).collect(),
                holds: (0..chunks).map(|_| AtomicU32::new(0)).collect(),
                views: Mutex::new(vec![ChunkViews::default(); chunks]),
            });
            {
                let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
                if pools.len() <= id {
                    pools.resize(id + 1, None);
                }
                assert!(pools[id].is_none());
                pools[id] = Some(Arc::clone(&pool));
            }
            let prefix = ((id as u32) + 1) << 24;
            let mut views = pool.views.lock().unwrap_or_else(|e| e.into_inner());
            for c in 0..chunks {
                for p in 0..(grain / K64) {
                    let page = base_page + c * (grain / K64) + p;
                    let page_at = page << 16;
                    views[c].insert(page_at);
                    FORWARD[page].store(prefix | c as u32, Ordering::Release);
                    ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
                }
            }
            drop(views);
            Self {
                _guard: guard,
                id,
                base_page,
                chunks,
                was_active,
                was_adaptive,
                pool,
            }
        }

        fn at(&self, chunk: usize) -> usize {
            (self.base_page + chunk * (CHUNK_2M / K64)) << 16
        }

        fn win(&self, chunk: usize) -> usize {
            self.pool.window + chunk * CHUNK_2M
        }

        fn is_asked(&self, chunk: usize) -> bool {
            let page = self.base_page + chunk * (CHUNK_2M / K64);
            ASKED[page / 64].load(Ordering::Acquire) & (1 << (page % 64)) != 0
        }
    }

    impl Drop for DemandUnitFixture {
        fn drop(&mut self) {
            for c in 0..self.chunks {
                for p in 0..(CHUNK_2M / K64) {
                    let page = self.base_page + c * (CHUNK_2M / K64) + p;
                    FORWARD[page].store(0, Ordering::Release);
                    ASKED[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
                }
            }
            POOLS.write().unwrap_or_else(|e| e.into_inner())[self.id] = None;
            ACTIVE.store(self.was_active, Ordering::Release);
            set_adaptive_wc(self.was_adaptive);
        }
    }

    #[test]
    fn one_shot_static_wc_upload_promotes_cleanly() {
        let f = DemandUnitFixture::new(2);
        // Initial one-shot upload (no prior GPU demand) stays COLD and becomes WANTED on want().
        window_written(f.win(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), COLD);
        want(f.at(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), WANTED);
        assert_ne!(f.pool.writes[0].load(Ordering::Acquire) & SEEN_GPU, 0);
    }

    #[test]
    fn cross_gpu_use_window_write_cancels_wanted_and_settles_in_ram() {
        let f = DemandUnitFixture::new(2);
        window_written(f.win(0), CHUNK_2M);
        want(f.at(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), WANTED);
        // Overwriting after GPU demand cancels the pending VRAM promotion.
        window_written(f.win(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), STREAMING);
    }

    #[test]
    fn repeated_post_promotion_writes_queue_demotion_to_ram() {
        let f = DemandUnitFixture::new(2);
        // Simulate static promotion on chunk 0.
        f.pool.state[0].store(ON_CARD, Ordering::Release);
        f.pool.writes[0].store(SEEN_GPU, Ordering::Release);
        // Generation 1 post-promotion write clears SEEN_GPU & ASKED, keeps ON_CARD.
        window_written(f.win(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), ON_CARD);
        assert!(!f.is_asked(0));
        // GPU reads again, setting SEEN_GPU.
        want(f.at(0), CHUNK_2M);
        assert_ne!(f.pool.writes[0].load(Ordering::Acquire) & SEEN_GPU, 0);
        // Generation 2 post-promotion write queues demotion to RAM.
        window_written(f.win(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), DEMOTE);
    }

    #[test]
    fn same_generation_multi_write_does_not_demote_static_patch() {
        let f = DemandUnitFixture::new(2);
        f.pool.state[0].store(ON_CARD, Ordering::Release);
        f.pool.writes[0].store(SEEN_GPU, Ordering::Release);
        // Two sub-chunk patches within the same generation without intervening GPU read.
        window_written(f.win(0), 64 << 10);
        window_written(f.win(0) + (64 << 10), 64 << 10);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), ON_CARD);
        assert_eq!(f.pool.writes[0].load(Ordering::Acquire) & WRITES_MASK, 1);
    }

    #[test]
    fn streaming_chunk_keeps_asked_fast_exit_without_requeue() {
        let f = DemandUnitFixture::new(2);
        f.pool.state[0].store(STREAMING, Ordering::Release);
        want(f.at(0), CHUNK_2M);
        assert_eq!(f.pool.state[0].load(Ordering::Acquire), STREAMING);
        assert!(f.is_asked(0));
    }
}

#[cfg(test)]
mod chunk_views_tests {
    use super::ChunkViews;

    #[test]
    fn chunk_views_promotes_dedups_and_removes_cleanly() {
        let mut cv = ChunkViews::default();
        for i in 0..40usize {
            cv.insert(0x2000_0000 + i * 0x1_0000);
        }
        cv.insert(0x2000_0000);
        assert!(matches!(cv, ChunkViews::Many(_)));
        assert_eq!(cv.to_vec().len(), 40);
        for i in 0..20usize {
            cv.remove(0x2000_0000 + i * 0x1_0000);
        }
        let mut remaining = cv.to_vec();
        remaining.sort_unstable();
        let expected: Vec<usize> = (20..40usize).map(|i| 0x2000_0000 + i * 0x1_0000).collect();
        assert_eq!(remaining, expected);
    }
}
