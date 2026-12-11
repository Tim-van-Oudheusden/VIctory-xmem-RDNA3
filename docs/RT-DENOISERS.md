# RT Denoiser Shader Audit & Resource Binding Map (`game_scarlett_master.exe` 1.0.2.1)

Measured directly on **RX 7900 XT 20 GB** (2560×1440 FSR 4 Quality, `1706×960` internal render, Series X profile, DXR 1.1 HWRT enabled, `downtown` BuildWatch route, `diag` build with `VICTORY_RT_STAMPS=1` and `VICTORY_PROBE_TEXTURES=1`).

- `stock` capture: `4,173` steady 3D world frames (`play-rt1075-diag-stamps-stock.log`, `probe-rt1075/probe.txt`).
- `raw` capture (`VICTORY_RT_TUNING=raw`): `4,211` steady 3D world frames (`play-rt1075-diag-stamps-raw.log`, `probe-rt1075-extra/probe.txt`).
- Shader hashes are the 16-hex BLAKE3 prefixes computed by `crates/victory-gpu/src/pipeline.rs` (`Shader::hash`); symbol names are verified directly from `known-shaders.bin`.

---

## 1. Cost Audit — All 28 Issue `#1075` Section 4 Shaders

All 28 hashes exist in `known-shaders.bin` (100% hash match). Only **7 of 28** execute during Series X `1.0.2.1` HWRT 1440p `downtown`, totaling **`0.162 ms/world-frame`** in `stock` and **`0.139 ms/world-frame`** in `raw`:

| Hash | Family | Symbol (`known-shaders.bin`) | Mode | `stock` ms/f | `raw` ms/f | Notes |
| --- | --- | --- | --- | ---: | ---: | --- |
| `8cb27ccf2d50c606` | `gi` | `CS_ScreenProbes_RadianceSpatialFilter_bd3e0c64_Wrapped` | direct (`6480`) | `0.070` | `0.073` | Active in both `stock` and `raw` |
| `488b12f581b37bfc` | `reflections` | `CS_Disocclusion_6789256b_Wrapped` | direct (`25680`) | `0.038` | `0.040` | Active in both `stock` and `raw` |
| `63381c3250b287fa` | `spatial` | `CS_SpatialFilter_Std_be0b86ce_Wrapped` | indirect | `0.030` | `0.020` | 2× half→full reflection spatial upscaler |
| `dce085c07b9414b6` | `history` | `CS_BilateralBlur_e877ef6e_Wrapped` | indirect | `0.012` | **`0.000`** | **Disabled by engine in `VICTORY_RT_TUNING=raw`** |
| `6fad2980c2774c90` | `history` | `CS_UpdateHistory_e877ef6e_Wrapped` | indirect | `0.006` | **`0.000`** | **Disabled by engine in `VICTORY_RT_TUNING=raw`** |
| `ff6fdf23ce0b9048` | `spatial` | `CS_SpatialFilter_be0b86ce_Wrapped` | indirect | `0.006` | `0.006` | 2× half→full reflection spatial upscaler |
| `0ea6fac38d096770` | `shadows` | `CS_DenoiseShadowMaskLDSPacked_113e2add_Wrapped` | indirect | `0.000` (`0.8 us`) | `0.000` | In-place packed shadow-mask denoiser |
| *(21 remaining hashes)* | `shadows` (5), `reflections` (11), `history` (3), `gi` (2) | `CS_DenoiseShadowMask*`, `CS_SVGF_*`, `CS_VarianceFilter_*`, `CS_DenoiseSpatial*`, `CS_CombinedReflections*`, `CS_BilateralBlur{X,Y,AndUpdateHistory}`, `CS_ScreenProbes_TemporalResolve_{757be8ff,a911b49c}` | — | `0.000` | `0.000` | Inactive on Series X `1.0.2.1` HWRT 1440p (replaced by Series X variants below) |

---

## 2. Additional Active Series X `1.0.2.1` Denoiser / Temporal-Resolve Variants

Mapping all `1,061` active compute pipelines from `VICTORY_RT_STAMPS=1` against `known-shaders.bin` identified **10 additional active denoiser/temporal-resolve shaders** (`0.273 ms/frame` in `stock`, `0.264 ms/frame` in `raw` including the `CS_TemporalResolve1_Opaque` swap):

| Hash | Family | Symbol | Mode | `stock` ms/f | `raw` ms/f | Notes |
| --- | --- | --- | --- | ---: | ---: | --- |
| `71883e40620a567a` | `reflections` | `CS_TemporalResolve2_Opaque_FrameStatistics_357e0818_Wrapped` | indirect | `0.084` | **`0.000`** | Swapped to `6547aeeef562cc81` (`CS_TemporalResolve1_Opaque`, `0.071 ms`) in `raw` |
| `34fb51b8a0312e82` | `gi` | `CS_ScreenProbes_TemporalResolve_ReflectiveCaustics_a911b49c_Wrapped` | direct (`51360`) | `0.081` | `0.074` | Active Series X RT-on variant of `CS_ScreenProbes_TemporalResolve` (writes `ambient.rs` UAV `(1, 176)`) |
| `34992f2b65a789a5` | `reflections` | `CS_TemporalResolve1_Alpha_68979fba_Wrapped` | indirect | `0.024` | `0.020` | Half-res `R11G11B10` → full-res `R32_UINT` packed `R9G9B9E5` |
| `9a33a94e28209a2f` | `reflections` | `CS_TemporalResolve2_Water_357e0818_Wrapped` | indirect | `0.019` | `0.020` | Half-res `R11G11B10` → full-res `R32_UINT` packed `R9G9B9E5` |
| `5964b734c70b91eb` | `spatial` | `CS_VarianceFilterAlpha_b92710bc_Wrapped` | direct (`512`) | `0.019` | `0.020` | 3D `32×16×64` volume pair (`R8G8B8A8` + `R11G11B10`) |
| `24da8a76ee9d2bda` | `gi` | `CS_IrradianceCache_SpatialFilter_Separable_4e4e8408_Wrapped` | indirect | `0.013` | `0.013` | Ping-pong structured buffer (`1,835,008 B`, stride `56`) |
| `27eda70a9b51b1b7` | `gi` | `CS_Primary_SpatialFilter_79016aae_Wrapped` | indirect | `0.013` | `0.013` | `2048×512` `R9G9B9E5` probe radiance spatial filter |
| `559fb027c6d5b1db` | `reflections` | `CS_AlphaTransmissionDenoise_2871f2e9_Wrapped` | direct (`1717`) | `0.007` | `0.012` | Writes mip `1` of `1706×960` `R11G11B10` (`853×480`) |
| `51b2cf55e244b3f5` | `gi` | `CS_ScreenProbes_ResponsivenessSpatialFilter_a94a5b0f_Wrapped` | direct (`203`) | `0.007` | `0.007` | Ping-pong typed buffer (`12,960 B`, `R16_UINT`) |
| `0b922bb75dab88ed` | `spatial` | `CS_SpatialFilterAlpha_08e7839f_Wrapped` | direct (`512`) | `0.006` | `0.006` | 3D `32×16×64` volume pair (`R8G8B8A8` + `R11G11B10`) |

**Key takeaway for RX 7900 XT (1440p FSR 4 Quality HWRT):** Total GPU time across *every* active RT denoiser/spatial/temporal-resolve shader is **`~0.435 ms/frame`** (`~2%` of a `21 ms` frame). In `VICTORY_RT_TUNING=raw`, `CS_BilateralBlur`, `CS_UpdateHistory`, and `CS_TemporalResolve2_Opaque_FrameStatistics` already turn off, while `CS_Gather_Classified_2` (`8bbcbda6008eaa37`) rises `+0.049 ms` (`0.344 → 0.392 ms`) due to `alpha² ×4`.

---

## 3. Verified SRV / UAV Resource Slot Map (`VICTORY_PROBE_TEXTURES=1`)

All offsets are `(root_slot, table_offset_dwords)` in compute root tables. Format numbers are `DXGI_FORMAT` (`10` = `R16G16B16A16_FLOAT`, `26` = `R11G11B10_FLOAT`, `28` = `R8G8B8A8_UNORM`, `42` = `R32_UINT` [packed `R9G9B9E5`], `50` = `R16_UINT`, `61` = `R8_UNORM`, `62` = `R8_UINT`, `67` = `R9G9B9E5_SHAREDEXP`).

| Shader Hash & Symbol | Family | Input SRV Slot(s) | Output UAV Slot(s) | Pass-Through Strategy |
| --- | --- | --- | --- | --- |
| `0ea6fac38d096770` `CS_DenoiseShadowMaskLDSPacked` | `shadows` | *(in-place)* | `(1, 8)` == `(1, 16)` `2D 2048×3240 f62`; `(1, 24)` `2D 10224×120 f42` | **Case A (in-place):** UAV barrier only |
| `dce085c07b9414b6` `CS_BilateralBlur` | `history` | `(1, 16)` `Placed 2D 1706×960 f67` (`R9G9B9E5`) | `(1, 40)` == `(1, 48)` `2D 1706×960 f42` (`R32_UINT`) | **Case C (compute pack):** read `Texture2D<float4>` SRV `(1, 16)`, pack `R9G9B9E5` → `RWTexture2D<uint>` UAV `(1, 40)` |
| `6fad2980c2774c90` `CS_UpdateHistory` | `history` | `(1, 16)` `Placed 2D 1706×960 f67` (`R9G9B9E5`) | `(1, 40)` == `(1, 48)` `2D 1706×960 f42` (`R32_UINT`); matches `ambient.rs:153` | **Case C (compute pack):** read SRV `(1, 16)`, pack `R9G9B9E5` → UAV `(1, 40)` (skip `ambient::Role::Reflected` when bypassed) |
| `63381c3250b287fa` `CS_SpatialFilter_Std` | `spatial` | `(1, 64)` `2D 853×480 f26` (`R11G11B10`) | `(1, 72)` `2D 1706×960 f26` (`R11G11B10`); `(1, 80)` `2D 1706×960 f10` (`RGBA16F`) | **Case C (compute 2× upscale):** bilinear/nearest sample SRV `(1, 64)` → write `rgb` to `(1, 72)` and `float4(rgb, 1.0)` to `(1, 80)` |
| `ff6fdf23ce0b9048` `CS_SpatialFilter` | `spatial` | `(1, 64)` `2D 853×480 f26` (`R11G11B10`) | `(1, 72)` `2D 1706×960 f26` (`R11G11B10`); `(1, 80)` `2D 1706×960 f10` (`RGBA16F`) | **Case C (compute 2× upscale):** identical layout to `CS_SpatialFilter_Std` |
| `0b922bb75dab88ed` `CS_SpatialFilterAlpha` | `spatial` | `(1, 0)` `3D 32×16×64 f28`; `(1, 8)` `3D 32×16×64 f26` | `(1, 16)` `3D 32×16×64 f28`; `(1, 24)` `3D 32×16×64 f26`; matches `ambient.rs:149` | **Case B (identical 3D `CopyResource`):** copy `(1, 0) → (1, 16)` and `(1, 8) → (1, 24)` |
| `5964b734c70b91eb` `CS_VarianceFilterAlpha` | `spatial` | `(1, 16)` `3D 32×16×64 f28`; `(1, 24)` `3D 32×16×64 f26` | `(1, 40)` `3D 32×16×64 f28`; `(1, 48)` `3D 32×16×64 f26` | **Case B (identical 3D `CopyResource`):** copy `(1, 16) → (1, 40)` and `(1, 24) → (1, 48)` |
| `8cb27ccf2d50c606` `CS_ScreenProbes_RadianceSpatialFilter` | `gi` | `(1, 64)` `Placed 2D 2048×208 f67`; bufs `(1, 0)` `25920B f42`, `(1, 8)` `6480B f62`, `(1, 16)` `12960B f50` | `(1, 104)` == `(1, 112)` `2D 2048×208 mips=4 f42`; bufs `(1, 88)` `25920B`, `(1, 96)` `6480B`, `(1, 80)` `12960B` | **Case C + buf copy:** `CopyBufferRegion` `(1,0)→(1,88)`, `(1,8)→(1,96)`, `(1,16)→(1,80)` + compute pack SRV `(1, 64)` → UAV `(1, 104)` mip 0 |
| `51b2cf55e244b3f5` `CS_ScreenProbes_ResponsivenessSpatialFilter` | `gi` | `(1, 8)` `buf 12960B f50` | `(1, 16)` `buf 12960B f50` | **Case B (buffer `CopyBufferRegion`):** copy `(1, 8) → (1, 16)` |
| `24da8a76ee9d2bda` `CS_IrradianceCache_SpatialFilter_Separable` | `gi` | `(1, 16)` `buf 1835008B stride=56` | `(1, 40)` `buf 1835008B stride=56` | **Case B (buffer `CopyBufferRegion`):** copy `(1, 16) → (1, 40)` |
| `34992f2b65a789a5` `CS_TemporalResolve1_Alpha` | `reflections` | `(1, 112)` `2D 853×480 f26` (`R11G11B10`) | `(1, 136)` == `(1, 152)` `2D 1706×960 f42` (`R32_UINT`) | **Case C (compute 2× upscale + pack):** sample SRV `(1, 112)` → pack `R9G9B9E5` to UAV `(1, 136)` |
| `9a33a94e28209a2f` `CS_TemporalResolve2_Water` | `reflections` | `(1, 104)` `2D 853×480 f26` (`R11G11B10`) | `(1, 128)` == `(1, 144)` `2D 1706×960 f42` (`R32_UINT`) | **Case C (compute 2× upscale + pack):** sample SRV `(1, 104)` → pack `R9G9B9E5` to UAV `(1, 128)` |
| `559fb027c6d5b1db` `CS_AlphaTransmissionDenoise` | `reflections` | `(1, 16)` `2D 853×480 mips=5 f26` | `(1, 40)` `2D 1706×960 mips=6 f26 mip=1..=5` | **Case B (subresource `CopyTextureRegion`):** copy `src_sub = dst_mip - 1` (`0..=4`) of `(1, 16)` → `dst_mip` (`1..=5`) of `(1, 40)` |
| `488b12f581b37bfc` `CS_Disocclusion` | `reflections` | Depth/normal/motion `(1, 8..40)` | `(1, 48)` `2D 1706×960 f62`; `(1, 56)` `2D 1706×960 f61` | Disocclusion mask generator (leave active by default unless explicitly bypassed; clearing to `0` forces full disocclusion) |
| `34fb51b8a0312e82` `CS_ScreenProbes_TemporalResolve_ReflectiveCaustics` | `gi` | `(1, 8..120)` (probe radiance, depth, history, caustics) | `(1, 128..208)` (9 UAVs: diffuse GI `(1, 176)` f42, caustics `(1, 160)` f42, history/variance/moments) | Multi-output GI resolver (matches `ambient.rs:142` UAV `(1, 176)`); documented here for Phase 4 guide/signal tapping rather than simple single-buffer bypass |
