"""Setup, driver, prefix, binary (`victory.source`), and cache freshness checks (pure stdlib).

Inspects a VIctory-xmem checkout completely read-only during `inspect_readiness()` so
both normal startup/refresh AND after a git pull or one-commit revert the launcher knows
precisely which setup/build/cache steps need to run again:
- `sdk` (`deps/msvc/VC`, `XWIN` pin)
- `dlls` (`deps/dxc/dxil.dll`, `deps/dxgi.dll`, `deps/d3dcompiler_47.dll` SHA-256)
- `mesa` (`deps/mesa-inst` ICD + `libvulkan_radeon.so`, `deps/mesa/.git/um-stamp` vs
  `MESA` + `patches/mesa*.patch`, and `RADV_BUILD_ID` vs `intro-buildoptions.json`)
- `vkd3d` (`deps/vkd3d/.git/um-stamp` vs `VKD3D` + `patches/vkd3d*.patch`, installed DLLs)
- `prefix` (`local/prefix` Wine prefix + `system32` DLL sync against `deps/`)
- `fsr4` (`deps/fsr4/` DLL presence + SHA-256 vs `FSR4`/`FSR4_FG`/`FSR4_DRIVER` pins)
- `build` (`victory.exe` + `victory.source` vs git `HEAD` source id)
- `shaders` (translated shaders + translator revision constants)
- `warm` (warmed pipelines + `SHADOW_REVISION`/`DESCRIPTOR_ABI`/`RADV_BUILD_ID`)
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import time
from collections.abc import Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path

from victory_launcher.core.cache_status import CacheReport, inspect_cache
from victory_launcher.core.run_conf import RunConfDocument


class StepStatus(Enum):
    """Readiness state for one setup/prepare milestone."""

    OK = "ok"
    NEEDS_ACTION = "needs-action"
    OPTIONAL = "optional"
    WARNING = "warning"


@dataclass(frozen=True)
class ReadinessItem:
    """One row of the Setup & Readiness checklist."""

    step_id: str
    title: str
    status: StepStatus
    summary: str
    action_label: str = ""


@dataclass(frozen=True)
class BinaryStatus:
    """Status of `victory.exe` and its `victory.source` hash against git HEAD."""

    exe_path: Path | None
    profile: str
    built_source_id: str
    expected_source_id: str

    @property
    def exists(self) -> bool:
        return self.exe_path is not None and self.exe_path.is_file()

    @property
    def is_stale(self) -> bool:
        if not self.exists:
            return False
        if not self.expected_source_id:
            return False
        return self.built_source_id != self.expected_source_id


@dataclass(frozen=True)
class SetupPins:
    """Pinned versions and hashes parsed from `<repo>/setup.sh`."""

    has_setup_sh: bool = False
    mesa_ref: str = ""
    radv_build_id: str = ""
    radv_compiler_hash: str = ""
    vkd3d_ref: str = ""
    xwin_sha256: str = ""
    dxc_sha256: str = ""
    dxvk_sha256: str = ""
    d3dcompiler_sha256: str = ""
    fsr4_sha256: str = ""
    fsr4_fg_sha256: str = ""
    fsr4_driver_sha256: str = ""


@dataclass(frozen=True)
class CacheRevisions:
    """Shader & pipeline revision markers parsed from the current checkout."""

    translator_version: str = ""
    fork_translator_revision: str = ""
    records_revision: str = ""
    shadow_revision: str = ""
    descriptor_abi: str = ""
    radv_build_id: str = ""

    @property
    def shader_key(self) -> str:
        if not (self.translator_version or self.fork_translator_revision or self.records_revision):
            return ""
        return f"t{self.translator_version}-f{self.fork_translator_revision}-r{self.records_revision}"

    @property
    def pipeline_key(self) -> str:
        if not (self.shader_key or self.shadow_revision or self.descriptor_abi or self.radv_build_id):
            return ""
        return f"{self.shader_key}|s{self.shadow_revision}|d{self.descriptor_abi}|m{self.radv_build_id}"


@dataclass
class LauncherCacheStamps:
    """Lightweight stamps stored in `<repo>/local/cache/.xmemlauncher-stamps.json`."""

    known_shader_keys: list[str] = field(default_factory=list)
    last_shader_key: str = ""
    known_pipeline_folders: dict[str, str] = field(default_factory=dict)
    last_pipeline_key: str = ""
    pending_setup_steps: dict[str, float] = field(default_factory=dict)
    checkout_changed_at: float = 0.0


_ARRAY_PIN_RE = re.compile(r"^([A-Z0-9_]+)=\(([^)]*)\)", re.MULTILINE)
_TRANSLATOR_VER_RE = re.compile(r"pub\s+const\s+TRANSLATOR_VERSION\s*:\s*u32\s*=\s*(\d+)")
_FORK_REV_RE = re.compile(r"pub\s+const\s+FORK_TRANSLATOR_REVISION\s*:\s*u32\s*=\s*(\d+)")
_RECORDS_REV_RE = re.compile(r"pub\s+const\s+RECORDS_REVISION\s*:\s*u32\s*=\s*(\d+)")
_SHADOW_REV_RE = re.compile(r'pub\s+const\s+SHADOW_REVISION\s*:\s*&str\s*=\s*"([^"]+)"')
_DESC_ABI_RE = re.compile(r"const\s+DESCRIPTOR_ABI\s*:\s*u32\s*=\s*(\d+)")

STAMPS_REL = Path("local") / "cache" / ".xmemlauncher-stamps.json"


def _file_sha256(path: Path) -> str:
    h = hashlib.sha256()
    try:
        with path.open("rb") as fh:
            for chunk in iter(lambda: fh.read(262144), b""):
                h.update(chunk)
    except OSError:
        return ""
    return h.hexdigest()


def _safe_mtime(path: Path) -> float:
    try:
        return path.stat().st_mtime
    except OSError:
        return 0.0


def _newest_glob_mtime(directory: Path, pattern: str) -> float:
    if not directory.is_dir():
        return 0.0
    newest = 0.0
    try:
        for entry in directory.glob(pattern):
            mt = _safe_mtime(entry)
            if mt > newest:
                newest = mt
    except OSError:
        return 0.0
    return newest


def parse_setup_pins(repo: Path) -> SetupPins:
    """Parse pinned dependency refs and SHA-256 hashes from `<repo>/setup.sh`."""
    setup_sh = repo / "setup.sh"
    if not setup_sh.is_file():
        return SetupPins(has_setup_sh=False)
    try:
        text = setup_sh.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return SetupPins(has_setup_sh=False)

    arrays: dict[str, list[str]] = {}
    for m in _ARRAY_PIN_RE.finditer(text):
        key = m.group(1)
        tokens = [tok.strip().strip("'\"") for tok in m.group(2).split() if tok.strip()]
        arrays[key] = tokens

    def _tok(name: str, idx: int) -> str:
        vals = arrays.get(name, [])
        return vals[idx] if idx < len(vals) else ""

    return SetupPins(
        has_setup_sh=True,
        mesa_ref=_tok("MESA", 1),
        radv_build_id=_tok("RADV_BUILD_ID", 0),
        radv_compiler_hash=_tok("RADV_BUILD_ID", 1),
        vkd3d_ref=_tok("VKD3D", 1),
        xwin_sha256=_tok("XWIN", 1),
        dxc_sha256=_tok("DXC", 1),
        dxvk_sha256=_tok("DXVK", 1),
        d3dcompiler_sha256=_tok("D3DCOMPILER", 1),
        fsr4_sha256=_tok("FSR4", 1),
        fsr4_fg_sha256=_tok("FSR4_FG", 1),
        fsr4_driver_sha256=_tok("FSR4_DRIVER", 1),
    )


def compute_patch_stamp(repo: Path, name: str, ref: str) -> str:
    """Compute the exact `setup.sh::source_of` `um-stamp` string for `mesa` or `vkd3d`."""
    patches_dir = repo / "patches"
    main_patch = patches_dir / f"{name}.patch"
    if not ref or not main_patch.is_file():
        return ""
    files = [main_patch, *sorted(patches_dir.glob(f"{name}.*.patch"))]
    h = hashlib.sha256()
    try:
        for p in files:
            h.update(p.read_bytes())
    except OSError:
        return ""
    return f"{ref} {h.hexdigest()}  -"


def read_radv_build_id_from_mesa_build(repo: Path) -> str:
    """Read the configured `-Dradv-build-id` from `deps/mesa/build/meson-info/intro-buildoptions.json`."""
    intro = repo / "deps" / "mesa" / "build" / "meson-info" / "intro-buildoptions.json"
    if not intro.is_file():
        return ""
    try:
        data = json.loads(intro.read_text(encoding="utf-8", errors="replace"))
    except (OSError, json.JSONDecodeError):
        return ""
    if not isinstance(data, list):
        return ""
    for opt in data:
        if isinstance(opt, dict) and opt.get("name") == "radv-build-id":
            return str(opt.get("value", "") or "").strip()
    return ""


def find_installed_radv_so(repo: Path) -> Path | None:
    """Locate the installed `libvulkan_radeon.so` inside `deps/mesa-inst/`."""
    mesa_inst = repo / "deps" / "mesa-inst"
    if not mesa_inst.is_dir():
        return None
    for rel in (
        Path("lib64") / "libvulkan_radeon.so",
        Path("lib") / "x86_64-linux-gnu" / "libvulkan_radeon.so",
        Path("lib") / "libvulkan_radeon.so",
    ):
        cand = mesa_inst / rel
        if cand.is_file():
            return cand
    for cand in mesa_inst.glob("lib*/**/libvulkan_radeon.so"):
        if cand.is_file():
            return cand
    return None


def parse_cache_revisions(repo: Path, pins: SetupPins | None = None) -> CacheRevisions:
    """Parse translator and pipeline cache revision constants from the checked-out source."""
    setup_pins = pins if pins is not None else parse_setup_pins(repo)

    def _find(rel: Path, pat: re.Pattern[str]) -> str:
        p = repo / rel
        if not p.is_file():
            return ""
        try:
            text = p.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return ""
        m = pat.search(text)
        return m.group(1) if m else ""

    return CacheRevisions(
        translator_version=_find(Path("crates/victory-shader/src/lib.rs"), _TRANSLATOR_VER_RE),
        fork_translator_revision=_find(Path("crates/victory-shader/src/fork.rs"), _FORK_REV_RE),
        records_revision=_find(Path("crates/victory-shader/src/emit/shader.rs"), _RECORDS_REV_RE),
        shadow_revision=_find(Path("crates/victory-gpu/src/pipeline/known.rs"), _SHADOW_REV_RE),
        descriptor_abi=_find(Path("crates/victory-gpu/src/pipeline/known.rs"), _DESC_ABI_RE),
        radv_build_id=setup_pins.radv_build_id,
    )


def load_cache_stamps(repo: Path) -> LauncherCacheStamps:
    """Read `<repo>/local/cache/.xmemlauncher-stamps.json` (never writes)."""
    path = repo / STAMPS_REL
    if not path.is_file():
        return LauncherCacheStamps()
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return LauncherCacheStamps()
    if not isinstance(raw, dict):
        return LauncherCacheStamps()
    known_shaders = [str(s) for s in raw.get("known_shader_keys", []) if str(s)]
    raw_pipes = raw.get("known_pipeline_folders")
    known_pipes = (
        {str(k): str(v) for k, v in raw_pipes.items() if str(k) and str(v)}
        if isinstance(raw_pipes, dict)
        else {}
    )
    raw_pending = raw.get("pending_setup_steps")
    pending: dict[str, float] = {}
    if isinstance(raw_pending, dict):
        for k, v in raw_pending.items():
            try:
                pending[str(k)] = float(v)
            except (TypeError, ValueError):
                continue
    try:
        changed_at = float(raw.get("checkout_changed_at", 0.0) or 0.0)
    except (TypeError, ValueError):
        changed_at = 0.0
    return LauncherCacheStamps(
        known_shader_keys=known_shaders,
        last_shader_key=str(raw.get("last_shader_key", "") or ""),
        known_pipeline_folders=known_pipes,
        last_pipeline_key=str(raw.get("last_pipeline_key", "") or ""),
        pending_setup_steps=pending,
        checkout_changed_at=changed_at,
    )


def save_cache_stamps(repo: Path, stamps: LauncherCacheStamps) -> None:
    """Atomically write `<repo>/local/cache/.xmemlauncher-stamps.json`."""
    path = repo / STAMPS_REL
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        payload = {
            "known_shader_keys": stamps.known_shader_keys[-24:],
            "last_shader_key": stamps.last_shader_key,
            "known_pipeline_folders": dict(stamps.known_pipeline_folders),
            "last_pipeline_key": stamps.last_pipeline_key,
            "pending_setup_steps": dict(stamps.pending_setup_steps),
            "checkout_changed_at": stamps.checkout_changed_at,
        }
        tmp = path.with_suffix(".json.tmp")
        tmp.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
        os.replace(tmp, path)
    except OSError:
        return


def snapshot_stamps_before_checkout(
    repo: Path,
    readiness: ReadinessReport | None,
    *,
    predicted_steps: Sequence[str] = (),
    now: float | None = None,
) -> None:
    """Record currently-valid cache revisions and checkout timestamp before revert/return/pull."""
    ts = time.time() if now is None else now
    stamps = load_cache_stamps(repo)
    pins = parse_setup_pins(repo)
    revs = parse_cache_revisions(repo, pins)

    if readiness is not None:
        if readiness.cache.shaders_translated and not readiness.shaders_stale and revs.shader_key:
            if revs.shader_key not in stamps.known_shader_keys:
                stamps.known_shader_keys.append(revs.shader_key)
            stamps.last_shader_key = revs.shader_key
        active = readiness.cache.active_folder
        if (
            readiness.cache.pipelines_warmed
            and active is not None
            and not readiness.warm_stale
            and not readiness.mesa_stale
            and revs.pipeline_key
        ):
            stamps.known_pipeline_folders[revs.pipeline_key] = active.name
            stamps.last_pipeline_key = revs.pipeline_key

    stamps.checkout_changed_at = ts
    # Track download-pin steps whose archives are deleted after extraction (sdk, dlls).
    for step in predicted_steps:
        if step in ("sdk", "dlls"):
            stamps.pending_setup_steps[step] = ts
    save_cache_stamps(repo, stamps)


def record_completed_step_stamp(repo: Path, step_id: str, cache: CacheReport | None = None) -> None:
    """Update stamps after a setup/shader/warm step finishes with exit code 0."""
    stamps = load_cache_stamps(repo)
    pins = parse_setup_pins(repo)
    revs = parse_cache_revisions(repo, pins)

    if step_id == "setup":
        for s in ("sdk", "dlls", "mesa", "vkd3d", "prefix"):
            stamps.pending_setup_steps.pop(s, None)
    else:
        stamps.pending_setup_steps.pop(step_id, None)

    if step_id == "shaders" and revs.shader_key:
        if revs.shader_key not in stamps.known_shader_keys:
            stamps.known_shader_keys.append(revs.shader_key)
        stamps.last_shader_key = revs.shader_key
    elif step_id == "warm" and revs.pipeline_key:
        report = cache if cache is not None else inspect_cache(repo)
        if report.active_folder is not None and report.active_folder.pso_count > 0:
            stamps.known_pipeline_folders[revs.pipeline_key] = report.active_folder.name
            stamps.last_pipeline_key = revs.pipeline_key

    save_cache_stamps(repo, stamps)


@dataclass(frozen=True)
class ReadinessReport:
    """Complete operational readiness & setup staleness state of a VIctory-xmem checkout."""

    repo: Path
    game_dir: str
    game_dir_valid: bool
    mesa_icd_exists: bool
    msvc_sdk_exists: bool
    dxc_exists: bool
    prefix_exists: bool
    fsr4_upscaler_exists: bool
    fsr4_framegen_exists: bool
    fsr4_requested: bool
    framegen_requested: bool
    binary: BinaryStatus
    cache: CacheReport
    items: tuple[ReadinessItem, ...]
    sdk_stale: bool = False
    sdk_reason: str = ""
    dlls_stale: bool = False
    dlls_reason: str = ""
    mesa_stale: bool = False
    mesa_radv_id_stale: bool = False
    mesa_reason: str = ""
    vkd3d_stale: bool = False
    vkd3d_reason: str = ""
    prefix_stale: bool = False
    prefix_reason: str = ""
    fsr4_stale: bool = False
    fsr4_reason: str = ""
    shaders_stale: bool = False
    shaders_reason: str = ""
    warm_stale: bool = False
    warm_reason: str = ""

    @property
    def can_play(self) -> bool:
        """True when all hard prerequisites for `./run.sh play` are present and up to date."""
        if not self.game_dir_valid:
            return False
        if not self.mesa_icd_exists or self.mesa_stale:
            return False
        if not self.prefix_exists or self.vkd3d_stale or self.prefix_stale:
            return False
        if not self.msvc_sdk_exists or self.sdk_stale or not self.dxc_exists or self.dlls_stale:
            return False
        if not self.binary.exists or self.binary.is_stale:
            return False
        if self.framegen_requested and (not self.fsr4_framegen_exists or self.fsr4_stale):
            return False
        return True

    @property
    def missing_prepare_steps(self) -> list[str]:
        """Ordered minimal prepare/setup steps needed to bring the checkout to ready-to-play state."""
        steps: list[str] = []
        fresh_checkout = (
            not self.msvc_sdk_exists
            and not self.mesa_icd_exists
            and not self.prefix_exists
        )
        if fresh_checkout:
            steps.append("setup")
        else:
            if not self.msvc_sdk_exists or self.sdk_stale:
                steps.append("sdk")
            if not self.dxc_exists or self.dlls_stale:
                steps.append("dlls")
            if not self.mesa_icd_exists or self.mesa_stale:
                steps.append("mesa")
            if not self.prefix_exists or self.vkd3d_stale:
                steps.append("vkd3d")
            if not self.prefix_exists or self.prefix_stale:
                steps.append("prefix")

        fsr4_missing = (self.fsr4_requested or self.framegen_requested) and not (
            self.fsr4_upscaler_exists and self.fsr4_framegen_exists
        )
        if fsr4_missing or self.fsr4_stale:
            steps.append("fsr4")

        if (not self.binary.exists or self.binary.is_stale) and "setup" not in steps:
            steps.append("build")

        if self.game_dir_valid and (not self.cache.shaders_translated or self.shaders_stale):
            steps.append("shaders")
        if self.game_dir_valid and (not self.cache.pipelines_warmed or self.warm_stale):
            steps.append("warm")
        return steps

    @property
    def setup_only_steps_needed(self) -> list[str]:
        """Subset of `missing_prepare_steps` that invoke `./setup.sh` or `./build.sh`."""
        return [s for s in self.missing_prepare_steps if s not in ("shaders", "warm")]

    @property
    def has_setup_action_needed(self) -> bool:
        """True when any setup, driver, build, shader, or pipeline step needs to run."""
        return bool(self.missing_prepare_steps) or not self.game_dir_valid


def compute_source_id_from_rev_parse(rev_parse_output: str) -> str:
    """Compute the 16-hex `source_id` matching `tools/built.sh::source_id`.

    `tools/built.sh` runs:
        git rev-parse HEAD:crates HEAD:apps HEAD:Cargo.toml HEAD:Cargo.lock HEAD:rust-toolchain.toml | sha256sum | cut -c1-16
    """
    lines = [line.strip() for line in rev_parse_output.splitlines() if line.strip()]
    if len(lines) != 5:
        return ""
    payload = ("\n".join(lines) + "\n").encode("utf-8")
    return hashlib.sha256(payload).hexdigest()[:16]


def locate_victory_binary(repo: Path, expected_source_id: str = "") -> BinaryStatus:
    """Locate release (or diag) `victory.exe` and read its companion `victory.source`."""
    release_exe = repo / "target" / "x86_64-pc-windows-msvc" / "release" / "victory.exe"
    diag_exe = repo / "target" / "x86_64-pc-windows-msvc" / "diag" / "victory.exe"
    if release_exe.is_file():
        exe_path = release_exe
        profile = "release"
    elif diag_exe.is_file():
        exe_path = diag_exe
        profile = "diag"
    else:
        return BinaryStatus(
            exe_path=None,
            profile="release",
            built_source_id="",
            expected_source_id=expected_source_id,
        )

    source_file = exe_path.with_suffix(".source")
    built_id = ""
    if source_file.is_file():
        try:
            built_id = source_file.read_text(encoding="utf-8").strip()
        except OSError:
            built_id = ""
    return BinaryStatus(
        exe_path=exe_path,
        profile=profile,
        built_source_id=built_id,
        expected_source_id=expected_source_id,
    )


def inspect_readiness(
    repo: Path,
    doc: RunConfDocument,
    *,
    expected_source_id: str = "",
    cache: CacheReport | None = None,
) -> ReadinessReport:
    """Build a complete setup, driver, binary, and cache freshness checklist (read-only)."""
    cache_report = cache if cache is not None else inspect_cache(repo)
    pins = parse_setup_pins(repo)
    revs = parse_cache_revisions(repo, pins)
    stamps = load_cache_stamps(repo)

    game_dir = doc.explicit.get("GAME", "")
    game_dir_valid = bool(game_dir) and (Path(game_dir).expanduser() / "game_scarlett_master.exe").is_file()

    deps = repo / "deps"
    sys32 = repo / "local" / "prefix" / "drive_c" / "windows" / "system32"
    mesa_icd = deps / "mesa-inst" / "share" / "vulkan" / "icd.d" / "radeon_icd.x86_64.json"
    mesa_icd_exists = mesa_icd.is_file()
    msvc_sdk_exists = (deps / "msvc" / "VC").is_dir()
    dxc_exists = (deps / "dxc" / "dxil.dll").is_file()
    d3d12_dll = sys32 / "d3d12.dll"
    prefix_exists = d3d12_dll.is_file()

    fsr4_upscaler = deps / "fsr4" / "amd_fidelityfx_upscaler_dx12.dll"
    fsr4_framegen = deps / "fsr4" / "amd_fidelityfx_framegeneration_dx12.dll"
    fsr4_driver = deps / "fsr4" / "system32" / "amdxcffx64.dll"
    fsr4_upscaler_exists = fsr4_upscaler.is_file()
    fsr4_framegen_exists = fsr4_framegen.is_file()

    fsr_eff, _ = doc.effective_value("VICTORY_FSR")
    fsr_host_eff, _ = doc.effective_value("VICTORY_FSR_HOST")
    fg_eff, _ = doc.effective_value("VICTORY_FIDELITYFX_FRAMEGEN")
    fsr4_requested = bool(fsr_eff) or fsr_host_eff == "1"
    framegen_requested = fg_eff == "1"

    binary = locate_victory_binary(repo, expected_source_id=expected_source_id)

    # --- 1. SDK staleness ---
    sdk_stale = False
    sdk_reason = ""
    pending_sdk = stamps.pending_setup_steps.get("sdk", 0.0)
    if msvc_sdk_exists and pending_sdk > 0 and _safe_mtime(deps / "msvc" / "VC") <= pending_sdk:
        sdk_stale = True
        sdk_reason = "Windows SDK pin (XWIN) changed on this commit — run ./setup.sh sdk."

    # --- 2. Core DLLs staleness (`dxc`, `dxgi`, `d3dcompiler_47`) ---
    dlls_stale = False
    dlls_reason = ""
    if pins.has_setup_sh:
        dxgi_dep = deps / "dxgi.dll"
        d3dcomp_dep = deps / "d3dcompiler_47.dll"
        if dxc_exists and not dxgi_dep.is_file():
            dlls_stale = True
            dlls_reason = "deps/dxgi.dll is missing — run ./setup.sh dlls."
        elif dxc_exists and not d3dcomp_dep.is_file():
            dlls_stale = True
            dlls_reason = "deps/d3dcompiler_47.dll is missing — run ./setup.sh dlls."
        elif d3dcomp_dep.is_file() and pins.d3dcompiler_sha256:
            if _file_sha256(d3dcomp_dep) != pins.d3dcompiler_sha256:
                dlls_stale = True
                dlls_reason = "deps/d3dcompiler_47.dll hash differs from setup.sh — run ./setup.sh dlls."
        if not dlls_stale:
            pending_dlls = stamps.pending_setup_steps.get("dlls", 0.0)
            if pending_dlls > 0:
                latest_dll = max(_safe_mtime(deps / "dxc" / "dxil.dll"), _safe_mtime(dxgi_dep))
                if latest_dll <= pending_dlls:
                    dlls_stale = True
                    dlls_reason = "DXC or DXVK pin changed in setup.sh — run ./setup.sh dlls."

    # --- 3. Patched Mesa RADV staleness ---
    mesa_stale = False
    mesa_radv_id_stale = False
    mesa_reason = ""
    if mesa_icd_exists and pins.has_setup_sh:
        expected_mesa_stamp = compute_patch_stamp(repo, "mesa", pins.mesa_ref)
        mesa_stamp_file = deps / "mesa" / ".git" / "um-stamp"
        radv_so = find_installed_radv_so(repo)
        if expected_mesa_stamp and mesa_stamp_file.is_file():
            try:
                actual_stamp = mesa_stamp_file.read_text(encoding="utf-8", errors="replace").strip()
            except OSError:
                actual_stamp = ""
            if actual_stamp and actual_stamp != expected_mesa_stamp.strip():
                mesa_stale = True
                mesa_reason = "patches/mesa.patch or Mesa version changed — rebuild patched Mesa (./setup.sh mesa)."
            elif radv_so is not None and _safe_mtime(mesa_stamp_file) > _safe_mtime(radv_so) + 2.0:
                mesa_stale = True
                mesa_reason = "Mesa source was updated after the last install — finish ./setup.sh mesa."
        if pins.radv_build_id:
            built_radv_id = read_radv_build_id_from_mesa_build(repo)
            if built_radv_id and built_radv_id != pins.radv_build_id:
                mesa_stale = True
                mesa_radv_id_stale = True
                mesa_reason = (
                    f"RADV_BUILD_ID changed ({built_radv_id[:8]} ≠ {pins.radv_build_id[:8]}) — "
                    "rebuild patched Mesa (./setup.sh mesa)."
                )
        if radv_so is None and mesa_stamp_file.is_file():
            mesa_stale = True
            mesa_reason = "Installed libvulkan_radeon.so is missing in deps/mesa-inst/ — run ./setup.sh mesa."

    # --- 4. vkd3d-proton staleness ---
    vkd3d_stale = False
    vkd3d_reason = ""
    if prefix_exists and pins.has_setup_sh:
        expected_vkd3d_stamp = compute_patch_stamp(repo, "vkd3d", pins.vkd3d_ref)
        vkd3d_stamp_file = deps / "vkd3d" / ".git" / "um-stamp"
        vkd3d_built_dll = deps / "vkd3d" / "build" / "libs" / "d3d12" / "d3d12.dll"
        if expected_vkd3d_stamp and vkd3d_stamp_file.is_file():
            try:
                actual_vkd3d = vkd3d_stamp_file.read_text(encoding="utf-8", errors="replace").strip()
            except OSError:
                actual_vkd3d = ""
            if actual_vkd3d and actual_vkd3d != expected_vkd3d_stamp.strip():
                vkd3d_stale = True
                vkd3d_reason = "patches/vkd3d.patch or vkd3d-proton commit changed — run ./setup.sh vkd3d."
            elif _safe_mtime(vkd3d_stamp_file) > _safe_mtime(d3d12_dll) + 2.0:
                vkd3d_stale = True
                vkd3d_reason = "vkd3d-proton source is newer than prefix d3d12.dll — run ./setup.sh vkd3d."
        if not vkd3d_stale and vkd3d_built_dll.is_file():
            if not (sys32 / "d3d12core.dll").is_file():
                vkd3d_stale = True
                vkd3d_reason = "Prefix is missing d3d12core.dll — run ./setup.sh vkd3d."
            elif _safe_mtime(vkd3d_built_dll) > _safe_mtime(d3d12_dll) + 2.0:
                vkd3d_stale = True
                vkd3d_reason = "Built vkd3d-proton DLLs are newer than the Wine prefix — run ./setup.sh vkd3d."

    # --- 5. Wine prefix sync staleness ---
    prefix_stale = False
    prefix_reason = ""
    if prefix_exists and pins.has_setup_sh:
        sync_mismatches: list[str] = []
        for dep_path, sys_name in (
            (deps / "dxgi.dll", "dxgi.dll"),
            (deps / "d3dcompiler_47.dll", "d3dcompiler_47.dll"),
            (fsr4_driver, "amdxcffx64.dll"),
        ):
            if not dep_path.is_file():
                continue
            sys_path = sys32 / sys_name
            if not sys_path.is_file() or _file_sha256(dep_path) != _file_sha256(sys_path):
                sync_mismatches.append(sys_name)
        if sync_mismatches:
            prefix_stale = True
            prefix_reason = (
                f"Wine prefix needs updated {', '.join(sync_mismatches)} — run ./setup.sh prefix."
            )

    # --- 6. AMD FSR 4 DLL freshness ---
    fsr4_stale = False
    fsr4_reason = ""
    fsr4_any_installed = fsr4_upscaler_exists or fsr4_framegen_exists or fsr4_driver.is_file()
    if pins.has_setup_sh and (fsr4_any_installed or fsr4_requested or framegen_requested):
        bad_fsr4: list[str] = []
        if fsr4_upscaler_exists and pins.fsr4_sha256 and _file_sha256(fsr4_upscaler) != pins.fsr4_sha256:
            bad_fsr4.append("upscaler")
        if fsr4_framegen_exists and pins.fsr4_fg_sha256 and _file_sha256(fsr4_framegen) != pins.fsr4_fg_sha256:
            bad_fsr4.append("frame generation")
        if fsr4_driver.is_file() and pins.fsr4_driver_sha256 and _file_sha256(fsr4_driver) != pins.fsr4_driver_sha256:
            bad_fsr4.append("FSR 4 driver (amdxcffx64.dll)")
        elif fsr4_upscaler_exists and pins.fsr4_driver_sha256 and not fsr4_driver.is_file():
            bad_fsr4.append("FSR 4 driver (amdxcffx64.dll)")
        if bad_fsr4:
            fsr4_stale = True
            fsr4_reason = f"Pinned FSR 4 file(s) changed in setup.sh ({', '.join(bad_fsr4)}) — run ./setup.sh fsr4."

    # --- 7. Translated shaders staleness ---
    shaders_stale = False
    shaders_reason = ""
    if cache_report.shaders_translated and revs.shader_key and stamps.last_shader_key:
        if revs.shader_key not in stamps.known_shader_keys:
            # Clear automatically if the user already ran `./run.sh shaders` in a terminal after checkout.
            ran_externally = (
                stamps.checkout_changed_at > 0
                and _newest_glob_mtime(repo / "local" / "run", "shaders-*.log") > stamps.checkout_changed_at + 1.0
            )
            if not ran_externally:
                shaders_stale = True
                shaders_reason = (
                    f"Shader translator revision changed ({stamps.last_shader_key} → {revs.shader_key}) — "
                    "re-run ./run.sh shaders."
                )

    # --- 8. Warmed GPU pipelines staleness ---
    warm_stale = False
    warm_reason = ""
    active_folder = cache_report.active_folder
    if cache_report.pipelines_warmed and active_folder is not None:
        if mesa_radv_id_stale:
            warm_stale = True
            warm_reason = "RADV_BUILD_ID changed — rebuild Mesa and re-run ./run.sh warm."
        elif revs.shadow_revision and revs.shadow_revision not in active_folder.name:
            warm_stale = True
            warm_reason = (
                f"Pipeline shadow revision changed ({revs.shadow_revision} not in {active_folder.name}) — "
                "re-run ./run.sh warm."
            )
        elif revs.pipeline_key and stamps.last_pipeline_key:
            recorded_folder = stamps.known_pipeline_folders.get(revs.pipeline_key, "")
            folder_still_exists = bool(
                recorded_folder
                and any(f.name == recorded_folder and f.pso_count > 0 for f in cache_report.pipeline_folders)
            )
            if not folder_still_exists:
                known_other_folders = set(stamps.known_pipeline_folders.values())
                ran_externally = (
                    stamps.checkout_changed_at > 0
                    and not mesa_stale
                    and (
                        (
                            active_folder.name not in known_other_folders
                            and active_folder.last_modified > stamps.checkout_changed_at + 1.0
                        )
                        or _newest_glob_mtime(repo / "local" / "run", "warm-*.log")
                        > stamps.checkout_changed_at + 1.0
                    )
                )
                if not ran_externally:
                    warm_stale = True
                    warm_reason = (
                        "Shader translator or RADV pipeline key changed on this commit — "
                        "re-run ./run.sh warm."
                    )

    # --- Assemble granular checklist items ---
    items: list[ReadinessItem] = []

    # 1. Game dump
    if game_dir_valid:
        items.append(
            ReadinessItem(
                step_id="game",
                title="Game Dump Folder",
                status=StepStatus.OK,
                summary=f"Found game_scarlett_master.exe in {game_dir}",
            )
        )
    else:
        items.append(
            ReadinessItem(
                step_id="game",
                title="Game Dump Folder",
                status=StepStatus.NEEDS_ACTION,
                summary=(
                    f"GAME={game_dir} does not contain game_scarlett_master.exe"
                    if game_dir
                    else "Set GAME=/path/to/your/dump so VIctory can locate your game files."
                ),
                action_label="Choose Game Folder",
            )
        )

    fresh_checkout = not msvc_sdk_exists and not mesa_icd_exists and not prefix_exists
    if fresh_checkout:
        missing_deps = ["MSVC SDK", "Patched Mesa RADV", "Wine prefix + vkd3d-proton"]
        if not dxc_exists:
            missing_deps.insert(1, "DXC DLLs")
        items.append(
            ReadinessItem(
                step_id="setup",
                title="Patched Drivers & Dependencies",
                status=StepStatus.NEEDS_ACTION,
                summary=f"Missing: {', '.join(missing_deps)}. Run ./setup.sh to download and build them.",
                action_label="Run Setup",
            )
        )
    else:
        # 2a. SDK & Core DLLs
        if not msvc_sdk_exists or sdk_stale:
            items.append(
                ReadinessItem(
                    step_id="sdk",
                    title="Windows SDK & Core DLLs",
                    status=StepStatus.NEEDS_ACTION,
                    summary=sdk_reason or "Windows MSVC SDK (deps/msvc/VC) is missing — run ./setup.sh sdk.",
                    action_label="Install SDK",
                )
            )
        elif not dxc_exists or dlls_stale:
            items.append(
                ReadinessItem(
                    step_id="dlls",
                    title="Windows SDK & Core DLLs",
                    status=StepStatus.NEEDS_ACTION,
                    summary=dlls_reason or "DXC / DXGI / d3dcompiler_47 DLLs are missing — run ./setup.sh dlls.",
                    action_label="Update DLLs",
                )
            )
        else:
            items.append(
                ReadinessItem(
                    step_id="dlls",
                    title="Windows SDK & Core DLLs",
                    status=StepStatus.OK,
                    summary="MSVC SDK, DXC, DXGI, and d3dcompiler_47 match setup.sh.",
                )
            )

        # 2b. Patched Mesa RADV
        if not mesa_icd_exists:
            items.append(
                ReadinessItem(
                    step_id="mesa",
                    title="Patched Mesa RADV",
                    status=StepStatus.NEEDS_ACTION,
                    summary="Patched Mesa RADV is not installed in deps/mesa-inst/ — run ./setup.sh mesa.",
                    action_label="Build Mesa",
                )
            )
        elif mesa_stale:
            items.append(
                ReadinessItem(
                    step_id="mesa",
                    title="Patched Mesa RADV",
                    status=StepStatus.NEEDS_ACTION,
                    summary=mesa_reason,
                    action_label="Rebuild Mesa",
                )
            )
        else:
            mesa_note = f" ({pins.mesa_ref})" if pins.mesa_ref else ""
            items.append(
                ReadinessItem(
                    step_id="mesa",
                    title="Patched Mesa RADV",
                    status=StepStatus.OK,
                    summary=f"Matches patches/mesa.patch and setup.sh{mesa_note}.",
                )
            )

        # 2c. vkd3d-proton & Wine Prefix
        if not prefix_exists:
            items.append(
                ReadinessItem(
                    step_id="vkd3d",
                    title="vkd3d-proton & Wine Prefix",
                    status=StepStatus.NEEDS_ACTION,
                    summary="Wine prefix or vkd3d-proton (d3d12.dll) is missing — run ./setup.sh vkd3d prefix.",
                    action_label="Build vkd3d",
                )
            )
        elif vkd3d_stale:
            items.append(
                ReadinessItem(
                    step_id="vkd3d",
                    title="vkd3d-proton & Wine Prefix",
                    status=StepStatus.NEEDS_ACTION,
                    summary=vkd3d_reason,
                    action_label="Rebuild vkd3d",
                )
            )
        elif prefix_stale:
            items.append(
                ReadinessItem(
                    step_id="prefix",
                    title="vkd3d-proton & Wine Prefix",
                    status=StepStatus.NEEDS_ACTION,
                    summary=prefix_reason,
                    action_label="Refresh Prefix",
                )
            )
        else:
            items.append(
                ReadinessItem(
                    step_id="vkd3d",
                    title="vkd3d-proton & Wine Prefix",
                    status=StepStatus.OK,
                    summary="vkd3d-proton matches patches/vkd3d.patch and prefix DLLs are in sync.",
                )
            )

    # 3. FSR 4 DLLs
    if fsr4_stale:
        items.append(
            ReadinessItem(
                step_id="fsr4",
                title="AMD FSR 4 & Frame Generation DLLs",
                status=StepStatus.NEEDS_ACTION,
                summary=fsr4_reason,
                action_label="Update FSR 4",
            )
        )
    elif fsr4_upscaler_exists and fsr4_framegen_exists:
        items.append(
            ReadinessItem(
                step_id="fsr4",
                title="AMD FSR 4 & Frame Generation DLLs",
                status=StepStatus.OK,
                summary="Upscaler and Frame Generation DLLs match setup.sh in deps/fsr4/.",
            )
        )
    elif framegen_requested or fsr4_requested:
        items.append(
            ReadinessItem(
                step_id="fsr4",
                title="AMD FSR 4 & Frame Generation DLLs",
                status=StepStatus.NEEDS_ACTION,
                summary="Your run.conf enables FSR 4 or Frame Generation, but deps/fsr4/ DLLs are missing.",
                action_label="Install FSR 4",
            )
        )
    else:
        items.append(
            ReadinessItem(
                step_id="fsr4",
                title="AMD FSR 4 & Frame Generation DLLs",
                status=StepStatus.OPTIONAL,
                summary="Optional — install if you want FSR 4 upscaling or AMD Frame Generation.",
                action_label="Install FSR 4",
            )
        )

    # 4. VIctory binary & victory.source freshness
    if not binary.exists:
        items.append(
            ReadinessItem(
                step_id="build",
                title="VIctory Binary",
                status=StepStatus.NEEDS_ACTION,
                summary="victory.exe has not been compiled yet.",
                action_label="Build VIctory",
            )
        )
    elif binary.is_stale:
        items.append(
            ReadinessItem(
                step_id="build",
                title="VIctory Binary",
                status=StepStatus.NEEDS_ACTION,
                summary=(
                    f"Built from a different commit ({binary.built_source_id or 'unknown'} ≠ "
                    f"{binary.expected_source_id}). Rebuild so ./run.sh play can start."
                ),
                action_label="Rebuild VIctory",
            )
        )
    else:
        src_note = f"source {binary.built_source_id}" if binary.built_source_id else binary.profile
        items.append(
            ReadinessItem(
                step_id="build",
                title="VIctory Binary",
                status=StepStatus.OK,
                summary=f"Up to date ({binary.profile} build, {src_note}).",
            )
        )

    # 5. Shaders
    if not cache_report.shaders_translated:
        items.append(
            ReadinessItem(
                step_id="shaders",
                title="Translated Shaders",
                status=StepStatus.NEEDS_ACTION,
                summary="Shaders have not been translated yet. Run './run.sh shaders' once.",
                action_label="Translate Shaders",
            )
        )
    elif shaders_stale:
        items.append(
            ReadinessItem(
                step_id="shaders",
                title="Translated Shaders",
                status=StepStatus.NEEDS_ACTION,
                summary=shaders_reason,
                action_label="Translate Shaders",
            )
        )
    else:
        items.append(
            ReadinessItem(
                step_id="shaders",
                title="Translated Shaders",
                status=StepStatus.OK,
                summary=(
                    f"{cache_report.shader_file_count:,} cached shader files"
                    + (
                        " · known-shaders.bin present"
                        if cache_report.known_shaders_exists
                        else ""
                    )
                ),
            )
        )

    # 6. Pipeline warming
    if not (active_folder and active_folder.pso_count > 0):
        items.append(
            ReadinessItem(
                step_id="warm",
                title="Warmed GPU Pipelines",
                status=StepStatus.WARNING,
                summary=(
                    "No warmed pipeline cache found yet. Run './run.sh warm' (or first './run.sh play' will learn "
                    "and compile them automatically)."
                ),
                action_label="Warm Pipelines",
            )
        )
    elif warm_stale:
        items.append(
            ReadinessItem(
                step_id="warm",
                title="Warmed GPU Pipelines",
                status=StepStatus.WARNING,
                summary=warm_reason,
                action_label="Warm Pipelines",
            )
        )
    else:
        items.append(
            ReadinessItem(
                step_id="warm",
                title="Warmed GPU Pipelines",
                status=StepStatus.OK,
                summary=f"{active_folder.pso_count:,} compiled pipelines ready in active cache ({active_folder.key_hash}).",
            )
        )

    return ReadinessReport(
        repo=repo,
        game_dir=game_dir,
        game_dir_valid=game_dir_valid,
        mesa_icd_exists=mesa_icd_exists,
        msvc_sdk_exists=msvc_sdk_exists,
        dxc_exists=dxc_exists,
        prefix_exists=prefix_exists,
        fsr4_upscaler_exists=fsr4_upscaler_exists,
        fsr4_framegen_exists=fsr4_framegen_exists,
        fsr4_requested=fsr4_requested,
        framegen_requested=framegen_requested,
        binary=binary,
        cache=cache_report,
        items=tuple(items),
        sdk_stale=sdk_stale,
        sdk_reason=sdk_reason,
        dlls_stale=dlls_stale,
        dlls_reason=dlls_reason,
        mesa_stale=mesa_stale,
        mesa_radv_id_stale=mesa_radv_id_stale,
        mesa_reason=mesa_reason,
        vkd3d_stale=vkd3d_stale,
        vkd3d_reason=vkd3d_reason,
        prefix_stale=prefix_stale,
        prefix_reason=prefix_reason,
        fsr4_stale=fsr4_stale,
        fsr4_reason=fsr4_reason,
        shaders_stale=shaders_stale,
        shaders_reason=shaders_reason,
        warm_stale=warm_stale,
        warm_reason=warm_reason,
    )
