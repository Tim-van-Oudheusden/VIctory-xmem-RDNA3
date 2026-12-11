//! Ray-tracing engine bug fixes and optional denoiser/GI tuning presets for
//! `game_scarlett_master.exe` build `1.0.2.1`.
//!
//! Global RVAs, tier-table layout, and engine bug characterizations follow
//! `sov87/larp-rt-ultra 2.0.0` (GPL-3.0-or-later); see `THIRD-PARTY.md`.
//!
//! Two independent layers:
//! 1. **Always-on RT engine bug fixes** (`VICTORY_RT_FIXES=1` by default when
//!    ray tracing is enabled; diagnostic opt-out `VICTORY_RT_FIXES=0`):
//!    - Reflection tile teardown double-free guard (`0x0358D170`): clears
//!      aliased slots in `0x0876E640`/`0x0876E660` that equal their owning
//!      slots in `0x0876E680`/`0x0876E6A0` right before teardown frees both.
//!    - Ultra-row `1 / (e1 - e0)` NaN sanitization: replaces degenerate
//!      `[1.0; 4]` / `e0 == e1` / non-finite smoothstep vectors in Tier 3
//!      (`0x06B4DA60 + 0x60..+0xA0`) and live copies (`0x06B4DF70/80/90`,
//!      `0x0876E160/70/80`) with Tier 2 High's finite vectors.
//!    - Reflection upscale switch (`0x06B4DF58`, `u8`): keeps `0` while GI
//!      tier `0x06B4DEF4 == 3` (full-res Ultra) and `1` otherwise.
//! 2. **Opt-in RT tuning presets** (`VICTORY_RT_TUNING=stock|crisp|crisp-perf|raw`,
//!    default `stock`) and **experimental tier edits**
//!    (`VICTORY_RT_EXPERIMENTAL=0|1`, default `0`, Series X only):
//!    - Verified fail-closed against every stock global constant and entry
//!      prologue before any title thread executes.
//!    - Enforced synchronously before reflection/GI frame setup and across RT
//!      tier resets (`0x01EEA9E0`), writing only when a volatile read differs.

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use victory_game::hooks::RtTuningGlobals;

/// Minimum and maximum clamped reflection roughness `alpha^2` thresholds.
pub const ALPHA2_MIN: f32 = 0.005;
pub const ALPHA2_MAX: f32 = 0.5;
/// Minimum and maximum clamped reflection ray trace distances.
pub const TRACE_DIST_MIN: f32 = 50.0;
pub const TRACE_DIST_MAX: f32 = 600.0;

/// Verified stock `.data` baseline values for `game_scarlett_master.exe` 1.0.2.1.
const STOCK_GI_TIER: i32 = 1;
const STOCK_ALPHA2: [f32; 2] = [0.025, 0.05];
const STOCK_REFL_CAPS: [u32; 2] = [16, 16];
const STOCK_REFL_DENOISE: u8 = 1;
const STOCK_REFL_MIN_BLEND: f32 = 0.05;
const STOCK_REFL_RAMP: f32 = 8.0;
const STOCK_REFL_UPSCALE: u8 = 1;
const STOCK_TRACE_DIST: [f32; 4] = [75.0, 150.0, 75.0, 75.0];
const STOCK_SPATIAL_PASSES: u32 = 4;
const STOCK_GI_PROBE_WEIGHT: f32 = 8.0;
const STOCK_GI_PROBE_HYST: f32 = 0.995;
const STOCK_GI_RAD_HYST_A: f32 = 0.995;
const STOCK_GI_RAD_HYST_B: f32 = 0.95;
const STOCK_GI_RAD_FLAG: i32 = 1;
const STOCK_GI_RAD_BATCH: i32 = 8;
const STOCK_GI_RAD_HYST_C: f32 = 0.95;
const STOCK_CANARY_1_0: f32 = 1.0;
const STOCK_CANARY_0_25: f32 = 0.25;
const STOCK_CANARY_0_75: f32 = 0.75;
const STOCK_HIGH_0X40: i32 = 24;
const STOCK_HIGH_0XF0: i32 = 16;
const STOCK_ULTRA_0X00: i32 = 8;
const STOCK_ULTRA_0X04: i32 = 1;
const STOCK_ULTRA_0X08: f32 = 1.0;
const STOCK_ULTRA_0X0C: f32 = 4.0;
const STOCK_ULTRA_CAPS: [u32; 2] = [16, 16];
const STOCK_ULTRA_SPATIAL: u32 = 16;

/// Tier-row byte offsets (`0x100`-byte rows at `0x06B4D760..0x06B4DB60`).
const TIER_ROW_SIZE: usize = 0x100;
const TIER_OFF_PROBE_A: usize = 0x00;
const TIER_OFF_PROBE_B: usize = 0x04;
const TIER_OFF_PROBE_SCALE_A: usize = 0x08;
const TIER_OFF_PROBE_SCALE_B: usize = 0x0C;
const TIER_OFF_REFL_CAP_0: usize = 0x2C;
const TIER_OFF_REFL_CAP_1: usize = 0x30;
const TIER_OFF_REFL_SPATIAL: usize = 0x38;
const TIER_OFF_BUDGET_A: usize = 0x40;
const TIER_OFF_VEC_60: usize = 0x60;
const TIER_OFF_VEC_70: usize = 0x70;
const TIER_OFF_VEC_80: usize = 0x80;
const TIER_OFF_VEC_90: usize = 0x90;
const TIER_OFF_VEC_A0: usize = 0xA0;
const TIER_OFF_BUDGET_B: usize = 0xF0;

/// Tier 2 (High) finite smoothstep vectors (`e1 > e0`), used to replace
/// degenerate `e0 == e1` / non-finite vectors in Tier 3 (Ultra) and live slots.
const FINITE_VEC_60: [f32; 4] = [1.0, 2.0, 1.0, 1.0];
const FINITE_VEC_70: [f32; 4] = [0.5, 0.75, 0.5, 0.5];
const FINITE_VEC_80: [f32; 4] = [0.0, 0.25, 0.0, 0.0];
const DEGENERATE_EPS: f32 = 1e-5;

/// Number of `u64` entries in each `0x20`-byte reflection tile teardown array.
const TEARDOWN_SLOTS: usize = 4;

/// RT denoiser and GI responsiveness preset (`VICTORY_RT_TUNING`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RtTuningPreset {
    /// Leave game RT globals untouched (always-on engine bug fixes still run).
    #[default]
    Stock,
    /// Sharper reflections & faster GI convergence (`1.5x` trace dist, batch `12`).
    Crisp,
    /// Same reflection/GI temporal responsiveness as `crisp`, keeping stock
    /// `1.0x` trace distances and stock radiance-cache batch `8` for RDNA 2/3.
    CrispPerf,
    /// Disables the title's reflection denoiser & spatial filter passes (`raw` 1-spp).
    Raw,
}

impl RtTuningPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stock => "stock",
            Self::Crisp => "crisp",
            Self::CrispPerf => "crisp-perf",
            Self::Raw => "raw",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "stock" | "default" | "off" | "0" => Some(Self::Stock),
            "crisp" => Some(Self::Crisp),
            "crisp-perf" | "crisp_perf" => Some(Self::CrispPerf),
            "raw" => Some(Self::Raw),
            _ => None,
        }
    }
}

/// Resolved RT tuning & engine-fix configuration from environment variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RtTuningConfig {
    pub preset: RtTuningPreset,
    pub experimental: bool,
    pub fixes: bool,
}

impl Default for RtTuningConfig {
    fn default() -> Self {
        Self {
            preset: RtTuningPreset::Stock,
            experimental: false,
            fixes: true,
        }
    }
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "on" | "true" | "yes" => Some(true),
        "0" | "off" | "false" | "no" => Some(false),
        _ => None,
    }
}

impl RtTuningConfig {
    /// Parses configuration from explicit optional env strings (for unit tests
    /// and runtime startup). Invalid values log a warning and fall back to defaults.
    pub fn from_raw(
        tuning_env: Option<&str>,
        experimental_env: Option<&str>,
        fixes_env: Option<&str>,
    ) -> Self {
        let preset = match tuning_env {
            None => RtTuningPreset::Stock,
            Some(raw) => match RtTuningPreset::parse(raw) {
                Some(p) => p,
                None => {
                    tracing::warn!(
                        value = raw,
                        "VICTORY_RT_TUNING: expected stock, crisp, crisp-perf, or raw; using stock"
                    );
                    RtTuningPreset::Stock
                }
            },
        };
        let experimental = match experimental_env.map(str::trim).filter(|s| !s.is_empty()) {
            None => false,
            Some(raw) => match parse_bool(raw) {
                Some(b) => b,
                None => {
                    tracing::warn!(
                        value = raw,
                        "VICTORY_RT_EXPERIMENTAL: expected 0 or 1; using 0"
                    );
                    false
                }
            },
        };
        let fixes = match fixes_env.map(str::trim).filter(|s| !s.is_empty()) {
            None => true,
            Some(raw) => match parse_bool(raw) {
                Some(b) => b,
                None => {
                    tracing::warn!(value = raw, "VICTORY_RT_FIXES: expected 0 or 1; using 1");
                    true
                }
            },
        };
        Self {
            preset,
            experimental,
            fixes,
        }
    }

    pub fn from_env() -> Self {
        let tuning = std::env::var("VICTORY_RT_TUNING").ok();
        let experimental = std::env::var("VICTORY_RT_EXPERIMENTAL").ok();
        let fixes = std::env::var("VICTORY_RT_FIXES").ok();
        Self::from_raw(tuning.as_deref(), experimental.as_deref(), fixes.as_deref())
    }

    pub fn any_active(self) -> bool {
        self.fixes || self.preset != RtTuningPreset::Stock || self.experimental
    }
}

/// Concrete clamped values applied to live RT globals for non-stock presets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresetValues {
    pub refl_denoise: u8,
    pub refl_spatial_passes: u32,
    pub refl_caps: [u32; 2],
    pub refl_ramp: f32,
    pub refl_min_blend: f32,
    pub refl_alpha2: [f32; 2],
    pub refl_trace_dist: [f32; 4],
    pub gi_probe_weight: f32,
    pub gi_probe_hyst: f32,
    pub gi_rad_hyst_a: f32,
    pub gi_rad_hyst_b: f32,
    pub gi_rad_hyst_c: f32,
    pub gi_rad_batch: i32,
}

pub fn scale_alpha2(stock: [f32; 2], mult: f32) -> [f32; 2] {
    [
        (stock[0] * mult).clamp(ALPHA2_MIN, ALPHA2_MAX),
        (stock[1] * mult).clamp(ALPHA2_MIN, ALPHA2_MAX),
    ]
}

pub fn scale_trace_dist(stock: [f32; 4], mult: f32) -> [f32; 4] {
    [
        (stock[0] * mult).clamp(TRACE_DIST_MIN, TRACE_DIST_MAX),
        (stock[1] * mult).clamp(TRACE_DIST_MIN, TRACE_DIST_MAX),
        (stock[2] * mult).clamp(TRACE_DIST_MIN, TRACE_DIST_MAX),
        (stock[3] * mult).clamp(TRACE_DIST_MIN, TRACE_DIST_MAX),
    ]
}

impl PresetValues {
    pub fn for_preset(preset: RtTuningPreset) -> Option<Self> {
        match preset {
            RtTuningPreset::Stock => None,
            RtTuningPreset::Crisp => Some(Self {
                refl_denoise: 1,
                refl_spatial_passes: 2,
                refl_caps: [2, 2],
                refl_ramp: 3.0,
                refl_min_blend: 0.15,
                refl_alpha2: scale_alpha2(STOCK_ALPHA2, 2.0),
                refl_trace_dist: scale_trace_dist(STOCK_TRACE_DIST, 1.5),
                gi_probe_weight: 5.0,
                gi_probe_hyst: 0.94,
                gi_rad_hyst_a: 0.94,
                gi_rad_hyst_b: 0.90,
                gi_rad_hyst_c: 0.90,
                gi_rad_batch: 12,
            }),
            RtTuningPreset::CrispPerf => Some(Self {
                refl_denoise: 1,
                refl_spatial_passes: 2,
                refl_caps: [2, 2],
                refl_ramp: 3.0,
                refl_min_blend: 0.15,
                refl_alpha2: scale_alpha2(STOCK_ALPHA2, 2.0),
                refl_trace_dist: scale_trace_dist(STOCK_TRACE_DIST, 1.0),
                gi_probe_weight: 5.0,
                gi_probe_hyst: 0.94,
                gi_rad_hyst_a: 0.94,
                gi_rad_hyst_b: 0.90,
                gi_rad_hyst_c: 0.90,
                gi_rad_batch: STOCK_GI_RAD_BATCH,
            }),
            RtTuningPreset::Raw => Some(Self {
                refl_denoise: 0,
                refl_spatial_passes: 0,
                refl_caps: [1, 1],
                refl_ramp: 1.5,
                refl_min_blend: 0.30,
                refl_alpha2: scale_alpha2(STOCK_ALPHA2, 4.0),
                refl_trace_dist: scale_trace_dist(STOCK_TRACE_DIST, 1.5),
                gi_probe_weight: 5.0,
                gi_probe_hyst: 0.94,
                gi_rad_hyst_a: 0.94,
                gi_rad_hyst_b: 0.90,
                gi_rad_hyst_c: 0.90,
                gi_rad_batch: 12,
            }),
        }
    }
}

/// Failure from [`verify_stock_globals`] naming the exact mismatched RVA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StockMismatch {
    pub name: &'static str,
    pub rva: usize,
    pub expected: String,
    pub observed: String,
}

impl fmt::Display for StockMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} at title+{:#x}: expected {}, observed {}",
            self.name, self.rva, self.expected, self.observed
        )
    }
}

fn check_bounds(name: &'static str, rva: usize, len: usize, image_size: usize) -> Result<(), StockMismatch> {
    if rva.checked_add(len).is_none_or(|end| end > image_size) {
        return Err(StockMismatch {
            name,
            rva,
            expected: format!("within image size {image_size:#x} (len {len:#x})"),
            observed: "out of bounds".into(),
        });
    }
    Ok(())
}

/// # Safety
/// `base + rva` must be readable for `size_of::<T>()` bytes.
unsafe fn read_val<T: Copy>(base: usize, rva: usize) -> T {
    // SAFETY: caller verified bounds within mapped image.
    unsafe { ((base + rva) as *const T).read_unaligned() }
}

fn f32_approx_eq(a: f32, b: f32) -> bool {
    a.is_finite() && (a - b).abs() <= 1e-6
}

fn check_f32(base: usize, name: &'static str, rva: usize, expected: f32) -> Result<(), StockMismatch> {
    // SAFETY: bounds checked by caller.
    let observed: f32 = unsafe { read_val(base, rva) };
    if !f32_approx_eq(observed, expected) {
        return Err(StockMismatch {
            name,
            rva,
            expected: format!("{expected}"),
            observed: format!("{observed}"),
        });
    }
    Ok(())
}

fn check_i32(base: usize, name: &'static str, rva: usize, expected: i32) -> Result<(), StockMismatch> {
    // SAFETY: bounds checked by caller.
    let observed: i32 = unsafe { read_val(base, rva) };
    if observed != expected {
        return Err(StockMismatch {
            name,
            rva,
            expected: format!("{expected}"),
            observed: format!("{observed}"),
        });
    }
    Ok(())
}

fn check_u32(base: usize, name: &'static str, rva: usize, expected: u32) -> Result<(), StockMismatch> {
    // SAFETY: bounds checked by caller.
    let observed: u32 = unsafe { read_val(base, rva) };
    if observed != expected {
        return Err(StockMismatch {
            name,
            rva,
            expected: format!("{expected}"),
            observed: format!("{observed}"),
        });
    }
    Ok(())
}

fn check_u8(base: usize, name: &'static str, rva: usize, expected: u8) -> Result<(), StockMismatch> {
    // SAFETY: bounds checked by caller.
    let observed: u8 = unsafe { read_val(base, rva) };
    if observed != expected {
        return Err(StockMismatch {
            name,
            rva,
            expected: format!("{expected}"),
            observed: format!("{observed}"),
        });
    }
    Ok(())
}

/// Bounds-checks every RT global/table RVA against `image_size` and verifies
/// all pre-execution stock values in `.data`. Fails closed on any mismatch.
///
/// # Safety
/// `base..base + image_size` must be readable mapped image memory, with no
/// title threads executing yet.
pub unsafe fn verify_stock_globals(
    base: usize,
    image_size: usize,
    g: &RtTuningGlobals,
) -> Result<(), StockMismatch> {
    let bounds: &[(&'static str, usize, usize)] = &[
        ("gi_tier", g.gi_tier, 4),
        ("refl_alpha2", g.refl_alpha2, 8),
        ("refl_caps", g.refl_caps, 8),
        ("refl_denoise", g.refl_denoise, 1),
        ("refl_min_blend", g.refl_min_blend, 4),
        ("refl_ramp", g.refl_ramp, 4),
        ("refl_upscale", g.refl_upscale, 1),
        ("refl_nan_live[0]", g.refl_nan_live[0], 16),
        ("refl_nan_live[1]", g.refl_nan_live[1], 16),
        ("refl_nan_live[2]", g.refl_nan_live[2], 16),
        ("refl_nan_live[3]", g.refl_nan_live[3], 16),
        ("refl_nan_live[4]", g.refl_nan_live[4], 16),
        ("refl_nan_live[5]", g.refl_nan_live[5], 16),
        ("refl_trace_dist", g.refl_trace_dist, 16),
        ("refl_spatial_passes", g.refl_spatial_passes, 4),
        ("gi_probe_weight", g.gi_probe_weight, 4),
        ("gi_probe_hyst", g.gi_probe_hyst, 4),
        ("gi_rad_hyst_a", g.gi_rad_hyst_a, 4),
        ("gi_rad_hyst_b", g.gi_rad_hyst_b, 4),
        ("gi_rad_flag", g.gi_rad_flag, 4),
        ("gi_rad_batch", g.gi_rad_batch, 4),
        ("gi_rad_hyst_c", g.gi_rad_hyst_c, 4),
        ("tier_high", g.tier_high, TIER_ROW_SIZE),
        ("tier_ultra", g.tier_ultra, TIER_ROW_SIZE),
        ("canary_1_0", g.canary_1_0, 4),
        ("canary_0_25", g.canary_0_25, 4),
        ("canary_0_75", g.canary_0_75, 4),
        ("teardown_res_alias", g.teardown_res_alias, TEARDOWN_SLOTS * 8),
        ("teardown_view_alias", g.teardown_view_alias, TEARDOWN_SLOTS * 8),
        ("teardown_res_owner", g.teardown_res_owner, TEARDOWN_SLOTS * 8),
        ("teardown_view_owner", g.teardown_view_owner, TEARDOWN_SLOTS * 8),
    ];
    for &(name, rva, len) in bounds {
        check_bounds(name, rva, len, image_size)?;
    }

    check_i32(base, "gi_tier", g.gi_tier, STOCK_GI_TIER)?;
    check_f32(base, "refl_alpha2[0]", g.refl_alpha2, STOCK_ALPHA2[0])?;
    check_f32(base, "refl_alpha2[1]", g.refl_alpha2 + 4, STOCK_ALPHA2[1])?;
    check_u32(base, "refl_caps[0]", g.refl_caps, STOCK_REFL_CAPS[0])?;
    check_u32(base, "refl_caps[1]", g.refl_caps + 4, STOCK_REFL_CAPS[1])?;
    check_u8(base, "refl_denoise", g.refl_denoise, STOCK_REFL_DENOISE)?;
    check_f32(base, "refl_min_blend", g.refl_min_blend, STOCK_REFL_MIN_BLEND)?;
    check_f32(base, "refl_ramp", g.refl_ramp, STOCK_REFL_RAMP)?;
    check_u8(base, "refl_upscale", g.refl_upscale, STOCK_REFL_UPSCALE)?;
    for (i, &expected) in STOCK_TRACE_DIST.iter().enumerate() {
        check_f32(base, "refl_trace_dist", g.refl_trace_dist + i * 4, expected)?;
    }
    check_u32(
        base,
        "refl_spatial_passes",
        g.refl_spatial_passes,
        STOCK_SPATIAL_PASSES,
    )?;
    check_f32(base, "gi_probe_weight", g.gi_probe_weight, STOCK_GI_PROBE_WEIGHT)?;
    check_f32(base, "gi_probe_hyst", g.gi_probe_hyst, STOCK_GI_PROBE_HYST)?;
    check_f32(base, "gi_rad_hyst_a", g.gi_rad_hyst_a, STOCK_GI_RAD_HYST_A)?;
    check_f32(base, "gi_rad_hyst_b", g.gi_rad_hyst_b, STOCK_GI_RAD_HYST_B)?;
    check_i32(base, "gi_rad_flag", g.gi_rad_flag, STOCK_GI_RAD_FLAG)?;
    check_i32(base, "gi_rad_batch", g.gi_rad_batch, STOCK_GI_RAD_BATCH)?;
    check_f32(base, "gi_rad_hyst_c", g.gi_rad_hyst_c, STOCK_GI_RAD_HYST_C)?;
    check_f32(base, "canary_1_0", g.canary_1_0, STOCK_CANARY_1_0)?;
    check_f32(base, "canary_0_25", g.canary_0_25, STOCK_CANARY_0_25)?;
    check_f32(base, "canary_0_75", g.canary_0_75, STOCK_CANARY_0_75)?;
    check_i32(base, "tier_high+0x40", g.tier_high + TIER_OFF_BUDGET_A, STOCK_HIGH_0X40)?;
    check_i32(base, "tier_high+0xF0", g.tier_high + TIER_OFF_BUDGET_B, STOCK_HIGH_0XF0)?;
    check_i32(base, "tier_ultra+0x00", g.tier_ultra + TIER_OFF_PROBE_A, STOCK_ULTRA_0X00)?;
    check_i32(base, "tier_ultra+0x04", g.tier_ultra + TIER_OFF_PROBE_B, STOCK_ULTRA_0X04)?;
    check_f32(base, "tier_ultra+0x08", g.tier_ultra + TIER_OFF_PROBE_SCALE_A, STOCK_ULTRA_0X08)?;
    check_f32(base, "tier_ultra+0x0C", g.tier_ultra + TIER_OFF_PROBE_SCALE_B, STOCK_ULTRA_0X0C)?;
    check_u32(base, "tier_ultra+0x2C", g.tier_ultra + TIER_OFF_REFL_CAP_0, STOCK_ULTRA_CAPS[0])?;
    check_u32(base, "tier_ultra+0x30", g.tier_ultra + TIER_OFF_REFL_CAP_1, STOCK_ULTRA_CAPS[1])?;
    check_u32(
        base,
        "tier_ultra+0x38",
        g.tier_ultra + TIER_OFF_REFL_SPATIAL,
        STOCK_ULTRA_SPATIAL,
    )?;

    Ok(())
}

/// Dirty-checked volatile writes — only store when the in-memory bit pattern
/// differs so read-mostly cachelines are not dirtied every frame.
///
/// # Safety
/// `addr` must be a valid, aligned, writable address for `T`.
#[inline]
unsafe fn write_u8_if_changed(addr: usize, value: u8) -> bool {
    let p = addr as *mut u8;
    // SAFETY: caller's promise.
    if unsafe { p.read_volatile() } != value {
        unsafe { p.write_volatile(value) };
        true
    } else {
        false
    }
}

/// # Safety
/// `addr` must be a valid, aligned, writable address for `u32`.
#[inline]
unsafe fn write_u32_if_changed(addr: usize, value: u32) -> bool {
    let p = addr as *mut u32;
    // SAFETY: caller's promise.
    if unsafe { p.read_volatile() } != value {
        unsafe { p.write_volatile(value) };
        true
    } else {
        false
    }
}

/// # Safety
/// `addr` must be a valid, aligned, writable address for `i32`.
#[inline]
unsafe fn write_i32_if_changed(addr: usize, value: i32) -> bool {
    let p = addr as *mut i32;
    // SAFETY: caller's promise.
    if unsafe { p.read_volatile() } != value {
        unsafe { p.write_volatile(value) };
        true
    } else {
        false
    }
}

/// # Safety
/// `addr` must be a valid, aligned, writable address for `f32`.
#[inline]
unsafe fn write_f32_if_changed(addr: usize, value: f32) -> bool {
    let p = addr as *mut f32;
    // SAFETY: caller's promise.
    if unsafe { p.read_volatile() }.to_bits() != value.to_bits() {
        unsafe { p.write_volatile(value) };
        true
    } else {
        false
    }
}

/// Returns `true` when `[e0, e1, ..]` would produce `NaN` or `Inf` in
/// `1.0 / (e1 - e0)` (the unguarded `vrcpps` path at `0x0358EB9D..0x0358EC5E`).
#[inline]
pub fn is_degenerate_edge_vec(v: [f32; 4]) -> bool {
    !v.iter().all(|x| x.is_finite()) || (v[1] - v[0]).abs() < DEGENERATE_EPS
}

/// Replaces `[f32; 4]` at `addr` with `fallback` ONLY if it is degenerate
/// (`e0 == e1` or non-finite). Returns `true` if a write occurred.
///
/// # Safety
/// `addr` must be readable and writable as 4 consecutive `f32` values.
unsafe fn sanitize_vec4(addr: usize, fallback: [f32; 4]) -> bool {
    let p = addr as *mut f32;
    // SAFETY: caller's promise.
    let cur = unsafe {
        [
            p.add(0).read_volatile(),
            p.add(1).read_volatile(),
            p.add(2).read_volatile(),
            p.add(3).read_volatile(),
        ]
    };
    if !is_degenerate_edge_vec(cur) {
        return false;
    }
    // SAFETY: caller's promise.
    unsafe {
        for (i, &lane) in fallback.iter().enumerate() {
            p.add(i).write_volatile(lane);
        }
    }
    true
}

/// Clears aliased slots in `teardown_{res,view}_alias` that match their owning
/// entry in `teardown_{res,view}_owner` immediately before `0x0358D170` frees
/// both arrays. Returns the number of aliased slots cleared.
///
/// # Safety
/// `base` + teardown RVAs must point to writable mapped image memory.
pub unsafe fn guard_tile_teardown(base: usize, g: &RtTuningGlobals) -> u64 {
    let mut cleared = 0u64;
    let pairs = [
        (g.teardown_res_alias, g.teardown_res_owner),
        (g.teardown_view_alias, g.teardown_view_owner),
    ];
    for (alias_rva, owner_rva) in pairs {
        let alias = (base + alias_rva) as *mut u64;
        let owner = (base + owner_rva) as *const u64;
        for i in 0..TEARDOWN_SLOTS {
            // SAFETY: caller verified bounds within mapped image.
            let a = unsafe { alias.add(i).read_volatile() };
            let o = unsafe { owner.add(i).read_volatile() };
            if a != 0 && a == o {
                // SAFETY: caller verified bounds within mapped image.
                unsafe { alias.add(i).write_volatile(0) };
                cleared += 1;
            }
        }
    }
    cleared
}

/// Sanitizes Tier 3 (Ultra) smoothstep edge vectors (`+0x60..+0xA0`) so
/// `0x01EEA9E0` copies finite non-degenerate vectors into live slots.
/// Returns the number of vectors sanitized.
///
/// # Safety
/// `base + g.tier_ultra..+0x100` must be writable mapped image memory.
pub unsafe fn sanitize_tier_ultra_vectors(base: usize, g: &RtTuningGlobals) -> u64 {
    let row = base + g.tier_ultra;
    let specs = [
        (TIER_OFF_VEC_60, FINITE_VEC_60),
        (TIER_OFF_VEC_70, FINITE_VEC_70),
        (TIER_OFF_VEC_80, FINITE_VEC_80),
        (TIER_OFF_VEC_90, FINITE_VEC_80),
        (TIER_OFF_VEC_A0, FINITE_VEC_80),
    ];
    let mut fixed = 0u64;
    for (off, fallback) in specs {
        // SAFETY: caller verified bounds.
        if unsafe { sanitize_vec4(row + off, fallback) } {
            fixed += 1;
        }
    }
    fixed
}

/// Sanitizes the 6 live smoothstep edge vectors (`0x06B4DF70/80/90` and
/// `0x0876E160/70/80`) whenever any slot is degenerate, without touching
/// valid Tier 0/1/2 values. Returns the number of vectors sanitized.
///
/// # Safety
/// `base` + `refl_nan_live` RVAs must be writable mapped image memory.
pub unsafe fn sanitize_live_nan_vectors(base: usize, g: &RtTuningGlobals) -> u64 {
    let fallbacks = [
        FINITE_VEC_60, // 0x06B4DF70
        FINITE_VEC_60, // 0x06B4DF80
        FINITE_VEC_70, // 0x06B4DF90
        FINITE_VEC_80, // 0x0876E160
        FINITE_VEC_80, // 0x0876E170
        FINITE_VEC_80, // 0x0876E180
    ];
    let mut fixed = 0u64;
    for (&rva, fallback) in g.refl_nan_live.iter().zip(fallbacks) {
        // SAFETY: caller verified bounds.
        if unsafe { sanitize_vec4(base + rva, fallback) } {
            fixed += 1;
        }
    }
    fixed
}

/// Keeps the reflection upscale switch (`0x06B4DF58`, `u8`) at `0` while GI
/// tier `0x06B4DEF4 == 3` and `1` otherwise. Returns `true` if updated.
///
/// # Safety
/// `base` + `gi_tier` / `refl_upscale` must be valid mapped image memory.
pub unsafe fn enforce_upscale_switch(base: usize, g: &RtTuningGlobals) -> bool {
    // SAFETY: caller verified bounds.
    let tier = unsafe { ((base + g.gi_tier) as *const i32).read_volatile() };
    let desired = u8::from(tier != 3);
    // SAFETY: caller verified bounds.
    unsafe { write_u8_if_changed(base + g.refl_upscale, desired) }
}

/// Applies experimental High/Ultra tier row overrides (`VICTORY_RT_EXPERIMENTAL=1`).
/// Returns the number of dirty-checked fields written.
///
/// # Safety
/// `base` + `tier_high` / `tier_ultra` must be writable mapped image memory.
pub unsafe fn apply_experimental_tier_rows(
    base: usize,
    g: &RtTuningGlobals,
    preset: RtTuningPreset,
) -> u64 {
    let mut writes = 0u64;
    let high = base + g.tier_high;
    let ultra = base + g.tier_ultra;
    // SAFETY: caller verified bounds.
    unsafe {
        writes += u64::from(write_i32_if_changed(high + TIER_OFF_BUDGET_A, 32));
        writes += u64::from(write_i32_if_changed(high + TIER_OFF_BUDGET_B, 32));
        writes += u64::from(write_i32_if_changed(ultra + TIER_OFF_PROBE_A, 32));
        writes += u64::from(write_i32_if_changed(ultra + TIER_OFF_PROBE_B, 4));
        writes += u64::from(write_f32_if_changed(ultra + TIER_OFF_PROBE_SCALE_B, 2.0));
        if let Some(vals) = PresetValues::for_preset(preset) {
            writes += u64::from(write_u32_if_changed(
                ultra + TIER_OFF_REFL_CAP_0,
                vals.refl_caps[0],
            ));
            writes += u64::from(write_u32_if_changed(
                ultra + TIER_OFF_REFL_CAP_1,
                vals.refl_caps[1],
            ));
            writes += u64::from(write_u32_if_changed(
                ultra + TIER_OFF_REFL_SPATIAL,
                vals.refl_spatial_passes,
            ));
        }
    }
    writes
}

/// Enforces live reflection tuning globals for a non-stock preset.
/// Returns the number of dirty-checked fields written.
///
/// # Safety
/// `base` + reflection global RVAs must be writable mapped image memory.
pub unsafe fn apply_reflection_tuning(base: usize, g: &RtTuningGlobals, vals: &PresetValues) -> u64 {
    let mut writes = 0u64;
    // SAFETY: caller verified bounds.
    unsafe {
        writes += u64::from(write_u8_if_changed(base + g.refl_denoise, vals.refl_denoise));
        writes += u64::from(write_u32_if_changed(
            base + g.refl_spatial_passes,
            vals.refl_spatial_passes,
        ));
        writes += u64::from(write_u32_if_changed(base + g.refl_caps, vals.refl_caps[0]));
        writes += u64::from(write_u32_if_changed(base + g.refl_caps + 4, vals.refl_caps[1]));
        writes += u64::from(write_f32_if_changed(base + g.refl_ramp, vals.refl_ramp));
        writes += u64::from(write_f32_if_changed(base + g.refl_min_blend, vals.refl_min_blend));
        writes += u64::from(write_f32_if_changed(base + g.refl_alpha2, vals.refl_alpha2[0]));
        writes += u64::from(write_f32_if_changed(
            base + g.refl_alpha2 + 4,
            vals.refl_alpha2[1],
        ));
        for (i, &dist) in vals.refl_trace_dist.iter().enumerate() {
            writes += u64::from(write_f32_if_changed(base + g.refl_trace_dist + i * 4, dist));
        }
    }
    writes
}

/// Enforces live GI screen-probe globals (`0x06B4DC94`, `0x06B4DC98`).
/// Returns the number of dirty-checked fields written.
///
/// # Safety
/// `base` + GI screen-probe global RVAs must be writable mapped image memory.
pub unsafe fn apply_gi_screen_probe_tuning(
    base: usize,
    g: &RtTuningGlobals,
    vals: &PresetValues,
) -> u64 {
    let mut writes = 0u64;
    // SAFETY: caller verified bounds.
    unsafe {
        writes += u64::from(write_f32_if_changed(
            base + g.gi_probe_weight,
            vals.gi_probe_weight,
        ));
        writes += u64::from(write_f32_if_changed(base + g.gi_probe_hyst, vals.gi_probe_hyst));
    }
    writes
}

/// Enforces live GI radiance-cache globals (`0x06B4DD94/9C/DE20/24/28`).
/// Returns the number of dirty-checked fields written.
///
/// # Safety
/// `base` + GI radiance-cache global RVAs must be writable mapped image memory.
pub unsafe fn apply_gi_radiance_cache_tuning(
    base: usize,
    g: &RtTuningGlobals,
    vals: &PresetValues,
) -> u64 {
    let mut writes = 0u64;
    // SAFETY: caller verified bounds.
    unsafe {
        writes += u64::from(write_f32_if_changed(base + g.gi_rad_hyst_a, vals.gi_rad_hyst_a));
        writes += u64::from(write_f32_if_changed(base + g.gi_rad_hyst_b, vals.gi_rad_hyst_b));
        writes += u64::from(write_i32_if_changed(base + g.gi_rad_flag, STOCK_GI_RAD_FLAG));
        writes += u64::from(write_i32_if_changed(base + g.gi_rad_batch, vals.gi_rad_batch));
        writes += u64::from(write_f32_if_changed(base + g.gi_rad_hyst_c, vals.gi_rad_hyst_c));
    }
    writes
}

/// Runtime telemetry counters (logged once at first hook activation and on demand).
static ACTIVE: AtomicBool = AtomicBool::new(false);
static FIRST_TICK_LOGGED: AtomicBool = AtomicBool::new(false);
static TEARDOWN_CALLS: AtomicU64 = AtomicU64::new(0);
static TEARDOWN_ALIASES_CLEARED: AtomicU64 = AtomicU64::new(0);
static TIER_RESET_CALLS: AtomicU64 = AtomicU64::new(0);
static NAN_VECTORS_SANITIZED: AtomicU64 = AtomicU64::new(0);
static UPSCALE_WRITES: AtomicU64 = AtomicU64::new(0);
static TUNING_WRITES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Telemetry {
    pub teardown_calls: u64,
    pub teardown_aliases_cleared: u64,
    pub tier_reset_calls: u64,
    pub nan_vectors_sanitized: u64,
    pub upscale_writes: u64,
    pub tuning_writes: u64,
}

pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

pub fn telemetry() -> Telemetry {
    Telemetry {
        teardown_calls: TEARDOWN_CALLS.load(Ordering::Relaxed),
        teardown_aliases_cleared: TEARDOWN_ALIASES_CLEARED.load(Ordering::Relaxed),
        tier_reset_calls: TIER_RESET_CALLS.load(Ordering::Relaxed),
        nan_vectors_sanitized: NAN_VECTORS_SANITIZED.load(Ordering::Relaxed),
        upscale_writes: UPSCALE_WRITES.load(Ordering::Relaxed),
        tuning_writes: TUNING_WRITES.load(Ordering::Relaxed),
    }
}

#[cfg(windows)]
mod live {
    use std::cell::RefCell;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use victory_game::hooks::{Function, RtTuning, RtTuningGlobals};
    use victory_loader::callhook::{self, Regs};

    use super::*;

    struct LiveState {
        base: usize,
        globals: RtTuningGlobals,
        cfg: RtTuningConfig,
        preset_vals: Option<PresetValues>,
    }

    static STATE: OnceLock<LiveState> = OnceLock::new();
    static TIER_RESET_AFTER: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        static TIER_RESET_RETS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
    }

    fn verify_prologue(base: usize, image_size: usize, name: &'static str, f: &Function) -> Result<(), String> {
        if f.entry.len() < 5 {
            return Err(format!("{name} at title+{:#x}: prologue < 5 bytes", f.rva));
        }
        if f.rva.checked_add(f.entry.len()).is_none_or(|end| end > image_size) {
            return Err(format!("{name} at title+{:#x}: outside image ({image_size:#x})", f.rva));
        }
        // SAFETY: bounds checked above against mapped image.
        let found = unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) };
        if found != f.entry {
            return Err(format!(
                "{name} at title+{:#x}: bytes {:02x?}, expected {:02x?}",
                f.rva, found, f.entry
            ));
        }
        Ok(())
    }

    fn log_first_tick(st: &LiveState) {
        if !FIRST_TICK_LOGGED.swap(true, Ordering::AcqRel) {
            let t = telemetry();
            tracing::info!(
                preset = st.cfg.preset.as_str(),
                experimental = st.cfg.experimental,
                fixes = st.cfg.fixes,
                nan_sanitized = t.nan_vectors_sanitized,
                tuning_writes = t.tuning_writes,
                upscale_writes = t.upscale_writes,
                "rt_tuning: first frame hook active"
            );
        }
    }

    fn enforce_reflection_live(st: &LiveState) {
        if st.cfg.fixes {
            // SAFETY: verified mapped image bounds during `install`.
            let fixed = unsafe { sanitize_live_nan_vectors(st.base, &st.globals) };
            if fixed > 0 {
                NAN_VECTORS_SANITIZED.fetch_add(fixed, Ordering::Relaxed);
            }
            // SAFETY: verified mapped image bounds during `install`.
            if unsafe { enforce_upscale_switch(st.base, &st.globals) } {
                UPSCALE_WRITES.fetch_add(1, Ordering::Relaxed);
            }
        }
        if let Some(ref vals) = st.preset_vals {
            // SAFETY: verified mapped image bounds during `install`.
            let w = unsafe { apply_reflection_tuning(st.base, &st.globals, vals) };
            if w > 0 {
                TUNING_WRITES.fetch_add(w, Ordering::Relaxed);
            }
        }
        log_first_tick(st);
    }

    unsafe extern "C" fn on_tile_teardown(_regs: *mut Regs) {
        let Some(st) = STATE.get() else {
            return;
        };
        if !st.cfg.fixes {
            return;
        }
        TEARDOWN_CALLS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: verified mapped image bounds during `install`.
        let cleared = unsafe { guard_tile_teardown(st.base, &st.globals) };
        if cleared > 0 {
            let total = TEARDOWN_ALIASES_CLEARED.fetch_add(cleared, Ordering::Relaxed) + cleared;
            tracing::info!(
                cleared,
                total_cleared = total,
                "rt_tuning: cleared aliased reflection tile teardown slots before free"
            );
        }
    }

    unsafe extern "C" fn on_tier_reset_enter(regs: *mut Regs) {
        let Some(st) = STATE.get() else {
            return;
        };
        TIER_RESET_CALLS.fetch_add(1, Ordering::Relaxed);
        if st.cfg.fixes {
            // SAFETY: verified mapped image bounds during `install`.
            let fixed = unsafe { sanitize_tier_ultra_vectors(st.base, &st.globals) };
            if fixed > 0 {
                NAN_VECTORS_SANITIZED.fetch_add(fixed, Ordering::Relaxed);
            }
        }
        if st.cfg.experimental {
            // SAFETY: verified mapped image bounds during `install`.
            let w = unsafe { apply_experimental_tier_rows(st.base, &st.globals, st.cfg.preset) };
            if w > 0 {
                TUNING_WRITES.fetch_add(w, Ordering::Relaxed);
            }
        }
        let after = TIER_RESET_AFTER.load(Ordering::Acquire);
        if after != 0 {
            // SAFETY: `regs` is the thunk's saved register frame.
            let r = unsafe { &mut *regs };
            TIER_RESET_RETS.with(|stack| stack.borrow_mut().push(r.ret));
            r.ret = after as u64;
        }
    }

    unsafe extern "C" fn on_tier_reset_return(_rax: u64, slot: *mut u64) {
        let ret = TIER_RESET_RETS
            .with(|stack| stack.borrow_mut().pop())
            .unwrap_or_else(|| crate::hook_return_lost("rt_tuning::tier_reset"));
        if let Some(st) = STATE.get() {
            enforce_reflection_live(st);
        }
        // SAFETY: `slot` is the after_stub's return-address slot.
        unsafe { *slot = ret };
    }

    unsafe extern "C" fn on_refl_frame(_regs: *mut Regs) {
        if let Some(st) = STATE.get() {
            enforce_reflection_live(st);
        }
    }

    unsafe extern "C" fn on_gi_screen_probes(_regs: *mut Regs) {
        let Some(st) = STATE.get() else {
            return;
        };
        if let Some(ref vals) = st.preset_vals {
            // SAFETY: verified mapped image bounds during `install`.
            let w = unsafe { apply_gi_screen_probe_tuning(st.base, &st.globals, vals) };
            if w > 0 {
                TUNING_WRITES.fetch_add(w, Ordering::Relaxed);
            }
        }
    }

    unsafe extern "C" fn on_gi_radiance_cache(_regs: *mut Regs) {
        let Some(st) = STATE.get() else {
            return;
        };
        if let Some(ref vals) = st.preset_vals {
            // SAFETY: verified mapped image bounds during `install`.
            let w = unsafe { apply_gi_radiance_cache_tuning(st.base, &st.globals, vals) };
            if w > 0 {
                TUNING_WRITES.fetch_add(w, Ordering::Relaxed);
            }
        }
    }

    /// Installs verified RT bug fixes and optional tuning hooks on `base`
    /// before any title thread runs. Fails closed if any stock global or
    /// entry prologue mismatches.
    ///
    /// # Safety
    /// `base..base + image_size` must be the mapped title image and no title
    /// threads may have started yet.
    pub unsafe fn install(
        rt: &RtTuning,
        base: usize,
        image_size: usize,
        rt_enabled: bool,
        is_series_s: bool,
    ) {
        let mut cfg = RtTuningConfig::from_env();
        if !rt_enabled {
            if cfg.preset != RtTuningPreset::Stock || cfg.experimental {
                tracing::info!(
                    preset = cfg.preset.as_str(),
                    experimental = cfg.experimental,
                    "rt_tuning: ray tracing is off (VICTORY_BVH_BUILDER=0); RT tuning and fixes skipped"
                );
            }
            return;
        }
        if is_series_s && cfg.experimental {
            victory_core::menu::needs_attention(
                "VICTORY_RT_EXPERIMENTAL",
                "experimental Ultra GI/RT tier edits require Series X (CONSOLE=series-x)",
            );
            tracing::warn!(
                "rt_tuning: VICTORY_RT_EXPERIMENTAL=1 ignored on Series S profile"
            );
            cfg.experimental = false;
        }
        if !cfg.any_active() {
            tracing::info!("rt_tuning: VICTORY_RT_FIXES=0 and preset=stock; no RT hooks installed");
            return;
        }

        // Fail-closed step 1: verify every stock global value before touching anything.
        // SAFETY: caller's promise.
        if let Err(mismatch) = unsafe { verify_stock_globals(base, image_size, &rt.globals) } {
            tracing::error!(
                %mismatch,
                "rt_tuning: stock global canary mismatch; disabling all RT fixes and tuning"
            );
            victory_core::menu::needs_attention(
                "VICTORY_RT_TUNING",
                &format!("RT tuning disabled: stock global mismatch ({mismatch})"),
            );
            return;
        }

        // Fail-closed step 2: verify every prologue we plan to hook before patching any.
        let need_gi_hooks = cfg.preset != RtTuningPreset::Stock;
        let mut checks: Vec<(&'static str, &Function)> = vec![
            ("tier_reset", &rt.tier_reset),
            ("refl_frame", &rt.refl_frame),
            ("refl_dispatch_a", &rt.refl_dispatch_a),
            ("refl_dispatch_b", &rt.refl_dispatch_b),
        ];
        if cfg.fixes {
            checks.push(("tile_teardown", &rt.tile_teardown));
        }
        if need_gi_hooks {
            checks.push(("gi_screen_probes", &rt.gi_screen_probes));
            checks.push(("gi_radiance_a", &rt.gi_radiance_a));
            checks.push(("gi_radiance_b", &rt.gi_radiance_b));
        }
        for (name, func) in &checks {
            if let Err(err) = verify_prologue(base, image_size, name, func) {
                tracing::error!(
                    error = %err,
                    "rt_tuning: prologue mismatch; disabling all RT fixes and tuning"
                );
                victory_core::menu::needs_attention(
                    "VICTORY_RT_TUNING",
                    &format!("RT tuning disabled: hook site mismatch ({err})"),
                );
                return;
            }
        }

        let after = match callhook::after_stub(on_tier_reset_return) {
            Ok(stub) => stub,
            Err(e) => {
                tracing::error!(
                    error = %e,
                    "rt_tuning: failed to allocate tier_reset after_stub; disabling RT hooks"
                );
                victory_core::menu::needs_attention(
                    "VICTORY_RT_TUNING",
                    "RT tuning disabled: failed to allocate hook return stub",
                );
                return;
            }
        };
        TIER_RESET_AFTER.store(after, Ordering::Release);

        let preset_vals = PresetValues::for_preset(cfg.preset);
        let _ = STATE.set(LiveState {
            base,
            globals: rt.globals,
            cfg,
            preset_vals,
        });

        let mut hooks_to_place: Vec<(&'static str, &Function, callhook::Before)> = vec![
            ("tier_reset", &rt.tier_reset, on_tier_reset_enter),
            ("refl_frame", &rt.refl_frame, on_refl_frame),
            ("refl_dispatch_a", &rt.refl_dispatch_a, on_refl_frame),
            ("refl_dispatch_b", &rt.refl_dispatch_b, on_refl_frame),
        ];
        if cfg.fixes {
            hooks_to_place.push(("tile_teardown", &rt.tile_teardown, on_tile_teardown));
        }
        if need_gi_hooks {
            hooks_to_place.push(("gi_screen_probes", &rt.gi_screen_probes, on_gi_screen_probes));
            hooks_to_place.push(("gi_radiance_a", &rt.gi_radiance_a, on_gi_radiance_cache));
            hooks_to_place.push(("gi_radiance_b", &rt.gi_radiance_b, on_gi_radiance_cache));
        }

        let mut placed = 0usize;
        for (name, func, callback) in hooks_to_place {
            // SAFETY: every prologue verified above; title not running yet.
            match unsafe { callhook::hook_entry(base + func.rva, func.entry, callback) } {
                Ok(()) => placed += 1,
                Err(e) => {
                    tracing::error!(
                        hook = name,
                        rva = format_args!("{:#x}", func.rva),
                        error = %e,
                        "rt_tuning: hook_entry failed after prologue verification"
                    );
                }
            }
        }

        // Apply boot-time tier-row sanitizers and initial tuning writes before main().
        if let Some(st) = STATE.get() {
            if st.cfg.fixes {
                // SAFETY: bounds verified above.
                let fixed_row = unsafe { sanitize_tier_ultra_vectors(st.base, &st.globals) };
                let fixed_live = unsafe { sanitize_live_nan_vectors(st.base, &st.globals) };
                NAN_VECTORS_SANITIZED.fetch_add(fixed_row + fixed_live, Ordering::Relaxed);
                // SAFETY: bounds verified above.
                if unsafe { enforce_upscale_switch(st.base, &st.globals) } {
                    UPSCALE_WRITES.fetch_add(1, Ordering::Relaxed);
                }
            }
            if st.cfg.experimental {
                // SAFETY: bounds verified above.
                let w = unsafe {
                    apply_experimental_tier_rows(st.base, &st.globals, st.cfg.preset)
                };
                TUNING_WRITES.fetch_add(w, Ordering::Relaxed);
            }
            if let Some(ref vals) = st.preset_vals {
                // SAFETY: bounds verified above.
                let w1 = unsafe { apply_reflection_tuning(st.base, &st.globals, vals) };
                let w2 = unsafe { apply_gi_screen_probe_tuning(st.base, &st.globals, vals) };
                let w3 = unsafe { apply_gi_radiance_cache_tuning(st.base, &st.globals, vals) };
                TUNING_WRITES.fetch_add(w1 + w2 + w3, Ordering::Relaxed);
            }
        }

        ACTIVE.store(true, Ordering::Release);
        tracing::info!(
            preset = cfg.preset.as_str(),
            experimental = cfg.experimental,
            fixes = cfg.fixes,
            hooks = placed,
            nan_sanitized = NAN_VECTORS_SANITIZED.load(Ordering::Relaxed),
            "rt_tuning: active (stock canaries verified)"
        );
    }
}

#[cfg(windows)]
pub use live::install;

#[cfg(test)]
mod tests {
    use super::*;

    /// Compact synthetic image buffer laying out every `RtTuningGlobals` field
    /// with valid stock values so all logic tests run portably without the PE.
    struct MockImage {
        buf: Vec<u8>,
        globals: RtTuningGlobals,
    }

    impl MockImage {
        fn stock() -> Self {
            // Allocate 0x1000 bytes (aligned for u64/f32/vec4).
            let mut buf = vec![0u8; 0x1000];
            let g = RtTuningGlobals {
                gi_tier: 0x000,
                refl_alpha2: 0x010,
                refl_caps: 0x020,
                refl_denoise: 0x030,
                refl_min_blend: 0x034,
                refl_ramp: 0x038,
                refl_upscale: 0x03C,
                refl_nan_live: [0x040, 0x050, 0x060, 0x070, 0x080, 0x090],
                refl_trace_dist: 0x0A0,
                refl_spatial_passes: 0x0B0,
                gi_probe_weight: 0x0B4,
                gi_probe_hyst: 0x0B8,
                gi_rad_hyst_a: 0x0BC,
                gi_rad_hyst_b: 0x0C0,
                gi_rad_flag: 0x0C4,
                gi_rad_batch: 0x0C8,
                gi_rad_hyst_c: 0x0CC,
                canary_1_0: 0x0D0,
                canary_0_25: 0x0D4,
                canary_0_75: 0x0D8,
                tier_high: 0x100,
                tier_ultra: 0x200,
                teardown_res_alias: 0x300,
                teardown_view_alias: 0x320,
                teardown_res_owner: 0x340,
                teardown_view_owner: 0x360,
            };
            let put_i32 = |b: &mut [u8], off: usize, v: i32| {
                b[off..off + 4].copy_from_slice(&v.to_le_bytes());
            };
            let put_u32 = |b: &mut [u8], off: usize, v: u32| {
                b[off..off + 4].copy_from_slice(&v.to_le_bytes());
            };
            let put_f32 = |b: &mut [u8], off: usize, v: f32| {
                b[off..off + 4].copy_from_slice(&v.to_le_bytes());
            };
            let put_vec4 = |b: &mut [u8], off: usize, v: [f32; 4]| {
                for (i, &x) in v.iter().enumerate() {
                    put_f32(b, off + i * 4, x);
                }
            };

            put_i32(&mut buf, g.gi_tier, STOCK_GI_TIER);
            put_f32(&mut buf, g.refl_alpha2, STOCK_ALPHA2[0]);
            put_f32(&mut buf, g.refl_alpha2 + 4, STOCK_ALPHA2[1]);
            put_u32(&mut buf, g.refl_caps, STOCK_REFL_CAPS[0]);
            put_u32(&mut buf, g.refl_caps + 4, STOCK_REFL_CAPS[1]);
            buf[g.refl_denoise] = STOCK_REFL_DENOISE;
            put_f32(&mut buf, g.refl_min_blend, STOCK_REFL_MIN_BLEND);
            put_f32(&mut buf, g.refl_ramp, STOCK_REFL_RAMP);
            buf[g.refl_upscale] = STOCK_REFL_UPSCALE;
            for &rva in &g.refl_nan_live {
                put_vec4(&mut buf, rva, [1.0, 1.0, 1.0, 1.0]);
            }
            put_vec4(&mut buf, g.refl_trace_dist, STOCK_TRACE_DIST);
            put_u32(&mut buf, g.refl_spatial_passes, STOCK_SPATIAL_PASSES);
            put_f32(&mut buf, g.gi_probe_weight, STOCK_GI_PROBE_WEIGHT);
            put_f32(&mut buf, g.gi_probe_hyst, STOCK_GI_PROBE_HYST);
            put_f32(&mut buf, g.gi_rad_hyst_a, STOCK_GI_RAD_HYST_A);
            put_f32(&mut buf, g.gi_rad_hyst_b, STOCK_GI_RAD_HYST_B);
            put_i32(&mut buf, g.gi_rad_flag, STOCK_GI_RAD_FLAG);
            put_i32(&mut buf, g.gi_rad_batch, STOCK_GI_RAD_BATCH);
            put_f32(&mut buf, g.gi_rad_hyst_c, STOCK_GI_RAD_HYST_C);
            put_f32(&mut buf, g.canary_1_0, STOCK_CANARY_1_0);
            put_f32(&mut buf, g.canary_0_25, STOCK_CANARY_0_25);
            put_f32(&mut buf, g.canary_0_75, STOCK_CANARY_0_75);
            put_i32(&mut buf, g.tier_high + TIER_OFF_BUDGET_A, STOCK_HIGH_0X40);
            put_i32(&mut buf, g.tier_high + TIER_OFF_BUDGET_B, STOCK_HIGH_0XF0);
            put_i32(&mut buf, g.tier_ultra + TIER_OFF_PROBE_A, STOCK_ULTRA_0X00);
            put_i32(&mut buf, g.tier_ultra + TIER_OFF_PROBE_B, STOCK_ULTRA_0X04);
            put_f32(&mut buf, g.tier_ultra + TIER_OFF_PROBE_SCALE_A, STOCK_ULTRA_0X08);
            put_f32(&mut buf, g.tier_ultra + TIER_OFF_PROBE_SCALE_B, STOCK_ULTRA_0X0C);
            put_u32(&mut buf, g.tier_ultra + TIER_OFF_REFL_CAP_0, STOCK_ULTRA_CAPS[0]);
            put_u32(&mut buf, g.tier_ultra + TIER_OFF_REFL_CAP_1, STOCK_ULTRA_CAPS[1]);
            put_u32(&mut buf, g.tier_ultra + TIER_OFF_REFL_SPATIAL, STOCK_ULTRA_SPATIAL);
            for off in [
                TIER_OFF_VEC_60,
                TIER_OFF_VEC_70,
                TIER_OFF_VEC_80,
                TIER_OFF_VEC_90,
                TIER_OFF_VEC_A0,
            ] {
                put_vec4(&mut buf, g.tier_ultra + off, [1.0, 1.0, 1.0, 1.0]);
            }

            Self { buf, globals: g }
        }

        fn base(&mut self) -> usize {
            self.buf.as_mut_ptr() as usize
        }

        fn read_f32(&self, rva: usize) -> f32 {
            f32::from_le_bytes(self.buf[rva..rva + 4].try_into().unwrap())
        }

        fn read_vec4(&self, rva: usize) -> [f32; 4] {
            [
                self.read_f32(rva),
                self.read_f32(rva + 4),
                self.read_f32(rva + 8),
                self.read_f32(rva + 12),
            ]
        }

        fn read_i32(&self, rva: usize) -> i32 {
            i32::from_le_bytes(self.buf[rva..rva + 4].try_into().unwrap())
        }

        fn read_u32(&self, rva: usize) -> u32 {
            u32::from_le_bytes(self.buf[rva..rva + 4].try_into().unwrap())
        }

        fn read_u64(&self, rva: usize) -> u64 {
            u64::from_le_bytes(self.buf[rva..rva + 8].try_into().unwrap())
        }

        fn write_u64(&mut self, rva: usize, v: u64) {
            self.buf[rva..rva + 8].copy_from_slice(&v.to_le_bytes());
        }

        fn write_vec4(&mut self, rva: usize, v: [f32; 4]) {
            for (i, &x) in v.iter().enumerate() {
                self.buf[rva + i * 4..rva + i * 4 + 4].copy_from_slice(&x.to_le_bytes());
            }
        }
    }

    #[test]
    fn env_parsing_and_defaults() {
        assert_eq!(
            RtTuningConfig::from_raw(None, None, None),
            RtTuningConfig {
                preset: RtTuningPreset::Stock,
                experimental: false,
                fixes: true,
            }
        );
        assert_eq!(
            RtTuningConfig::from_raw(Some("crisp-perf"), Some("1"), Some("0")),
            RtTuningConfig {
                preset: RtTuningPreset::CrispPerf,
                experimental: true,
                fixes: false,
            }
        );
        assert_eq!(
            RtTuningConfig::from_raw(Some("RAW"), Some("false"), Some("on")),
            RtTuningConfig {
                preset: RtTuningPreset::Raw,
                experimental: false,
                fixes: true,
            }
        );
        // Unknown values fall back safely.
        assert_eq!(
            RtTuningConfig::from_raw(Some("nonsense"), Some("maybe"), Some("huh")),
            RtTuningConfig::default()
        );
    }

    #[test]
    fn preset_values_and_clamps_match_spec() {
        assert!(PresetValues::for_preset(RtTuningPreset::Stock).is_none());

        let crisp = PresetValues::for_preset(RtTuningPreset::Crisp).unwrap();
        assert_eq!(crisp.refl_denoise, 1);
        assert_eq!(crisp.refl_spatial_passes, 2);
        assert_eq!(crisp.refl_caps, [2, 2]);
        assert_eq!(crisp.refl_ramp, 3.0);
        assert_eq!(crisp.refl_min_blend, 0.15);
        assert_eq!(crisp.refl_alpha2, [0.05, 0.10]);
        assert_eq!(crisp.refl_trace_dist, [112.5, 225.0, 112.5, 112.5]);
        assert_eq!(crisp.gi_probe_weight, 5.0);
        assert_eq!(crisp.gi_probe_hyst, 0.94);
        assert_eq!(crisp.gi_rad_hyst_a, 0.94);
        assert_eq!(crisp.gi_rad_hyst_b, 0.90);
        assert_eq!(crisp.gi_rad_hyst_c, 0.90);
        assert_eq!(crisp.gi_rad_batch, 12);

        let perf = PresetValues::for_preset(RtTuningPreset::CrispPerf).unwrap();
        assert_eq!(perf.refl_denoise, crisp.refl_denoise);
        assert_eq!(perf.refl_spatial_passes, crisp.refl_spatial_passes);
        assert_eq!(perf.refl_ramp, crisp.refl_ramp);
        assert_eq!(perf.refl_min_blend, crisp.refl_min_blend);
        assert_eq!(perf.refl_alpha2, crisp.refl_alpha2);
        assert_eq!(perf.refl_trace_dist, STOCK_TRACE_DIST);
        assert_eq!(perf.gi_rad_batch, STOCK_GI_RAD_BATCH);

        let raw = PresetValues::for_preset(RtTuningPreset::Raw).unwrap();
        assert_eq!(raw.refl_denoise, 0);
        assert_eq!(raw.refl_spatial_passes, 0);
        assert_eq!(raw.refl_caps, [1, 1]);
        assert_eq!(raw.refl_ramp, 1.5);
        assert_eq!(raw.refl_min_blend, 0.30);
        assert_eq!(raw.refl_alpha2, [0.10, 0.20]);
        assert_eq!(raw.refl_trace_dist, [112.5, 225.0, 112.5, 112.5]);

        // Clamps guard extreme multipliers.
        assert_eq!(scale_alpha2([0.001, 2.0], 1.0), [ALPHA2_MIN, ALPHA2_MAX]);
        assert_eq!(
            scale_trace_dist([10.0, 1000.0, 75.0, 600.0], 1.0),
            [TRACE_DIST_MIN, TRACE_DIST_MAX, 75.0, TRACE_DIST_MAX]
        );
    }

    #[test]
    fn stock_canary_passes_and_fails_closed_on_mismatch_or_oob() {
        let mut img = MockImage::stock();
        let g = img.globals;
        let len = img.buf.len();
        // SAFETY: synthetic buffer.
        assert!(unsafe { verify_stock_globals(img.base(), len, &g) }.is_ok());

        // Bounds check fails closed if image is truncated.
        assert!(unsafe { verify_stock_globals(img.base(), 0x200, &g) }.is_err());

        // Perturb a canary and verify exact field & RVA reported.
        img.buf[g.refl_ramp..g.refl_ramp + 4].copy_from_slice(&7.0f32.to_le_bytes());
        let err = unsafe { verify_stock_globals(img.base(), len, &g) }.unwrap_err();
        assert_eq!(err.name, "refl_ramp");
        assert_eq!(err.rva, g.refl_ramp);
    }

    #[test]
    fn dirty_checked_writes_are_noop_when_unchanged() {
        let mut img = MockImage::stock();
        let g = img.globals;
        let vals = PresetValues::for_preset(RtTuningPreset::Crisp).unwrap();

        let base = img.base();
        // SAFETY: synthetic buffer.
        let first_refl = unsafe { apply_reflection_tuning(base, &g, &vals) };
        let second_refl = unsafe { apply_reflection_tuning(base, &g, &vals) };
        assert!(first_refl > 0);
        assert_eq!(second_refl, 0);

        let first_gi_p = unsafe { apply_gi_screen_probe_tuning(base, &g, &vals) };
        let second_gi_p = unsafe { apply_gi_screen_probe_tuning(base, &g, &vals) };
        assert_eq!(first_gi_p, 2);
        assert_eq!(second_gi_p, 0);

        let first_gi_r = unsafe { apply_gi_radiance_cache_tuning(base, &g, &vals) };
        let second_gi_r = unsafe { apply_gi_radiance_cache_tuning(base, &g, &vals) };
        assert_eq!(first_gi_r, 4); // hyst_a, hyst_b, batch, hyst_c (flag already 1)
        assert_eq!(second_gi_r, 0);
    }

    #[test]
    fn teardown_guard_zeroes_only_aliased_slots() {
        let mut img = MockImage::stock();
        let g = img.globals;
        // Slot 0: aliased resource & view (must clear alias only).
        img.write_u64(g.teardown_res_alias, 0xAAAA);
        img.write_u64(g.teardown_res_owner, 0xAAAA);
        img.write_u64(g.teardown_view_alias, 0xBBBB);
        img.write_u64(g.teardown_view_owner, 0xBBBB);
        // Slot 1: distinct allocations (must stay untouched).
        img.write_u64(g.teardown_res_alias + 8, 0x1111);
        img.write_u64(g.teardown_res_owner + 8, 0x2222);
        img.write_u64(g.teardown_view_alias + 8, 0x3333);
        img.write_u64(g.teardown_view_owner + 8, 0x4444);
        // Slot 2: zero alias & zero owner (no-op).
        // Slot 3: aliased resource, distinct view.
        img.write_u64(g.teardown_res_alias + 24, 0xDEAD);
        img.write_u64(g.teardown_res_owner + 24, 0xDEAD);
        img.write_u64(g.teardown_view_alias + 24, 0x5555);
        img.write_u64(g.teardown_view_owner + 24, 0x6666);

        let base = img.base();
        // SAFETY: synthetic buffer.
        let cleared = unsafe { guard_tile_teardown(base, &g) };
        assert_eq!(cleared, 3);
        assert_eq!(img.read_u64(g.teardown_res_alias), 0);
        assert_eq!(img.read_u64(g.teardown_res_owner), 0xAAAA);
        assert_eq!(img.read_u64(g.teardown_view_alias), 0);
        assert_eq!(img.read_u64(g.teardown_view_owner), 0xBBBB);
        assert_eq!(img.read_u64(g.teardown_res_alias + 8), 0x1111);
        assert_eq!(img.read_u64(g.teardown_view_alias + 8), 0x3333);
        assert_eq!(img.read_u64(g.teardown_res_alias + 24), 0);
        assert_eq!(img.read_u64(g.teardown_view_alias + 24), 0x5555);
        // Re-running is a no-op.
        assert_eq!(unsafe { guard_tile_teardown(base, &g) }, 0);
    }

    #[test]
    fn nan_sanitizer_fixes_degenerate_ultra_vectors_and_preserves_valid_tiers() {
        let mut img = MockImage::stock();
        let g = img.globals;
        // Put a valid Tier 1 vector in live slot 0 (`0x06B4DF70`) and NaN in slot 3 (`0x0876E160`).
        let valid_tier1 = [0.5, 1.0, 0.5, 0.5];
        img.write_vec4(g.refl_nan_live[0], valid_tier1);
        img.write_vec4(g.refl_nan_live[3], [f32::NAN, 1.0, 0.0, 0.0]);

        let base = img.base();
        // SAFETY: synthetic buffer.
        assert_eq!(unsafe { sanitize_tier_ultra_vectors(base, &g) }, 5);
        assert_eq!(img.read_vec4(g.tier_ultra + TIER_OFF_VEC_60), FINITE_VEC_60);
        assert_eq!(img.read_vec4(g.tier_ultra + TIER_OFF_VEC_70), FINITE_VEC_70);
        assert_eq!(img.read_vec4(g.tier_ultra + TIER_OFF_VEC_80), FINITE_VEC_80);
        assert_eq!(img.read_vec4(g.tier_ultra + TIER_OFF_VEC_90), FINITE_VEC_80);
        assert_eq!(img.read_vec4(g.tier_ultra + TIER_OFF_VEC_A0), FINITE_VEC_80);
        assert_eq!(unsafe { sanitize_tier_ultra_vectors(base, &g) }, 0);

        // Live sanitizer leaves slot 0 (valid Tier 1) intact and fixes the other 5 degenerate slots.
        assert_eq!(unsafe { sanitize_live_nan_vectors(base, &g) }, 5);
        assert_eq!(img.read_vec4(g.refl_nan_live[0]), valid_tier1);
        assert_eq!(img.read_vec4(g.refl_nan_live[1]), FINITE_VEC_60);
        assert_eq!(img.read_vec4(g.refl_nan_live[2]), FINITE_VEC_70);
        assert_eq!(img.read_vec4(g.refl_nan_live[3]), FINITE_VEC_80);
        assert_eq!(unsafe { sanitize_live_nan_vectors(base, &g) }, 0);
    }

    #[test]
    fn upscale_switch_tracks_gi_tier_3() {
        let mut img = MockImage::stock();
        let g = img.globals;
        let base = img.base();
        // Tier 1 -> upscale stays 1 (no write).
        // SAFETY: synthetic buffer.
        assert!(!unsafe { enforce_upscale_switch(base, &g) });
        assert_eq!(img.buf[g.refl_upscale], 1);

        // Switch to Tier 3 -> upscale forced to 0.
        img.buf[g.gi_tier..g.gi_tier + 4].copy_from_slice(&3i32.to_le_bytes());
        assert!(unsafe { enforce_upscale_switch(base, &g) });
        assert_eq!(img.buf[g.refl_upscale], 0);
        assert!(!unsafe { enforce_upscale_switch(base, &g) });

        // Switch back to Tier 2 -> upscale restored to 1.
        img.buf[g.gi_tier..g.gi_tier + 4].copy_from_slice(&2i32.to_le_bytes());
        assert!(unsafe { enforce_upscale_switch(base, &g) });
        assert_eq!(img.buf[g.refl_upscale], 1);
    }

    #[test]
    fn experimental_tier_edits_match_spec() {
        let mut img = MockImage::stock();
        let g = img.globals;
        let base = img.base();
        // SAFETY: synthetic buffer.
        let writes = unsafe { apply_experimental_tier_rows(base, &g, RtTuningPreset::Raw) };
        assert_eq!(writes, 8);
        assert_eq!(img.read_i32(g.tier_high + TIER_OFF_BUDGET_A), 32);
        assert_eq!(img.read_i32(g.tier_high + TIER_OFF_BUDGET_B), 32);
        assert_eq!(img.read_i32(g.tier_ultra + TIER_OFF_PROBE_A), 32);
        assert_eq!(img.read_i32(g.tier_ultra + TIER_OFF_PROBE_B), 4);
        assert_eq!(img.read_f32(g.tier_ultra + TIER_OFF_PROBE_SCALE_B), 2.0);
        assert_eq!(img.read_u32(g.tier_ultra + TIER_OFF_REFL_CAP_0), 1);
        assert_eq!(img.read_u32(g.tier_ultra + TIER_OFF_REFL_CAP_1), 1);
        assert_eq!(img.read_u32(g.tier_ultra + TIER_OFF_REFL_SPATIAL), 0);
        assert_eq!(
            unsafe { apply_experimental_tier_rows(base, &g, RtTuningPreset::Raw) },
            0
        );
    }
}
