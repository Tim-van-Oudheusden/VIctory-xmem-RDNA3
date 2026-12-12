//! Paces tight `QueryPerformanceCounter` busy-wait loops inside loaded host
//! DLLs (such as AMD FidelityFX Frame Generation) so pacing threads sleep until
//! just before their deadline instead of spinning a CPU core at 100%.
//!
//! Each matched site has the exact x86-64 shape:
//! ```asm
//! .loop:
//!     lea rcx, [mem]                  ; &now
//!     call qword ptr [rip + iat_qpc]  ; QueryPerformanceCounter(&now)
//!     cmp [mem], r64_until            ; (0x39) or cmp r64_until, [mem] (0x3b)
//!     jl .loop                        ; (or jg for 0x3b)
//! ```
//! where `r64_until` is a callee-saved register (`rbx`, `rbp`, `rsi`, `rdi`,
//! `r12`–`r15`). The 6-byte indirect call is redirected to a 32-byte stub near
//! the DLL that passes `r64_until` in `rdx` to [`query_performance_counter_until`],
//! which sleeps via a high-resolution waitable timer up to an adaptive lead
//! time before finishing the final sub-millisecond stretch in a short spin.
//!
//! Enabled by default; disable with `VICTORY_FG_PACE_QPC=0`.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use victory_pe::{ImageInfo, ImportSymbol};

use crate::x86_decode::{Flow, decode_insn};

const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const CALL_LEN: usize = 6;
const STUB_LEN: usize = 32;
/// Callee-saved x86-64 GP registers (`rbx`, `rbp`, `rsi`, `rdi`, `r12`..=`r15`).
const KEPT_ACROSS_CALLS: [u8; 8] = [3, 5, 6, 7, 12, 13, 14, 15];

const PACED_GUARD_NS: u64 = 50_000;
const PACED_LEAD_MAX_NS: u64 = 2_000_000;
const PACED_LEAD_FALL: u64 = 32;
/// Cap any single sleep so an unexpected or far-future register value can never stall.
const MAX_SINGLE_SLEEP_NS: u64 = 100_000_000;

static PACED_LEAD_NS: AtomicU64 = AtomicU64::new(PACED_LEAD_MAX_NS / 2);

/// One matched `QueryPerformanceCounter` spin-wait site inside an executable section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Poll {
    /// Virtual address (or RVA when scanning an image at base 0) of the 6-byte `call [rip+disp32]`.
    call: usize,
    /// Callee-saved x86-64 register index holding the QPC deadline.
    until: u8,
}

/// Scans `code` (mapped at `at`) for `QueryPerformanceCounter` busy-wait loops
/// targeting any IAT slot in `slots`.
fn polls_in<'a>(code: &'a [u8], at: usize, slots: &'a [usize]) -> impl Iterator<Item = Poll> + 'a {
    (0..code.len()).filter_map(move |i| poll_at(code, at, i, slots))
}

fn poll_at(code: &[u8], at: usize, i: usize, slots: &[usize]) -> Option<Poll> {
    if code.get(i..i + 2)? != [0xff, 0x15] {
        return None;
    }
    let call = decode_insn(&code[i..], (at + i) as u64)?;
    let slot = call.ip_rel_memory_address((at + i) as u64) as usize;
    if call.len != CALL_LEN || !slots.contains(&slot) {
        return None;
    }
    let c = i + CALL_LEN;
    let &[rex, op, modrm] = code.get(c..c + 3)? else {
        return None;
    };
    // 0x39: cmp [mem], reg (loop while [mem] < reg -> jl 0x7c)
    // 0x3b: cmp reg, [mem] (loop while reg > [mem] -> jg 0x7f)
    let loops_while = match op {
        0x39 => 0x7c,
        0x3b => 0x7f,
        _ => return None,
    };
    let until = ((rex & 4) << 1) | ((modrm >> 3) & 7);
    if rex & 0xf8 != 0x48 || !KEPT_ACROSS_CALLS.contains(&until) {
        return None;
    }
    let compare = decode_insn(&code[c..], (at + c) as u64)?;
    if !compare.has_memory || compare.is_ip_rel {
        return None;
    }
    // Reconstruct the expected `lea rcx, [mem]` immediately preceding the call:
    // keep REX.X/B bits from `cmp`, set reg field to `rcx` (0b001 << 3 = 0x08).
    let mut lea = vec![0x48 | (rex & 3), 0x8d, (modrm & 0xc7) | 0x08];
    lea.extend_from_slice(code.get(c + 3..c + compare.len)?);
    let start = i.checked_sub(lea.len())?;
    if code[start..i] != lea[..] {
        return None;
    }
    let j = c + compare.len;
    let branch = decode_insn(code.get(j..)?, (at + j) as u64)?;
    let condition = match code.get(j..j + 2)? {
        [0x0f, second] => second.wrapping_sub(0x10),
        [first, _] => *first,
        _ => return None,
    };
    (branch.flow == Flow::ConditionalBranch
        && condition == loops_while
        && branch.branch_target == (at + start) as u64)
        .then_some(Poll {
            call: at + i,
            until,
        })
}

/// Generates a 32-byte trampoline stub that copies `until` into `rdx` and jumps
/// to `to` (`query_performance_counter_until(count: rcx, until: rdx)`).
fn stub(until: u8, to: usize) -> [u8; STUB_LEN] {
    let mut out = [0xcc; STUB_LEN];
    // mov rdx, r64(until)
    out[..3].copy_from_slice(&[
        0x48 | ((until >> 3) << 2),
        0x89,
        0xc0 | ((until & 7) << 3) | 2,
    ]);
    // jmp qword ptr [rip + 0]
    out[3..9].copy_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
    out[9..17].copy_from_slice(&(to as u64).to_le_bytes());
    out
}

/// Updates the adaptive wake-lead estimate (in ns) from the observed timer
/// overshoot `late_ns`.
fn learn_lead(lead: u64, late_ns: i64) -> u64 {
    let wanted = late_ns
        .max(0)
        .unsigned_abs()
        .saturating_add(PACED_GUARD_NS)
        .min(PACED_LEAD_MAX_NS);
    let next = if wanted >= lead {
        wanted
    } else {
        lead - (lead - wanted) / PACED_LEAD_FALL
    };
    PACED_LEAD_NS.store(next, Ordering::Relaxed);
    next
}

/// Collects all matching QPC spin-wait sites from parsed PE metadata and a
/// byte reader for each executable section.
fn find_polls_in_info<'a, F>(base: usize, info: &ImageInfo, mut section_bytes: F) -> Vec<Poll>
where
    F: FnMut(&victory_pe::SectionInfo) -> Option<&'a [u8]>,
{
    let slots: Vec<usize> = info
        .imports
        .iter()
        .flat_map(|m| &m.entries)
        .filter(|e| {
            matches!(&e.symbol, ImportSymbol::Name { name, .. } if name == "QueryPerformanceCounter")
        })
        .map(|e| base.saturating_add(e.iat_slot_rva as usize))
        .collect();
    if slots.is_empty() {
        return Vec::new();
    }
    let mut polls = Vec::new();
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & IMAGE_SCN_MEM_EXECUTE != 0)
    {
        if let Some(code) = section_bytes(section) {
            polls.extend(polls_in(code, base.saturating_add(section.rva as usize), &slots));
        }
    }
    polls
}

fn enabled() -> bool {
    std::env::var_os("VICTORY_FG_PACE_QPC").is_none_or(|v| v != "0")
}

/// Scans a loaded DLL on disk + in memory (`base`) for tight
/// `QueryPerformanceCounter` spin loops and patches them to sleep until just
/// before their deadline.
///
/// Returns the number of patched loops (0 when disabled, unsupported, or no
/// matching loop is present). Never fatal: logs and leaves the DLL untouched
/// on any error.
///
/// # Safety
/// `base` must be the live base address (`HMODULE`) of the PE image at `dll_path`,
/// and no thread may be actively executing inside the DLL yet.
#[cfg(windows)]
pub unsafe fn pace_loaded_dll(dll_path: &Path, base: usize) -> usize {
    if !enabled() || base == 0 {
        return 0;
    }
    let bytes = match std::fs::read(dll_path) {
        Ok(b) => b,
        Err(error) => {
            tracing::warn!(dll = %dll_path.display(), %error, "counter polls: could not read DLL bytes");
            return 0;
        }
    };
    let info = match ImageInfo::parse(&bytes) {
        Ok(i) => i,
        Err(error) => {
            tracing::warn!(dll = %dll_path.display(), %error, "counter polls: could not parse PE image");
            return 0;
        }
    };
    let image_size = info.size_of_image as usize;
    let polls = find_polls_in_info(base, &info, |section| {
        let start = section.rva as usize;
        let end = start
            .saturating_add(section.virtual_size.min(section.file_size) as usize)
            .min(image_size);
        if start >= end {
            return None;
        }
        // SAFETY: `base..base+image_size` is the mapped image of `dll_path`.
        Some(unsafe { std::slice::from_raw_parts((base + start) as *const u8, end - start) })
    });
    if polls.is_empty() {
        tracing::info!(
            dll = %dll_path.display(),
            "counter polls: no QueryPerformanceCounter spin loop matched"
        );
        return 0;
    }
    match unsafe { redirect(&polls) } {
        Ok(n) => {
            tracing::info!(
                dll = %dll_path.display(),
                polls = n,
                "counter polls: patched QueryPerformanceCounter spin loops to sleep until near deadline"
            );
            n
        }
        Err(error) => {
            tracing::warn!(
                dll = %dll_path.display(),
                %error,
                "counter polls: could not patch QueryPerformanceCounter spin loops"
            );
            0
        }
    }
}

#[cfg(windows)]
unsafe fn redirect(polls: &[Poll]) -> std::io::Result<usize> {
    use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
    use windows_sys::Win32::System::Memory::{PAGE_EXECUTE_READWRITE, VirtualProtect};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let (Some(first), Some(last)) = (polls.first(), polls.last()) else {
        return Ok(0);
    };
    let target = query_performance_counter_until as *const () as usize;
    let stubs: Vec<u8> = polls.iter().flat_map(|p| stub(p.until, target)).collect();
    let place = crate::near::place_near_range(
        "paced QueryPerformanceCounter stubs",
        first.call..last.call.saturating_add(CALL_LEN),
        &stubs,
    )
    .ok_or_else(|| std::io::Error::other("no free executable memory within rel32 reach"))?;

    let mut calls = Vec::with_capacity(polls.len());
    for (k, poll) in polls.iter().enumerate() {
        let mut call_bytes = [0x90u8; CALL_LEN];
        let Some(rel) = crate::near::call(poll.call, place + k * STUB_LEN) else {
            return Err(std::io::Error::other("stub out of rel32 call reach"));
        };
        call_bytes[..5].copy_from_slice(&rel);
        calls.push((poll.call, call_bytes));
    }

    for (at, call_bytes) in calls {
        let mut old = 0u32;
        // SAFETY: `at..at+CALL_LEN` lies inside an executable section of the loaded DLL.
        unsafe {
            if VirtualProtect(at as *const _, CALL_LEN, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            std::ptr::copy_nonoverlapping(call_bytes.as_ptr(), at as *mut u8, CALL_LEN);
            let mut unused = 0u32;
            let _ = VirtualProtect(at as *const _, CALL_LEN, old, &mut unused);
            FlushInstructionCache(GetCurrentProcess(), at as *const _, CALL_LEN);
        }
    }
    Ok(polls.len())
}

#[cfg(windows)]
fn qpc_now() -> i64 {
    let mut now = 0i64;
    // SAFETY: valid writable `i64` pointer.
    unsafe {
        windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut now);
    }
    now
}

#[cfg(windows)]
fn qpc_freq() -> i64 {
    use std::sync::OnceLock;
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // SAFETY: valid writable `i64` pointer.
        unsafe {
            windows_sys::Win32::System::Performance::QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    })
}

#[cfg(windows)]
fn ticks_to_ns(ticks: i64, freq: i64) -> i64 {
    ((i128::from(ticks) * 1_000_000_000i128) / i128::from(freq))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(windows)]
struct ThreadTimer(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Drop for ThreadTimer {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: owned waitable timer handle created by this thread.
            unsafe {
                windows_sys::Win32::Foundation::CloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn sleep_precise_ns(sleep_ns: u64) {
    use std::cell::RefCell;
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        Sleep, TIMER_ALL_ACCESS, WaitForSingleObject,
    };

    thread_local! {
        static TIMER: RefCell<Option<ThreadTimer>> = const { RefCell::new(None) };
    }

    let due_100ns = -((sleep_ns / 100).max(1) as i64);
    let slept = TIMER.with(|cell| {
        let mut guard = cell.borrow_mut();
        if guard.is_none() {
            // SAFETY: null name/security attributes, standard high-resolution waitable timer.
            let h = unsafe {
                CreateWaitableTimerExW(
                    std::ptr::null(),
                    std::ptr::null(),
                    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                    TIMER_ALL_ACCESS,
                )
            };
            if !h.is_null() {
                *guard = Some(ThreadTimer(h));
            }
        }
        let Some(timer) = guard.as_ref() else {
            return false;
        };
        // SAFETY: valid timer handle and relative 100 ns due time.
        unsafe {
            if SetWaitableTimer(timer.0, &due_100ns, 0, None, std::ptr::null(), 0) == 0 {
                return false;
            }
            WaitForSingleObject(timer.0, INFINITE) == 0
        }
    });

    if !slept {
        let ms = (sleep_ns / 1_000_000) as u32;
        if ms > 0 {
            // SAFETY: standard Win32 Sleep fallback.
            unsafe { Sleep(ms) };
        }
    }
}

#[cfg(windows)]
fn count_reaching(until: i64) -> i64 {
    let freq = qpc_freq();
    let mut now = qpc_now();
    if now >= until {
        return now;
    }
    let remaining_ns = ticks_to_ns(until.saturating_sub(now), freq);
    let lead = PACED_LEAD_NS.load(Ordering::Relaxed);
    if remaining_ns > lead as i64 {
        let sleep_ns = ((remaining_ns - lead as i64) as u64).min(MAX_SINGLE_SLEEP_NS);
        let before = now;
        sleep_precise_ns(sleep_ns);
        now = qpc_now();
        let actual_ns = ticks_to_ns(now.saturating_sub(before), freq);
        let late_ns = actual_ns.saturating_sub(sleep_ns as i64);
        learn_lead(lead, late_ns);
    }
    // Only finish spinning when we are close to the deadline (not clamped).
    if ticks_to_ns(until.saturating_sub(now), freq) <= (PACED_LEAD_MAX_NS as i64) * 2 {
        while now < until {
            std::hint::spin_loop();
            now = qpc_now();
        }
    }
    now
}

#[cfg(windows)]
unsafe extern "system" fn query_performance_counter_until(count: *mut i64, until: i64) -> i32 {
    if count.is_null() {
        return 0;
    }
    let reached = count_reaching(until);
    // SAFETY: caller passed a valid `LARGE_INTEGER*` output pointer as for QPC.
    unsafe { count.write_unaligned(reached) };
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_exact_fg_qpc_spin_loop_pattern() {
        // Real pattern from amd_fidelityfx_framegeneration_dx12.dll (0xfcc10..0xfcc22):
        //   0: 48 8d 4c 24 20         lea rcx, [rsp+0x20]
        //   5: ff 15 85 94 01 00      call [rip+0x19485]
        //  11: 48 39 7c 24 20         cmp [rsp+0x20], rdi
        //  16: 7c ee                  jl 0
        let base = 0x1000_0000usize;
        let at = base + 0xfcc10;
        let code: [u8; 18] = [
            0x48, 0x8d, 0x4c, 0x24, 0x20,
            0xff, 0x15, 0x85, 0x94, 0x01, 0x00,
            0x48, 0x39, 0x7c, 0x24, 0x20,
            0x7c, 0xee,
        ];
        let slot = at + 5 + 6 + 0x19485;
        let found: Vec<Poll> = polls_in(&code, at, &[slot]).collect();
        assert_eq!(found, vec![Poll { call: at + 5, until: 7 }]); // rdi = 7

        // Non-matching IAT slot must not match.
        assert!(polls_in(&code, at, &[slot + 8]).next().is_none());

        // Caller-saved register (rax = 0) must not match.
        let mut bad_reg = code;
        bad_reg[13] = 0x44; // cmp [rsp+0x20], rax
        assert!(polls_in(&bad_reg, at, &[slot]).next().is_none());
    }

    #[test]
    fn matches_reversed_cmp_jg_variant() {
        //   0: 48 8d 4c 24 20         lea rcx, [rsp+0x20]
        //   5: ff 15 00 10 00 00      call [rip+0x1000]
        //  11: 4c 3b 64 24 20         cmp r12, [rsp+0x20]
        //  16: 7f ee                  jg 0
        let at = 0x2000_0000usize;
        let code: [u8; 18] = [
            0x48, 0x8d, 0x4c, 0x24, 0x20,
            0xff, 0x15, 0x00, 0x10, 0x00, 0x00,
            0x4c, 0x3b, 0x64, 0x24, 0x20,
            0x7f, 0xee,
        ];
        let slot = at + 5 + 6 + 0x1000;
        let found: Vec<Poll> = polls_in(&code, at, &[slot]).collect();
        assert_eq!(found, vec![Poll { call: at + 5, until: 12 }]); // r12 = 12
    }

    #[test]
    fn stub_encodes_mov_rdx_and_indirect_jump() {
        let s = stub(7, 0x1122_3344_5566_7788); // rdi -> rdx: 48 89 fa
        assert_eq!(&s[..3], &[0x48, 0x89, 0xfa]);
        assert_eq!(&s[3..9], &[0xff, 0x25, 0, 0, 0, 0]);
        assert_eq!(&s[9..17], &0x1122_3344_5566_7788u64.to_le_bytes());

        let s12 = stub(12, 0xdead_beef); // r12 -> rdx: 4c 89 e2
        assert_eq!(&s12[..3], &[0x4c, 0x89, 0xe2]);
    }

    #[test]
    fn adaptive_lead_rises_immediately_and_decays_gently() {
        let raised = learn_lead(500_000, 900_000);
        assert_eq!(raised, 950_000);
        let decayed = learn_lead(950_000, 0);
        assert!(decayed < 950_000 && decayed > 900_000);
        let capped = learn_lead(500_000, 50_000_000);
        assert_eq!(capped, PACED_LEAD_MAX_NS);
    }

    #[cfg(windows)]
    #[test]
    fn count_reaching_sleeps_accurately_to_deadline() {
        let freq = qpc_freq();
        let start = qpc_now();
        let target_ticks = (freq * 8) / 1000; // 8 ms
        let until = start + target_ticks;
        let reached = count_reaching(until);
        assert!(reached >= until, "woke early: reached={reached} < until={until}");
        let elapsed_ms = ticks_to_ns(reached - start, freq) as f64 / 1_000_000.0;
        assert!(
            elapsed_ms >= 7.5 && elapsed_ms < 40.0,
            "unexpected elapsed time: {elapsed_ms:.2} ms"
        );
    }
}
