//! Opt-in per-pass RT denoiser pass-through (`VICTORY_RT_DENOISE_BYPASS`).
//!
//! Replaces verified compute denoiser dispatches (both direct and indirect)
//! with minimal state-safe pass-through operations documented in
//! `docs/RT-DENOISERS.md`:
//! - **Case A (in-place):** UAV barrier only (never self-copy).
//! - **Case B (identical format & extent):** `CopyResource` / `CopyTextureRegion`
//!   (3D volumes or mip subresources) or `CopyBufferRegion` (ping-pong probe
//!   buffers), resolving `direct_alias_of` and marking `texture_written` +
//!   `host_written`.
//! - **Case C (format conversion / 2× spatial upscale / multi-output):**
//!   lightweight HLSL compute shaders compiled lazily with `crate::host::compile`
//!   (`pack_r9g9b9e5` for `R9G9B9E5_SHAREDEXP`/`R11G11B10_FLOAT` → `R32_UINT`,
//!   and `upscale_rgb_f16_pair` for half-res `R11G11B10` → full-res `R11G11B10`
//!   + `RGBA16F`).
//! - **Fail-safe:** if any expected descriptor slot, resource dimension, or
//!   format does not match the verified signature at runtime, logs once and
//!   returns `false` so the caller runs the original title dispatch untouched.
//!
//! Zero shader/pipeline cache invalidation: classification is pure in-memory
//! runtime metadata keyed by `Shader::hash` (16-hex BLAKE3 prefix).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::{Interface, s};

use crate::host::HostList;
use crate::object::This;

/// Bitmask of enabled denoiser pass-through families.
pub(crate) const FAMILY_SHADOWS: u8 = 1 << 0;
pub(crate) const FAMILY_HISTORY: u8 = 1 << 1;
pub(crate) const FAMILY_SPATIAL: u8 = 1 << 2;
pub(crate) const FAMILY_GI: u8 = 1 << 3;
pub(crate) const FAMILY_REFLECTIONS: u8 = 1 << 4;
pub(crate) const FAMILY_ALL: u8 =
    FAMILY_SHADOWS | FAMILY_HISTORY | FAMILY_SPATIAL | FAMILY_GI | FAMILY_REFLECTIONS;

/// Active build `1.0.2.1` compute denoiser passes with verified slot maps in
/// `docs/RT-DENOISERS.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DenoisePass {
    /// `0ea6fac38d096770` — `CS_DenoiseShadowMaskLDSPacked` (in-place UAVs).
    ShadowMaskLdsPacked,
    /// `dce085c07b9414b6` — `CS_BilateralBlur` (`R9G9B9E5` SRV `(1,16)` → `R32_UINT` UAV `(1,40)`).
    BilateralBlur,
    /// `6fad2980c2774c90` — `CS_UpdateHistory` (`R9G9B9E5` SRV `(1,16)` → `R32_UINT` UAV `(1,40)`).
    UpdateHistory,
    /// `63381c3250b287fa` — `CS_SpatialFilter_Std` (2× `R11G11B10` SRV `(1,64)` → `(1,72)` + `(1,80)`).
    SpatialFilterStd,
    /// `ff6fdf23ce0b9048` — `CS_SpatialFilter` (2× `R11G11B10` SRV `(1,64)` → `(1,72)` + `(1,80)`).
    SpatialFilter,
    /// `0b922bb75dab88ed` — `CS_SpatialFilterAlpha` (3D volume pair `(1,0)→(1,16)`, `(1,8)→(1,24)`).
    SpatialFilterAlpha,
    /// `5964b734c70b91eb` — `CS_VarianceFilterAlpha` (3D volume pair `(1,16)→(1,40)`, `(1,24)→(1,48)`).
    VarianceFilterAlpha,
    /// `8cb27ccf2d50c606` — `CS_ScreenProbes_RadianceSpatialFilter` (3 ping-pong bufs + `R9G9B9E5` `(1,64)` → `R32_UINT` `(1,104)`).
    ScreenProbesRadianceSpatial,
    /// `51b2cf55e244b3f5` — `CS_ScreenProbes_ResponsivenessSpatialFilter` (buf `(1,8)` → `(1,16)`).
    ScreenProbesResponsivenessSpatial,
    /// `24da8a76ee9d2bda` — `CS_IrradianceCache_SpatialFilter_Separable` (buf `(1,16)` → `(1,40)`).
    IrradianceCacheSpatialSeparable,
    /// `34992f2b65a789a5` — `CS_TemporalResolve1_Alpha` (2× `R11G11B10` SRV `(1,112)` → `R32_UINT` UAV `(1,136)`).
    TemporalResolveAlpha,
    /// `9a33a94e28209a2f` — `CS_TemporalResolve2_Water` (2× `R11G11B10` SRV `(1,104)` → `R32_UINT` UAV `(1,128)`).
    TemporalResolveWater,
    /// `559fb027c6d5b1db` — `CS_AlphaTransmissionDenoise` (mip 0 of `(1,16)` → mip 1 of `(1,40)`).
    AlphaTransmissionDenoise,
}

impl DenoisePass {
    pub(crate) fn family(self) -> u8 {
        match self {
            Self::ShadowMaskLdsPacked => FAMILY_SHADOWS,
            Self::BilateralBlur | Self::UpdateHistory => FAMILY_HISTORY,
            Self::SpatialFilterStd
            | Self::SpatialFilter
            | Self::SpatialFilterAlpha
            | Self::VarianceFilterAlpha => FAMILY_SPATIAL,
            Self::ScreenProbesRadianceSpatial
            | Self::ScreenProbesResponsivenessSpatial
            | Self::IrradianceCacheSpatialSeparable => FAMILY_GI,
            Self::TemporalResolveAlpha
            | Self::TemporalResolveWater
            | Self::AlphaTransmissionDenoise => FAMILY_REFLECTIONS,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ShadowMaskLdsPacked => "CS_DenoiseShadowMaskLDSPacked",
            Self::BilateralBlur => "CS_BilateralBlur",
            Self::UpdateHistory => "CS_UpdateHistory",
            Self::SpatialFilterStd => "CS_SpatialFilter_Std",
            Self::SpatialFilter => "CS_SpatialFilter",
            Self::SpatialFilterAlpha => "CS_SpatialFilterAlpha",
            Self::VarianceFilterAlpha => "CS_VarianceFilterAlpha",
            Self::ScreenProbesRadianceSpatial => "CS_ScreenProbes_RadianceSpatialFilter",
            Self::ScreenProbesResponsivenessSpatial => "CS_ScreenProbes_ResponsivenessSpatialFilter",
            Self::IrradianceCacheSpatialSeparable => "CS_IrradianceCache_SpatialFilter_Separable",
            Self::TemporalResolveAlpha => "CS_TemporalResolve1_Alpha",
            Self::TemporalResolveWater => "CS_TemporalResolve2_Water",
            Self::AlphaTransmissionDenoise => "CS_AlphaTransmissionDenoise",
        }
    }
}

/// Classifies a compute shader by its 16-hex BLAKE3 prefix (`Shader::hash`).
pub(crate) fn classify(hash: &str) -> Option<DenoisePass> {
    match hash {
        "0ea6fac38d096770" => Some(DenoisePass::ShadowMaskLdsPacked),
        "dce085c07b9414b6" => Some(DenoisePass::BilateralBlur),
        "6fad2980c2774c90" => Some(DenoisePass::UpdateHistory),
        "63381c3250b287fa" => Some(DenoisePass::SpatialFilterStd),
        "ff6fdf23ce0b9048" => Some(DenoisePass::SpatialFilter),
        "0b922bb75dab88ed" => Some(DenoisePass::SpatialFilterAlpha),
        "5964b734c70b91eb" => Some(DenoisePass::VarianceFilterAlpha),
        "8cb27ccf2d50c606" => Some(DenoisePass::ScreenProbesRadianceSpatial),
        "51b2cf55e244b3f5" => Some(DenoisePass::ScreenProbesResponsivenessSpatial),
        "24da8a76ee9d2bda" => Some(DenoisePass::IrradianceCacheSpatialSeparable),
        "34992f2b65a789a5" => Some(DenoisePass::TemporalResolveAlpha),
        "9a33a94e28209a2f" => Some(DenoisePass::TemporalResolveWater),
        "559fb027c6d5b1db" => Some(DenoisePass::AlphaTransmissionDenoise),
        _ => None,
    }
}

/// Parses `VICTORY_RT_DENOISE_BYPASS` (comma-separated family names, `all`, or `0`).
pub(crate) fn parse_families(raw: &str) -> u8 {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return 0;
    }
    let mut mask = 0u8;
    for tok in trimmed.split([',', ';', '|', '+']) {
        match tok.trim().to_ascii_lowercase().as_str() {
            "" | "0" | "off" | "none" => {}
            "all" | "1" => mask |= FAMILY_ALL,
            "shadows" | "shadow" => mask |= FAMILY_SHADOWS,
            "history" | "bilateral" => mask |= FAMILY_HISTORY,
            "spatial" => mask |= FAMILY_SPATIAL,
            "gi" | "probes" => mask |= FAMILY_GI,
            "reflections" | "reflection" | "refl" => mask |= FAMILY_REFLECTIONS,
            other => {
                tracing::warn!(
                    token = other,
                    "VICTORY_RT_DENOISE_BYPASS: unknown family (expected shadows, history, spatial, gi, reflections, all, or 0)"
                );
            }
        }
    }
    mask
}

pub(crate) fn active_mask() -> u8 {
    static MASK: OnceLock<u8> = OnceLock::new();
    *MASK.get_or_init(|| {
        let raw = std::env::var("VICTORY_RT_DENOISE_BYPASS").unwrap_or_default();
        let mask = parse_families(&raw);
        if mask != 0 {
            tracing::info!(
                families = %raw.trim(),
                mask = format_args!("{mask:#04x}"),
                "RT denoiser pass-through active (VICTORY_RT_DENOISE_BYPASS)"
            );
        }
        mask
    })
}

#[inline]
pub(crate) fn enabled(pass: DenoisePass) -> bool {
    let mask = active_mask();
    mask != 0 && (mask & pass.family()) != 0
}

static BYPASSED: AtomicU64 = AtomicU64::new(0);
static FALLBACKS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn note_bypassed(pass: DenoisePass) {
    let n = BYPASSED.fetch_add(1, Relaxed) + 1;
    if n == 1 || n == 100 || n == 1000 {
        tracing::info!(
            pass = pass.name(),
            total_bypassed = n,
            total_fallbacks = FALLBACKS.load(Relaxed),
            "denoise_bypass: pass-through active"
        );
    }
}

pub(crate) fn note_fallback(pass: DenoisePass, why: &'static str) {
    let n = FALLBACKS.fetch_add(1, Relaxed) + 1;
    if n <= 8 || n.is_power_of_two() {
        tracing::warn!(
            pass = pass.name(),
            why,
            fallbacks = n,
            "denoise_bypass: signature mismatch; running original title dispatch"
        );
    }
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), DescriptorTable(UAV(u1))"

cbuffer Dim : register(b0) {
    uint src_w;
    uint src_h;
    uint dst_w;
    uint dst_h;
};

Texture2D<float4> src_tex : register(t0);

float3 sanitize_rgb(float3 c) {
    return (any(isnan(c)) || any(isinf(c))) ? float3(0.0, 0.0, 0.0) : max(c, 0.0);
}

#ifdef PACK_R9G9B9E5
RWTexture2D<uint> dst_u32 : register(u0);

uint pack_r9g9b9e5(float3 c) {
    float top = max(c.r, max(c.g, c.b));
    if (top <= 0.0) return 0u;
    int e = clamp(int(floor(log2(top))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void pack_r9g9b9e5_main(uint3 at : SV_DispatchThreadID) {
    if (at.x >= dst_w || at.y >= dst_h) return;
    uint2 sp = min((at.xy * uint2(src_w, src_h)) / uint2(dst_w, dst_h), uint2(src_w - 1u, src_h - 1u));
    float3 c = sanitize_rgb(src_tex.Load(int3(sp, 0)).rgb);
    dst_u32[at.xy] = pack_r9g9b9e5(c);
}
#endif

#ifdef UPSCALE_PAIR
RWTexture2D<float3> dst_rgb : register(u0);
RWTexture2D<float4> dst_aux : register(u1);

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void upscale_pair_main(uint3 at : SV_DispatchThreadID) {
    if (at.x >= dst_w || at.y >= dst_h) return;
    uint2 sp = min((at.xy * uint2(src_w, src_h)) / uint2(dst_w, dst_h), uint2(src_w - 1u, src_h - 1u));
    float3 c = sanitize_rgb(src_tex.Load(int3(sp, 0)).rgb);
    dst_rgb[at.xy] = c;
    dst_aux[at.xy] = float4(c, 1.0);
}
#endif
"#;

struct Pipelines {
    root: ID3D12RootSignature,
    pack_r9g9b9e5: ID3D12PipelineState,
    upscale_pair: ID3D12PipelineState,
}

// SAFETY: D3D12 root signatures and pipeline states are free-threaded.
unsafe impl Send for Pipelines {}
// SAFETY: as above.
unsafe impl Sync for Pipelines {}

fn build_pipelines(device: &ID3D12Device) -> windows::core::Result<Pipelines> {
    let pack_bc = crate::host::compile(
        &format!("#define PACK_R9G9B9E5\n{SOURCE}"),
        s!("pack_r9g9b9e5_main"),
        s!("cs_5_1"),
    )?;
    let pair_bc = crate::host::compile(
        &format!("#define UPSCALE_PAIR\n{SOURCE}"),
        s!("upscale_pair_main"),
        s!("cs_5_1"),
    )?;
    // SAFETY: root signature embedded in compiled DXBC; standard pipeline creation.
    unsafe {
        let root: ID3D12RootSignature = device.CreateRootSignature(0, &pack_bc)?;
        let make_pso = |bc: &[u8]| {
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: bc.as_ptr().cast(),
                    BytecodeLength: bc.len(),
                },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        };
        let pack_r9g9b9e5 = make_pso(&pack_bc)?;
        let upscale_pair = make_pso(&pair_bc)?;
        Ok(Pipelines {
            root,
            pack_r9g9b9e5,
            upscale_pair,
        })
    }
}

fn pipelines() -> Option<&'static Pipelines> {
    static MADE: OnceLock<Option<Pipelines>> = OnceLock::new();
    MADE.get_or_init(|| {
        let host = crate::host::host()?;
        build_pipelines(&host.device)
            .inspect_err(|e| tracing::warn!(error = %e, "denoise_bypass: failed to build compute pass-through pipelines"))
            .ok()
    })
    .as_ref()
}

pub(crate) fn uav_barrier(list: &HostList) {
    match list.list.precise() {
        Some(p) => {
            let (ran, dirty) = list.since_wait();
            let stages = ((ran | dirty) & crate::waits::SHADERS) | crate::waits::COMPUTE;
            // SAFETY: open command list.
            unsafe { crate::waits::record(p, &crate::waits::after(stages)) };
            list.waited_mem(stages);
        }
        None => {
            let barrier = D3D12_RESOURCE_BARRIER {
                Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                ..Default::default()
            };
            // SAFETY: open command list; null UAV barrier covers all UAVs.
            unsafe { list.list.ResourceBarrier(&[barrier]) };
            list.waited_mem(crate::waits::SHADERS);
        }
    }
}

/// Case B: copies an entire texture (`CopyResource`) when tracked src and dst
/// differ and have identical dimension/extent/format/mips. If in-place
/// (`tracked_src == tracked_dst`), emits a UAV barrier only.
pub(crate) fn copy_texture(list: &HostList, src: This, dst: This) -> bool {
    let tracked_src = crate::resource::direct_alias_of(src).unwrap_or(src);
    let tracked_dst = crate::resource::direct_alias_of(dst).unwrap_or(dst);
    if tracked_src == tracked_dst {
        uav_barrier(list);
        return true;
    }
    let (Some(src_res), Some(dst_res)) = (
        crate::resource::host_resource(tracked_src),
        crate::resource::host_resource(tracked_dst),
    ) else {
        return false;
    };
    // SAFETY: live host resources.
    let (sd, dd) = unsafe { (src_res.GetDesc(), dst_res.GetDesc()) };
    if sd.Dimension != dd.Dimension
        || sd.Width != dd.Width
        || sd.Height != dd.Height
        || sd.DepthOrArraySize != dd.DepthOrArraySize
        || sd.MipLevels != dd.MipLevels
        || sd.Format != dd.Format
        || sd.SampleDesc.Count != dd.SampleDesc.Count
    {
        return false;
    }
    crate::list::ensure_state(list, tracked_src, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
    crate::list::ensure_state(list, tracked_dst, D3D12_RESOURCE_STATE_COPY_DEST.0 as u32);
    // SAFETY: matching dimensions and formats in COPY_SOURCE / COPY_DEST states.
    unsafe { list.list.CopyResource(dst_res, src_res) };
    list.texture_written(tracked_dst);
    crate::texture::host_written(tracked_dst);
    true
}

/// Case B (subresource): copies `src_sub` of `src` into `dst_sub` of `dst`
/// using `CopyTextureRegion` when subresource extents & formats match.
pub(crate) fn copy_subresource(
    list: &HostList,
    src: This,
    src_sub: u32,
    dst: This,
    dst_sub: u32,
) -> bool {
    let tracked_src = crate::resource::direct_alias_of(src).unwrap_or(src);
    let tracked_dst = crate::resource::direct_alias_of(dst).unwrap_or(dst);
    if tracked_src == tracked_dst && src_sub == dst_sub {
        uav_barrier(list);
        return true;
    }
    let (Some(src_res), Some(dst_res)) = (
        crate::resource::host_resource(tracked_src),
        crate::resource::host_resource(tracked_dst),
    ) else {
        return false;
    };
    // SAFETY: live host resources.
    let (sd, dd) = unsafe { (src_res.GetDesc(), dst_res.GetDesc()) };
    if sd.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || dd.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
        || sd.Format != dd.Format
        || src_sub >= u32::from(sd.MipLevels)
        || dst_sub >= u32::from(dd.MipLevels)
    {
        return false;
    }
    let sw = (sd.Width >> src_sub).max(1);
    let sh = (sd.Height >> src_sub).max(1);
    let dw = (dd.Width >> dst_sub).max(1);
    let dh = (dd.Height >> dst_sub).max(1);
    if sw != dw || sh != dh {
        return false;
    }
    crate::list::ensure_state(list, tracked_src, D3D12_RESOURCE_STATE_COPY_SOURCE.0 as u32);
    crate::list::ensure_state(list, tracked_dst, D3D12_RESOURCE_STATE_COPY_DEST.0 as u32);
    // SAFETY: verified matching 2D subresource extents & formats.
    unsafe {
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(src_res),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: src_sub,
            },
        };
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(dst_res),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
                SubresourceIndex: dst_sub,
            },
        };
        list.list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
    list.texture_written(tracked_dst);
    crate::texture::host_written(tracked_dst);
    true
}

/// Case B (buffer): copies `len` bytes between two title GPU buffer addresses
/// via their UM host mirrors (`CopyBufferRegion`), skipping if identical.
pub(crate) fn copy_buffer(list: &HostList, src_addr: u64, dst_addr: u64, len: u64) -> bool {
    if len == 0 || src_addr == 0 || dst_addr == 0 {
        return false;
    }
    if src_addr == dst_addr {
        uav_barrier(list);
        return true;
    }
    let (Some((src_buf, src_off)), Some((dst_buf, dst_off))) = (
        crate::um::mirror_at(src_addr, len),
        crate::um::mirror_at(dst_addr, len),
    ) else {
        return false;
    };
    if src_buf.as_raw() == dst_buf.as_raw() && src_off == dst_off {
        return true;
    }
    // SAFETY: UM mirrors are in COMMON/COPY-compatible state; validated lengths.
    // The title's own pre/post barriers synchronize around this pass.
    unsafe {
        list.list
            .CopyBufferRegion(&dst_buf, dst_off, &src_buf, src_off, len);
    }
    true
}

/// Case C: dispatches `pack_r9g9b9e5` reading `src_srv` (`src_size`) and
/// writing packed `R9G9B9E5` `u32` texels to `dst_uav` (`dst_size`).
/// Caller must invalidate `host_pipeline`, `host_roots[1]`, and `sent.begin(true)`.
pub(crate) fn dispatch_pack_r9g9b9e5(
    list: &HostList,
    src_srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    src_size: [u32; 2],
    dst_uav: D3D12_GPU_DESCRIPTOR_HANDLE,
    dst_size: [u32; 2],
    dst_res: This,
) -> bool {
    if src_size[0] == 0 || src_size[1] == 0 || dst_size[0] == 0 || dst_size[1] == 0 {
        return false;
    }
    let Some(p) = pipelines() else { return false };
    let dims = [src_size[0], src_size[1], dst_size[0], dst_size[1]];
    // SAFETY: open host list with canonical descriptor heap bound; validated handles.
    unsafe {
        list.list.SetComputeRootSignature(&p.root);
        list.list.SetPipelineState(&p.pack_r9g9b9e5);
        list.list
            .SetComputeRoot32BitConstants(0, 4, dims.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, src_srv);
        list.list.SetComputeRootDescriptorTable(2, dst_uav);
        list.list.SetComputeRootDescriptorTable(3, dst_uav);
        list.list
            .Dispatch(dst_size[0].div_ceil(8), dst_size[1].div_ceil(8), 1);
    }
    let tracked = crate::resource::direct_alias_of(dst_res).unwrap_or(dst_res);
    list.texture_written(tracked);
    crate::texture::host_written(tracked);
    true
}

/// Case C: dispatches `upscale_pair` reading `src_srv` (`src_size`) and
/// writing `dst_rgb` (`R11G11B10_FLOAT`) + `dst_aux` (`RGBA16F` with `w=1.0`).
/// Caller must invalidate `host_pipeline`, `host_roots[1]`, and `sent.begin(true)`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_upscale_pair(
    list: &HostList,
    src_srv: D3D12_GPU_DESCRIPTOR_HANDLE,
    src_size: [u32; 2],
    dst_rgb_uav: D3D12_GPU_DESCRIPTOR_HANDLE,
    dst_aux_uav: D3D12_GPU_DESCRIPTOR_HANDLE,
    dst_size: [u32; 2],
    dst_rgb_res: This,
    dst_aux_res: This,
) -> bool {
    if src_size[0] == 0 || src_size[1] == 0 || dst_size[0] == 0 || dst_size[1] == 0 {
        return false;
    }
    let Some(p) = pipelines() else { return false };
    let dims = [src_size[0], src_size[1], dst_size[0], dst_size[1]];
    // SAFETY: open host list with canonical descriptor heap bound; validated handles.
    unsafe {
        list.list.SetComputeRootSignature(&p.root);
        list.list.SetPipelineState(&p.upscale_pair);
        list.list
            .SetComputeRoot32BitConstants(0, 4, dims.as_ptr().cast(), 0);
        list.list.SetComputeRootDescriptorTable(1, src_srv);
        list.list.SetComputeRootDescriptorTable(2, dst_rgb_uav);
        list.list.SetComputeRootDescriptorTable(3, dst_aux_uav);
        list.list
            .Dispatch(dst_size[0].div_ceil(8), dst_size[1].div_ceil(8), 1);
    }
    for res in [dst_rgb_res, dst_aux_res] {
        let tracked = crate::resource::direct_alias_of(res).unwrap_or(res);
        list.texture_written(tracked);
        crate::texture::host_written(tracked);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_family_lists_and_defaults() {
        assert_eq!(parse_families(""), 0);
        assert_eq!(parse_families("0"), 0);
        assert_eq!(parse_families("off"), 0);
        assert_eq!(parse_families("shadows"), FAMILY_SHADOWS);
        assert_eq!(
            parse_families("shadows,history,spatial"),
            FAMILY_SHADOWS | FAMILY_HISTORY | FAMILY_SPATIAL
        );
        assert_eq!(parse_families("gi,reflections"), FAMILY_GI | FAMILY_REFLECTIONS);
        assert_eq!(parse_families("ALL"), FAMILY_ALL);
        assert_eq!(parse_families("unknown_tok,gi"), FAMILY_GI);
    }

    #[test]
    fn classifies_verified_active_denoiser_hashes() {
        assert_eq!(
            classify("0ea6fac38d096770"),
            Some(DenoisePass::ShadowMaskLdsPacked)
        );
        assert_eq!(classify("dce085c07b9414b6"), Some(DenoisePass::BilateralBlur));
        assert_eq!(classify("6fad2980c2774c90"), Some(DenoisePass::UpdateHistory));
        assert_eq!(
            classify("63381c3250b287fa"),
            Some(DenoisePass::SpatialFilterStd)
        );
        assert_eq!(classify("ff6fdf23ce0b9048"), Some(DenoisePass::SpatialFilter));
        assert_eq!(
            classify("8cb27ccf2d50c606"),
            Some(DenoisePass::ScreenProbesRadianceSpatial)
        );
        assert_eq!(classify("0000000000000000"), None);
    }

    #[test]
    fn bypass_compute_shaders_compile_on_host_device() {
        let Some(host) = crate::host::host() else {
            return;
        };
        assert!(
            build_pipelines(&host.device).is_ok(),
            "denoise_bypass HLSL compute shaders must compile cleanly"
        );
    }
}
