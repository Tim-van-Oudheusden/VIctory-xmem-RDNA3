# Investigation: Auditing `VictoryArch` for Tree & Shadow Fixes (`unstable`)

- **Branch:** `investigate/trees-shadows-victoryarch` (based on `origin/unstable` at `9971227`)
- **Date:** 2026-12-10
- **Environment:** Headless server (source, git history, and offline analysis only — no AMD GPU/display available for live visual verification; every unmeasured hypothesis is marked `[inference]`).
- **External repos audited:**
  - `https://git.gtahub.st/VictoryArch/VictoryArch-Launcher` (launcher wrapper; points at releases of the engine repo below)
  - `https://git.gtahub.st/VictoryArch/VictoryArch` (head `bdbb14a`, release `VA-2.0.0-P` `185642f`, built on upstream `larp v1.2.2` + VictoryArch patches `9aa2cec..bdbb14a`)
- **Target open issues on `unstable` (`lobomfz/VIctory-xmem#1038`, RX 7900 XT, 2560×1440, FSR 4 Quality `1706×960` render, HWRT on):**
  1. **Issue 1:** Razor-sharp `16×8` render-resolution foliage shadow tile flickering (stationary camera, mangrove foliage near Shoeless Keys bridge railing; reproduced on `main` with `VICTORY_HW_RT=1`; persisted after `0eb13b2`).
  2. **Issue 2:** Distant tree 1-game-frame empty-sky vanish at impostor → 3D handoff (frame `N-1` solid impostor → frame `N` 100% empty sky → frame `N+1` crisp 3D; persisted after `729f79a`).

---

## Executive Summary

1. **`VictoryArch-Launcher` is a thin Tauri installer/launcher**, not where GPU/shader fixes live. Its `baseline.toml` and `allow.toml` download builds of its sibling engine repository **`VictoryArch/VictoryArch`**, which is a fork of upstream `larp v1.2.2` focused primarily on **NVIDIA (32-lane wave)** hardware while also carrying upstream `larp v1.2.2` cross-vendor fixes.
2. **Issue 1 (`16×8` foliage shadow tile flickering):**
   - **VictoryArch's headline tiled-shadow fix (`cd73947` / PR #15 + `a813d79`, `Rule::LanePairs` on 11 `CS_ShadowRenderTiled*` variants, plus `191ecaed66eea3b1.compute.hlsl`) is NVIDIA Wave32-only.** It fixes static `16×16` blocky "staircase" tiles caused by Wave64 → Wave32 half-wave splitting on 32-lane GPUs. On AMD RDNA 3 (`host_max_wave() == 64`), `CS_ShadowRenderTiledCascades*` and `CS_ShadowRenderTiledMisc*` already lower natively as Wave64 (`crates/victory-shader/src/emit/lower.rs:2817-2830`).
   - **Key shader-architecture confirmation from VictoryArch's hand-audited `shaders/replace/a1b20bc47e3c9597.compute.hlsl` (`CS_RTDistantShadowTrace32_Tiled_d6296256_Wrapped`):**
     - `a1b20bc47e3c9597` runs `[WaveSize(32)] [numthreads(32, 1, 1)]` over **exact `16×8` render-resolution tiles** (8×4 lanes × 2×2 pixel quads = `16×8` pixels per wave; `(_75 & 1) << 3` selects top/bottom half of a `16×16` tile, lines 248–249).
     - Each `2×2` quad alternates its traced sub-pixel each frame (`_272 = (y >> 3) + (x >> 3) + frame_index`, lines 259–263).
     - After Site 1 & Site 2, the wave evaluates two **`16×8`-tile-wide wave gates**:
       1. Shadow disagreement across the 32 lanes (`WaveReadLaneFirst(_7785)` + `WaveActiveBallot(shadow != first_lane_shadow)`, lines 963–965, 1009) gates whether the diagonal neighbour pixel (Sites 3 & 4) is traced.
       2. Dynamic-hit / early-out ballot (`WaveActiveBallot(0 != _7786)` + `WaveReadLaneFirst(_14948)`, lines 967–976, 1575–1583) **resets temporal history (`_15872 = 0`) for the entire `16×8` tile** whenever *any* lane in the tile hits a dynamic/swaying caster (checked from Site 1's committed `InstanceContribution + GeometryIndex`, lines 705–733) or hits the `!_330 && !_979` path (line 536).
   - **Concrete HWRT & shader gaps found in `VIctory-xmem` by comparing against `VictoryArch` (directly relevant to Issue 1 `[inference]` and RT shadow correctness):**
     1. **No `ray_valid` guard (`tmin < tmax` and `!any(isnan(origin | dir))`) before `TraceRayInline`** (`crates/victory-shader/src/emit/rayquery.rs:7858` vs `VictoryArch/crates/larp-shader/src/emit/rayquery.rs:199-208` and `a1b20bc47e3c9597.compute.hlsl:631, 791, 1216, 1373`). At sky/canopy depth discontinuities, `rq_tmin = 0.5 * _916` (or `_1101`) vs `rq_tmax = 4096.0 - rq_tmin` can yield `tmin >= tmax` or NaN inputs, which is undefined behavior in DXR 1.1 / RADV `[inference]`.
     2. **Wave-wide branches (`self.x.st.wide`) inside lifted Template B candidate callbacks are never checked or de-widened** (`crates/victory-shader/src/emit/rayquery.rs` never checks `st.wide`, while `crates/victory-shader/src/emit/lower.rs:20165-20170` emits `self.wave_wide(b, when)` for any block in `st.wide`). VictoryArch's `shaders/replace/trace_shadow_rays.hlsli:21-24` explicitly notes that console 32-bit Template B callbacks (e.g. `CS_TraceShadowRays_Eighth` `96cc 0x2A68-0x2A6C`) branch wave-wide on instance owner match assuming a single shared instance per wave; under DXR 1.1 `Proceed()`, lanes hold independent candidates `[inference]`.
     3. **No `SHIFT_STRUCTURE` (`0x80`) validation on heap-picked TLASes (`TlasSource::Heap`)** (`VictoryArch` `d6fd4bf` / upstream `1a4d2dc5` vs `crates/victory-shader/src/emit/rayquery.rs:7741-7752`), which fixes an AMD RDNA 2 world-entry GPUVM fault / `0x887A0006` hang in `CS_TraceShadowRays_*`.
     4. **Unmasked top bits (`0xC0`) in TLAS `D3D12_RAYTRACING_INSTANCE_DESC` flags byte (`d3.y`)** (`crates/victory-gpu/src/hwrt.rs:2046-2115` vs `VictoryArch/crates/larp-gpu/src/hlsl/rt_instances.hlsl:17`: `d3.y &= 0x0FFFFFFFu`). Note: our local Mesa RADV (`deps/mesa/src/amd/vulkan/bvh/bvh_helpers.h:64-98`) checks only the 4 defined Vulkan instance flag bits individually and masks `src & 0xffffff`, so `0xC0` is likely benign on current RADV `[inference]`, but still worth masking as a 1-line hygiene fix.
     5. **No `65535` candidate-loop `Abort()` cap** in `crates/victory-shader/src/emit/rayquery.rs:7884-8162` (safety guard matching console walk pass cap in `a1b20bc47e3c9597.compute.hlsl:641-646`).
     6. **For the `#1038` `VICTORY_HW_RT=0` A/B test (software/inline BVH fallback):** `VIctory-xmem` lacks `FAR_SLACK` (`2 * gamma_3`, Ize JCGT 2013, `VictoryArch` `138445d`) in `crates/victory-shader/src/bvh.rs:230` and `crates/victory-shader/src/emit/intersect.rs:683` (note: on RDNA 3/4 when `host_bvh()` is active, hardware `bvh64IntersectRay` is used instead of inline `bvh_boxes`).
3. **Issue 2 (1-frame distant tree impostor → 3D empty-sky vanish):**
   - **No direct fix exists in `VictoryArch`.** Neither `VictoryArch-Launcher` nor `VictoryArch` has any loader patches for tree LODs, impostor distances, `OctaSLOD`, or `ValidateInst` (`crates/larp-loader/src/` only has watchdog heartbeat/quit, PS5 rumble, and PS5 vehicle R2 trigger notch).
   - `CS_Tree_BatchCull` (`0x55679a0547649d0b`) and `CS_Tree_BatchCull_ImposterOnly` (`0x89d08e561897d4e5`) are listed in VictoryArch's `by_hash/stripped_gone.rs` and `by_hash/idle_lds_reads.rs`, which are Wave32-only fallbacks not used on AMD Wave64.
   - Related streaming/residency work in VictoryArch: `a2f2ddf` (`larp#2231`, landing dropped DirectStorage mip reads as failed when a queue closes so coarse mips don't stick permanently) and `4fa8425` (GPU resource quarantine). Neither explains an exact 1-game-frame empty-sky handoff gap `[inference]`.
4. **High-value bonus cross-vendor (Wave64 + Wave32) fixes found in `VictoryArch` that `VIctory-xmem` is missing:**
   - **Descriptor join after per-lane skip** (`0d2f75b` + `214411c`, upstream `larp#1118`): widens the skip wave-wide (in 1-wave groups) or marks the handle `NonUniformResourceIndex` to eliminate D3D12/Vulkan UB on joined descriptors.
   - **`made_as_float` + `made_as_halves` NaN scrub precision** (`21b5a2b` PR #14 + `29fb3a1`): fixes `NanGuard::RawStore` clobbering packed integer/bitmask/`R9G9B9E5` UAV writes (`0x7FC0_0000`, `0x7FFF_FFFF`, `0x7F80_0000`) globally instead of only the 30 shaders in `cascade_tiles.rs`.
   - **`CB_SHADER_MASK` dense `mrt<n>` color-output routing (`mudface`, `d2334f6` / `larp#3260 + #3261`) + `BOUNDED_SCALAR_READS` (`larp#3259`)**: fixes 221 pixel shaders identically on Wave64 and Wave32 (e.g., `PS_DecorationBlend_1010` declaring `SV_Target0/2/4` and exporting dense `mrt0/1/2`).
   - **Null UAV channel-class matching (`dfd23d1` + `eab4d21`)**: writes `R32_FLOAT` for float/UNORM/SNORM null UAVs and distinguishes raw vs typed null buffer UAVs instead of unconditionally writing `R32_UINT`.
   - **Translator speedups (byte-equal DXIL):** `live_edges` deterministic seed ordering + skipping nested `read_phis` (`d2334f6`, cutting worst-case 3–27 s shader translates) and `Bools::mark`/`rollback` + `FxHash` (`d2334f6`, ~18% faster translation).

---

## Detailed Cross-Reference Matrix (`VictoryArch` vs `VIctory-xmem` `unstable` `9971227`)

### A. Shadow, RT & HWRT Findings (Relevant to `#1038` Issue 1)

| VictoryArch item | Commit / File | Already in `VIctory-xmem`? | AMD Wave64 relevance | Notes & exact local comparison |
| --- | --- | --- | --- | --- |
| `ray_valid` guard (`tmin <= tmax` / `tmin < tmax`, `!isnan(origin/dir)`) before `TraceRayInline` | `larp-shader/src/emit/rayquery.rs:199-208`, `shaders/replace/a1b20bc47e3c9597.compute.hlsl:631,791,1216,1373` | **NO** | **HIGH (all GPUs)** | `crates/victory-shader/src/emit/rayquery.rs:7858` calls `ray_query_trace_inline` unconditionally whenever active. In `a1b20bc47e3c9597`, `rq_tmax = 4096.0 - rq_tmin`; extreme/sky depth or NaN inputs hit DXR 1.1 UB `[inference]`. |
| De-widening wave-wide branches inside lifted Template B candidate callbacks | `shaders/replace/trace_shadow_rays.hlsli:21-24` (documents `96cc 0x2A68-0x2A6C`) | **PARTIAL** (`0eb13b2` fixed `v_readfirstlane` + `NonUniformResourceIndex` only) | **HIGH (all GPUs)** | `crates/victory-shader/src/emit/rayquery.rs` never checks `self.x.st.wide` inside `CallbackKind::Blocks`; `crates/victory-shader/src/emit/lower.rs:20165-20170` emits `self.wave_wide(b, when)` unconditionally if any callback block is in `st.wide` `[inference]`. |
| `SHIFT_STRUCTURE` (`0x80`) check on heap-picked TLAS slots | `d6fd4bf` (upstream `1a4d2dc5`), `larp-gpu/src/descriptor/host.rs`, `trace_shadow_rays.hlsli` | **NO** | **HIGH (AMD RDNA 2 crash fix)** | `crates/victory-shader/src/emit/rayquery.rs:7741-7752` (`TlasSource::Heap`) indexes `ResourceDescriptorHeap[idx]` directly without verifying the slot actually holds a TLAS; on RDNA 2 non-TLAS light-record slots cause GPUVM fault / `0x887A0006`. |
| Mask TLAS instance `Flags` to 4 D3D12 bits (`d3.y &= 0x0FFFFFFFu`) | `larp-gpu/src/hlsl/rt_instances.hlsl:17`, `larp-gpu/src/rt.rs:3962-3966` | **NO** | **LOW on current RADV / good hygiene** | `crates/victory-gpu/src/hwrt.rs:2046-2115` (`REMAP_HLSL`) forwards `d3.y` unmasked (title can set `0xC0` in `+55`). Verified `deps/mesa/src/amd/vulkan/bvh/bvh_helpers.h:64-98` only tests bits `0x1..0x8`, so likely benign on RADV today `[inference]`. |
| Candidate-loop `65535` pass cap (`Abort()`) | `shaders/replace/a1b20bc47e3c9597.compute.hlsl:641-646`, `17829ac71aab4e8d`, `e8c962358d862e3f` | **NO** | **MEDIUM (hang safety)** | `crates/victory-shader/src/emit/rayquery.rs:7884-8162` loops `while (rayQuery_Proceed(rq))` with no candidate cap. |
| Software BVH box test `FAR_SLACK` (`2 * gamma_3 = 3.5762795e-7`) | `138445d` (`larp-shader/src/bvh.rs`, `emit/intersect.rs`) | **NO** | **MEDIUM (`VICTORY_HW_RT=0` / non-`host_bvh` fallback)** | `crates/victory-shader/src/bvh.rs:230` and `emit/intersect.rs:683` use strict `leave >= from` without slab slack; inline software BVH misses ~1 in 1,000 grazing box edges. |
| Tiled shadow `Rule::LanePairs` on 11 `CS_ShadowRenderTiled*` variants + `191ecaed66eea3b1.compute.hlsl` | `cd73947` (PR #15 / `larp d0522978`), `a813d79`, `by_hash/whole.rs` | N/A | **NONE on RDNA 2/3/4 Wave64** | NVIDIA 32-lane-only fix for static `16×16` blocky tiles caused by half-wave splitting (`s_bcnt1_i32_b64`). On AMD (`host_max_wave() == 64`), these shaders run natively as Wave64. |
| `R32_UINT` shadow/raster classifier + cascade SRV lowering | `1903165`, `eae4837`, `11db1ac` | **YES — ours is strictly broader** (`0eb13b2`, `cascade_tiles.rs`) | Covered | `VIctory-xmem` already covers all 30 active build 1.0.2.1 shadow/raster/cascade/misc/RT-distant shaders (vs 3+1 in `VictoryArch`). |
| Per-lane `v_readfirstlane` + `NonUniformResourceIndex` in RT callbacks | `shaders/replace/a1b20bc47e3c9597.compute.hlsl:158-178` etc. | **YES** (`0eb13b2`, `rayquery.rs:1315-1420`, `hwrt_callbacks.rs`) | Covered | Already fixed dynamically for all 25 affected RT shaders. |
| `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES` (`0x200`) | `7e0a7f0` | **YES** (`c68756b0`, `rayquery.rs:435,1604,1905`) | Covered | Already present. |
| Meshlet vertex stride bit 15 winding flip (`swap` / `flip_winding`) | `larp-gpu/src/rt.rs:2624-2625` | **YES** (`crates/victory-gpu/src/hwrt.rs:10337`) | Covered | Already present. |
| `CS_CalcRasterClassificationListCounts` (`eae3498e6553afa8`) rewrite | `e1c8780` (`shaders/replace/eae3498e6553afa8.compute.hlsl`) | N/A (perf rewrite for Wave32) | Low (Wave64 doesn't emulate 64-lane waves via 1700 barriers) | Perf optimization for 32-lane hosts; outputs bit-equal to translated shader. |
| Approximate Wave32 reflection/probe/shadow pass widening (`CS_GenerateShadowMasks`, `CS_IrradianceCache_Shade`, etc.) | `3782be1` (`emit/alike.rs`, `by_hash/whole.rs`) | N/A | **NONE on AMD Wave64** | 32-lane-host-only wave64→wave32 exactness rules. |

### B. Tree, Impostor, Streaming & Residency Findings (Relevant to `#1038` Issue 2)

| VictoryArch item | Commit / File | Already in `VIctory-xmem`? | Relevance to `#1038` Issue 2 | Notes |
| --- | --- | --- | --- | --- |
| Tree LOD / impostor / `OctaSLOD` / `ValidateInst` loader patches | `crates/larp-loader/src/` | N/A | **None found** | `VictoryArch` has zero tree/LOD/impostor loader patches (only watchdog, PS5 rumble, PS5 vehicle R2 trigger notch). |
| `CS_Tree_BatchCull` (`0x55679a0547649d0b`) & `CS_Tree_BatchCull_ImposterOnly` (`0x89d08e561897d4e5`) | `by_hash/stripped_gone.rs:79-80`, `by_hash/idle_lds_reads.rs:46,51` | N/A | **None on AMD Wave64** | Entries apply only to stripped/local-wave 32-lane fallback on NVIDIA. |
| DirectStorage dropped mip reads on closed queue (`larp#2231`) | `a2f2ddf` (`larp-hle/src/modules/dstorage.rs:922-975`) | **NO** (`victory-hle/src/modules/dstorage.rs:1070-1081` just clears `unsubmitted`/`reads`) | **Low for 1-frame empty-sky vanish** `[inference]` (relevant to stuck coarse mips if `victory-gpu` tracks pending mip reads) | Worth auditing if `victory-hle::dstorage` holds any pending completion hooks, though `VIctory-xmem` streams textures through unified memory (`watch`/`residency`) rather than `larp_gpu::mips::landed`. |
| GPU memory quarantine + serial-ID view resolution | `4fa8425` (`quarantine.rs`, `resource.rs`, `descriptor.rs`) | Different design (`3849a09` `REUSED_HEADS` VA-reuse invalidation) | Low for 1-frame vanish `[inference]` | Addresses UAF on freed texture memory, not the impostor → 3D 1-frame visibility gap. |
| `Texture1DArray` SRV `ResourceMinLODClamp` preserved | `d569e10` (`larp-gpu/src/descriptor.rs:725`) | **YES** (`crates/victory-gpu/src/descriptor.rs:814`) | Covered | Already `(false, 1 \| 3 \| 10) => 9` in `shape_of`. |
| `HostHeap::release` dynamic slot race (`larp#1735`) | `289cfcf` (`larp-gpu/src/descriptor/host.rs`) | Different design (`crates/victory-gpu/src/descriptor/host.rs:4673-4687`) | None | `VIctory-xmem`'s `HostHeap::release` does not clear `self.kept` outside the slot lock (it retains `kept[slot]` until overwritten by `keep()`), avoiding the unlock-gap race. |

### C. Cross-Vendor Shader & GPU Correctness Fixes Found in `VictoryArch` (Missing from `VIctory-xmem`)

| Priority | Fix | VictoryArch commit | What it fixes on AMD Wave64 & Wave32 | Where `VIctory-xmem` differs |
| --- | --- | --- | --- | --- |
| **P1** | `ray_valid` guard before `TraceRayInline` | `emit/rayquery.rs:199-208`, `a1b20bc47e3c9597.compute.hlsl:631` | Prevents DXR 1.1 / RADV UB when `tmin >= tmax` or ray origin/dir has NaN (direct candidate for `#1038` Issue 1 `[inference]`). | `crates/victory-shader/src/emit/rayquery.rs:7858` has no guard. |
| **P1** | Audit / handle `st.wide` branches & scalar ops inside lifted Template B callbacks | `shaders/replace/trace_shadow_rays.hlsli:21-24` | Prevents wave-wide owner-match/scalar branches in lifted callbacks from correlating independent per-lane candidates (direct candidate for `#1038` Issue 1 `[inference]`). | `crates/victory-shader/src/emit/rayquery.rs` checks `v_readfirstlane_b32` and `s_load_*`, not `st.wide`. |
| **P1** | `SHIFT_STRUCTURE` (`0x80`) guard on `TlasSource::Heap` | `d6fd4bf` (upstream `1a4d2dc5`) | Fixes AMD RDNA 2 world-entry GPUVM fault / `0x887A0006` in `CS_TraceShadowRays_*` when light record names a non-TLAS heap slot. | `crates/victory-shader/src/emit/rayquery.rs:7741-7752` traces heap slots unchecked. |
| **P1** | Descriptor join after per-lane skip (`larp#1118`) | `0d2f75b` + `214411c` | Eliminates D3D12/Vulkan UB when a scalar descriptor is loaded inside a per-lane skip and joined after it under a uniform handle. | No `joined_alike` / `split_joins` in `crates/victory-shader/src/emit/lower.rs`. |
| **P2** | `made_as_float` + `made_as_halves` NaN scrub precision | `21b5a2b` (PR #14) + `29fb3a1` | Stops `NanGuard::RawStore` from corrupting packed integer/bitmask/`R9G9B9E5` UAV stores (`0x7FC0_0000`, `0x7FFF_FFFF`, `0x7F80_0000`) globally instead of only the 30 `cascade_tiles.rs` shaders. | `crates/victory-shader/src/emit/lower.rs:6827-6848, 18183-18193, 19415`. |
| **P2** | `CB_SHADER_MASK` dense `mrt<n>` color-output routing (`mudface`, `larp#3260 + #3261`) + `BOUNDED_SCALAR_READS` (`larp#3259`) | `d2334f6` (`native.rs`, `lower.rs`, `by_hash/bounded_scalar_reads.rs`) | Fixes 221 pixel shaders identically on Wave64 and Wave32 where sparse `SV_Target`s use dense `mrt0..N-1` exports (e.g., `PS_DecorationBlend_1010` mirror makeup "mudface"). | `crates/victory-shader/src/native.rs` does not read `PS_CB_SHADER_MASK` (`0x13c`). |
| **P2** | Null UAV channel-class matching (`R32_FLOAT` vs `R32_UINT`, raw vs typed) | `dfd23d1` + `eab4d21` | Eliminates D3D12/GBV UAV channel-class mismatch (`FLOAT/UNORM/SNORM` handle vs `R32_UINT` null descriptor). | `crates/victory-gpu/src/descriptor/host.rs:7780-7805` hardcodes `DXGI_FORMAT_R32_UINT`. |
| **P3** | Mask TLAS instance `Flags` (`d3.y &= 0x0FFFFFFFu`) | `larp-gpu/src/hlsl/rt_instances.hlsl:17` | Strips non-D3D12 `0xC0` bits set by `rt_instance_flags_to_d3d12` in `+55`. | `crates/victory-gpu/src/hwrt.rs:2046-2115` leaves `d3.y` untouched. |
| **P3** | Software BVH `FAR_SLACK` (`2 * gamma_3`) | `138445d` (`bvh.rs`, `emit/intersect.rs`) | Stops inline software BVH slab tests from losing ~1 in 1,000 grazing rays on box edges (only relevant when `VICTORY_HW_RT=0` and `!host_bvh()`). | `crates/victory-shader/src/bvh.rs:230` & `emit/intersect.rs:683`. |
| **P3** | `live_edges` seed ordering + `Bools::rollback` + `FxHash` | `d2334f6` (`structure.rs`, `lower.rs`) | Pure translation speedup (byte-equal DXIL; eliminates 3–27 s `live_edges` pathological cases and cuts corpus translate time ~18%). | `crates/victory-shader/src/emit/lower.rs` & `structure.rs`. |

---

## Deep Dive: Why `a1b20bc47e3c9597` (`CS_RTDistantShadowTrace32_Tiled`) Matches `#1038` Issue 1 Geometry

From `VictoryArch/shaders/replace/a1b20bc47e3c9597.compute.hlsl`:

1. **Exact `16×8` render-resolution tile footprint:**
   - `[WaveSize(32)] [numthreads(32, 1, 1)]` (lines 1952–1953).
   - Each thread covers one `2×2` pixel block inside a `16×16` tile:
     - `x_base = tile_x * 16 + ((lane % 8) << 1)` -> spans `16` render-res pixels horizontally (line 248).
     - `y_base = tile_y * 16 + (((lane / 8) % 4) << 1) + ((group_x << 3) & 8)` -> spans `8` render-res pixels vertically, splitting each `16×16` tile into top (`y+0..7`) and bottom (`y+8..15`) **`16×8` halves** (line 249).
2. **Per-frame sub-pixel alternation + tile-wide temporal history reset:**
   - Each frame, `_272 = (y >> 3) + (x >> 3) + frame_index` (line 259) selects a different pixel of each `2×2` quad (`_276`, `_278`), or overrides it to the min/max depth pixel when depth variance in the `2×2` exceeds 2.5% (lines 281–338).
   - After Site 1 (`sceneP`, near TLAS) and Site 2 (`sceneQ`, far TLAS), the wave checks:
     - `WaveActiveBallot(shadow != WaveReadLaneFirst(shadow))` (lines 963–965, 1009): if all 32 lanes agree, skips the diagonal second ray (Sites 3 & 4).
     - `WaveActiveBallot(0 != _7786)` (lines 967–976) -> `WaveReadLaneFirst(_14948)` (lines 1575–1583): if **any** single lane in the `16×8` wave sets `_7786 = 1`, **the entire `16×8` tile sets its output temporal history count to `0` (`_15872 = 0`) and skips temporal reprojection completely**, outputting raw single-frame shadow directly.
3. **Why foliage/sky edges are uniquely vulnerable `[inference]`:**
   - Canopy foliage triggers **both** non-opaque alpha-tested callbacks (`candidate_commits`, lines 115–203) **and** dynamic/swaying object velocity checks (`_4535`, lines 708–733, which set `_7786 = 1`) **and** extreme depth/sky discontinuities (`_687 == 0.0` vs foreground foliage) where `rq_tmin` / `rq_tmax` can become invalid or NaN.
   - If *even one lane* in a `16×8` wave gets a spurious hit/miss or corrupt committed `InstanceContribution`/`GeometryIndex` (from missing `ray_valid` guard, callback branch/commit mismatch, or `c68756b0` eager-attr / shared-handle / `Wave32` edge case), the `16×8` tile flips between temporally blended and raw 1-frame shadow — or flips shadowed↔sunlit across the entire `16×8` tile on consecutive frames as the `2×2` checkerboard alternates `[inference]`.

---

## Concrete Action Plan for a Machine with an AMD GPU + Display

### Step 1: Isolate `#1038` Issue 1 (`16×8` foliage shadow tile flicker) first
1. **Run the A/B matrix at the Shoeless Keys mangrove spot** (no code changes needed yet):
   - `VICTORY_HW_RT=0` (software RT / `host_bvh`) vs `VICTORY_HW_RT=1` (HWRT).
   - If `VICTORY_HW_RT=0` eliminates the `16×8` flicker, the bug is 100% inside our HWRT path (`rayquery.rs` or `hwrt.rs`) `[inference]`.
   - If `VICTORY_HW_RT=1` flickers, also check `VICTORY_HW_RT_WHY=1` during shader translation of `a1b20bc47e3c9597`, `17829ac71aab4e8d`, `e8c962358d862e3f`, `afeea48bbb9913ad`, and `CS_TraceShadowRays_*` to confirm:
     - exact `const_ray_flags` (`ACCEPT_FIRST_HIT_AND_END_SEARCH | CULL_BACK_FACING_TRIANGLES`), `instance_mask` (`0xA0`), `tmin`, `tmax`, `abort_on_commit`, and `divergent_first_lanes` / `divergent_desc_loads` counts for every site;
     - whether any block inside a lifted callback is in `st.wide`!
   - Also check whether `VICTORY_HW_RT=1` with `c68756b0` reverted (specifically shared `RayQuery` handle + eager attrs + Wave32 switch) changes the flicker `[inference]`.
2. **Test the top targeted HWRT fixes from this audit (single small patch):**
   - Add `ray_valid` (`pred::OLT` `tmin < tmax` and `pred::ORD` on `origin[0..3]` & `dir[0..3]`) guard in `crates/victory-shader/src/emit/rayquery.rs::emit_ray_query` (skipping `TraceRayInline` + `Proceed` and returning miss / pre-loop live-outs when invalid, matching `VictoryArch/crates/larp-shader/src/emit/rayquery.rs:199-208` and `a1b20bc47e3c9597.compute.hlsl:631`).
   - Check and fix any `self.x.st.wide` block inside lifted `CallbackKind::Blocks` in `crates/victory-shader/src/emit/rayquery.rs` / `lower.rs`.
   - Add `d3.y &= 0x0FFFFFFFu;` to `REMAP_HLSL` in `crates/victory-gpu/src/hwrt.rs:2058`.
   - Check if `CS_RTDistantShadowTraceLeakPlug32_Tiled` (`e8c962358d862e3f`) has any wave-stack register (`v12`, `v29` — see `VictoryArch/shaders/replace/e8c962358d862e3f.compute.hlsl:36-47`) that leaks an uninitialized or wrong value on lanes outside `active_mask` `[inference]`.
3. **If `VICTORY_HW_RT=0` still flickers** (meaning the flicker is in `CS_ShadowRenderTiledCascades*` or `CS_RTDistantShadowTrace*` non-HWRT logic):
   - Use `VictoryArch`'s diagnostic approach (compute dispatch replay / `LARP_RECORD`-style single-pass capture) or inspect the translated DXIL of `a1b20bc47e3c9597` and `be6ce5d849d51127` / `922e1d0ee1e19a85` directly against `VictoryArch/shaders/replace/a1b20bc47e3c9597.compute.hlsl` and `191ecaed66eea3b1.compute.hlsl`.

### Step 2: Port High-Value Cross-Vendor Correctness Fixes from `VictoryArch` (independent of `#1038`)
1. `SHIFT_STRUCTURE` (`0x80`) guard on `TlasSource::Heap` (`d6fd4bf` / upstream `1a4d2dc5`) — protects RDNA 2 users from world-entry `0x887A0006` crashes.
2. Descriptor join after per-lane skip (`0d2f75b` + `214411c`, upstream `larp#1118`).
3. `made_as_float` + `made_as_halves` NaN scrub (`21b5a2b` PR #14 + `29fb3a1`).
4. `CB_SHADER_MASK` dense `mrt<n>` color-output routing (`d2334f6` / `larp#3260 + #3261`) + `BOUNDED_SCALAR_READS` (`larp#3259`).
5. Null UAV channel-class matching (`dfd23d1` + `eab4d21`).
6. Software BVH `FAR_SLACK` (`138445d`) if `VICTORY_HW_RT=0` is used.

### Step 3: `#1038` Issue 2 (1-frame distant tree impostor → 3D vanish)
- Since `VictoryArch` has no tree LOD/impostor patches, continue the title-binary / GPU visibility investigation outlined in `#1038`:
  1. Trace the CPU writer of the 76-byte GPU imposter arch buffer `[s4+800]` (matching the `729f79a` LOD table extension so impostors stay visible until 3D is resident/visible).
  2. Check `[entity+0x130]` (`s58`) / `[batch+0x14]` / parent SLOD `type 0x08` (`fn_0d34dd0` / `OctaSLOD`).
  3. Check the 2-pass HiZ visibility bitmask `[batch+0x300]` (`ValidateInst` / `ValidateInstInv`), where a freshly promoted 3D tree batch may fail pass-1 HiZ for 1 frame before pass-2 populates `[batch+0x300]` `[inference]`.

---

## Provenance & Attribution Notes

If any code from `VictoryArch` (`https://git.gtahub.st/VictoryArch/VictoryArch`, GPL-3.0-or-later) or upstream `larp` (`v1.2.2`, GPL-3.0-or-later) is ported in follow-up commits, keep commit attribution and `-x`/provenance notes matching the original authors (`VictoryArch`, `Arno`, `Kal0s-design`, `owsware`, `Sanjeev Kumar`, `unluckiestly`, `aptenstudio`, `c4k3ss`, `gamingwithhomie`, and upstream `larp` PR numbers).

---

## Implemented on this branch (`investigate/trees-shadows-victoryarch`)

The following offline-verifiable fixes from this audit have been implemented on `investigate/trees-shadows-victoryarch` (translator cache key bumped: `FORK_TRANSLATOR_REVISION` `17 -> 18`):

1. **HWRT ray-query, callback, heap-TLAS, and instance-flag safety (`crates/victory-shader`, `crates/victory-gpu`):**
   - `ray_valid` + `safe_tmin` guard before `dx.op.rayQuery_TraceRayInline` in `crates/victory-shader/src/emit/rayquery.rs`: skips traversal and returns a clean miss (`CommittedHitSentinel = 0`, `CommittedRayT = tmax`, unchanged accumulators) when `safe_tmin >= tmax`, `tmin`/`tmax` or any `origin`/`dir` component is NaN, or a dynamic heap TLAS slot fails validation; clamps ordered negative `tmin` to `0.0` while preserving separate inactive-lane `active_mask` pre-loop state.
   - `65,535` (`0xFFFF`) candidate-callback pass cap calling `ray_query_abort` in `emit_ray_query` when `q.callback.is_some()`.
   - De-widened `st.wide` / `st.helped` branches inside `self.rq.callback_blocks` (`crates/victory-shader/src/emit/lower.rs::exit_with_sample_coverage`) so lifted candidate callbacks never force wave-wide or quad-wide branch decisions across lanes with independent candidates `[inference: direct candidate for #1038 Issue 1 16×8 foliage shadow tile flickering]`.
   - Heap-TLAS structure validation (after `VictoryArch` `d6fd4bf` / Arno): reserves `VIEW_STRUCTURE` (`1 << 28`) in the heap strides/flags table (`VIEW_STRIDE_BITS = (1 << 28) - 1`), tracks it continuously via `HostHeap::note_tlas_slot` / `set_structure_flag` / `keep_inner`, and reads it via a dedicated lightweight root SRV `SLOT_VIEW_FLAGS` (`t251`, `draw.rs::heap_view_flags`) without triggering `heap_buffer_pass` or `tiles::BY_INDEX`.
   - Masks non-D3D12 instance flag bits (`d3.y &= 0x0FFFFFFFu;`) in `REMAP_HLSL` (`crates/victory-gpu/src/hwrt.rs`, after `VictoryArch` `rt_instances.hlsl`).
2. **Software BVH grazing-ray fix (`crates/victory-shader`, ported from `VictoryArch` `138445d`):**
   - Adds `FAR_SLACK = 3.576_279_5e-7` (`2 * gamma_3`, Ize JCGT 2013) to `emit/intersect.rs::bvh_boxes` and its CPU model `bvh.rs::boxes`, plus grazing-ray unit tests.
3. **Dense `CB_SHADER_MASK` pixel color-output routing (`crates/victory-shader`, ported from `VictoryArch` `d2334f6` / `larp#3260 + #3261`):**
   - Parses `PS_CB_SHADER_MASK` (`0x13c` in FSSM, `r(9)` in FSPX) into `StageIo::Ps.cb_shader_mask` and routes `Target::Color(n)` through `color_outputs()` when exports are densely packed `mrt0..mrt<N-1>` across enabled targets, plus `color_output_tests`.
4. **Null UAV channel-class & raw-buffer matching (`crates/victory-gpu`, ported from `VictoryArch` `eab4d21` / Kal0s-design + `dfd23d1` / Sanjeev Kumar):**
   - Matches null UAV buffer mode (`R32_TYPELESS` + `D3D12_BUFFER_UAV_FLAG_RAW` for raw/structured/undescribed views) and channel class (`R32_FLOAT` for float/UNORM/SNORM/depth/typeless views, `R32_UINT` for integer/unknown/BC views) in `crates/victory-gpu/src/descriptor/host.rs`, plus unit tests.

### Offline verification completed on headless server
- Native Linux portable Rust test suites: `victory-core` (45/45), `victory-formats` (85/85), `victory-game` (4/4), `victory-pe` (32/32), `victory-pipeline` (7/7), `victory-shader` (328/328) — **0 failures**.
- Shell syntax (`bash -n`) and `launcher/tests` (109/109) — **0 failures**.
- Windows MSVC release cross-builds (`x86_64-pc-windows-msvc`): `victory` binary + `victory-gpu`, `victory-hle`, `victory-loader`, and `victory` bin test executables all compiled and linked with **0 new warnings**.

### Next steps for the GPU / display machine
1. Check out `investigate/trees-shadows-victoryarch`, rebuild (`PKG=victory ./build.sh build`), and run Wine unit tests (`victory_gpu`, `victory_hle`, `victory_loader` — including the new null-UAV and `REMAP_HLSL` tests).
2. Because `FORK_TRANSLATOR_REVISION` bumped `17 -> 18`, re-translate and re-warm shaders before playtesting:
   ```sh
   ./run.sh shaders && ./run.sh warm
   ```
3. Visually verify `#1038` Issue 1 (Shoeless Keys foliage shadow `16×8` tile flickering) with `VICTORY_HW_RT=1` and A/B test `VICTORY_HW_RT=0` (software BVH with `FAR_SLACK`). Also check whether `PS_DecorationBlend_*` (mirror makeup) renders cleanly.
4. For `#1038` Issue 2 (1-frame distant tree impostor -> 3D vanish), continue the title-binary / GPU visibility investigation in Step 3 above.
