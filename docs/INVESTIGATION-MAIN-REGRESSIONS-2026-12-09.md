# Main Regression Triage & Preliminary Investigation (2026-12-09)

- **Branch:** `investigate/main-regression-triage` (branched off `origin/main` at `2f9ebc5`, pushed to `fork`)
- **Prepared on:** Headless server (offline source/log/binary/devcoredump forensics; no live gameplay or visual runs performed)
- **Scope:** All 15 open bug/regression/measurement issues filed on `lobomfz/VIctory-xmem` (`#944`–`#959`, excluding feature requests `#943`/`#936`/`#926`/`#925`/`#920`) plus a line-by-line audit of all 21 commits on `main` from `afc60c1` to `2f9ebc5` (including Xmemlauncher `0.2.5`, KB/M + `VICTORY_PROMPTS=auto`, and the 6 merged low-risk PRs `#855`, `#857`, `#859`, `#860`, `#932`, `#854`).
- **Epistemic convention:** Per `AGENTS.md`, every claim not directly observed in attached logs, devcoredumps, binary disassembly, or repository source is marked `[inference]`.

---

## 1. Executive Verdict

### Did the recent merge batch (`6f309b2..2f9ebc5`, 6 PRs + launcher `0.2.5`) regress `main`?
- **The 6 merged PRs (`ee6e54d..2f9ebc5`: `#855`, `#857`, `#859`, `#860`, `#932`, `#854`) caused ZERO of the reported regressions.** Every line of all 6 commits was audited; none touch runtime descriptors/barriers/UM/shaders/input in a way that explains any open crash or hitch.
- **The two most alarming `2f9ebc5` crash reports (`#958` and `#956`: `0xc0000005` in `ntdll.dll`, `read 0x10`) are NOT a Victory regression.** Machine-level PDB symbolication + Wine `ntdll.dll` disassembly proves `#958` (and `[inference]` `#956`) hit upstream Wine's pre-11.20 `RtlWaitOnAddress` / `RtlWakeAddressSingle` `futex_queues` race (fixed in Wine 11.20 commit `81e52628b25`; `#958` ran `GE-Proton11-7` with `VICTORY_NATIVE_INPUT=0`, so zero `callhook` hooks even installed).
- **There ARE real, high-impact bugs and earlier regressions currently live on `main` (`2f9ebc5`) that need immediate fixes on a display-equipped machine:**
  1. **P0 — `#948` (True regression exposed in `10e2c16..b2144a8`):** Once VRAM crosses 84%, `vram_plan_at()` (`host.rs:306-309`) hits a `keep.room == 0` dead zone in `let_go_idle()` (`resource.rs:3771-3961`), abandoning incremental eviction, scanning 200k–410k textures with per-texture `K32QueryWorkingSetEx` syscalls, evicting **0**, stalling `TEXTURES` `RwLock` 55× (`1.08 → 58.99 ms` avg), and eventually saturating VRAM at 94% so cars/tires stay stuck on bright-grey `neutral()`.
  2. **P0 — `#944` (True regression since `0627ba6` defaulted `VICTORY_PAGES=0`):** ~29 s startup stall (`28.3 s` reproduced in `benchmark-016/victory.log`) because `dstorage.rs:1774-1788` (`into_destination()`) lacks a `um::touches_card()` bounce-buffer check, forcing `libdeflate` LZ77 decompression to read back from uncached write-combined PCIe BAR VRAM (`1w` pool) at 7.6–9.0 MB/s.
  3. **P1 — `#955` (Real pre-existing KB/M bug, 2-line fix + live feel test):** `mouse.rs:1090-1113, 1168-1193` (`raw_quiet > 250 ms`) mistakes "user stopped moving mouse for 250 ms" for "`WM_INPUT` unavailable" and re-injects the residual `<= 48 px` `GetCursorPos()` offset into `mousehook::add_motion()` a second time (~95% of camera stops). Also missing non-numpad KB right-stick guidance/bindings (`Left Alt + Mouse` works, `config/native-keys.default.txt:3` comment is stale).
  4. **P1 — `#950`, `#951`, `#954`, `#949` (Real Flatpak launcher / Ubuntu distrobox / Proton discovery blockers, all clean offline-testable fixes):**
     - `#950`: Xmemlauncher Flatpak writes `/run/flatpak/doc/<id>/...` FUSE paths verbatim to `run.conf` (`dialogs.py:28-50`), which fail on the host, while manual host paths fail in-sandbox `readiness.py:986-987`. Secondary bug in `#950`: `meson install` preserves old `libvulkan_radeon.so` mtime (`shutil.copy2`), causing `readiness.py:1060` to report stale Mesa forever even after exit-0 `./setup.sh mesa`.
     - `#951`: On Ubuntu 24.04 Noble (`apt`), `clang-cl` is in `clang-tools`, not `clang` (`install.py:92` maps `"clang-cl"` to `["clang"]`).
     - `#954` + `#949`: `env.sh:21-33` selects 2022 `GE-Proton7-20` ahead of Steam's Proton Experimental with no Win10 DLL compatibility check (`exit 53` = `STATUS_DLL_NOT_FOUND` for `api-ms-win-core-memory-l1-1-6.dll` / `bcryptprimitives.dll`), globs `Proton*` unsorted, and misses AUR `/usr/share/steam/compatibilitytools.d/proton-ge-custom`. Also `PROTON=` must be documented as comment-only in `run.conf.default` (uncommented keys break `menu.rs` and `test_settings_catalog.py`).
  5. **P1 — `#957`, `#946`, `#959` (GPUVM write/read faults & HWRT GFX hang needing live desktop/GPU capture):**
     - `#957` (`fd3fb8f`): `benchmark-020` is a **proven** `TCP` write fault (`PERMISSION_FAULTS: 0x4`, `RW: 1`) hitting read-only `um->zero_bo` via `VICTORY_HIDE_TEX_PAGES` / `um/lazy.rs:want_onward_with` (`skip_live_tex = true`); `benchmark-021..023` are `TCP` write faults (`PERMISSION_FAULTS: 0x5`, `RW: 1`) at `+0x2000_0000_0000` (bit 45) above host Vulkan BOs (needs `RADV_DEBUG=hang,vm` on the bridge save).
     - `#946` (`test` `93727ea`, HWRT downtown pure GFX hang, 0 page faults): Highest code-level suspect is Mesa's `ploc_internal.comp:229-278` O(N) global-sync degeneracy when `hwrt.rs:1012, 1065` feeds `PositionClass::Far` (`|v| > 1e10`, 1.29M vertices in `#946`) into static / `DEMOTE=1` BLAS builds (`aabb_surface_area` produces `NaN` = `2 * Inf * 0`, breaking `encoded_sah <= encoded_min_sah`). Needs devcoredump + `RADV_DEBUG=hang` + `PositionClass::Far` test.
     - `#959` (`2f9ebc5`, RX 7900 XTX stock `run.conf`, pre-existing): Two `SQC (data)` `PERMISSION_FAULTS: 0x3` faults at non-RADV 48-bit VAs (`0x8862_76f1_d000` and `0x002f_0010_0000`). Needs devcoredump / `RADV_DEBUG=hang` + A/B on `VICTORY_RECORDS_VSHARP=0` / `VICTORY_RECORDS_COPY=0`.

---

## 2. Master Triage Matrix (`#944`–`#959`)

| Issue | Reporter | Commit / Branch | Classification | Root Cause Status | Needs Display / GPU? | Recommended Priority |
|---|---|---|---|---|---|---|
| **#948** | `khift363` | `b2144a8` / `fd3fb8f` (`main`) | **Real regression** (`10e2c16..b2144a8` exposed latent eviction bug) | **Confirmed** (`host.rs:306-309`, `resource.rs:3771-3969`, `4940-4947`) | Yes (measured run at VRAM cap) | **P0** |
| **#944** | `arturbac` | `a798fc5` (`main`) | **Real regression** (since `0627ba6` `VICTORY_PAGES=0` default) | **Confirmed** (`dstorage.rs:1774-1788`, `um.rs:1357`) | Yes (startup timing check) | **P0** |
| **#955** | `VisMajor5` | latest (`main`) | **Real bug** (pre-existing `raw_quiet` + KB/M right-stick UX) | **Confirmed** (`mouse.rs:1090-1113, 1168-1193`, `native-keys.default.txt`) | Yes (live aim feel check) | **P1** |
| **#950** | `JustAp4u` | `2f9ebc5` (`main`, launcher `0.2.5`) | **Real Flatpak launcher bug** (+ Mesa mtime readiness bug) | **Confirmed** (`dialogs.py:28-50`, `readiness.py:518-534, 986-987, 1060`, `setup.sh:177-186`) | Flatpak UI test helpful | **P1** |
| **#951** | `XikoCat` | `main` (Ubuntu distrobox) | **Real installer bug** | **Confirmed** (`install.py:92` missing `clang-tools`, `setup.sh:94-97`) | No (offline tests + apt check) | **P1** |
| **#954** | `snu-moe-dee` | `main` (SteamOS) | **Real Proton discovery bug** (`GE-Proton7-20` → exit `53`) | **Confirmed** (`env.sh:21-33`, `run.sh:297`, `window.py:696-701`) | No (shell + launcher tests) | **P1** |
| **#949** | `Benschi99` | `main` (CachyOS AUR) | **Real enhancement / env gap** | **Confirmed** (`env.sh:21-33`, `run.conf.default` header comments) | No (combine with `#954`) | **P1** |
| **#957** | `khift363` | `fd3fb8f` (`main`, pre-KB/M) | **Real GPUVM write fault** (2 distinct signatures at bridge cutscene) | `020` **Confirmed** (`um/lazy.rs:506-516` → `zero_bo`); `021-023` **Bit-45 lead** `[inference]` | Yes (`RADV_DEBUG=hang,vm` + repro) | **P1** |
| **#946** | `Tim-van-Oudheusden` | `93727ea` (`test`, HWRT on) | **Real HWRT GFX hang** (0 page faults, MES/MODE1 reset) | **Strong code suspect** (`hwrt.rs:1065` `Far` verts → `ploc_internal.comp:229-278` NaN SAH) `[inference]` | Yes (RX 7900 XT HWRT + devcoredump) | **P1** |
| **#959** | `kappel79` | `2f9ebc5` (`main`, stock) | **Pre-existing GPUVM read fault** (`SQC (data)` corrupt 48-bit VA) | **Narrowed** (not `b2144a8..2f9ebc5`; needs devcoredump + `VSHARP=0` A/B) `[inference]` | Yes (`RADV_DEBUG=hang` / reporter A/B) | **P1/P2** |
| **#958** | `onewireout` | `2f9ebc5` (`main`, `GE-Proton11-7`) | **Upstream Wine bug** (NOT Victory regression) | **Proven** (Wine `RtlWaitOnAddress` race fixed in Wine 11.20 `81e52628b25`) | No (close/advise GE-Proton11-17+) | **Info / Env guard** |
| **#956** | `Vikingtons` | `2f9ebc5` (`main`, Fedora 45) | **Same signature as #958** (`ntdll.dll+0x3aae8`, `read 0x10`) `[inference]` | **Likely upstream Wine bug** `[inference]`; missing diagnostic `.txt` | Ask reporter for `.txt` + Proton ver | **Needs info** |
| **#953** | `onewireout` | `2f9ebc5` (`main`, RX 6800 XT RT off) | **Pre-existing RT-off GI/exposure** (+ check PR `#937` at 2/3 render) | **Not a recent regression**; needs reporter log + `VICTORY_AMBIENT` test | Ask reporter for log / visual check | **P2** |
| **#945** | `arturbac` | `a798fc5` (`main`, RX 7900 XTX) | **Benchmark report / questions** (`VICTORY_PAGES=1` +20% FPS) | **Explained** (`0627ba6` default + `residency.rs` 90–120 s warm-up) | Informational (consider default later) | **Info** |
| **#947** | `cwkaike-svg` | `4a76151` (`main`, RX 7600 8 GB, ReBAR off) | **Incomplete crash report** (template blank, no `.txt` attached) | Blocked on log; note `1841a8d` (`<=14 GiB` headroom) only on `test` | Ask reporter for `.txt` | **Needs info** |

---

## 3. Recommended Pick-Up Order for the Display-Equipped Agent

Group the work into clean, independent branches off `origin/main` (`2f9ebc5`) so each stage needs minimal measured runs (per `AGENTS.md` §"How a change goes"):

1. **Batch 1 — Quick Non-GPU Blockers (zero gameplay run needed, immediate user relief):**
   - **Branch A (`fix/launcher-portal-clang-proton`):** Fix `#950` (Flatpak portal path resolver + host-side `GAME` check + Mesa `.um-stamp`/ICD check), `#951` (`clang-tools` in `install.py` + `CLANG_CL` fallback), `#954` + `#949` (`env.sh` Win10 DLL compatibility predicate, `sort -rV` for `Proton*`, AUR `proton-ge-custom`, exit-53 hint in `run.sh`, comment-only `PROTON=` in `run.conf.default`, launcher failure toast `Create Report` + Proton check, and optional warning for pre-Wine-11.20 Proton builds per `#958`).
   - Verify offline with `launcher/tests`, `bash -n`, `tools/` shell tests, and Flatpak build + `--smoke`, then ship a launcher Flatpak release (`0.2.6`).
2. **Batch 2 — Confirmed Perf & Input Fixes (1–2 measured/live runs):**
   - **Branch B (`fix/vram-sweep-dstorage-mouse` or split cleanly into 3 focused commits/branches):**
     - `#944`: Add `um::touches_card()` RAM bounce buffer in `dstorage.rs:1774-1790` (`into_destination()`) and evaluate decoupling `use_demand` in `um.rs:1357`. Verify startup time drops from ~29 s to ~1–2 s with `VICTORY_PAGES=0`.
     - `#948`: Fix the `keep.room == 0` dead-zone trap in `resource.rs:3666-3969` + `host.rs:306-309`, replace per-texture `host_wrote()` lock with `host_written_snapshot()`, stop nesting `SWEEP_MEMBERS` inside `TEXTURES.write()` in `Drop for Resource` (`resource.rs:4940-4947`), and bound `backing_gone_raw` / `shrink_held` work. Verify on a long/VRAM-capped run that `let_go_idle` stays low, `TEXTURES` lock wait stays `<5 ms`, and idle textures actually evict before 94%.
     - `#955`: Fix `raw_quiet` in `mouse.rs:1090-1113, 1168-1193` (`state.motion.last_raw.is_none()`), fix `config/native-keys.default.txt:3,66-70`, wire `right_stick_drag` in `VICTORY_KBM_PC=1` (`gameinput.rs:1323-1352`), and optionally add fault-safe reads / pool bounds checks in `mousehook.rs`/`vehicle.rs`/`mapmouse.rs` (proactive hardening from audit). Verify live mouse aim stop + car jumpstart right-stick feel.
3. **Batch 3 — GPU Stability & HWRT Hang Investigations (live desktop/GPU):**
   - **#946 (RX 7900 XT HWRT downtown hang):** Capture devcoredump + `RADV_DEBUG=hang`, and write a quick RX 7900 XT unit test for `ploc_internal.comp` with flat `> 1e20` `PositionClass::Far` triangles (`hwrt.rs:1065`)! If reproduced, clamping/inactivating `Far` vertices (`|v| > 1e10` or `1e18`) or patching Mesa `ploc_internal.comp` will cleanly fix it.
   - **#957 (`TCP` write faults at bridge cutscene):** First fix `um/lazy.rs:506-516` / `draw.rs:2826-2889` for `020` (`PERMISSION_FAULTS: 0x4` writing to read-only `um->zero_bo`), and ask `khift363` for a `RADV_DEBUG=hang,vm` + `VICTORY_HIDE_TEX_PAGES=0` run on the bridge save to unmask the bit-45 (`0xa0...`) fault in `021–023`.
   - **#959 (`SQC (data)` fault on stock `2f9ebc5`):** Ask `kappel79` for a devcoredump / `RADV_DEBUG=hang` and A/B of `VICTORY_RECORDS_VSHARP=0` / `VICTORY_RECORDS_COPY=0` / `VICTORY_SMEM_MITIGATION=1`.

---

## 4. Detailed Findings Per Issue

### 4.1 `#948` — Severe 1s/4s Hitching at VRAM Cap + Snow-White Car Textures (`khift363`)

- **Observed log evidence (`benchmark-016`: `revision.txt = b2144a8`, RX 7900 XTX 24 GB, `VICTORY_PAGES=0`, `VICTORY_TEXTURE_PREWARM_MB=8192`):**
  - Note on commit window: `f31bd1a` (`2026-12-08 03:46`) is an ancestor of `10e2c16` (`2026-12-08 23:55`); `benchmark-016` ran `b2144a8` and `018` ran `fd3fb8f`. The actual behavioral transition window is `10e2c16..b2144a8`.
  - Why VRAM now crosses 84%: `6b68283` (`fix(residency): do not mark descriptor-pinned textures leaving in pool`, `crates/victory-gpu/src/resource.rs`) removed premature `pool::leaving()` calls that had been inflating `coming_back` and artificially keeping `settled = used - coming_back` below 84%, alongside live retention fixes `cc9ff68` and `e081e62`.
  - Exact step-function transition in `benchmark-016/victory.log` at `05:41:21` (10 min into the 33-min run):
    - `05:41:15` (`83.5%` VRAM, `18,587 / 22,251 MB`): `let_go_idle` avg **13.9 ms** (max **22.3 ms**), `picked_textures` `longest_lock_wait_ms[3]` (`TEXTURES` `RwLock`) = **0.33 ms** (`<84%` overall avg **1.08 ms**, max **8.59 ms**, `n=112`).
    - `05:41:21` (`84.5%` VRAM, `18,805 / 22,251 MB`): `let_go_idle` avg jumps to **77.7 → 287.7 ms** (max **421.4 ms**), `unshown` jumps `0 → 7,255 MB` (reaching **8,125 MB** at end), and **`TEXTURES` lock wait jumps 55× to avg 58.99 ms, max 93.31 ms** (`n=276`).
    - Between looks 568 (`84.5%`) and 600 (`87.9%`), `aged` (`LET_GO_FOR[2]`) stays frozen at `219,049` (**0 evicted**) while sweeps take 100–421 ms.
    - Every end-of-run `present timing` hitch (45–162 ms at ~1s/2s/4s intervals) aligns to the millisecond with `shrink_held` / `let_go_idle` timestamps.
    - At `06:04:35.560` (33 min, `20,381 / 21,311 MB = 95.6%`), `benchmark-016` logs `WARN victory_gpu::draw: textures picked by index: the card has no room for more; they wait`.

- **Four compounding defects in source:**
  1. **`keep.room == 0` dead-zone trap (`crates/victory-gpu/src/host.rs:223, 278-316` & `crates/victory-gpu/src/resource.rs:2471-2481, 3666-3961`):**
     - On `>= 16 GiB` cards, `effective_keep_line(budget) = 90%`, so pressure begins at `line - 6 = 84%` (`host.rs:223`).
     - Because 188 texture blocks hold 2.0–2.4 GiB of fragmented free space (`free = 2,359 MiB` in `benchmark-016`), `settled - free` stays below 84% even at 91.6% real VRAM → `vram_plan_at()` (`host.rs:306-309`) sets `back = 192 MiB`, `idle_ms = 4000`, `open = true`, and **`keep.room = 0`** (NOT `u64::MAX`).
     - `let_go_idle()` (`resource.rs:3666`) checks `keep.room == u64::MAX` → **false** → abandons the bounded `PART = 8192` incremental walk (stopping `take_gone_verified` — explaining why the reporter measured faster eviction MiB/s below 84%!).
     - Enters `else if !quiet(open && keep.room == 0)` (`resource.rs:3771-3961`): clones all `sweep_members()` (`BTreeSet<usize>`, 200k–410k entries), walks in 128-item chunks (~3,125 `textures()` locks), locks the **global `HOST_WRITTEN` mutex per texture** (`resource.rs:3794`: `crate::texture::host_wrote(at)`, unlike `move_out`/`shrink_held` which use `host_written_snapshot()`), calls `backing_gone_raw()` on **every candidate** (`resource.rs:3828` → `K32QueryWorkingSetEx` Wine VM syscall per candidate when `VICTORY_PAGES=0`), sorts 350k–410k `Idle` structs (`resource.rs:3839`), finds 0 100%-idle blocks in `block_fates()`, then reaches `if room >= keep.room { break; }` (`resource.rs:3926-3929`) and **breaks on iteration 0, evicting 0** — discarding even the `dead` unmapped textures it just probed!
     - Then `move_out()` (`resource.rs:3954-3959`) clones all 200k–410k `sweep_members()` a second time + takes 3,125 more `textures()` locks. Seeing `went == 0`, line 3960 sets `QUIET.store(3, Relaxed)` → skips 3 ticks → **exact 4-second 250–580 ms hitch**.
  2. **Unconditional 1-second `shrink_held()` (`resource.rs:3962-3969, 3283-3464`):** `shrink_needed` is true on every 1 s tick (even during the 3 `QUIET`-skipped ticks), cloning all 200k–410k `sweep_members()` again + taking 3,125 `textures()` locks → **exact 1-second 50–80 ms hitch**.
  3. **`TEXTURES.write()` → `SWEEP_MEMBERS` lock convoy (`resource.rs:4940-4947, 2201`):** `Drop for Resource` takes `TEXTURES.write()` and nests `sweep_members().remove(&address)` inside it. While `victory-sweep` holds `SWEEP_MEMBERS` to clone 200k–410k nodes (up to 3×/tick) and hammers `textures()` (triggering `textures_drain()` → `TEXTURES.write()`), `picked_textures` and `Drop for Resource` stall behind `TEXTURES` (`58.99 ms` avg wait).
  4. **Snow-white car textures / white-wall tires after 3 hours:** Failing to evict 8+ GB of `sole_idle` copies drives VRAM into the 94% hard admission cap (`draw.rs:4290, 4828-4836`), freezing newly streamed/re-uploaded textures on `neutral()` (`descriptor/host.rs:453-475, 806-873`), which is `0x80` (`0.5` linear → `~0.73` sRGB, explicitly noted at `descriptor/host.rs:780-781` as *"turns dark materials white"*) `[inference for 017/018 external 3h logs; corroborated by benchmark-016 hitting no-room at 33 min with 8,125 MB un-evicted idle copies]`.

- **Concrete fix plan:**
  1. Evict `dead` (`backing_gone_raw`) entries in the pressure branch even when `keep.room == 0`, and when `keep.room == 0 && open` with high real VRAM (`used >= line - 6`), do not abandon bounded incremental unmapped/cold reclamation just to scan 400k entries and evict 0 (either compute a non-zero target room/empty-block budget or continue bounded `PART = 8192` sweeping).
  2. Never run `backing_gone_raw()` (`K32QueryWorkingSetEx`) across all 400k candidates in one sweep: bound probes per tick and only probe entries eligible to be evicted.
  3. Snapshot `host_written_snapshot()` once outside the `let_go_idle()` loop (`resource.rs:3794`).
  4. Un-nest `sweep_members().remove()` from `TEXTURES.write()` in `Drop for Resource` (`resource.rs:4940-4947`), avoid cloning the entire `BTreeSet` 3×/tick (share one snapshot or shard/paginate), and rate-limit / chunk `shrink_held()`.

---

### 4.2 `#944` & `#945` — 29 s Startup Stall with `VICTORY_PAGES=0` + RX 7900 XTX Measurements (`arturbac`)

- **Confirmed 100% in source + `benchmark-016/victory.log` (`05:31:18.546 → 05:31:46.830` = 28.3 s stall):**
  - `benchmark-016/victory.log:118-119, 335-343` reproduces `#944` verbatim on RX 7900 XTX with `VICTORY_PAGES=0`:
    - `write-combined pool backed by contiguous VRAM (2 MiB pages) mb=2199`
    - Five consecutive 5 s `dstorage` reports showing `busy_workers=3.98`, `reading_workers=0.00`, `mb_per_s=7.6–9.0` while `waiting` drains from `3072 → 0` right before the first `victory_gpu::device: a pipeline creation method that is not implemented` warning!
- **Exact root cause:**
  1. In `crates/victory-gpu/src/um.rs:1350-1374`, `VICTORY_PAGES=0` makes `um.paging()` (`um.rs:1023`) return `false` → `use_demand` (`um.rs:1357`) becomes `false` → `static_card` (`um.rs:1359`) becomes `true`, placing the 2,199 MiB `1w` committed pool directly in **uncached write-combined PCIe BAR VRAM** via `um::alias()` (`!um::lazy::bound()`). With `VICTORY_PAGES=1`, `use_demand` is `true` so `1w` starts in cached system RAM (`lazy::bind_committed`).
  2. In `crates/victory-hle/src/modules/dstorage.rs:1768-1907`, `into_bound()` (`1839-1858`) and `into_pages()` (`1886-1907`) both check `window_on_card` / `on_card()` and bounce-buffer through RAM, **but `into_destination()` (`dstorage.rs:1774-1788`, the `!lazy::bound` path used by static VRAM `1w`) has NO `um::touches_card()` check!**
  3. It hands uncached WC PCIe BAR VRAM directly as `out: &mut [u8]` to `libdeflater::Decompressor::zlib_decompress` (`dstorage.rs:1552, 1644`) and `prompts::rewrite(&mut out[..written])` (`1553`). LZ77 sliding-window readbacks + Adler-32 reads from uncached WC VRAM stall all 4 workers at 7.6–9.0 MB/s for 28–29 s while the GPU is idle.
  4. Why `old-main` (`b76b876`) was fast: `5b2585a` added static 2 MiB VRAM pools, `b448675` added `VICTORY_DEMAND_VRAM` gated on `&& um.paging()`, and `0627ba6` defaulted `VICTORY_PAGES=0` — silently disabling `use_demand` and exposing the missing bounce buffer in `dstorage.rs:1774-1788`.
- **Concrete fix plan (`#944`):**
  1. In `crates/victory-hle/src/modules/dstorage.rs:1774-1790` (`into_destination`), when `victory_gpu::um::touches_card(request.destination as usize, len)` is true, decompress/decode (and run `prompts::rewrite`) into a reusable RAM buffer and perform a single sequential WC write copy into `request.destination`.
  2. Evaluate decoupling `use_demand` (`crates/victory-gpu/src/um.rs:1357`) from `pages_requested()` (checking driver `pages_move()` capability instead) so `VICTORY_DEMAND_VRAM=1` behaves as documented in `docs/ARCHITECTURE-PERF.md:4436` even when 64 KiB `VICTORY_PAGES=0`.
- **Answers to `#945` (`arturbac`):**
  - `VICTORY_PAGES=0` was made default in `0627ba6` (`docs/ARCHITECTURE-PERF.md:4436`, `README.md:585`) to eliminate dynamic 64 KiB `anchor_va` GPU stalls and CPU `touch_wait` hitches (especially on <=16–20 GB cards); on 24 GB RX 7900 XTX with `VICTORY_PAGES=1` + `VICTORY_PAGES_SEEN=1`, `um/residency.rs` (`WAVE=5`, `MOST=384` pages/wave ≈ 24 MiB/wave) migrates working-set pools into VRAM over the first 90–150 s, directly explaining the `42.3 → 50.0 fps` climb (`17.1 → 12.4 ms` GPU busy).

---

### 4.3 `#955` — Post-Stop Mouse Jump (~95% of Stops) + Missing KB Right-Stick Binding (`VisMajor5`)

- **Bug A — Post-stop jump along the exact same vector (~95% of stops):**
  - **Exact root cause (`crates/victory-hle/src/modules/gameinput/mouse.rs:641-675, 1090-1113, 1168-1193`):**
    1. `raw_motion()` (`mouse.rs:641-675`) processes `WM_INPUT` relative deltas directly via `mousehook::add_motion(rdx, rdy)` and only calls `recenter(center)` when `|pos.x - center.x| > 48 || |pos.y - center.y| > 48`. Thus whenever the user stops moving, the hidden Win32 cursor sits displaced from `state.center` by up to `(±48, ±48)` px along the final motion vector (~95% of stops; the ~5% clean stops are those that ended right after crossing `±48 px`).
    2. **250 ms after stopping**, `read_native()` (`1168-1193`) and `read_parts()` (`1090-1113`) evaluate `let raw_quiet = state.motion.last_raw.is_none_or(|t| now.duration_since(t) > Duration::from_millis(250));`, mistake "user stopped moving" for "`WM_INPUT` broken", read `GetCursorPos()`, and **inject `(pos - anchor)` into `mousehook::add_motion(dx, dy)` a second time!**
  - **2-line fix:** Change `raw_quiet` at `mouse.rs:1090-1094` and `1168-1172` to `state.motion.last_raw.is_none()` (once `WM_INPUT` has delivered raw packets in the current capture session, never harvest cursor offset as fallback motion; `acquire()` already resets `Capture::default()` on focus changes).
- **Bug B — Right-stick KB binding (car jumpstart / trunk break-in) + mismatched `R` icon:**
  - `prompts.rs:68-71, 94-96, 1033-1034` intentionally leaves Xbox Right Stick icons (`21..=24, 26..=29, 59`) un-redrawn under mouse look while redrawing `X` as PC keycap `R` (`prompts.rs:52`) — hence the different-font `(R)` icon.
  - Holding **`Left Alt` + moving the mouse** already steers the 360° right stick (`gameinput.rs:1136-1142, 1253-1259`, `docs/CONTROLS.md:14`), including inside vehicles.
  - Gaps to fix:
    1. `config/native-keys.default.txt:3` has a stale misleading comment (`# Left Alt / Win frees mouse cursor to Windows.`).
    2. `config/native-keys.default.txt:66-70` only binds `Numpad4/5/6/8` (unavailable on TKL/60%/75% keyboards), and `Numpad4`/`Numpad8` omit `INPUT_SCRIPT_RIGHT_AXIS_X`/`Y` (only `Numpad5`/`Numpad6` include them) `[inference: likely breaks scripted right-stick up/left on keyboard]`.
    3. Under `VICTORY_KBM_PC=1` (`!native_input()`, `gameinput.rs:1323-1352`), holding `Left Alt` sets `right_stick_drag = true` without feeding `wheel_stick` into `base_raw.right_x/y`.

---

### 4.4 `#950` — `Cant start: destination issue` + Stale Mesa Readiness (`JustAp4u`, Xmemlauncher `0.2.5` Flatpak)

- **Root cause A (Flatpak document portal FUSE path):**
  - Diagnostic log (`issue_950_att_0_xmem-diagnostic-20261209-141105.txt:29, 55, 379-382`):
    - `[ok] Game Dump Folder: Found game_scarlett_master.exe in /run/flatpak/doc/CAWFzHnT5GRsTCNtq7V9rQ/game`
    - `run.conf`: `GAME=/run/flatpak/doc/CAWFzHnT5GRsTCNtq7V9rQ/game`
    - `Warm Pipelines`: `no game: write GAME=/path/to/your/dump in ~/Games/VIctory-xmem/run.conf`
  - `launcher/flatpak/io.github.tim_van_oudheusden.Xmemlauncher.json:13` has `--filesystem=host`, which Flatpak excludes from `/var`, `/tmp`, restricted mounts, and Flatseal-restricted paths.
  - `launcher/victory_launcher/ui/dialogs.py:28-50` (`choose_folder`) returns `Path(gfile.get_path())` verbatim from `Gtk.FileDialog.select_folder()` — affecting `prompt_choose_game_dir` (`window.py:370-387`), `prompt_choose_repo` (`window.py:350-369`), and `ask_clone_location` (`dialogs.py:538-542`).
  - Inside the sandbox, `/run/flatpak/doc/...` exists so `window.py:383` accepts it and writes it to `run.conf`; on the host (`flatpak-spawn --host`), `/run/flatpak/doc/...` does not exist so `run.sh:36` fails. Conversely, when the user writes the real host path in `run.conf`, `readiness.py:986-987` runs `Path.is_file()` **inside the Flatpak sandbox**, fails to see the excluded path, and disables Play (`readiness.py:850-851`).
- **Root cause B (Secondary Mesa readiness bug in `#950`):**
  - Diagnostic line 31 shows `[needs-action] Patched Mesa RADV: Mesa source was updated after the last install` even after two exit-0 `Setup mesa` runs (lines 369-377), while `shaders-20261209-210726.log:319` logs `RADV lacks inline image VM waits` (pre-`1615c35` binary).
  - Three code defects:
    1. `meson install` (`minstall.py:343-345, 451`) uses `shutil.copy2` preserving `build/.../libvulkan_radeon.so`'s old `st_mtime` (no `DT_RPATH`, so `fix_rpath` is a no-op). Whenever `deps/mesa/.git/um-stamp` is >2 s newer than `build/.../libvulkan_radeon.so` and `ninja` is a no-op, `readiness.py:1060` stays permanently stale across unlimited exit-0 runs.
    2. `setup.sh:177-185` never verifies `--prefix` on an existing `deps/mesa/build` — a relocated checkout installs into the old prefix and exits `0` `[inference]`.
    3. `readiness.py:518-534` (`find_installed_radv_so`) checks `lib64/` → `lib/x86_64-linux-gnu/` → `lib/` instead of reading `ICD.library_path` from `deps/mesa-inst/share/vulkan/icd.d/radeon_icd.x86_64.json` `[inference]`.
- **Concrete fix plan:**
  1. Resolve `/run/flatpak/doc/<doc_id>/...` in `host.py` via `os.getxattr(path, "user.document-portal.host-path")` → D-Bus `org.freedesktop.portal.Documents.GetHostPaths` → host `flatpak document-info`; wire into `dialogs.py:28-50` and refuse to save unresolved `/run/flatpak/doc/` paths.
  2. Add `host.check_game_dir(game_dir)` (rejecting `/run/flatpak/doc/`, falling back to `flatpak-spawn --host` `[ -f "$p/game_scarlett_master.exe" ]`) and pass `game_dir_valid: bool | None` into pure `readiness.inspect_readiness()` (`readiness.py:959-987`).
  3. In `setup.sh:177-186`, verify `meson` build prefix matches `$deps/mesa-inst` and write `deps/mesa-inst/.um-stamp` after `meson install`; in `readiness.py:518-534, 1052-1062`, read `radeon_icd.x86_64.json` `library_path` and compare `.um-stamp` when present.
  4. Add `exited with code [1-9]` and `no game:` to `_HIGHLIGHT_RE` in `launcher/victory_launcher/core/diagnostics.py:37-43`.

---

### 4.5 `#951` — `clang-cl` Reported Missing in Ubuntu Distrobox (`XikoCat`)

- **Confirmed root cause:**
  - `setup.sh:94-97` checks `command -v clang-cl`; `build.sh:21` hardcodes `CC/CXX_x86_64_pc_windows_msvc=clang-cl`.
  - `launcher/victory_launcher/core/install.py:92` maps `"clang-cl"` under `"apt"` to `["clang"]`. On Ubuntu 24.04 Noble (`llvm-defaults 1:18.0-59~exp2`, visible verbatim in `#951`), `clang` does **not** ship `clang-cl` — Debian/Ubuntu split `clang-cl` into **`clang-tools`** (`clang-tools-18`).
  - Note: `origin/test` commit `d365619` only hardens `tools/sdk.sh` exit code 2 detection; it does not fix `install.py:92` or versioned `clang-cl-18` lookup.
- **Concrete fix plan:**
  1. Change `"apt"` `"clang-cl"` in `launcher/victory_launcher/core/install.py:92` from `["clang"]` to `["clang", "clang-tools"]` + add unit test in `launcher/tests/test_install.py`.
  2. Add versioned `CLANG_CL` discovery (`clang-cl`, then newest `clang-cl-[0-9]*` on `PATH`, then `/usr/lib/llvm-*/bin/clang-cl`) in `setup.sh:94-97` (preserving `clang-cl` in the `for t in ...` list parsed by `test_install.py:26-31`) and `build.sh:21`.

---

### 4.6 `#954` & `#949` — `Translate Shaders exited with code 53` (`snu-moe-dee`) & AUR `proton-ge-custom` (`Benschi99`)

- **Confirmed root causes:**
  1. **`#954` exit code `53` = Windows `STATUS_DLL_NOT_FOUND` (`0xC0000135 & 0xFF == 0x35 == 53`):** `env.sh` launched `GE-Proton7-20` (May 2022, Wine 7.0), which lacks `api-ms-win-core-memory-l1-1-6.dll` (`VirtualAlloc2`) and `bcryptprimitives.dll` (`ProcessPrng`), both directly imported by `victory.exe` (verified via `objdump -p`). `WINEDEBUG=-all` (`run.sh:121`, `env.sh:5`) hid Wine's missing-DLL message.
  2. **`env.sh:21-33` selection flaws:** `GE-Proton*` is already version-sorted (`sort -rV`, `env.sh:22`), so `GE-Proton7-20` was simply the only/newest GE-Proton present — but `"${ge[@]}"` precedes `Proton - Experimental` and `steamapps/common/Proton*` with **no minimum compatibility check**, shadowing modern Steam Protons! Additionally, `"$HOME/.local/share/Steam/steamapps/common"/Proton*` (`env.sh:27`) is **unsorted** (`Proton 7.0` wins over `Proton 9.0`/`10.0`).
  3. **`#949` AUR gap:** `env.sh:21-33` never checks `/usr/share/steam/compatibilitytools.d/proton-ge-custom*` (or `/usr/share/steam/compatibilitytools.d/GE-Proton*`). Note: `proton-cachyos-slr` is currently listed first (`env.sh:24`), so decide explicitly whether `proton-cachyos-slr` stays ahead of `proton-ge-custom`.
  4. **Critical `run.conf.default` constraint (`#949`):** `crates/victory-core/src/menu.rs:27-68` and `launcher/victory_launcher/core/run_conf.py:40-86` parse every **uncommented** `NAME=default` line into the F1 in-game menu and `test_settings_catalog.py`. Document `PROTON=/path/to/proton` strictly as a **comment-only** line in `run.conf.default:1-11` (like `GAME=`), in `run.conf.example`, and in `README.md:84, ~614`.
  5. **Launcher UX (`#954`):** `window.py:696-701` only shows a plain `Adw.Toast` on non-zero exit with no `Create Diagnostic Report` button, and `readiness.py`/`diagnostics.py` do not inspect or report the selected Proton runtime.
- **Concrete fix plan:**
  1. Add a zero-fork `proton_compatible "$cand"` check in `env.sh` requiring `files/bin/wine` plus `api-ms-win-core-memory-l1-1-6.dll` and `bcryptprimitives.dll` in `files/lib{,64}/wine/x86_64-windows/`; add `/usr/share/steam/compatibilitytools.d/{proton-ge-custom*,GE-Proton*}`, `Proton Hotfix`, and `sort -rV` for `steamapps/common/Proton*`; warn clearly if an explicit `PROTON=` or only-found Proton fails the check. Mirror the `sort -rV` + `proton-ge-custom` search in `setup.sh:266` (`step_fsr4`).
  2. In `run.sh:297`, print an explicit hint when `code == 53` (`STATUS_DLL_NOT_FOUND` — outdated Proton or incomplete prefix; set `PROTON=` or re-run with `VERBOSE=1`).
  3. In launcher `window.py:696-701`, attach a `Create Report` action (`win.diagnostic-report`) to non-zero task failure toasts (with extra hint for exit code 53), and add a Proton runtime probe in `host.py`/`readiness.py`/`diagnostics.py` (which can also warn on pre-Wine-11.20 / older GE-Proton11 builds per `#958`).

---

### 4.7 `#958` & `#956` — `ntdll.dll` `0xc0000005` (`read 0x10`) (`onewireout`, `Vikingtons`)

- **Verdict: Proven upstream Wine bug (pre-Wine-11.20 `RtlWaitOnAddress` / `RtlWakeAddressSingle` `futex_queues` race, fixed in Wine 11.20 commit `81e52628b25` on 2026-10-12) — NOT a Victory regression.**
- **Machine-level proof from `#958` (`issue_958_att_0_xmem-diagnostic-20261209-170433.txt`, `2f9ebc5`, `GE-Proton11-7`, `VICTORY_NATIVE_INPUT=0`):**
  - PDB symbolication of `victory.exe` stack trace (`#1..#7` exact match against `victory.pdb`):
    - `#0 ntdll.dll+0x3b228` (`RtlWakeAddressSingle`, via IAT `api-ms-win-core-synch-l1-2-0.dll!WakeByAddressSingle`)
    - `#1 victory.exe+0x3b94b5` → `victory_gpu::list::thin::Recording::run` (`list/thin.rs:330`) → `queue::line_moved` (`queue.rs:63`) → `queue::behind::wake` (`queue/behind.rs:1083`) → `Lane::wake` (`behind.rs:259`) → `Condvar::notify_one()`
    - `#2..#7` → `victory-list-*` worker thread.
  - Disassembly of Wine `ntdll!RtlWakeAddressSingle` matches every register in `#958`:
    - `rbx = 0x6ffffb72a0c8` (`&LANE.work`), `r10 = 0xc` (`(addr >> 4) & 0xff`), `r9 = 0x120` (`0xc * 24`), `r11 = 0x6ffffff68860` (`&futex_queues[0]`), `rcx = 0x6ffffff68980` (`&futex_queues[12].queue`), `rdx = 0x6ffffff68990` (`&futex_queues[12].lock`), `rsi = 0xffffffff` (spinlock `-1`), `rax = 0x0` (NULL corrupted `entry.next`) → `mov 0x10(%rax), %rcx` (`read 0x10`).
  - Why this happens on `GE-Proton11-7` (Sept 2026): before Wine 11.20 `81e52628b25`, `RtlWaitOnAddress`'s unlocked `entry.addr == NULL` pre-check could race with `list_remove(&entry.entry)`, letting a waking thread return and overwrite its stack-allocated `struct futex_entry` (zeroing `entry.next`) while still linked in `futex_queues[hash]`. Verified fixed in Wine 11.23 disassembly (`list_remove` strictly precedes `entry->addr = NULL`).
  - `VICTORY_NATIVE_INPUT=0` in `#958` meant zero `callhook` hooks installed; `watch.rs` VEH, `crash.rs` unwind VEH, and `threads.rs` `TerminateThread` (exit-only) were all ruled out.
  - `#958`'s author already noted the Wine sync bug and updated to `GE-Proton11-17`.
- **`#956` (`Vikingtons`, Fedora 45, `2f9ebc5`, RX 9070 XT, 2/2 repro delivering Phoenix to Brian's garage):**
  - Identical `0xc0000005 at ntdll.dll+0x3aae8 (read 0x10: nothing mapped there)` (shifted offset from a different Proton build; diagnostic `.txt` was not attached).
  - `[inference]` Heavy streaming/cutscene transitions spike `Lane::serve` (`wait_timeout(1 ms)`) vs `victory-list-*` `WakeByAddressSingle` contention, hitting the same pre-11.20 Wine race. Ask Vikingtons to attach `xmem-diagnostic-20261209-165747.txt`, confirm their Proton version, and retest on `GE-Proton11-17+` / Wine `11.20+`.

---

### 4.8 `#957` — 5 Consecutive Crashes at Bridge North of Gellhorn (`khift363`, `fd3fb8f`)

- **Observed facts across all 4 devcoredump archives (`benchmark-020..023`, RX 7900 XTX, `fd3fb8f` — pre-KB/M & pre-6-PRs):**
  - All 4 are `TCP (0x8)` shader **WRITE** faults (`RW: 0x1`), hanging `ME_WAITING_ON_PARTIAL_FLUSH` (`GRBM_STATUS = 0xa840302c`, `DB_CLEAN=1, CB_CLEAN=1`), recovering via soft `Ring gfx_0.0.0 reset succeeded`.
  - VRAM healthy (`~15.3 / 22.0 GB`, `128` texture blocks alive, `0` being emptied, `0` given back — ruling out freed texture blocks and `VICTORY_TEXTURE_ROOM_PERCENT=97`).
  - **Two distinct write-fault signatures:**
    1. **`benchmark-020` (`PERMISSION_FAULTS: 0x4`, `RW: 1` — valid READ-ONLY PTE):**
       - Fault VAs `0x800dd421c000`, `0x800dd4a52000`, `0x800dd40bd000` subtract UM arena base `0x8002_69a0_0000` to title VA `0x0b_6a6b_d000..0x0b_6b05_2000` (9.8 MiB span).
       - **Proven mechanism:** `radv_amdgpu_um_mirror_zero()` (`patches/mesa.patch:2563-2566, 2636-2655`) maps hidden/unmapped UM pages to `um->zero_bo` with `RADEON_FLAG_READ_ONLY`. `VICTORY_HIDE_TEX_PAGES` (`um/lazy.rs:141-163`) leaves `LIVE_TEX`/`TILED_TEX` pages on read-only `zero_bo`. `draw.rs:2826-2835` calls `um::lazy::want_onward(address, Who::Root)`, and `um/lazy.rs:506-516` (`want_onward_with`) only reclaims `is_hidden_tex` on the **first 4 MiB cell**, passing `skip_live_tex = true` beyond 4 MiB (and `root_writes` `draw.rs:2868-2889` only covers `shadow.left(address)` = 4 MiB or `bvh_lengths`). Any shader UAV write crossing >4 MiB or hitting a hidden texture page writes directly to read-only `zero_bo` → `PERMISSION_FAULTS: 0x4`, `RW: 1`.
    2. **`benchmark-021..023` (`PERMISSION_FAULTS: 0x5`, `RW: 1` — unmapped PTE, bit-45 `+0x2000_0000_0000` anomaly):**
       - Fault VAs: `021 = 0xa026_85f6_8000`, `022 = 0xa002_3907_9000 / 0xa002_3905_b000`, `023 = 0xa002_36a3_2000` (persisting across a full system reboot between `022` and `023`, with bit-for-bit identical `CP_PFP_HEADER_DUMP` / `CP_ME_HEADER_DUMP` inside a 24-dw chain IB).
       - Clearing bit 45 (`0x2000_0000_0000`) maps all 3 squarely into active host Vulkan BO VA space (`0x8026_85f6_8000` post-arena, `0x8002_3907_9000` / `0x8002_36a3_2000` pre-arena).
       - Ruled out: freed texture blocks (0 freed), RADV `address_prt_wa_control_bit` (verified bit 46 on GFX11, `nosmemmitigation` active, no sparse buffers), `VSHARP_TEMPLATE` (`dw1_hi=0x0`), direct read-only `VICTORY_BVH_HARDWARE=1`.
       - Every run (`020..023`) logs `Shadow::hole start=0x0 len=4194304 window=true` + `shaders are given memory outside unified memory to write` `0.3–7.6 s` before the fault (`023` also logged `queue::behind: a queue still stood at a wait at a present: it was not met` with `VICTORY_CROSS_QUEUE_JOIN=1`) `[inference: a storage image T# or buffer UAV V# / 64-bit UAV pointer is getting bit 45 set or +0x2000_0000_0000 added; needs RADV_DEBUG=hang,vm to identify the exact shader & BO]`.
- **Next steps:**
  1. Fix/test `VICTORY_HIDE_TEX_PAGES=0` and audit `um/lazy.rs:506-516` (`want_onward_with` for writable root views) to eliminate `020`-class `PERMISSION_FAULTS: 0x4` write faults.
  2. Have `khift363` (or desktop agent on a bridge save) capture **`RADV_DEBUG=hang,vm`** and A/B `VICTORY_HIDE_TEX_PAGES=0`, `VICTORY_CROSS_QUEUE_JOIN=0`, `VICTORY_BVH_HARDWARE=0`, `VICTORY_RECORDS_VSHARP=0`, `VICTORY_SNAPSHOT_UAV_TABLES=0` to pinpoint `021–023`.

---

### 4.9 `#946` — HWRT Downtown Vice City Hang (`Tim-van-Oudheusden`, `test` @ `93727ea`, RX 7900 XT)

- **Observed facts (`issue_946_att_0_xmem-diagnostic-20261209-130600.txt`):**
  - `VICTORY_HW_RT=1`, `VICTORY_HW_RT_REUSE=1`, `VICTORY_HW_RT_DEMOTE=1`, `gamescope`, `RADV_LAZY_L2_WRITEBACK=3`.
  - **Pure GFX hang with ZERO GPUVM page faults:** `ring gfx_0.0.0 timeout (seq 53302026 -> 53302027)` → `MES failed to respond to msg=RESET` → `failed to halt cp gfx` → `MODE1 reset` (`VRAM lost`) → `gamescope` + `gnome-shell` SIGABRT → `image_fence.rs:141` prints `device removed at image publication; 0x887A0005` (symptom of post-MODE1 lost device, not an image-publication bug).
  - All HWRT software loss counters are `0` across `51,007,094` BLAS lookups.
  - **`hardware RT inputs` logged `farther than 1e10: 1,288,651 (both given as they are)`** (`positions with X not a number: 1,000,070`, `only Y or Z not a number: 4,421`).
  - Audited all `origin/main..93727ea` `test`-only commits: none touch HWRT BVH build/refit/traversal or `patches/mesa.patch`.
- **Highest code-level suspect `[inference]` — Mesa `ploc_internal.comp` O(N) global-sync hang on `NaN` AABB surface area:**
  - `crates/victory-gpu/src/hwrt.rs:1012, 1065` passes `PositionClass::Far` (`|v| > 1e10`) vertices unchanged to RADV.
  - Every static (`!ALLOW_UPDATE && !PREFER_FAST_BUILD`) BLAS — including all `VICTORY_HW_RT_DEMOTE=1` rebuilds (`hwrt.rs:8065`) — uses RADV's **`ploc_internal.comp`** (`vk_acceleration_structure.c:231-233`).
  - For a flat/degenerate triangle with `|v| > ~1.3e19`, `aabb_surface_area()` (`deps/mesa/src/vulkan/runtime/bvh/vk_bvh_helpers.h:79-83`) computes `2 * (+Inf) * 0.0 = NaN` (`0x7FC0_0000`).
  - In `deps/mesa/src/vulkan/runtime/bvh/ploc_internal.comp:229-278`: `min_offset` initializes to `INFINITY` (`0x7F80_0000`), and `floatBitsToUint(NaN) > 0x7F80_0000`, so even the equal-area fallback `if (encoded_sah <= encoded_min_sah)` (lines 268-277) **fails**! Only pair `(0, 1)` merges per iteration → `O(log N)` collapses to **`O(N)` full `USE_GLOBAL_SYNC` cross-workgroup spin-barrier iterations**, easily exceeding the 2 s amdgpu timeout and wedging CUs/MES with zero GPUVM faults `[inference]`.
- **Secondary checks:** `encode.comp:111-121` unbounded spin-loop if scratch/offsets desync (`host.rs:2219-2223` `record_joint` adds `BUILD_RTAS` but not `COPY_RTAS`/`EMIT_POSTBUILD` sync bits; `RADV_LAZY_L2_WRITEBACK=3` defers `WB_L2` on imageless AS barriers); environmental co-factors (`gamescope` + 14 Vulkan layers + `gpu-screen-recorder` active 36 s prior + 94% VRAM).
- **Next steps on RX 7900 XT:**
  1. Write a standalone RX 7900 XT test feeding flat `> 1e20` vertices to `BuildRaytracingAccelerationStructure` (`PREFER_FAST_TRACE`, no `ALLOW_UPDATE`) to verify `ploc_internal.comp` O(N) hang directly.
  2. Capture `/sys/class/drm/card1/device/devcoredump/data` + `RADV_DEBUG=hang` on the next downtown HWRT hang, and A/B clamping/inactivating `PositionClass::Far` (`hwrt.rs:1062` & `SANITIZE_HLSL`), `VICTORY_HW_RT_DEMOTE=0`, `RADV_LAZY_L2_WRITEBACK=0`, and direct launch without `gamescope`/`gpu-screen-recorder`.

---

### 4.10 `#959` — `SQC (data)` Page Fault on Stock `main` (`kappel79`, RX 7900 XTX, `2f9ebc5`)

- **Observed facts:** Stock `run.conf` (`GAME=...` only), healthy VRAM (`15.6 / 23.1 GB`, 0 texture blocks freed, 0 canonical slots freed). Two separate sessions 11 min apart hit `SQC (data) (0xa)`, `PERMISSION_FAULTS: 0x3`, `RW: 0x0`, `Ring gfx_0.0.0 reset succeeded`:
  - Session 1 (`17:36:56Z`): `0x0000_8862_76f1_d000` (`+8.38 TiB` above `0x8000_0000_0000`).
  - Session 2 (`17:47:29Z`): `0x0000_002f_0010_0000` (bit 47 = 0, outside RADV `AMDGPU_VA_RANGE_HIGH >= 0x8000_0000_0000`).
- **Deduction:** Neither address can come from a 32-bit OOB offset on a valid BO; the scalar load had a corrupt/non-RADV 48-bit base pointer. Not a `b2144a8..2f9ebc5` regression.
- **Hypotheses `[inference]`:** Unfenced live CPU WC overwrites of `heap_copy` (`records.rs:1550-1637, 2215`) tearing a `V#` or letting a shader read unencoded title words (`words[4]=base, words[5]=len`); unfenced 64 MiB wrap-around ring `records::aside()` (`records.rs:2515`); or `nosmemmitigation` / `RADV_LAZY_L2_WRITEBACK=3` scalar load hazard (also check mesh pipeline `b3737c1b92722775` first bound 0.9 s before Fault #2).
- **Next steps:** Ask `kappel79` for a devcoredump / `RADV_DEBUG=hang` capture and A/B `VICTORY_RECORDS_VSHARP=0`, `VICTORY_RECORDS_COPY=0`, `VICTORY_SMEM_MITIGATION=1`, `RADV_LAZY_L2_WRITEBACK=0`.

---

### 4.11 `#953` (`onewireout` Lighting Bug) & `#947` (`cwkaike-svg` Blank Crash Report)

- **`#953` (RX 6800 XT, RT off, `balanced`, `2/3 render`, `2f9ebc5`):** Not a recent `main` regression (`3046d44`/`#914` don't touch exposure/ambient; `tcc_rb_non_coherent` doesn't apply to Navi 21; `ambient.rs` unchanged since Dec 5). Primarily pre-existing RT-off missing indoor GI bounce + physical auto-exposure (`PS_CalculateExposure`) + `ambient.rs:554-590` screen-space stand-in contrast swings. Worth checking reporter's `victory.log` for `"no stand-in for the indirect light"` / `"no verified opaque reflection target"` at `2/3 render` (possible interaction with open PR `#937` checkerboard ambient UAV selection at `draw.rs:5557-5620`, `[inference]`) and testing `VICTORY_AMBIENT=constant:0.3` or `VICTORY_BVH_BUILDER=1`.
- **`#947` (RX 7600 8 GB, ReBAR Disabled, Xeon E5-2690 v4, 2160×1440, `4a76151`):** Template blank and no `xmem-diagnostic-20261209-130810.txt` attached. Ask reporter for the diagnostic file, describe crash timing, note ReBAR Disabled + 8 GB VRAM at 2160×1440 constraints (`CONSOLE=series-s`, lower res), and consider cherry-picking `1841a8d` (`<= 14 GiB` VRAM headroom scaling) from `origin/test` onto `main`.

---

## 5. Complete Commit Audit (`afc60c1..2f9ebc5`)

Every single commit merged on `main` since `afc60c1` (21 commits) was inspected:

| Commit | Summary | Regression Verdict & Notes |
|---|---|---|
| `5588a21` | `feat(launcher): support a user-selected Nix shell (#938)` | **Safe** (launcher Python only). |
| `73cdd87` | `feat(loader): port callhook` | **Clean** (x86-64 ABI/alignment verified byte-for-byte). Minor hygiene: add `expected.len() == new.len()` check in unused `patch_bytes` (`callhook.rs:217-225`); thunks lack `.pdata` unwind entries. |
| `7db0438` | `feat(hle,gpu): mousehook, mapmouse, vehicle, presenter routing` | **Non-causal for `#958`/`#956`** (disabled when `VICTORY_NATIVE_INPUT=0`). **Proactive hardening needed:** `mousehook::is_radial_wheel_active` (`mousehook.rs:298-378`), `vehicle::seat`/`equipped_weapon_hash` (`vehicle.rs:361-650`), and `mapmouse::is_map_active` (`mapmouse.rs:232-315`) do raw unguarded `read_unaligned` on live title ECS/HUD pointers from the 8 ms poll thread without `safecopy` or pool-capacity bounds checks (`vehicle.rs:467, 543`) — latent `victory.exe` AV risk under `VICTORY_NATIVE_INPUT=1` during entity/HUD teardown `[inference]`. |
| `157b132`, `498a395`, `12a34fb`, `1cf8ef5`, `961702b`, `ba68f8b`, `6492886`, `624b5c2`, `cdc45f7` | KB/M controls, radial wheel pad routing, PC/PS prompts + `VICTORY_PROMPTS=auto` | **Safe** (safe Rust + bounded GDI/SetupDi RAII in `prompts/font.rs` and `hid.rs`; lock ordering in `keyboard_events.rs` verified clean). |
| `4daa8a8`, `4a76151`, `6f309b2` | Shader hash readiness + launcher `0.2.5` (HWRT readiness + HDR warnings) | **Safe** (no game runtime change; note pre-existing Flatpak portal path & Mesa mtime readiness bugs tracked in `#950`). |
| `ee6e54d` | `fix(run): keep stock FidelityFX render scale on Series S` (#855) | **Safe** (`apps/victory/src/run.rs:42-44, 157-167`, Series S startup env only). |
| `0c188c6` | `test(gpu): verify descriptor copies through shader readback` (#857) | **Safe** (`#[cfg(test)]` only). |
| `a2dbf14` | `Fix: Restore the lower launch reserve on small RAM hosts` (#859) | **Safe** (`run.sh:257-262`, `<= 18432 MiB` RAM only). |
| `231cb1d` | `fix(gpu): let the device-loss report see long live allocations` (#860) | **Safe** (`book.rs:151-175`, read-only device-loss reporting only). |
| `615c0fb` | `Perf: Size null descriptor staging to the fill` (#932) | **Safe** (`descriptor/host.rs:2997-3083`, bounds verified; identical for `CBV_SRV_UAV` heap). |
| `2f9ebc5` | `Perf: Honor --jobs during shader cache repair` (#854) | **Safe** (`warm.rs`, `pipeline/known.rs`, offline `warm` only). |
