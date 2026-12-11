use super::*;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(200);
const COLD: u8 = 150;
const NEVER: u64 = 600;
const BUSY: usize = 512;
const WHOLE: usize = 64 << 20;
const READ: usize = 4096;
const PROBATION: u8 = 25;
const WARM: u8 = 2;
/// Sustained GPU-read ticks (1.6 s) required before moving a `card_written`
/// page whole to VRAM, so transient Pool 15 pages the CPU reads right after
/// creation stay in RAM instead of triggering whole-up + `DOWN_TOUCHED` churn,
/// while persistent Pool 7 dynamic buffers and live RT BVHs stay resident.
const WARM_WRITTEN: u8 = 8;
const RESERVE: u64 = 768 << 20;
const LOW: u64 = 384 << 20;
const RUN: usize = 16;
const WAVE: u64 = 5;
const MOST: usize = 384;
const RETIRES: usize = 48;
const VIEWS: usize = 4;
const MOST_POOLS: usize = 255;

const ON_CARD: u8 = 1;
const RETIRED: u8 = 2;
const CROWDED: u8 = 4;
const TOUCHED: u8 = 8;
const STRIKES: u8 = 0xf0;
/// Strikes after which a non-combined page stays in RAM: the CPU took it down
/// this many times across doubling probations. Without this cap, probation
/// stopped at 51 s and CPU-touched pages thrashed up and down forever
/// (upstream `7910104`).
const SETTLED: u8 = 4;

/// Access-provenance bits in [`Paged::access`]:
/// - bits `0..=1`: cross-tick RAM write generation counter (`0..=3`),
///   preventing repeated CPU-written streaming slots from triggering a doomed
///   first-bounce promotion without penalizing multi-chunk static uploads
///   within the same tick.
/// - bit `2`: CPU `read_through` observed on a RAM page.
/// - bit `3`: page was written in RAM during the current 200 ms tick.
const PROV_WRITES_MASK: u8 = 0x03;
const PROV_CPU_READ: u8 = 0x04;
const PROV_WRITTEN_TICK: u8 = 0x08;

#[cfg(test)]
static ACCESS_PROVENANCE_ON: AtomicBool = AtomicBool::new(true);

#[inline]
fn access_provenance_on() -> bool {
    #[cfg(test)]
    {
        ACCESS_PROVENANCE_ON.load(Ordering::Acquire)
    }
    #[cfg(not(test))]
    {
        true
    }
}

#[cfg(test)]
static GOVERN_PAUSED: AtomicBool = AtomicBool::new(false);
#[cfg(test)]
static GOVERN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(super) struct PauseGovern;

#[cfg(test)]
impl PauseGovern {
    pub(super) fn new() -> Self {
        GOVERN_PAUSED.store(true, Ordering::Release);
        drop(GOVERN_LOCK.lock().unwrap_or_else(|e| e.into_inner()));
        Self
    }
}

#[cfg(test)]
impl Drop for PauseGovern {
    fn drop(&mut self) {
        GOVERN_PAUSED.store(false, Ordering::Release);
    }
}

#[cfg(test)]
pub(super) fn set_access_provenance(on: bool) {
    ACCESS_PROVENANCE_ON.store(on, Ordering::Release);
}

#[cfg(test)]
pub(super) fn test_step(ticks: u64) {
    tick(ticks);
    drain();
}

#[cfg(test)]
pub(super) fn test_counts() -> [u64; 5] {
    [
        COUNTS[UP].load(Ordering::Relaxed) + COUNTS[UP_SEEN].load(Ordering::Relaxed),
        COUNTS[COPIES].load(Ordering::Relaxed),
        COUNTS[DOWN_WRITTEN].load(Ordering::Relaxed),
        COUNTS[DOWN_TOUCHED].load(Ordering::Relaxed),
        COUNTS[STRUCK].load(Ordering::Relaxed),
    ]
}

/// Whether a page's accumulated CPU-touch strikes have reached [`SETTLED`],
/// keeping it in RAM permanently.
fn settled_strikes(flags: u8) -> bool {
    (flags & STRIKES) >> 4 >= SETTLED
}

const UP: usize = 0;
const DOWN_COLD: usize = 1;
const DOWN_ROOM: usize = 2;
const DOWN_TOUCHED: usize = 3;
const RETIRINGS: usize = 4;
const STRUCK: usize = 5;
const MOVE_MICROS: usize = 6;
const WAITING: usize = 7;
const HEATED: usize = 8;
const NOT_PLACED: usize = 9;
const HELD_BACK: usize = 10;
const FREE_MB: usize = 11;
const UP_SEEN: usize = 12;
const KEPT_ON: usize = 13;
const COPIES: usize = 14;
const DOWN_WRITTEN: usize = 15;
const DOWN_CARD: usize = 16;

struct Paged {
    window: usize,
    bytes: u64,
    opened: u64,
    combined: AtomicBool,
    age: Box<[AtomicU8]>,
    hits: Box<[AtomicU8]>,
    flags: Box<[AtomicU8]>,
    quiet: Box<[AtomicU8]>,
    views: Box<[AtomicU32]>,
    /// Per page: [`MOVING`] while a move of it is under way, and below that
    /// how many [`WindowHold`]s read or write it through the pool's window.
    holds: Box<[AtomicU32]>,
    /// First touches by the CPU of pages kept off it ([`faulted`]): reads
    /// and writes of pages on the card, reads and writes of watched pages.
    kinds: [AtomicU64; 4],
    /// Per page, while it is on the card and the CPU has not reached it:
    /// what its bytes summed to as it went up; 0 otherwise. Empty unless
    /// [`audit`].
    sums: Box<[AtomicU64]>,
    /// The audit's findings ([`SAME_REACHED`] and on).
    audits: [AtomicU64; 5],
    /// Per page: 1 while it has, or is being given, a copy on the card
    /// beside its own frame ([`copy_up`], [`collapse`]).
    rep: Box<[AtomicU8]>,
    /// Per page: RAM-side access provenance (`PROV_*` bits) so repeated
    /// cross-tick streaming writes and CPU-read `card_written` buffers stay in
    /// RAM instead of first-bounce migrating up to VRAM and immediately down.
    access: Box<[AtomicU8]>,
    /// Page-ticks by state ([`HOT_CARD`] and on), summed at every tick with
    /// [`reads`].
    hot: [AtomicU64; 9],
}

impl Paged {
    fn pages(&self) -> usize {
        self.flags.len()
    }

    fn page_bytes(&self, index: usize) -> u64 {
        (self.bytes - (index * K64) as u64).min(K64 as u64)
    }

    fn views_of(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        self.views[index * VIEWS..(index + 1) * VIEWS]
            .iter()
            .map(|v| v.load(Ordering::Acquire) as usize)
            .filter(|&v| v != 0)
            .map(|v| v << 16)
    }
}

static POOLS: RwLock<Vec<Option<Arc<Paged>>>> = RwLock::new(Vec::new());
static HEAT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static FORWARD: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
static COUNTS: [AtomicU64; 17] = [const { AtomicU64::new(0) }; 17];

/// Title pages that show a pool page with a copy on the card ([`Paged::rep`]).
static COPIED: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];

/// Title pages the card may have written lately ([`card_writes`]): those of
/// the round now and of the round before ([`WRITTEN_NOW`], changed every
/// [`WRITTEN_TICKS`]). Such a page gets no copy on the card: the card's write
/// would land in the copy and never reach the page's own frame.
static WRITTEN: [[AtomicU64; PAGES / 64]; 2] =
    [const { [const { AtomicU64::new(0) }; PAGES / 64] }; 2];
static WRITTEN_NOW: AtomicUsize = AtomicUsize::new(0);

/// Ticks of a round of [`WRITTEN`]: 30 s.
const WRITTEN_TICKS: u64 = 150;

/// Whether a page that goes to the card gets a copy there and keeps its own
/// frame in memory, where the CPU and the pool window stay (on unless
/// `VICTORY_PAGE_COPIES=0`). The page moved whole before: its bytes were
/// copied up and, at the CPU's next touch, down again, and a thread that
/// touched it meanwhile waited for the card's queue, 20 to 42 ms at the
/// longest in every 5 s (run `play-20261202-150300`). With a copy the CPU
/// never waits: whoever is about to write the page takes the copy away
/// first, which copies nothing ([`collapse`]). Off with the audit, which
/// compares what a page holds on the card with what it went up with.
fn copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !audit() && std::env::var_os("VICTORY_PAGE_COPIES").is_none_or(|v| v != "0")
    })
}

fn bit(bits: &[AtomicU64; PAGES / 64], page: usize, set: bool) {
    let Some(word) = bits.get(page / 64) else {
        return;
    };
    if set {
        word.fetch_or(1 << (page % 64), Ordering::Relaxed);
    } else {
        word.fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
    }
}

/// Whether the card may have written page `index` lately, by any address
/// that shows it.
fn card_written(paged: &Paged, index: usize) -> bool {
    paged.views_of(index).any(|view| {
        let page = view >> 16;
        WRITTEN
            .iter()
            .any(|round| round[page / 64].load(Ordering::Relaxed) & 1 << (page % 64) != 0)
    })
}

/// Coalesces `(pool_window, page_index, page_bytes)` entries into contiguous
/// `[pool_window, byte_offset, byte_len]` runs for one batched
/// `um.collapse_runs()` driver call.
fn coalesce_collapse_runs(pages: &mut [(u64, usize, u64)]) -> Vec<[u64; 3]> {
    if pages.is_empty() {
        return Vec::new();
    }
    pages.sort_unstable_by_key(|&(win, idx, _)| (win, idx));
    let mut runs: Vec<[u64; 3]> = Vec::new();
    for &(win, idx, bytes) in pages.iter() {
        let off = (idx * K64) as u64;
        if let Some(last) = runs.last_mut()
            && last[0] == win
            && last[1] + last[2] == off
        {
            last[2] += bytes;
        } else {
            runs.push([win, off, bytes]);
        }
    }
    runs
}

/// Takes the copy on the card from page `index`, if it has one or is being
/// given one: the card reads the page's own frame from its next submission
/// on. Nothing is copied or waited for. Counted as `why`.
fn collapse(paged: &Paged, index: usize, why: usize) -> bool {
    if paged
        .rep
        .get(index)
        .is_none_or(|rep| rep.swap(0, Ordering::AcqRel) == 0)
    {
        return false;
    }
    if let Some(um) = get() {
        um.collapse_runs(&[[
            paged.window as u64,
            (index * K64) as u64,
            paged.page_bytes(index),
        ]]);
    }
    for view in paged.views_of(index) {
        bit(&COPIED, view >> 16, false);
    }
    placed(paged, index, false);
    count(why, 1);
    true
}

/// Claims replicas on `indices` of `paged` and collapses all of them in a
/// single batched `um.collapse_runs()` call (one `um->lock` acquisition instead
/// of one per 64 KiB page). Returns the page indices that had a replica.
fn collapse_pages(
    paged: &Paged,
    indices: impl IntoIterator<Item = usize>,
    why: usize,
) -> Vec<usize> {
    let mut taken: Vec<usize> = Vec::new();
    let mut raw: Vec<(u64, usize, u64)> = Vec::new();
    for index in indices {
        if paged
            .rep
            .get(index)
            .is_some_and(|rep| rep.swap(0, Ordering::AcqRel) != 0)
        {
            taken.push(index);
            raw.push((paged.window as u64, index, paged.page_bytes(index)));
        }
    }
    if taken.is_empty() {
        return taken;
    }
    if let Some(um) = get() {
        let runs = coalesce_collapse_runs(&mut raw);
        um.collapse_runs(&runs);
    }
    for &index in &taken {
        for view in paged.views_of(index) {
            bit(&COPIED, view >> 16, false);
        }
        placed(paged, index, false);
    }
    count(why, taken.len() as u64);
    taken
}

/// The card is about to write the title memory of `ranges` (start, end), in
/// place: called before the submission that does is sent. Pages there that
/// have a copy on the card lose it, so the write lands in their own frames,
/// and get none for a while ([`WRITTEN`]).
pub(crate) fn card_writes(ranges: &[(usize, usize)]) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let now = &WRITTEN[WRITTEN_NOW.load(Ordering::Relaxed) & 1];
    let mut taken: Vec<(Arc<Paged>, usize)> = Vec::new();
    let mut raw: Vec<(u64, usize, u64)> = Vec::new();
    for &(start, end) in ranges {
        if start >= end || start >= SPACE.1 {
            continue;
        }
        let (first, last) = (start >> 16, (end.min(SPACE.1) - 1) >> 16);
        for word in first / 64..=last / 64 {
            let low = if word == first / 64 { first % 64 } else { 0 };
            let high = if word == last / 64 { last % 64 } else { 63 };
            let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
            if now[word].load(Ordering::Relaxed) & mask != mask {
                now[word].fetch_or(mask, Ordering::Relaxed);
            }
            let mut copied = COPIED[word].load(Ordering::Relaxed) & mask;
            while copied != 0 {
                let page = word * 64 + copied.trailing_zeros() as usize;
                copied &= copied - 1;
                if let Some((id, index)) = forward(page)
                    && let Some(paged) = pool(id).filter(|p| index < p.pages())
                    && paged
                        .rep
                        .get(index)
                        .is_some_and(|rep| rep.swap(0, Ordering::AcqRel) != 0)
                {
                    raw.push((paged.window as u64, index, paged.page_bytes(index)));
                    taken.push((paged, index));
                }
            }
        }
    }
    if !taken.is_empty() {
        if let Some(um) = get() {
            let runs = coalesce_collapse_runs(&mut raw);
            um.collapse_runs(&runs);
        }
        for (paged, index) in &taken {
            for view in paged.views_of(*index) {
                bit(&COPIED, view >> 16, false);
            }
            placed(paged, *index, false);
        }
        count(DOWN_CARD, taken.len() as u64);
    }
}
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SAMPLING: AtomicBool = AtomicBool::new(false);
static SEEN: [AtomicU64; 1 << 13] = [const { AtomicU64::new(0) }; 1 << 13];
static ROUND: AtomicU64 = AtomicU64::new(0);
static BUSY_TICKS: AtomicU64 = AtomicU64::new(0);

const SAME_REACHED: usize = 0;
const CHANGED_REACHED: usize = 1;
const SAME_DOWN: usize = 2;
const CHANGED_DOWN: usize = 3;
const OURS: usize = 4;

/// Bytes and nanoseconds of the audit's reads of pages on the card through
/// the pool windows: with plain loads, then with streaming loads.
static CARD_READ: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The first pages the audit found changed on the card, by a title address
/// that shows them (0: none yet), and how many were found.
static CHANGED_AT: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
static CHANGED: AtomicUsize = AtomicUsize::new(0);

/// Whether pages that go up are checked for writes of the card
/// (`VICTORY_PAGE_AUDIT=1`): a page's bytes are summed as it goes up, and
/// again from the card when the CPU first reaches it or it comes down
/// unreached. A sum that differs is a write on the card: nothing of the
/// CPU's reaches the page between the two but a write of ours through the
/// window, which takes the page out of the audit ([`wrote_window`]). The
/// second read is from the card (64 KiB through the window), on the thread
/// that touched the page: touch waits are longer with this on.
fn audit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGE_AUDIT").is_some_and(|v| v == "1"))
}

/// What the page's bytes sum to, read through the pool's window; never 0.
/// `None` if a read failed. The caller keeps the page from moving. Reads of
/// a page on the card are timed, pages of odd index with streaming loads.
fn sum(paged: &Paged, index: usize, card: bool) -> Option<u64> {
    let (at, len) = (paged.window + index * K64, paged.page_bytes(index) as usize);
    let streamed = index % 2 == 1;
    let mut piece = [0u64; 512];
    let mut sum = 0u64;
    let mut nanos = 0;
    for done in (0..len).step_by(size_of_val(&piece)) {
        let n = (len - done).min(size_of_val(&piece));
        if !n.is_multiple_of(8) {
            piece[n / 8] = 0;
        }
        let (to, from) = (piece.as_mut_ptr().cast::<u8>(), (at + done) as *const u8);
        let started = Instant::now();
        // SAFETY: the window's page, of that many bytes; a fault there
        // fails the read.
        let read = unsafe {
            if streamed {
                crate::safecopy::read_wc(to, from, n)
            } else {
                crate::safecopy::copy(to, from, n)
            }
        };
        nanos += started.elapsed().as_nanos() as u64;
        if !read {
            return None;
        }
        for &word in &piece[..n.div_ceil(8)] {
            sum = (sum ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            sum ^= sum >> 29;
        }
    }
    if card {
        let which = 2 * usize::from(streamed);
        CARD_READ[which].fetch_add(len as u64, Ordering::Relaxed);
        CARD_READ[which + 1].fetch_add(nanos, Ordering::Relaxed);
    }
    Some(sum | 1)
}

/// The audit, for a page about to go up (claimed, in RAM).
fn going_up(paged: &Paged, index: usize) {
    if let Some(cell) = paged.sums.get(index) {
        cell.store(sum(paged, index, false).unwrap_or(0), Ordering::Release);
    }
}

/// The audit, for a page on the card that the CPU is about to reach
/// (`reached`), or that is about to come down (claimed): whether its bytes
/// are those it went up with.
fn compare(paged: &Paged, index: usize, reached: bool) {
    let Some(cell) = paged.sums.get(index) else {
        return;
    };
    let was = cell.swap(0, Ordering::AcqRel);
    if was == 0 {
        return;
    }
    if let Some(now) = sum(paged, index, true) {
        let what = match (reached, now == was) {
            (true, true) => SAME_REACHED,
            (true, false) => CHANGED_REACHED,
            (false, true) => SAME_DOWN,
            (false, false) => CHANGED_DOWN,
        };
        paged.audits[what].fetch_add(1, Ordering::Relaxed);
        if now != was
            && let Some(view) = paged.views_of(index).next()
            && let Some(cell) = CHANGED_AT.get(CHANGED.fetch_add(1, Ordering::Relaxed))
        {
            cell.store(view, Ordering::Relaxed);
        }
    }
}

/// The CPU is about to get the view at `at` (`lazy::materialize`, which
/// keeps a move of the page from beginning meanwhile): a page with a copy
/// on the card loses it before the CPU can write.
pub(super) fn reaching(at: usize) {
    let Some((id, index)) = forward(at >> 16) else {
        return;
    };
    let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
        return;
    };
    if collapse(&paged, index, DOWN_TOUCHED) {
        strike(&paged, index);
    } else if audit() && paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0 {
        compare(&paged, index, true);
    }
}

/// A write of ours through the pool window at `[window, window + len)`,
/// its pages held ([`hold_window`]): those with a copy on the card lose it
/// (the write lands in the page's own frame), and those on the card leave
/// the audit.
pub fn window_written(window: usize, len: usize) {
    if !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let found = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .flatten()
        .find(|p| (p.window..p.window + p.bytes as usize).contains(&window))
        .cloned();
    let Some(paged) = found else {
        return;
    };
    let first = (window - paged.window) / K64;
    let end = (window + len.max(1) - paged.window)
        .div_ceil(K64)
        .min(paged.pages());
    let collapsed = collapse_pages(&paged, first..end, DOWN_WRITTEN);
    let combined = paged.combined.load(Ordering::Relaxed);
    let mut ci = 0usize;
    for index in first..end {
        if collapsed.get(ci) == Some(&index) {
            ci += 1;
            // A page written through the pool window (e.g., DirectStorage
            // streaming into Pool 15) had its read-only replica revoked: cool
            // down its heat and strike it so one-time streamed pages back off
            // cleanly while repeatedly overwritten streaming slots settle in RAM
            // after `SETTLED` collisions instead of ping-ponging under `um->lock`.
            paged.hits[index].store(0, Ordering::Relaxed);
            strike(&paged, index);
        } else if access_provenance_on()
            && !combined
            && paged.flags[index].load(Ordering::Acquire) & ON_CARD == 0
        {
            note_ram_write(&paged, index);
        }
    }
    for index in first..end {
        if let Some(cell) = paged.sums.get(index)
            && paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0
            && cell.swap(0, Ordering::AcqRel) != 0
        {
            paged.audits[OURS].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A fault at `at`, a page the CPU is kept off: counted by what the access
/// was and where the page is. Only the first access of a page faults: one
/// read first may be written after, and the other way round.
pub(crate) fn faulted(at: usize, write: bool) {
    let Some((id, index)) = forward(at >> 16) else {
        return;
    };
    let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
        return;
    };
    if paged.combined.load(Ordering::Relaxed) {
        return;
    }
    let flags = paged.flags[index].load(Ordering::Relaxed);
    let class = if flags & ON_CARD != 0 {
        0
    } else if flags & RETIRED != 0 {
        2
    } else {
        return;
    };
    paged.kinds[class + usize::from(write)].fetch_add(1, Ordering::Relaxed);
}

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn pool(id: usize) -> Option<Arc<Paged>> {
    POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
        .flatten()
}

/// A page's move is under way ([`Paged::holds`]).
const MOVING: u32 = 1 << 31;
/// A read-only replica copy is under way ([`Paged::holds`]): allows concurrent
/// [`WindowHold`] reads/writes (which collapse `rep`), while serializing new
/// `um::map` aliases of the exact same page without taking `um.state()`.
const COPYING: u32 = 1 << 30;

/// Waits while the atomic `word` holds `seen`, a value of its size (bounded:
/// a move that takes a second or more is told, and waited for on).
pub(super) fn wait_word<A, V>(word: &A, seen: V, what: &str) {
    use windows_sys::Win32::System::Threading::WaitOnAddress;
    debug_assert_eq!(size_of::<A>(), size_of::<V>());
    let began = Instant::now();
    // SAFETY: the address and the compared value are of the same size, and
    // live on through the call.
    let woken = unsafe {
        WaitOnAddress(
            (word as *const A).cast(),
            (&raw const seen).cast(),
            size_of::<V>(),
            1000,
        )
    };
    if woken == 0 && began.elapsed() >= Duration::from_secs(1) {
        tracing::warn!(
            what,
            "unified memory: a page move has gone on for a second and more; waiting on"
        );
    }
}

/// Pages of a pool window held for reading or writing through it: no move
/// of them begins until this is dropped. Held only for pools whose pages
/// move (`opened`).
pub struct WindowHold {
    paged: Option<Arc<Paged>>,
    pages: std::ops::Range<usize>,
}

impl WindowHold {
    pub(super) fn empty() -> Self {
        Self {
            paged: None,
            pages: 0..0,
        }
    }
}

impl Drop for WindowHold {
    fn drop(&mut self) {
        let Some(paged) = &self.paged else {
            return;
        };
        // Write-combined stores through the window are done before the page
        // can be taken for a move.
        std::sync::atomic::fence(Ordering::SeqCst);
        for index in self.pages.clone() {
            paged.holds[index].fetch_sub(1, Ordering::Release);
        }
    }
}

/// Holds the pages of `[at, at + len)` of a pool window, after any move of
/// them under way has ended (the window shows a moving page's old frame,
/// read-only, until then). Address ranges outside pool windows hold nothing.
pub fn hold_window(at: usize, len: usize) -> WindowHold {
    let found = ACTIVE.load(Ordering::Relaxed).then(|| {
        POOLS
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flatten()
            .find(|p| (p.window..p.window + p.bytes as usize).contains(&at))
            .cloned()
    });
    let Some(paged) = found.flatten() else {
        return WindowHold {
            paged: None,
            pages: 0..0,
        };
    };
    let first = (at - paged.window) / K64;
    let end = (at + len.max(1) - paged.window)
        .div_ceil(K64)
        .min(paged.pages());
    for index in first..end {
        let hold = &paged.holds[index];
        loop {
            let seen = hold.load(Ordering::Acquire);
            if seen & MOVING != 0 {
                wait_word(hold, seen, "a read or write through a pool window");
            } else if hold
                .compare_exchange(seen, seen + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }
    WindowHold {
        paged: Some(paged),
        pages: first..end,
    }
}

/// Holds the pages of `[offset, offset + len)` of paged pool `id` across
/// `um::map`, waiting only for any in-flight whole move or replica copy on
/// those exact pages and collapsing existing replicas before a writable alias
/// is installed.
pub(super) fn alias_begin(id: usize, offset: u64, len: usize, writable: bool) -> WindowHold {
    if !ACTIVE.load(Ordering::Relaxed) || len == 0 {
        return WindowHold::empty();
    }
    let Some(paged) = pool(id) else {
        return WindowHold::empty();
    };
    let first = (offset / K64 as u64) as usize;
    let end = (offset + len as u64)
        .div_ceil(K64 as u64)
        .min(paged.pages() as u64) as usize;
    if first >= end {
        return WindowHold::empty();
    }
    for index in first..end {
        let hold = &paged.holds[index];
        loop {
            let seen = hold.load(Ordering::Acquire);
            if seen & (MOVING | COPYING) != 0 {
                wait_word(hold, seen, "mapping a view of a moving page");
            } else if hold
                .compare_exchange(seen, seen + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }
    if writable {
        let collapsed = collapse_pages(&paged, first..end, DOWN_TOUCHED);
        let combined = paged.combined.load(Ordering::Relaxed);
        let mut ci = 0usize;
        for index in first..end {
            if collapsed.get(ci) == Some(&index) {
                ci += 1;
                paged.hits[index].store(0, Ordering::Relaxed);
                strike(&paged, index);
            } else if access_provenance_on()
                && !combined
                && paged.flags[index].load(Ordering::Acquire) & ON_CARD == 0
            {
                note_ram_write(&paged, index);
            }
        }
    }
    WindowHold {
        paged: Some(paged),
        pages: first..end,
    }
}

pub(super) fn any_moving(at: usize, len: usize) -> bool {
    if !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 || len == 0 {
        return false;
    }
    let first = at >> 16;
    let end = at.saturating_add(len).min(SPACE.1).div_ceil(K64);
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    for page in first..end {
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if pools
            .get(id)
            .and_then(Option::as_ref)
            .is_some_and(|p| p.holds.get(index).is_some_and(|h| h.load(Ordering::Relaxed) & MOVING != 0))
        {
            return true;
        }
    }
    false
}

/// Takes the page for a move: false if a reader, writer, alias, or copy holds it.
fn claim(paged: &Paged, index: usize) -> bool {
    paged.holds[index]
        .compare_exchange(0, MOVING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn unclaim(paged: &Paged, index: usize) {
    use windows_sys::Win32::System::Threading::WakeByAddressAll;
    paged.holds[index].fetch_and(!MOVING, Ordering::Release);
    // SAFETY: the address of a word the Arc keeps.
    unsafe { WakeByAddressAll(paged.holds[index].as_ptr().cast()) };
}

/// Marks the page as undergoing a replica copy: false if any holder or move is active.
fn claim_copy(paged: &Paged, index: usize) -> bool {
    paged.holds[index]
        .compare_exchange(0, COPYING, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

fn unclaim_copy(paged: &Paged, index: usize) {
    use windows_sys::Win32::System::Threading::WakeByAddressAll;
    paged.holds[index].fetch_and(!COPYING, Ordering::Release);
    // SAFETY: the address of a word the Arc keeps.
    unsafe { WakeByAddressAll(paged.holds[index].as_ptr().cast()) };
}

fn forward(page: usize) -> Option<(usize, usize)> {
    match FORWARD.get(page)?.load(Ordering::Acquire) {
        0 => None,
        word => Some(((word >> 24) as usize - 1, (word & 0xff_ffff) as usize)),
    }
}

pub(super) fn takes(id: usize, bytes: u64) -> bool {
    id < MOST_POOLS && bytes.div_ceil(K64 as u64) <= 0xff_ffff
}

pub(super) fn opened(id: usize, window: usize, bytes: u64, card: bool, combined: bool) {
    let pages = bytes.div_ceil(K64 as u64) as usize;
    let bytes_of = |n: usize| (0..n).map(|_| AtomicU8::new(0)).collect::<Box<[AtomicU8]>>();
    let paged = Arc::new(Paged {
        window,
        bytes,
        opened: BUSY_TICKS.load(Ordering::Relaxed),
        combined: AtomicBool::new(combined),
        age: (0..pages).map(|_| AtomicU8::new(u8::MAX)).collect(),
        hits: bytes_of(pages),
        flags: (0..pages)
            .map(|_| AtomicU8::new(if card { ON_CARD } else { 0 }))
            .collect(),
        quiet: bytes_of(pages),
        views: (0..pages * VIEWS).map(|_| AtomicU32::new(0)).collect(),
        holds: (0..pages).map(|_| AtomicU32::new(0)).collect(),
        kinds: Default::default(),
        sums: if audit() {
            (0..pages).map(|_| AtomicU64::new(0)).collect()
        } else {
            Box::default()
        },
        audits: Default::default(),
        rep: (0..pages).map(|_| AtomicU8::new(0)).collect(),
        access: bytes_of(pages),
        hot: Default::default(),
    });
    let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
    if pools.len() <= id {
        pools.resize(id + 1, None);
    }
    pools[id] = Some(paged);
    drop(pools);
    if !ACTIVE.swap(true, Ordering::AcqRel) {
        let spawned = std::thread::Builder::new()
            .name("page residency".into())
            .spawn(govern);
        if spawned.is_err() {
            ACTIVE.store(false, Ordering::Release);
        }
    }
}

pub(super) fn closed(id: usize) -> Option<u64> {
    let paged = POOLS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(id)
        .and_then(Option::take)?;
    Some(
        (0..paged.pages())
            .filter(|&index| paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0)
            .map(|index| paged.page_bytes(index))
            .sum(),
    )
}

pub(super) fn combined(id: usize) {
    if let Some(paged) = pool(id) {
        paged.combined.store(true, Ordering::Release);
    }
}

pub(super) fn shown(id: usize, offset: u64, len: usize, at: usize) {
    let Some(paged) = pool(id) else {
        return;
    };
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if index >= paged.pages() || page >= PAGES {
            break;
        }
        FORWARD[page].store(((id as u32 + 1) << 24) | index as u32, Ordering::Release);
        let slots = &paged.views[index * VIEWS..(index + 1) * VIEWS];
        let placed = slots.iter().any(|slot| {
            let held = slot.load(Ordering::Acquire);
            held == page as u32
                || (held == 0
                    && slot
                        .compare_exchange(0, page as u32, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok())
        });
        if !placed {
            paged.flags[index].fetch_or(CROWDED, Ordering::AcqRel);
        }
        if paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0 {
            mark_vram(page << 16, K64, true);
        }
        if paged.rep[index].load(Ordering::Acquire) != 0 {
            bit(&COPIED, page, true);
        }
    }
}

pub(super) fn hidden(id: usize, offset: u64, len: usize, at: usize) {
    let paged = pool(id);
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if page >= PAGES {
            break;
        }
        let word = ((id as u32 + 1) << 24) | index as u32;
        let _ = FORWARD[page].compare_exchange(word, 0, Ordering::AcqRel, Ordering::Acquire);
        bit(&COPIED, page, false);
        let Some(paged) = paged.as_ref().filter(|p| index < p.pages()) else {
            continue;
        };
        for slot in &paged.views[index * VIEWS..(index + 1) * VIEWS] {
            let _ = slot.compare_exchange(page as u32, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
    mark_vram(at, len, false);
}

/// What asks the card to read title memory by address ([`heat`]).
#[derive(Clone, Copy)]
pub(crate) enum Reader {
    /// A vertex or index buffer bound where it lies.
    Geometry,
    /// A descriptor table the card reads where it lies.
    Table,
    /// A buffer that a descriptor of such a table names.
    View,
    /// A structure the ray-tracing programs build or walk.
    Structure,
    /// A title buffer a list uses in place.
    Buffer,
    /// Pages the card writes for culling.
    PageWrite,
    /// A title buffer in place that the card writes.
    PlacedWrite,
}

const READERS: [&str; 7] = [
    "geometry",
    "tables",
    "views",
    "structures",
    "buffers",
    "page writes",
    "placed writes",
];

/// Pools counted apart in [`READS`]; those past it share the last cell.
const READ_POOLS: usize = 32;

/// Per reader and pool, with [`reads`]: asks whose first page is on the
/// card, in RAM; pages asked for on the card, in RAM.
static READS: [[AtomicU64; 4]; READERS.len() * READ_POOLS] =
    [const { [const { AtomicU64::new(0) }; 4] }; READERS.len() * READ_POOLS];

/// Ticks summed into [`Paged::hot`].
static HOT_TICKS: AtomicU64 = AtomicU64::new(0);

const HOT_CARD: usize = 0;
const HOT_UP: usize = 1;
const HOT_CPU: usize = 2;
const HOT_WATCHED: usize = 3;
const HOT_STRUCK: usize = 4;
const HOT_WRITTEN: usize = 5;
const HOT_STUCK: usize = 6;
const WARM_CARD: usize = 7;
const WARM_RAM: usize = 8;

/// Whether the card's reads of title memory by address are counted by what
/// asks for them, and the pages it read lately by why they are where they
/// are (`VICTORY_PAGE_READS=1`, the `page reads:` line). Measurement: every
/// ask looks its pages up.
fn reads() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGE_READS").is_some_and(|v| v == "1"))
}

fn read_counted(first: usize, last: usize, who: Reader) {
    let mut held: Option<(usize, Arc<Paged>)> = None;
    let mut asked = false;
    for page in first..=last {
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if held.as_ref().is_none_or(|(of, _)| *of != id) {
            held = pool(id).map(|paged| (id, paged));
        }
        let Some(flags) = held.as_ref().and_then(|(_, paged)| paged.flags.get(index)) else {
            continue;
        };
        let ram = usize::from(flags.load(Ordering::Relaxed) & ON_CARD == 0);
        let cell = &READS[who as usize * READ_POOLS + id.min(READ_POOLS - 1)];
        if !asked {
            asked = true;
            cell[ram].fetch_add(1, Ordering::Relaxed);
        }
        cell[2 + ram].fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn heat(at: usize, len: usize, who: Reader) {
    if len == 0 || len >= WHOLE || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    if reads() {
        read_counted(first, last, who);
    }
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if HEAT[word].load(Ordering::Relaxed) & mask != mask {
            HEAT[word].fetch_or(mask, Ordering::Relaxed);
        }
    }
}

pub fn window_on_card(at: usize, len: usize) -> bool {
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    pools
        .iter()
        .flatten()
        .find(|p| at >= p.window && at - p.window < p.bytes as usize)
        .is_some_and(|p| {
            let first = (at - p.window) / K64;
            let last = ((at - p.window + len.max(1) - 1) / K64).min(p.pages() - 1);
            (first..=last).any(|index| p.flags[index].load(Ordering::Relaxed) & ON_CARD != 0)
        })
}

pub(crate) fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
}

pub(crate) fn fresh(key: u64) -> bool {
    let hash = (key ^ ROUND.load(Ordering::Relaxed)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (word, bit) = ((hash >> 40) as usize & (SEEN.len() - 1), 1u64 << (hash >> 58));
    SEEN[word].load(Ordering::Relaxed) & bit == 0
        && SEEN[word].fetch_or(bit, Ordering::Relaxed) & bit == 0
}

fn placed(paged: &Paged, index: usize, card: bool) {
    let was = if card {
        paged.flags[index].fetch_or(ON_CARD, Ordering::AcqRel)
    } else {
        paged.flags[index].fetch_and(!ON_CARD, Ordering::AcqRel)
    };
    if (was & ON_CARD != 0) == card {
        return;
    }
    if !card && let Some(cell) = paged.sums.get(index) {
        cell.store(0, Ordering::Release);
    }
    if card && let Some(cell) = paged.access.get(index) {
        cell.fetch_and(!(PROV_WRITES_MASK | PROV_WRITTEN_TICK | PROV_CPU_READ), Ordering::Relaxed);
    }
    let bytes = paged.page_bytes(index);
    if card {
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_add(bytes, Ordering::Relaxed);
        STATS[0].fetch_sub(bytes, Ordering::Relaxed);
    } else {
        LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
        STATS[0].fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_sub(bytes, Ordering::Relaxed);
    }
    for view in paged.views_of(index) {
        mark_vram(view, K64, card);
    }
}

/// Ends the moves placed so far (`Um::settle`): only this thread waits for
/// their copies.
fn settle() {
    if let Some(um) = get() {
        let started = Instant::now();
        um.settle();
        let took = started.elapsed().as_micros() as u64;
        count(MOVE_MICROS, took);
        SETTLE_LONGEST_US.fetch_max(took, Ordering::Relaxed);
    }
}

/// Since the last frame line, the longest wait for the copies of a wave of
/// moves ([`settle`]), in microseconds.
pub(crate) static SETTLE_LONGEST_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// The runs of `pages` (pool and page, in the order given) for the driver:
/// a pool's window, the offset in it, the length.
fn runs_of<'a>(pages: impl Iterator<Item = (&'a Paged, usize)>) -> Vec<[u64; 3]> {
    let mut runs: Vec<[u64; 3]> = Vec::new();
    let mut next: Option<(*const Paged, usize)> = None;
    for (paged, index) in pages {
        let bytes = paged.page_bytes(index);
        match runs.last_mut() {
            Some(run) if next == Some((std::ptr::from_ref(paged), index)) => run[2] += bytes,
            _ => runs.push([paged.window as u64, (index * K64) as u64, bytes]),
        }
        next = Some((std::ptr::from_ref(paged), index + 1));
    }
    runs
}

/// Moves `pages` (pool and page, in the order given) to the card or off it
/// in one call of the driver: one copy submit for them all.
fn place(um: &Um, pages: &[(&Paged, usize)], card: bool) -> bool {
    let runs = runs_of(pages.iter().copied());
    let started = Instant::now();
    let moved = um.place_runs(&runs, card, true);
    let took = started.elapsed().as_micros() as u64;
    count(MOVE_MICROS, took);
    PLACE_LONGEST_US.fetch_max(took, Ordering::Relaxed);
    if !moved {
        count(NOT_PLACED, pages.len() as u64);
        return false;
    }
    for &(paged, index) in pages {
        placed(paged, index, card);
    }
    true
}

/// Since the last frame line, the longest move of a batch's pages one way
/// ([`place`]), in microseconds.
pub(crate) static PLACE_LONGEST_US: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(super) fn touched(at: usize) {
    let Some((id, index)) = forward(at >> 16) else {
        return;
    };
    let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
        return;
    };
    if paged.combined.load(Ordering::Relaxed) {
        return;
    }
    let flags = paged.flags[index].load(Ordering::Acquire);
    if flags & (ON_CARD | RETIRED) == 0 {
        return;
    }
    if flags & ON_CARD != 0 {
        paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
        return;
    }
    strike(&paged, index);
}

/// Records a CPU write to a RAM-resident (`ON_CARD == 0`) non-combined page.
/// Multiple chunks written within the same tick leave the page unstruck so
/// static one-shot uploads still promote once warm; repeated writes across
/// distinct ticks strike the page in RAM before any doomed first-bounce move.
fn note_ram_write(paged: &Paged, index: usize) {
    if !access_provenance_on() || paged.combined.load(Ordering::Relaxed) || index >= paged.pages() {
        return;
    }
    let flags = paged.flags[index].load(Ordering::Acquire);
    if flags & ON_CARD != 0 {
        return;
    }
    paged.hits[index].store(0, Ordering::Relaxed);
    if settled_strikes(flags) {
        return;
    }
    let acc = &paged.access[index];
    let mut cur = acc.load(Ordering::Relaxed);
    loop {
        if cur & PROV_WRITTEN_TICK != 0 {
            return;
        }
        let writes = (cur & PROV_WRITES_MASK).saturating_add(1).min(3);
        let next = (cur & !PROV_WRITES_MASK) | writes | PROV_WRITTEN_TICK;
        match acc.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => {
                if writes >= 2 {
                    strike(paged, index);
                }
                return;
            }
            Err(observed) => cur = observed,
        }
    }
}

pub(crate) fn read_through(at: usize, len: usize) {
    if len < READ || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    if !access_provenance_on() {
        let Some((id, index)) = forward(at >> 16) else {
            return;
        };
        let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
            return;
        };
        if !paged.combined.load(Ordering::Relaxed)
            && paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | TOUCHED) == ON_CARD
        {
            paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
        }
        return;
    }
    if at >= SPACE.1 {
        return;
    }
    let first = at >> 16;
    let last = (at.saturating_add(len).min(SPACE.1) - 1) >> 16;
    let mut held: Option<(usize, Arc<Paged>, bool)> = None;
    for page in first..=last {
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if held.as_ref().is_none_or(|(of, _, _)| *of != id) {
            held = pool(id).map(|paged| {
                let comb = paged.combined.load(Ordering::Relaxed);
                (id, paged, comb)
            });
        }
        let Some((_, ref paged, combined)) = held else {
            continue;
        };
        if combined || index >= paged.pages() {
            continue;
        }
        let flags = paged.flags[index].load(Ordering::Acquire);
        if flags & ON_CARD != 0 {
            // Replicated pages keep their local RAM frame in `window` with
            // identical bytes, so `safecopy` reads without evicting the VRAM
            // replica. Only whole-moved VRAM pages (`rep == 0`) need `TOUCHED`.
            if flags & TOUCHED == 0 && paged.rep[index].load(Ordering::Acquire) == 0 {
                paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
            }
        } else {
            paged.access[index].fetch_or(PROV_CPU_READ, Ordering::Relaxed);
            // A card-written RAM page cannot replicate and would move whole up to
            // VRAM if promoted, turning future CPU reads into `TOUCHED` bounces.
            if copies() && card_written(paged, index) {
                paged.hits[index].store(0, Ordering::Relaxed);
                paged.quiet[index].fetch_max(PROBATION, Ordering::Relaxed);
            }
        }
    }
}

pub(crate) fn watched(at: usize) -> bool {
    forward(at >> 16).is_some_and(|(id, index)| {
        pool(id).is_some_and(|paged| {
            index < paged.pages()
                && !paged.combined.load(Ordering::Relaxed)
                && paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | RETIRED) != 0
        })
    })
}

fn strike(paged: &Paged, index: usize) {
    let flags = paged.flags[index].load(Ordering::Acquire);
    let strikes = ((flags & STRIKES) >> 4).saturating_add(1).min(15);
    paged.flags[index].store(
        (flags & !(RETIRED | TOUCHED | STRIKES)) | strikes << 4,
        Ordering::Release,
    );
    paged.quiet[index].store(
        (u32::from(PROBATION) << strikes.min(5)).min(255) as u8,
        Ordering::Release,
    );
    count(STRUCK, 1);
}

struct Move {
    id: usize,
    index: usize,
    weight: u8,
}

fn runs(mut moves: Vec<Move>, most: usize) -> Vec<(usize, usize, usize)> {
    if most == 0 {
        return Vec::new();
    }
    // The weights only choose who stays when not all fit.
    if moves.len() > most {
        moves.sort_unstable_by(|a, b| b.weight.cmp(&a.weight));
        moves.truncate(most);
    }
    moves.sort_unstable_by_key(|m| (m.id, m.index));
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for m in moves {
        match runs.last_mut() {
            Some((id, first, n)) if *id == m.id && *first + *n == m.index && *n < RUN => *n += 1,
            _ => runs.push((m.id, m.index, 1)),
        }
    }
    runs
}

fn govern() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut ticks = 0u64;
    loop {
        std::thread::sleep(TICK);
        #[cfg(test)]
        if GOVERN_PAUSED.load(Ordering::Acquire) {
            continue;
        }
        ticks += 1;
        #[cfg(test)]
        let _guard = GOVERN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(test)]
        if GOVERN_PAUSED.load(Ordering::Acquire) {
            continue;
        }
        tick(ticks);
        drain();
    }
}

fn tick(ticks: u64) {
    let pools: Vec<(usize, Arc<Paged>)> = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .enumerate()
        .filter_map(|(id, p)| Some((id, p.clone()?)))
        .collect();
    if ticks.is_multiple_of(WRITTEN_TICKS) {
        let next = 1 - (WRITTEN_NOW.load(Ordering::Relaxed) & 1);
        for word in &WRITTEN[next] {
            if word.load(Ordering::Relaxed) != 0 {
                word.store(0, Ordering::Relaxed);
            }
        }
        WRITTEN_NOW.store(next, Ordering::Relaxed);
    }
    SAMPLING.store(ticks.is_multiple_of(2), Ordering::Relaxed);
    if ticks.is_multiple_of(2) {
        ROUND.fetch_add(0x632b_e59b_d9b4_e019, Ordering::Relaxed);
        for word in &SEEN {
            word.store(0, Ordering::Relaxed);
        }
    }
    // The pools by their id, for the heat's pages (a look for each).
    let by: Vec<Option<&Arc<Paged>>> = {
        let mut by = vec![None; pools.last().map_or(0, |(id, _)| id + 1)];
        for (id, paged) in &pools {
            by[*id] = Some(paged);
        }
        by
    };
    let by_id = |id: usize| by.get(id).copied().flatten();
    let mut warm: Vec<(&Arc<Paged>, usize)> = Vec::new();
    for (w, word) in HEAT.iter().enumerate() {
        if word.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let mut bits = word.swap(0, Ordering::Relaxed);
        while bits != 0 {
            let page = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some((id, index)) = forward(page) else {
                continue;
            };
            if let Some(paged) = by_id(id).filter(|p| index < p.pages()) {
                warm.push((paged, index));
            }
        }
    }
    let heated = warm.len() as u64;
    let busy = warm.len() >= BUSY;
    if busy {
        let busy_ticks = BUSY_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        for (_, paged) in &pools {
            for age in paged.age.iter() {
                let a = age.load(Ordering::Relaxed);
                if a < u8::MAX - 1 {
                    age.store(a + 1, Ordering::Relaxed);
                }
            }
            if busy_ticks.is_multiple_of(32) {
                for hits in paged.hits.iter() {
                    let h = hits.load(Ordering::Relaxed);
                    if h != 0 {
                        hits.store(h / 2, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    for (paged, index) in warm {
        paged.age[index].store(0, Ordering::Relaxed);
        let h = paged.hits[index].load(Ordering::Relaxed);
        paged.hits[index].store(h.saturating_add(1), Ordering::Relaxed);
    }
    count(HEATED, heated);
    let Some(um) = get() else {
        return;
    };
    let Some((_, room)) = um.vram else {
        return;
    };
    let Some((total, used)) = um.usage() else {
        return;
    };
    let free = total.saturating_sub(used);
    COUNTS[FREE_MB].store(free >> 20, Ordering::Relaxed);
    let live = LIVE_VRAM.load(Ordering::Relaxed);
    let (mut up, mut cold, mut on_card): (Vec<Move>, Vec<Move>, Vec<Move>) = Default::default();
    let mut reached: Vec<Move> = Vec::new();
    // Below the heat: pages the card has asked for by address (`lazy::want`,
    // descriptors, records, mirrors, ranges of 64 MiB and more that `heat`
    // leaves out) and the CPU never touched; they go up after the warm ones.
    let mut seen: Vec<Move> = Vec::new();
    let pressed = free < LOW || live > room;
    // Who moves is planned on a wave's tick only (upstream's 0b3d415): on
    // the four ticks between, the lists were filled, with a look at every
    // view of every touched page on the card, and dropped. The tally, the
    // retirings, the strikes and the rests keep every tick.
    let wave = ticks.is_multiple_of(WAVE);
    let want_seen = wave && !pressed && moves() && seen_moves();
    let mut retires = RETIRES;
    let tally = reads();
    for (id, paged) in &pools {
        let combined = paged.combined.load(Ordering::Relaxed);
        let settled = BUSY_TICKS.load(Ordering::Relaxed).saturating_sub(paged.opened) >= NEVER;
        let mut hot = [0u64; 9];
        for index in 0..paged.pages() {
            let flags = paged.flags[index].load(Ordering::Relaxed);
            let age = paged.age[index].load(Ordering::Relaxed);
            let acc_before = paged.access[index].load(Ordering::Relaxed);
            if acc_before != 0 {
                let clear = if flags & ON_CARD == 0 && age >= COLD {
                    PROV_WRITES_MASK | PROV_WRITTEN_TICK | PROV_CPU_READ
                } else {
                    PROV_WRITTEN_TICK
                };
                if acc_before & clear != 0 {
                    paged.access[index].fetch_and(!clear, Ordering::Relaxed);
                }
            }
            if flags & ON_CARD != 0 {
                if tally && age < COLD {
                    let now = age <= 1 && paged.hits[index].load(Ordering::Relaxed) >= WARM;
                    hot[if now { HOT_CARD } else { WARM_CARD }] += 1;
                }
                if !wave {
                    continue;
                }
                let m = Move {
                    id: *id,
                    index,
                    weight: age,
                };
                if !combined && (flags & TOUCHED != 0 || touched_by_processor(paged, index)) {
                    reached.push(m);
                } else if age >= COLD && age != u8::MAX || age == u8::MAX && settled {
                    cold.push(m);
                } else if pressed {
                    on_card.push(m);
                }
                continue;
            }
            let hits = paged.hits[index].load(Ordering::Relaxed);
            if age > 1 || hits < WARM {
                hot[WARM_RAM] += u64::from(age < COLD);
                if flags & RETIRED != 0 && age >= COLD {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                }
                if want_seen
                    && !combined
                    && seen.len() < MOST
                    && flags & (CROWDED | RETIRED | STRIKES) == 0
                    && (!access_provenance_on() || acc_before & PROV_WRITTEN_TICK == 0)
                    && paged.quiet[index].load(Ordering::Relaxed) == 0
                    && seen_untouched(paged, index)
                {
                    seen.push(Move {
                        id: *id,
                        index,
                        weight: 0,
                    });
                }
                continue;
            }
            if !combined {
                if flags & CROWDED != 0 || paged.views_of(index).next().is_none() {
                    hot[HOT_STUCK] += 1;
                    continue;
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                let real = touched_by_processor(paged, index);
                if flags & RETIRED != 0 && real {
                    hot[HOT_STRUCK] += 1;
                    strike(paged, index);
                    continue;
                }
                if settled_strikes(flags) {
                    hot[HOT_STRUCK] += 1;
                    continue;
                }
                if quiet != 0 {
                    hot[if flags & RETIRED != 0 { HOT_WATCHED } else { HOT_STRUCK }] += 1;
                    paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                    continue;
                }
                if real {
                    hot[HOT_CPU] += 1;
                    let written = copies() && card_written(paged, index);
                    if written && flags & STRIKES != 0 {
                        // Already barred from whole promotion while card-written:
                        // do not waste retires budget or induce extra CPU faults.
                        hot[HOT_WRITTEN] += 1;
                        continue;
                    }
                    if retires != 0 && flags & STRIKES != STRIKES && moves() {
                        let views: Vec<usize> = paged.views_of(index).collect();
                        if views.iter().any(|&view| {
                            lazy::state(view) == lazy::Kind::Real
                                && crate::watch::is_protected(view)
                        }) {
                            // Write-watched pages cannot retire until the watch lifts:
                            // hold them off for one probation window without burning
                            // `retires` budget so unprotected hot pages (e.g., RT BVHs)
                            // behind them are not starved.
                            paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                        } else if views.iter().all(|&view| {
                            lazy::state(view) != lazy::Kind::Real || crate::watch::retire(view)
                        }) {
                            retires -= 1;
                            paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
                            paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                            count(RETIRINGS, 1);
                        } else {
                            // Transiently blocked (e.g., kernel guard or busy page):
                            // retry soon without starving subsequent pages this tick.
                            paged.quiet[index].store(2, Ordering::Relaxed);
                        }
                    }
                    continue;
                }
                // A page the card writes gets no copy and moves whole, and
                // a touch of a page on the move waits for the card's queue:
                // 17 to 38 ms at the longest in 20 of 27 windows of 5 s with
                // 553 such pages going up in two minutes (run
                // `play-20261202-203523`). Require sustained GPU reads
                // (`WARM_WRITTEN`) before moving whole, and keep struck pages
                // in memory.
                if copies()
                    && card_written(paged, index)
                    && (flags & STRIKES != 0 || hits < WARM_WRITTEN)
                {
                    hot[HOT_WRITTEN] += 1;
                    continue;
                }
            }
            hot[HOT_UP] += 1;
            if wave {
                up.push(Move {
                    id: *id,
                    index,
                    weight: hits,
                });
            }
        }
        if tally {
            for (cell, n) in paged.hot.iter().zip(hot) {
                if n != 0 {
                    cell.fetch_add(n, Ordering::Relaxed);
                }
            }
        }
    }
    if tally {
        HOT_TICKS.fetch_add(1, Ordering::Relaxed);
    }
    if !wave {
        return;
    }
    let mut budget = MOST;
    let mut plan: Vec<(Vec<(usize, usize, usize)>, bool, usize)> = Vec::new();
    let mut planned = |moves: Vec<Move>, most: usize, card: bool, what: usize, budget: &mut usize| {
        let runs = runs(moves, most.min(*budget));
        let pages: usize = runs.iter().map(|run| run.2).sum();
        *budget = budget.saturating_sub(pages);
        plan.push((runs, card, what));
        pages as u64
    };
    let mut freed = 0;
    let struck: Vec<(usize, usize)> = reached.iter().map(|m| (m.id, m.index)).collect();
    if !reached.is_empty() {
        let most = reached.len();
        let mut all = usize::MAX;
        freed += planned(reached, most, false, DOWN_TOUCHED, &mut all) * K64 as u64;
    }
    if pressed && moves() {
        let need = LOW.saturating_sub(free).max(live.saturating_sub(room));
        let most = (need.div_ceil(K64 as u64) as usize).max(RUN);
        cold.append(&mut on_card);
        freed += planned(std::mem::take(&mut cold), most, false, DOWN_ROOM, &mut budget) * K64 as u64;
    }
    count(WAITING, up.len() as u64);
    if !pressed && moves() {
        let live = LIVE_VRAM.load(Ordering::Relaxed);
        let space = room
            .saturating_sub(live)
            .min((free + freed).saturating_sub(RESERVE));
        let mut most = (space / K64 as u64) as usize;
        let lacking = up.len().min(budget).saturating_sub(most);
        if lacking != 0 {
            most += planned(std::mem::take(&mut cold), lacking, false, DOWN_COLD, &mut budget) as usize;
        }
        COUNTS[HELD_BACK].store(up.len().saturating_sub(most) as u64, Ordering::Relaxed);
        let warm = planned(up, most, true, UP, &mut budget) as usize;
        let left = most.saturating_sub(warm);
        if !seen.is_empty() && left != 0 && budget != 0 {
            planned(seen, left, true, UP_SEEN, &mut budget);
        }
    }
    // The plan is carried out over this tick and the next ones (`drain`), a
    // pure-direction batch of copies at a time so replica promotions (`UpCopy`),
    // whole promotions (`UpWhole`), and demotions (`Down`) do not split into
    // redundant full-GPU-draining RADV copy submits.
    let use_copies = copies();
    let mut down_items: Vec<(usize, usize, usize, MoveKind, usize)> = Vec::new();
    let mut up_copy_items: Vec<(usize, usize, usize, MoveKind, usize)> = Vec::new();
    let mut up_whole_items: Vec<(usize, usize, usize, MoveKind, usize)> = Vec::new();
    for (runs, card, what) in plan {
        for (id, first, n) in runs {
            if !card {
                down_items.push((id, first, n, MoveKind::Down, what));
            } else if !use_copies {
                up_whole_items.push((id, first, n, MoveKind::UpWhole, what));
            } else if let Some(paged) = by_id(id) {
                // Split contiguous run by whether pages are currently card-written
                // so `drain` groups replicas (up to COPY_BATCH=64) separately from
                // whole dynamic writes (up to BATCH=32).
                let mut cur_start = first;
                let mut cur_written = card_written(paged, first);
                for index in first + 1..first + n {
                    let w = card_written(paged, index);
                    if w != cur_written {
                        let item = (
                            id,
                            cur_start,
                            index - cur_start,
                            if cur_written {
                                MoveKind::UpWhole
                            } else {
                                MoveKind::UpCopy
                            },
                            what,
                        );
                        if cur_written {
                            up_whole_items.push(item);
                        } else {
                            up_copy_items.push(item);
                        }
                        cur_start = index;
                        cur_written = w;
                    }
                }
                let item = (
                    id,
                    cur_start,
                    first + n - cur_start,
                    if cur_written {
                        MoveKind::UpWhole
                    } else {
                        MoveKind::UpCopy
                    },
                    what,
                );
                if cur_written {
                    up_whole_items.push(item);
                } else {
                    up_copy_items.push(item);
                }
            }
        }
    }
    let up_copy_pages: usize = up_copy_items.iter().map(|i| i.2).sum();
    let mut items = std::collections::VecDeque::with_capacity(
        down_items.len() + up_whole_items.len() + up_copy_items.len(),
    );
    items.extend(down_items);
    items.extend(up_whole_items);
    // Avoid firing a full-GPU-draining anchor_va copy submit for a trickle of
    // < 16 replica pages; let them accumulate until >= 16 pages or every 4th wave.
    if up_copy_pages >= 16 || ticks.is_multiple_of(WAVE * 4) {
        items.extend(up_copy_items);
    }
    *QUEUE.lock().unwrap_or_else(|e| e.into_inner()) = items;
    for (id, index) in struck {
        if let Some(paged) = by_id(id) {
            strike(paged, index);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum MoveKind {
    Down,
    UpWhole,
    UpCopy,
}

/// Whole-move pages promoted up (`UpWhole`) whose copies are waited for
/// together.
const BATCH: usize = 16;

/// Active CPU-touched pages moved down (`Down`) per settle.
const DOWN_BATCH: usize = 8;

/// Zero-stall replica promotion batch size (`UpCopy`): 64 pages (4 MiB) keeps
/// `um->lock` holds and collapse churn low while still cutting RADV copy submits
/// in half compared to whole moves.
const COPY_BATCH: usize = 64;

/// The time a tick gives to moves; the rest of the plan waits for the next
/// ticks.
const MOVING_BUDGET: Duration = Duration::from_millis(8);

/// The runs of the last plan (`tick`) not moved yet: (pool, first page,
/// pages, move kind, what for).
static QUEUE: std::sync::Mutex<std::collections::VecDeque<(usize, usize, usize, MoveKind, usize)>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());

/// Moves planned runs a pure-kind batch at a time until the tick's time is spent.
fn drain() {
    let Some(um) = get() else {
        return;
    };
    let pools: Vec<(usize, Arc<Paged>)> = POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .enumerate()
        .filter_map(|(id, p)| Some((id, p.clone()?)))
        .collect();
    let started = Instant::now();
    while started.elapsed() < MOVING_BUDGET {
        let batch: Vec<(usize, usize, usize, MoveKind, usize)> = {
            let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&(_, _, _, kind, _)) = queue.front() else {
                break;
            };
            let limit = match kind {
                MoveKind::UpCopy => COPY_BATCH,
                MoveKind::UpWhole => BATCH,
                MoveKind::Down => DOWN_BATCH,
            };
            let mut pages = 0;
            let mut out = Vec::new();
            while pages < limit && queue.front().is_some_and(|run| run.3 == kind) {
                let mut run = queue.pop_front().expect("checked front");
                let room = limit - pages;
                if run.2 > room && kind == MoveKind::Down {
                    let rest = (run.0, run.1 + room, run.2 - room, run.3, run.4);
                    run.2 = room;
                    queue.push_front(rest);
                }
                pages += run.2;
                out.push(run);
            }
            out
        };
        if batch.is_empty() {
            break;
        }
        move_batch(um, &pools, &batch);
    }
}

/// Moves a batch of runs, then waits for their copies and ends their moves.
///
/// A page moves to a frame of the other kind, its bytes copied by the driver
/// (RADV `radv_amdgpu_um_pool_place`), and the CPU keeps off it until the
/// copy is done: each view of it is retired or was never mapped, and is
/// marked moving (`lazy::moving_begin`); a first touch of it waits for the
/// batch, alone. A page with a view that cannot be kept off (write-watched,
/// or more views than `VIEWS`) stays where it is.
///
/// With [`copies`], a page the card does not write goes up as a copy and
/// keeps its own frame ([`copy_up`]), and a page that has a copy comes down
/// by losing it ([`collapse`]): neither is marked moving, and no touch of
/// either waits.
fn move_batch(
    um: &Um,
    pools: &[(usize, Arc<Paged>)],
    items: &[(usize, usize, usize, MoveKind, usize)],
) {
    let by_id = |id: usize| pools.iter().find(|(i, _)| *i == id).map(|(_, p)| p);
    let mut whole: Vec<(usize, usize, bool, usize)> = Vec::new();
    let mut up: Vec<(usize, &Paged, usize, usize)> = Vec::new();
    let mut down_rep: Vec<(&Paged, usize, usize)> = Vec::new();
    let mut down_raw: Vec<(u64, usize, u64)> = Vec::new();
    for &(id, first, n, kind, what) in items {
        let card = !matches!(kind, MoveKind::Down);
        let Some(paged) = by_id(id) else {
            continue;
        };
        for index in first..first + n {
            if !card
                && paged
                    .rep
                    .get(index)
                    .is_some_and(|rep| rep.swap(0, Ordering::AcqRel) != 0)
            {
                down_rep.push((&**paged, index, what));
                down_raw.push((paged.window as u64, index, paged.page_bytes(index)));
                continue;
            }
            if card && copies() && !card_written(paged, index) {
                up.push((id, &**paged, index, what));
            } else {
                whole.push((id, index, card, what));
            }
        }
    }
    // Hold `WARMING` shared so `pool_closing` cannot free a pool window while
    // driver calls (`collapse_runs`, `replicate_runs`, `place_runs`, `settle`)
    // use it, without blocking `um.state()` (`reach`, `span`, unrelated `map`).
    let _live = lazy::warming_read();
    if !down_rep.is_empty() {
        let runs = coalesce_collapse_runs(&mut down_raw);
        um.collapse_runs(&runs);
        for (paged, index, what) in down_rep {
            for view in paged.views_of(index) {
                bit(&COPIED, view >> 16, false);
            }
            placed(paged, index, false);
            count(what, 1);
        }
    }
    let copied = copy_up(um, &up);
    let mut ready: Vec<(usize, usize, bool, usize)> = Vec::new();
    for (id, index, card, what) in whole {
        let Some(paged) = by_id(id) else {
            continue;
        };
        let views: Vec<usize> = paged
            .views_of(index)
            .filter(|&view| lazy::state(view) == lazy::Kind::Real)
            .collect();
        if paged.flags[index].load(Ordering::Acquire) & CROWDED != 0
            || !views.iter().all(|&view| crate::watch::retire(view))
        {
            count(KEPT_ON, 1);
            continue;
        }
        if !views.is_empty() && !card {
            paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
            paged.quiet[index].store(PROBATION, Ordering::Relaxed);
        }
        ready.push((id, index, card, what));
    }
    let mut marked: Vec<usize> = Vec::new();
    let mut claimed: Vec<(usize, usize)> = Vec::new();
    let mut begun: Vec<(usize, usize, bool, usize)> = Vec::new();
    for (id, index, card, what) in ready {
        let Some(paged) = by_id(id) else {
            continue;
        };
        // A page a reader or writer of the window holds stays; one taken
        // here waits them out (`hold_window`).
        if !claim(paged, index) {
            count(KEPT_ON, 1);
            continue;
        }
        let from = marked.len();
        let all = paged.views_of(index).all(|view| {
            let begun = lazy::moving_begin(view);
            if begun {
                marked.push(view);
            }
            begun
        });
        if all {
            claimed.push((id, index));
            begun.push((id, index, card, what));
        } else {
            for view in marked.drain(from..) {
                lazy::moving_end(view);
            }
            unclaim(paged, index);
            count(KEPT_ON, 1);
        }
    }
    // Ahead of the lock below: the audit's reads of pages on the card are
    // slow, and a first touch of any page waits for that lock.
    if audit() {
        for &(id, index, card, _) in &begun {
            match by_id(id) {
                Some(paged) if card => going_up(paged, index),
                Some(paged) => compare(paged, index, false),
                None => {}
            }
        }
    }
    let mut placing = copied;
    for card in [false, true] {
        // Every page in `begun` holds `MOVING` (`claim`, serializing `um::map`
        // on those exact pages via `alias_begin`) and `_live` (`WARMING.read()`)
        // keeps the pools alive across `place` + `settle` without holding `um.state()`.
        let mut fine: Vec<(&Paged, usize)> = Vec::new();
        let mut whats: Vec<usize> = Vec::new();
        for &(id, index, to_card, what) in &begun {
            if to_card != card {
                continue;
            }
            let Some(paged) = by_id(id) else {
                continue;
            };
            if pool(id).is_some_and(|now| Arc::ptr_eq(&now, paged))
                && paged.flags[index].load(Ordering::Acquire) & CROWDED == 0
                && paged.views_of(index).all(lazy::is_moving)
            {
                fine.push((&**paged, index));
                whats.push(what);
            } else {
                count(KEPT_ON, 1);
            }
        }
        if fine.is_empty() {
            continue;
        }
        placing = true;
        if place(um, &fine, card) {
            for what in whats {
                count(what, 1);
            }
            if card {
                // Pages the CPU reached all the same go back at once.
                let back: Vec<(&Paged, usize)> = fine
                    .iter()
                    .copied()
                    .filter(|&(paged, index)| {
                        !paged.combined.load(Ordering::Relaxed) && {
                            paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                            touched_by_processor(paged, index)
                        }
                    })
                    .collect();
                if !back.is_empty() && place(um, &back, false) {
                    for (paged, index) in back {
                        count(DOWN_TOUCHED, 1);
                        strike(paged, index);
                    }
                }
            }
        }
    }
    // Also after a move that failed part way: its submitted copies end here.
    if placing {
        settle();
    }
    drop(_live);
    for (id, index) in claimed {
        if let Some(paged) = by_id(id) {
            unclaim(paged, index);
        }
    }
    for view in marked {
        lazy::moving_end(view);
    }
}

/// Gives `pages` (pool id, pool, page, what the move is counted as) a copy on
/// the card in one call of the driver, the copies in one submit: whether any
/// was asked for (the caller then settles). The CPU is kept off the page as
/// for any move up, so that its first touch is seen: that touch takes the
/// copy away ([`reaching`]) and waits for nothing. A page a writer of the
/// pool window holds gets none now. Caller holds `lazy::warming_read()`.
fn copy_up(um: &Um, pages: &[(usize, &Paged, usize, usize)]) -> bool {
    let mut ready: Vec<(&Paged, usize, usize)> = Vec::new();
    for &(id, paged, index, what) in pages {
        let views: Vec<usize> = paged
            .views_of(index)
            .filter(|&view| lazy::state(view) == lazy::Kind::Real)
            .collect();
        if paged.flags[index].load(Ordering::Acquire) & CROWDED != 0
            || !views.iter().all(|&view| crate::watch::retire(view))
        {
            count(KEPT_ON, 1);
            continue;
        }
        // `COPYING` serializes new `um::map` aliases of this exact page without
        // holding `um.state()`, while still permitting concurrent `WindowHold`
        // reads/writes (whose `window_written` clears `rep` below).
        if !claim_copy(paged, index) {
            count(KEPT_ON, 1);
            continue;
        }
        // Publish `rep = 1` before re-checking window holds (SeqCst total order
        // with `hold_window` -> `window_written`), and confirm pool liveness.
        paged.rep[index].store(1, Ordering::SeqCst);
        if paged.holds[index].load(Ordering::SeqCst) & !(MOVING | COPYING) != 0
            || !pool(id).is_some_and(|now| std::ptr::eq(&*now, paged))
        {
            paged.rep[index].store(0, Ordering::Release);
            unclaim_copy(paged, index);
            count(KEPT_ON, 1);
            continue;
        }
        ready.push((paged, index, what));
    }
    if ready.is_empty() {
        return false;
    }
    let runs = runs_of(ready.iter().map(|&(paged, index, _)| (paged, index)));
    let started = Instant::now();
    let made = um.replicate_runs(&runs);
    let took = started.elapsed().as_micros() as u64;
    count(MOVE_MICROS, took);
    PLACE_LONGEST_US.fetch_max(took, Ordering::Relaxed);
    if !made {
        count(NOT_PLACED, ready.len() as u64);
    }
    for (paged, index, what) in ready {
        paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
        // Reached or written meanwhile, or refused: the copy, if the driver
        // made it after that, goes again.
        if !made
            || paged.rep[index].load(Ordering::Acquire) == 0
            || touched_by_processor(paged, index)
        {
            paged.rep[index].store(0, Ordering::Release);
            um.collapse_runs(&[[
                paged.window as u64,
                (index * K64) as u64,
                paged.page_bytes(index),
            ]]);
        } else {
            placed(paged, index, true);
            for view in paged.views_of(index) {
                bit(&COPIED, view >> 16, true);
            }
            count(what, 1);
            count(COPIES, 1);
        }
        unclaim_copy(paged, index);
    }
    true
}

fn touched_by_processor(paged: &Paged, index: usize) -> bool {
    paged
        .views_of(index)
        .any(|view| lazy::state(view) != lazy::Kind::Pending)
}

fn seen_untouched(paged: &Paged, index: usize) -> bool {
    let mut any_seen = false;
    for view in paged.views_of(index) {
        match lazy::untouched_seen(view) {
            Some(seen) => any_seen |= seen,
            None => return false,
        }
    }
    any_seen
}

/// First touches by kind, and the audit's findings if it is on: totals
/// since the start, then each pool with any.
pub(super) fn touches_line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let (mut kinds, mut audits) = ([0u64; 4], [0u64; 5]);
    let (mut by_kind, mut by_audit) = (String::new(), String::new());
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let k = paged.kinds.each_ref().map(|n| n.load(Ordering::Relaxed));
        let a = paged.audits.each_ref().map(|n| n.load(Ordering::Relaxed));
        if k != [0; 4] {
            let _ = write!(by_kind, " {id}:{}/{}/{}/{}", k[0], k[1], k[2], k[3]);
        }
        if a != [0; 5] {
            let _ = write!(by_audit, " {id}:{}/{}/{}/{}/{}", a[0], a[1], a[2], a[3], a[4]);
        }
        for (sum, n) in kinds.iter_mut().zip(k) {
            *sum += n;
        }
        for (sum, n) in audits.iter_mut().zip(a) {
            *sum += n;
        }
    }
    drop(pools);
    let mut line = format!(
        "page touches: since the start, first touches by the processor of pages on the card {} reads and {} writes, of watched pages {} reads and {} writes; pools (card read/card written/watched read/watched written):{by_kind}",
        kinds[0], kinds[1], kinds[2], kinds[3],
    );
    if audit() {
        let r: Vec<u64> = CARD_READ.iter().map(|n| n.load(Ordering::Relaxed)).collect();
        let rate = |bytes: u64, nanos: u64| bytes as f64 * 1e3 / nanos.max(1) as f64;
        let _ = write!(
            line,
            "; page audit: of pages on the card the processor reached {} held what they went up with and {} were changed on the card, of pages that came down unreached {} and {}, {} left out as written by us through the window; read from the card {} MB with plain loads at {:.0} MB/s, {} MB with streaming loads at {:.0} MB/s; pools (reached same/reached changed/down same/down changed/ours):{by_audit}",
            audits[SAME_REACHED],
            audits[CHANGED_REACHED],
            audits[SAME_DOWN],
            audits[CHANGED_DOWN],
            audits[OURS],
            r[0] >> 20,
            rate(r[0], r[1]),
            r[2] >> 20,
            rate(r[2], r[3]),
        );
        // Whether a title buffer the card uses in place holds the page's
        // first byte, now.
        let changed: Vec<String> = CHANGED_AT
            .iter()
            .map(|at| at.load(Ordering::Relaxed))
            .take_while(|&at| at != 0)
            .map(|at| {
                let placed = crate::shadow::peek(at as u64, 1).is_some_and(|s| s.in_place());
                format!("{at:#x}{}", if placed { " in place" } else { "" })
            })
            .collect();
        if !changed.is_empty() {
            let _ = write!(
                line,
                "; the first changed pages, by title address (in place: a buffer the card uses in place is there now): {}",
                changed.join(", ")
            );
        }
    }
    Some(line)
}

/// With [`reads`]: the card's reads of title memory by address, by what
/// asked and pool, and each pool's pages by state, summed over the ticks.
pub(super) fn reads_line() -> Option<String> {
    use std::fmt::Write;
    if !reads() || !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let mut asks = String::new();
    for (reader, name) in READERS.iter().enumerate() {
        let mut pools = String::new();
        for id in 0..READ_POOLS {
            let n = READS[reader * READ_POOLS + id]
                .each_ref()
                .map(|n| n.load(Ordering::Relaxed));
            if n != [0; 4] {
                let _ = write!(pools, " {id}:{}/{}/{}/{}", n[0], n[1], n[2], n[3]);
            }
        }
        if !pools.is_empty() {
            let _ = write!(asks, "; {name}{pools}");
        }
    }
    let mut states = String::new();
    for (id, paged) in POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .enumerate()
    {
        let Some(paged) = paged else {
            continue;
        };
        let n = paged.hot.each_ref().map(|n| n.load(Ordering::Relaxed));
        if n != [0; 9] {
            let _ = write!(states, " {id}:");
            for (i, n) in n.iter().enumerate() {
                let _ = write!(states, "{}{n}", if i == 0 { "" } else { "/" });
            }
        }
    }
    Some(format!(
        "page reads: since the start, asks for the card to read title memory by address, by what asks and pool (asks whose first page is on the card/in RAM/pages asked for on the card/in RAM){asks}; pages by pool and state, summed over {} ticks (read in the last two ticks: on the card/about to go up/the processor has them/watched/standing back after a touch/written by the card/cannot be kept off the processor; read lately but not in the last two ticks: on the card/in RAM):{states}; {} pages wanted up, summed over the waves; {} pages read, summed over the ticks",
        HOT_TICKS.load(Ordering::Relaxed),
        COUNTS[WAITING].load(Ordering::Relaxed),
        COUNTS[HEATED].load(Ordering::Relaxed),
    ))
}

/// Dynamic 64 KiB page residency migration (`VICTORY_PAGES=1`; off by default).
fn moves() -> bool {
    pages_requested()
}

/// Whether pages the card was shown and the CPU never touched go up as well,
/// after the warm ones (`VICTORY_PAGES_SEEN=1`). Off unless asked (upstream
/// PR #93): "shown" takes in whole stretches from what the card reads by
/// address to the end of its span (`lazy::want_onward`, up to 1 GiB), far
/// more than the card reads. Here they were 6,800 of 10,900 up moves in two
/// minutes, and half as many pages came down again at a CPU touch
/// (`docs/ARCHITECTURE-PERF.md`, run play-20261202-132409).
fn seen_moves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGES_SEEN").is_some_and(|v| v == "1"))
}

pub(super) fn line() -> Option<String> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let (mut pages, mut card) = (0usize, 0usize);
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let on = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & ON_CARD != 0)
            .count();
        let warm = paged
            .age
            .iter()
            .filter(|a| a.load(Ordering::Relaxed) < COLD)
            .count();
        let struck = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & STRIKES != 0)
            .count();
        pages += paged.pages();
        card += on;
        if paged.pages() >= 64 {
            use std::fmt::Write;
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}/{}",
                if paged.combined.load(Ordering::Relaxed) {
                    "w"
                } else {
                    ""
                },
                on * K64 >> 20,
                warm * K64 >> 20,
                struck * K64 >> 20,
                paged.bytes >> 20
            );
        }
    }
    Some(format!(
        "page residency: {} MB of {} MB of paged title memory on the card, card room for the title {} MB, {} MB of the card free; since the start {} pages moved up ({} of them seen by the card, never touched by the CPU), {} down cold, {} down for room, {} down when the processor touched them, {} taken from the processor to watch, {} touched while watched or up, {} not moved by the driver, {} not moved as a view of theirs could not be kept off the CPU, {:.1} s moving; {} pages wait for room; {} of the pages moved up got a copy on the card and kept their own frame, {} such copies taken away for a write of ours through the pool window and {} as the card was about to write the page; pools (MB on the card/read by the card lately/touched by the processor/all):{text}",
        card * K64 >> 20,
        pages * K64 >> 20,
        get().and_then(|um| um.vram).map_or(0, |v| v.1 >> 20),
        n[FREE_MB],
        n[UP] + n[UP_SEEN],
        n[UP_SEEN],
        n[DOWN_COLD],
        n[DOWN_ROOM],
        n[DOWN_TOUCHED],
        n[RETIRINGS],
        n[STRUCK],
        n[NOT_PLACED],
        n[KEPT_ON],
        n[MOVE_MICROS] as f64 / 1e6,
        n[HELD_BACK],
        n[COPIES],
        n[DOWN_WRITTEN],
        n[DOWN_CARD],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static UNIT_LOCK: Mutex<()> = Mutex::new(());

    struct UnitPoolFixture {
        _guard: MutexGuard<'static, ()>,
        id: usize,
        base_page: usize,
        pages: usize,
        was_active: bool,
        was_provenance: bool,
        paged: Arc<Paged>,
    }

    impl UnitPoolFixture {
        fn new(pages: usize) -> Self {
            let guard = UNIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            set_access_provenance(true);
            let was_provenance = true;
            let was_active = ACTIVE.swap(true, Ordering::AcqRel);
            let base_page = (PAGES - 64).saturating_sub(pages);
            let bytes_of = |n: usize| (0..n).map(|_| AtomicU8::new(0)).collect::<Box<[AtomicU8]>>();
            let window = 0x7000_0000_0000usize;
            let paged = Arc::new(Paged {
                window,
                bytes: (pages * K64) as u64,
                opened: 0,
                combined: AtomicBool::new(false),
                age: (0..pages).map(|_| AtomicU8::new(0)).collect(),
                hits: bytes_of(pages),
                flags: bytes_of(pages),
                quiet: bytes_of(pages),
                views: (0..pages * VIEWS).map(|_| AtomicU32::new(0)).collect(),
                holds: (0..pages).map(|_| AtomicU32::new(0)).collect(),
                kinds: Default::default(),
                sums: Box::default(),
                audits: Default::default(),
                rep: bytes_of(pages),
                access: bytes_of(pages),
                hot: Default::default(),
            });
            let id = {
                let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
                let id = MOST_POOLS - 1;
                if pools.len() <= id {
                    pools.resize(id + 1, None);
                }
                assert!(pools[id].is_none());
                pools[id] = Some(Arc::clone(&paged));
                id
            };
            for index in 0..pages {
                let page = base_page + index;
                FORWARD[page].store(((id as u32 + 1) << 24) | index as u32, Ordering::Release);
                paged.views[index * VIEWS].store(page as u32, Ordering::Release);
            }
            Self {
                _guard: guard,
                id,
                base_page,
                pages,
                was_active,
                was_provenance,
                paged,
            }
        }

        fn addr(&self, index: usize) -> usize {
            (self.base_page + index) << 16
        }

        fn window(&self, index: usize) -> usize {
            self.paged.window + index * K64
        }

        fn clear_tick_write(&self, index: usize) {
            self.paged.access[index].fetch_and(!PROV_WRITTEN_TICK, Ordering::Relaxed);
        }

        fn clear_written_bits(&self) {
            for index in 0..self.pages {
                let page = self.base_page + index;
                for round in &WRITTEN {
                    round[page / 64].fetch_and(!(1 << (page % 64)), Ordering::Relaxed);
                }
            }
        }
    }

    impl Drop for UnitPoolFixture {
        fn drop(&mut self) {
            self.clear_written_bits();
            for index in 0..self.pages {
                FORWARD[self.base_page + index].store(0, Ordering::Release);
            }
            POOLS.write().unwrap_or_else(|e| e.into_inner())[self.id] = None;
            ACTIVE.store(self.was_active, Ordering::Release);
            set_access_provenance(self.was_provenance);
        }
    }

    #[test]
    fn four_strikes_settle_a_page_in_ram() {
        for strikes in 0..SETTLED {
            assert!(!settled_strikes((strikes << 4) | ON_CARD | RETIRED));
        }
        for strikes in SETTLED..=15 {
            assert!(settled_strikes(strikes << 4));
            assert!(settled_strikes((strikes << 4) | RETIRED));
        }
    }

    #[test]
    fn same_tick_multi_chunk_window_writes_do_not_strike_static_asset() {
        let f = UnitPoolFixture::new(4);
        f.paged.hits[0].store(WARM, Ordering::Relaxed);

        // Two sub-page chunks written during one initial upload tick on a RAM page.
        window_written(f.window(0), 16 << 10);
        window_written(f.window(0) + (32 << 10), 16 << 10);

        let flags = f.paged.flags[0].load(Ordering::Acquire);
        let acc = f.paged.access[0].load(Ordering::Acquire);
        assert_eq!(flags & STRIKES, 0, "same-tick multi-chunk upload must not strike");
        assert_eq!(f.paged.quiet[0].load(Ordering::Relaxed), 0);
        assert_eq!(f.paged.hits[0].load(Ordering::Relaxed), 0, "stale hits cleared on write");
        assert_eq!(acc & PROV_WRITES_MASK, 1);
        assert_ne!(acc & PROV_WRITTEN_TICK, 0);
    }

    #[test]
    fn cross_tick_repeated_window_writes_strike_in_ram_before_first_bounce() {
        let f = UnitPoolFixture::new(2);
        // Generation 1 in tick 1: no strike.
        window_written(f.window(0), K64);
        assert_eq!(f.paged.flags[0].load(Ordering::Acquire) & STRIKES, 0);

        // Next tick boundary clears PROV_WRITTEN_TICK; second write strikes in RAM.
        f.clear_tick_write(0);
        f.paged.hits[0].store(WARM, Ordering::Relaxed);
        window_written(f.window(0), K64);

        let flags = f.paged.flags[0].load(Ordering::Acquire);
        assert_eq!((flags & STRIKES) >> 4, 1, "cross-tick rewrite must strike in RAM");
        assert!(f.paged.quiet[0].load(Ordering::Relaxed) >= PROBATION);
        assert_eq!(f.paged.hits[0].load(Ordering::Relaxed), 0);
        assert_eq!(f.paged.access[0].load(Ordering::Acquire) & PROV_WRITES_MASK, 2);
    }

    #[test]
    fn read_through_covers_all_pages_and_preserves_replicated_pages() {
        let f = UnitPoolFixture::new(4);
        // Pages 0..3 all on card with valid read-only replicas (`rep == 1`),
        // except page 2 which was whole-moved (`rep == 0`).
        for i in 0..3 {
            f.paged.flags[i].store(ON_CARD, Ordering::Release);
            f.paged.rep[i].store(if i == 2 { 0 } else { 1 }, Ordering::Release);
        }

        read_through(f.addr(0), 3 * K64);

        assert_eq!(
            f.paged.flags[0].load(Ordering::Acquire) & TOUCHED,
            0,
            "replicated page 0 must keep replica without TOUCHED"
        );
        assert_eq!(
            f.paged.flags[1].load(Ordering::Acquire) & TOUCHED,
            0,
            "replicated page 1 must keep replica without TOUCHED"
        );
        assert_ne!(
            f.paged.flags[2].load(Ordering::Acquire) & TOUCHED,
            0,
            "whole-moved page 2 past at>>16 must be marked TOUCHED"
        );
    }

    #[test]
    fn read_through_still_touches_whole_moved_vram_pages_and_defers_card_written_ram() {
        let f = UnitPoolFixture::new(2);
        // Page 0 in RAM and recently written by the card (`card_written == true`).
        // Whole promotion of a card-written page would cause CPU read_through bounces.
        let page0 = f.base_page;
        WRITTEN[0][page0 / 64].fetch_or(1 << (page0 % 64), Ordering::Relaxed);
        f.paged.hits[0].store(WARM_WRITTEN, Ordering::Relaxed);

        // Page 1 whole-moved on card (`rep == 0`).
        f.paged.flags[1].store(ON_CARD, Ordering::Release);

        read_through(f.addr(0), 2 * K64);

        assert_ne!(
            f.paged.access[0].load(Ordering::Acquire) & PROV_CPU_READ,
            0,
            "RAM read_through must record PROV_CPU_READ"
        );
        assert!(f.paged.quiet[0].load(Ordering::Relaxed) >= PROBATION);
        assert_eq!(f.paged.hits[0].load(Ordering::Relaxed), 0);
        assert_ne!(
            f.paged.flags[1].load(Ordering::Acquire) & TOUCHED,
            0,
            "whole-moved VRAM page must still receive TOUCHED"
        );
    }
}
