"""Steam non-Steam shortcut management (`shortcuts.vdf`) with zero GTK dependencies.

Discovers Steam installations (Native, Flatpak `com.valvesoftware.Steam`, and Snap)
and Steam user accounts, reads and writes Valve's binary KeyValues `shortcuts.vdf`
format losslessly, builds launch commands for Xmemlauncher (`--play --steam` or GUI),
and inspects Flatpak Steam's host-spawn permission.
"""

from __future__ import annotations

import os
import re
import shlex
import shutil
import struct
import zlib
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from victory_launcher import config
from victory_launcher.core.commands import HostCommand

STEAM_FLATPAK_APP_ID = "com.valvesoftware.Steam"
STEAM_ID64_BASE = 76561197960265728

# Binary KeyValues (VDF) type markers.
_VDF_MAP = 0x00
_VDF_STRING = 0x01
_VDF_INT32 = 0x02
_VDF_FLOAT32 = 0x03
_VDF_PTR = 0x04
_VDF_WSTRING = 0x05
_VDF_COLOR = 0x06
_VDF_UINT64 = 0x07
_VDF_END = 0x08

_VDF_FIXED_SIZES: dict[int, int] = {
    _VDF_FLOAT32: 4,
    _VDF_PTR: 4,
    _VDF_COLOR: 4,
    _VDF_UINT64: 8,
}

_MAX_VDF_DEPTH = 32
_ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_SAFE_UNQUOTED_RE = re.compile(r"^[A-Za-z0-9_@%+=:,./-]+$")

# Known Xmemlauncher identifiers to recognize existing shortcuts we manage.
_LAUNCHER_APP_IDS: tuple[str, ...] = (
    config.APP_ID,
    config.LEGACY_APP_ID,
)


class VdfFormatError(ValueError):
    """Raised when a binary `shortcuts.vdf` file is truncated or invalid."""


@dataclass(frozen=True)
class VdfTypedValue:
    """Preserves less-common binary VDF field types (float/ptr/wstring/color/uint64) verbatim."""

    tag: int
    raw: bytes


# ---------------------------------------------------------------------------
# Lossless Binary VDF parser / serializer
# ---------------------------------------------------------------------------


def _read_cstring(data: bytes, pos: int) -> tuple[str, int]:
    end = data.find(b"\x00", pos)
    if end < 0:
        raise VdfFormatError(f"Unterminated string at byte offset {pos}")
    raw = data[pos:end]
    return raw.decode("utf-8", errors="surrogateescape"), end + 1


def _read_wstring_raw(data: bytes, pos: int) -> tuple[bytes, int]:
    cur = pos
    n = len(data)
    while cur + 1 < n:
        if data[cur] == 0 and data[cur + 1] == 0:
            return data[pos:cur], cur + 2
        cur += 2
    raise VdfFormatError(f"Unterminated wide string at byte offset {pos}")


def _parse_map(data: bytes, pos: int, depth: int) -> tuple[dict[str, Any], int]:
    if depth > _MAX_VDF_DEPTH:
        raise VdfFormatError("Binary VDF nesting depth exceeded limit")
    out: dict[str, Any] = {}
    n = len(data)
    while pos < n:
        tag = data[pos]
        pos += 1
        if tag == _VDF_END:
            return out, pos
        key, pos = _read_cstring(data, pos)
        if tag == _VDF_MAP:
            sub, pos = _parse_map(data, pos, depth + 1)
            out[key] = sub
        elif tag == _VDF_STRING:
            val, pos = _read_cstring(data, pos)
            out[key] = val
        elif tag == _VDF_INT32:
            if pos + 4 > n:
                raise VdfFormatError(f"Truncated int32 for key {key!r} at byte offset {pos}")
            (val_i32,) = struct.unpack_from("<i", data, pos)
            pos += 4
            out[key] = val_i32
        elif tag == _VDF_WSTRING:
            raw_ws, pos = _read_wstring_raw(data, pos)
            out[key] = VdfTypedValue(_VDF_WSTRING, raw_ws)
        elif tag in _VDF_FIXED_SIZES:
            sz = _VDF_FIXED_SIZES[tag]
            if pos + sz > n:
                raise VdfFormatError(f"Truncated field (type 0x{tag:02x}) for key {key!r}")
            out[key] = VdfTypedValue(tag, data[pos : pos + sz])
            pos += sz
        else:
            raise VdfFormatError(f"Unknown binary VDF type marker 0x{tag:02x} at byte offset {pos - 1}")
    raise VdfFormatError("Unexpected end of binary VDF before closing map marker")


def loads_binary_vdf(data: bytes) -> dict[str, Any]:
    """Parse Steam's binary VDF bytes into a nested dict (preserving key order and types)."""
    if not data:
        return {"shortcuts": {}}
    root, pos = _parse_map(data, 0, 0)
    if pos != len(data):
        raise VdfFormatError(f"Unexpected trailing data ({len(data) - pos} bytes) in binary VDF")
    return root


def _encode_cstring(text: str) -> bytes:
    if "\x00" in text:
        raise VdfFormatError(f"Binary VDF string cannot contain NUL byte: {text!r}")
    return text.encode("utf-8", errors="surrogateescape") + b"\x00"


def _dump_map(mapping: Mapping[str, Any], out: bytearray, depth: int) -> None:
    if depth > _MAX_VDF_DEPTH:
        raise VdfFormatError("Binary VDF nesting depth exceeded limit")
    for key, val in mapping.items():
        key_bytes = _encode_cstring(str(key))
        if isinstance(val, Mapping):
            out.append(_VDF_MAP)
            out.extend(key_bytes)
            _dump_map(val, out, depth + 1)
        elif isinstance(val, str):
            out.append(_VDF_STRING)
            out.extend(key_bytes)
            out.extend(_encode_cstring(val))
        elif isinstance(val, bool):
            out.append(_VDF_INT32)
            out.extend(key_bytes)
            out.extend(struct.pack("<I", 1 if val else 0))
        elif isinstance(val, int):
            out.append(_VDF_INT32)
            out.extend(key_bytes)
            out.extend(struct.pack("<I", val & 0xFFFFFFFF))
        elif isinstance(val, VdfTypedValue):
            out.append(val.tag)
            out.extend(key_bytes)
            out.extend(val.raw)
            if val.tag == _VDF_WSTRING:
                out.extend(b"\x00\x00")
        else:
            raise VdfFormatError(f"Unsupported value type {type(val).__name__} for key {key!r}")
    out.append(_VDF_END)


def dumps_binary_vdf(root: Mapping[str, Any]) -> bytes:
    """Serialize a nested dict back to Steam's binary VDF format."""
    out = bytearray()
    _dump_map(root, out, 0)
    return bytes(out)


def _shortcuts_root_key(root: Mapping[str, Any]) -> str:
    for key in root:
        if key.lower() == "shortcuts":
            return key
    return "shortcuts"


def _entry_get(entry: Mapping[str, Any], name: str, default: Any = "") -> Any:
    if name in entry:
        return entry[name]
    lower = name.lower()
    for k, v in entry.items():
        if k.lower() == lower:
            return v
    return default


def _entry_set(entry: dict[str, Any], canonical: str, value: Any) -> None:
    """Update an existing key case-insensitively or insert under `canonical`."""
    lower = canonical.lower()
    for existing in list(entry.keys()):
        if existing.lower() == lower:
            entry[existing] = value
            return
    entry[canonical] = value


# ---------------------------------------------------------------------------
# Text VDF parser for `config/loginusers.vdf`
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class SteamUserMeta:
    """Friendly user metadata parsed from Steam's `config/loginusers.vdf`."""

    account_id: str
    account_name: str = ""
    persona_name: str = ""
    most_recent: bool = False
    timestamp: int = 0


def _tokenize_text_vdf(text: str) -> list[str]:
    tokens: list[str] = []
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if ch.isspace():
            i += 1
            continue
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            nl = text.find("\n", i + 2)
            i = n if nl < 0 else nl + 1
            continue
        if ch in ("{", "}"):
            tokens.append(ch)
            i += 1
            continue
        if ch == '"':
            i += 1
            buf: list[str] = []
            while i < n and text[i] != '"':
                if text[i] == "\\" and i + 1 < n:
                    nxt = text[i + 1]
                    buf.append("\n" if nxt == "n" else ("\t" if nxt == "t" else nxt))
                    i += 2
                else:
                    buf.append(text[i])
                    i += 1
            if i < n and text[i] == '"':
                i += 1
            tokens.append("".join(buf))
            continue
        # Bareword token
        start = i
        while i < n and not text[i].isspace() and text[i] not in ("{", "}", '"'):
            i += 1
        tokens.append(text[start:i])
    return tokens


def _parse_text_vdf_block(tokens: Sequence[str], idx: int, depth: int = 0) -> tuple[dict[str, Any], int]:
    if depth > _MAX_VDF_DEPTH:
        return {}, len(tokens)
    out: dict[str, Any] = {}
    n = len(tokens)
    while idx < n:
        tok = tokens[idx]
        if tok == "}":
            return out, idx + 1
        if tok == "{":
            idx += 1
            continue
        key = tok
        idx += 1
        if idx >= n:
            break
        if tokens[idx] == "{":
            sub, idx = _parse_text_vdf_block(tokens, idx + 1, depth + 1)
            out[key] = sub
        elif tokens[idx] == "}":
            return out, idx + 1
        else:
            out[key] = tokens[idx]
            idx += 1
    return out, idx


def parse_loginusers_vdf(text: str) -> dict[str, SteamUserMeta]:
    """Parse `<steam>/config/loginusers.vdf` into a map keyed by Steam3 `account_id`."""
    tokens = _tokenize_text_vdf(text)
    root, _ = _parse_text_vdf_block(tokens, 0)
    users_block: Mapping[str, Any] | None = None
    for k, v in root.items():
        if k.lower() == "users" and isinstance(v, Mapping):
            users_block = v
            break
    if not users_block:
        return {}

    result: dict[str, SteamUserMeta] = {}
    for raw_sid, block in users_block.items():
        if not isinstance(block, Mapping):
            continue
        try:
            sid64 = int(raw_sid)
        except ValueError:
            continue
        if sid64 <= STEAM_ID64_BASE:
            continue
        account_id = str(sid64 - STEAM_ID64_BASE)
        account_name = str(_entry_get(block, "AccountName", "") or "").strip()
        persona_name = str(_entry_get(block, "PersonaName", "") or "").strip()
        most_recent = str(_entry_get(block, "MostRecent", "0") or "").strip() == "1"
        raw_ts = str(_entry_get(block, "Timestamp", "0") or "").strip()
        try:
            ts = int(raw_ts)
        except ValueError:
            ts = 0
        result[account_id] = SteamUserMeta(
            account_id=account_id,
            account_name=account_name,
            persona_name=persona_name,
            most_recent=most_recent,
            timestamp=ts,
        )
    return result


# ---------------------------------------------------------------------------
# Steam installation & account discovery
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class ExistingSteamShortcut:
    """Summary of an existing Xmemlauncher shortcut inside a `shortcuts.vdf`."""

    index_key: str
    app_name: str
    appid: int
    exe: str
    start_dir: str
    launch_options: str
    launch_mode: str  # "play" | "launcher"
    repo_path: str


@dataclass(frozen=True)
class SteamAccount:
    """One Steam user account inside a discovered Steam installation."""

    install_kind: str  # "native" | "flatpak" | "snap" | "custom"
    steam_root: Path
    account_id: str
    shortcuts_path: Path
    persona_name: str = ""
    account_name: str = ""
    most_recent: bool = False
    timestamp: int = 0
    existing_shortcuts: tuple[ExistingSteamShortcut, ...] = ()

    @property
    def install_label(self) -> str:
        return {
            "native": "Native Steam",
            "flatpak": "Flatpak Steam",
            "snap": "Snap Steam",
            "custom": "Custom Steam",
        }.get(self.install_kind, self.install_kind)

    @property
    def display_label(self) -> str:
        if self.persona_name and self.account_name and self.persona_name.lower() != self.account_name.lower():
            who = f"{self.persona_name} ({self.account_name})"
        elif self.persona_name:
            who = self.persona_name
        elif self.account_name:
            who = self.account_name
        else:
            who = f"Account {self.account_id}"
        return f"{who} · {self.install_label}"

    @property
    def has_existing(self) -> bool:
        return bool(self.existing_shortcuts)


def _classify_resolved_steam_kind(resolved_root: Path, fallback_kind: str) -> str:
    text = str(resolved_root)
    if f"/.var/app/{STEAM_FLATPAK_APP_ID}/" in text or text.endswith(f"/.var/app/{STEAM_FLATPAK_APP_ID}"):
        return "flatpak"
    if "/snap/steam/" in text:
        return "snap"
    return fallback_kind


def _extract_launch_tokens(launch_options: str) -> list[str]:
    if not launch_options.strip():
        return []
    try:
        return shlex.split(launch_options, posix=True)
    except ValueError:
        return launch_options.split()


def inspect_managed_shortcut(index_key: str, entry: Mapping[str, Any]) -> ExistingSteamShortcut | None:
    """Return metadata if `entry` is a shortcut managed/launched via Xmemlauncher."""
    exe = str(_entry_get(entry, "Exe", "") or "")
    launch_opts = str(_entry_get(entry, "LaunchOptions", "") or "")
    flatpak_id = str(_entry_get(entry, "FlatpakAppID", "") or "")
    combined = f"{exe} {launch_opts} {flatpak_id}"

    is_xmem = any(aid in combined for aid in _LAUNCHER_APP_IDS) or "victory_launcher" in combined
    if not is_xmem:
        return None

    tokens = _extract_launch_tokens(launch_opts)
    # Find where the launcher's own arguments start (after APP_ID or victory_launcher).
    arg_start = 0
    for idx, tok in enumerate(tokens):
        if tok in _LAUNCHER_APP_IDS or tok == "victory_launcher":
            arg_start = idx + 1
            break
    launcher_args = tokens[arg_start:]

    launch_mode = "launcher"
    repo_path = ""
    skip_next = False
    for idx, tok in enumerate(launcher_args):
        if skip_next:
            skip_next = False
            continue
        if tok == "--":
            break
        if tok in ("--play", "-p", "play"):
            launch_mode = "play"
        elif tok == "--repo" and idx + 1 < len(launcher_args):
            repo_path = launcher_args[idx + 1]
            skip_next = True
        elif tok.startswith("--repo="):
            repo_path = tok.split("=", 1)[1]

    raw_appid = _entry_get(entry, "appid", 0)
    appid = int(raw_appid) if isinstance(raw_appid, int) else 0
    return ExistingSteamShortcut(
        index_key=index_key,
        app_name=str(_entry_get(entry, "AppName", "") or ""),
        appid=appid,
        exe=exe,
        start_dir=str(_entry_get(entry, "StartDir", "") or ""),
        launch_options=launch_opts,
        launch_mode=launch_mode,
        repo_path=repo_path,
    )


def _normalize_repo_str(path_str: str) -> str:
    if not path_str:
        return ""
    try:
        return str(Path(path_str).expanduser().resolve())
    except OSError:
        return path_str


def find_matching_shortcuts(
    shortcuts_path: Path,
    *,
    repo: Path | None = None,
    launch_mode: str | None = None,
) -> list[ExistingSteamShortcut]:
    """List Xmemlauncher shortcuts inside `shortcuts_path`, optionally filtered by repo/mode."""
    if not shortcuts_path.is_file():
        return []
    try:
        root = loads_binary_vdf(shortcuts_path.read_bytes())
    except (OSError, VdfFormatError):
        return []
    skey = _shortcuts_root_key(root)
    table = root.get(skey)
    if not isinstance(table, Mapping):
        return []

    target_repo = _normalize_repo_str(str(repo)) if repo is not None else ""
    matches: list[ExistingSteamShortcut] = []
    for idx_key, entry in table.items():
        if not isinstance(entry, Mapping):
            continue
        found = inspect_managed_shortcut(str(idx_key), entry)
        if found is None:
            continue
        if launch_mode is not None and found.launch_mode != launch_mode:
            continue
        if target_repo and found.repo_path:
            if _normalize_repo_str(found.repo_path) != target_repo:
                continue
        matches.append(found)
    return matches


def inspect_steam_root(
    path: Path | str,
    *,
    kind: str = "custom",
    repo: Path | None = None,
) -> tuple[list[SteamAccount], str]:
    """Inspect a user-chosen or candidate Steam folder and return discovered accounts.

    Accepts a Steam root (`.../Steam`), its `userdata/` folder, a specific
    `userdata/<account_id>` folder, or `userdata/<account_id>/config`.
    """
    raw = Path(path).expanduser()
    if not raw.exists() or not raw.is_dir():
        return [], f"Folder does not exist: {raw}"
    try:
        resolved = raw.resolve()
    except OSError:
        resolved = raw

    steam_root: Path | None = None
    only_account_id: str | None = None

    if (resolved / "userdata").is_dir():
        steam_root = resolved
    elif resolved.name == "userdata" and resolved.parent.is_dir():
        steam_root = resolved.parent
    elif resolved.name.isdigit() and resolved.parent.name == "userdata":
        steam_root = resolved.parent.parent
        only_account_id = resolved.name
    elif resolved.name == "config" and resolved.parent.name.isdigit() and resolved.parent.parent.name == "userdata":
        steam_root = resolved.parent.parent.parent
        only_account_id = resolved.parent.name

    if steam_root is None:
        return [], f"Could not find a Steam userdata folder inside {raw}."

    userdata_dir = steam_root / "userdata"
    if not userdata_dir.is_dir():
        return [], f"Missing userdata directory inside {steam_root}."

    effective_kind = _classify_resolved_steam_kind(steam_root, kind)
    users_meta: dict[str, SteamUserMeta] = {}
    loginusers = steam_root / "config" / "loginusers.vdf"
    if loginusers.is_file():
        try:
            users_meta = parse_loginusers_vdf(loginusers.read_text(encoding="utf-8", errors="replace"))
        except OSError:
            users_meta = {}

    accounts: list[SteamAccount] = []
    try:
        children = sorted(userdata_dir.iterdir(), key=lambda p: p.name)
    except OSError as exc:
        return [], f"Could not read {userdata_dir}: {exc}"

    for child in children:
        if not child.is_dir():
            continue
        acc_id = child.name
        if not acc_id.isdigit() or acc_id == "0":
            continue
        if only_account_id is not None and acc_id != only_account_id:
            continue
        shortcuts_path = child / "config" / "shortcuts.vdf"
        meta = users_meta.get(acc_id)
        existing = tuple(find_matching_shortcuts(shortcuts_path, repo=repo))
        accounts.append(
            SteamAccount(
                install_kind=effective_kind,
                steam_root=steam_root,
                account_id=acc_id,
                shortcuts_path=shortcuts_path,
                persona_name=meta.persona_name if meta else "",
                account_name=meta.account_name if meta else "",
                most_recent=meta.most_recent if meta else False,
                timestamp=meta.timestamp if meta else 0,
                existing_shortcuts=existing,
            )
        )

    if not accounts:
        return [], f"Found Steam at {steam_root}, but no signed-in Steam account exists under userdata/ yet."

    accounts.sort(
        key=lambda a: (
            0 if a.most_recent else 1,
            -a.timestamp,
            0 if a.install_kind == "native" else (1 if a.install_kind == "flatpak" else 2),
            a.account_id,
        )
    )
    return accounts, ""


def discover_steam_accounts(
    *,
    home: Path | None = None,
    repo: Path | None = None,
) -> list[SteamAccount]:
    """Discover all Native, Flatpak, and Snap Steam user accounts, deduplicating symlinks."""
    base_home = home if home is not None else Path.home()
    candidates: tuple[tuple[str, Path], ...] = (
        ("native", base_home / ".local" / "share" / "Steam"),
        ("native", base_home / ".steam" / "steam"),
        ("native", base_home / ".steam" / "root"),
        ("native", base_home / ".steam" / "debian-installation"),
        ("flatpak", base_home / ".var" / "app" / STEAM_FLATPAK_APP_ID / ".local" / "share" / "Steam"),
        ("flatpak", base_home / ".var" / "app" / STEAM_FLATPAK_APP_ID / ".steam" / "steam"),
        ("snap", base_home / "snap" / "steam" / "common" / ".local" / "share" / "Steam"),
    )

    seen_roots: set[Path] = set()
    seen_accounts: set[tuple[Path, str]] = set()
    found: list[SteamAccount] = []

    for kind, cand in candidates:
        if not cand.is_dir():
            continue
        try:
            resolved = cand.resolve()
        except OSError:
            continue
        if resolved in seen_roots:
            continue
        seen_roots.add(resolved)
        accounts, _ = inspect_steam_root(resolved, kind=kind, repo=repo)
        for acc in accounts:
            key = (acc.steam_root, acc.account_id)
            if key not in seen_accounts:
                seen_accounts.add(key)
                found.append(acc)

    found.sort(
        key=lambda a: (
            0 if a.most_recent else 1,
            -a.timestamp,
            0 if a.install_kind == "native" else (1 if a.install_kind == "flatpak" else 2),
            a.account_id,
        )
    )
    return found


# ---------------------------------------------------------------------------
# AppID, icon paths, and Flatpak Steam permission helpers
# ---------------------------------------------------------------------------


def compute_shortcut_appid(exe: str, app_name: str) -> int:
    """Compute Steam's standard 32-bit unsigned non-Steam shortcut AppID (CRC32 | 0x80000000)."""
    crc = zlib.crc32((exe + app_name).encode("utf-8")) & 0xFFFFFFFF
    return crc | 0x80000000


def to_signed_i32(value: int) -> int:
    """Convert an unsigned or signed 32-bit int into signed int32 range."""
    masked = value & 0xFFFFFFFF
    return masked - 0x100000000 if masked >= 0x80000000 else masked


def grid_icon_host_path(account: SteamAccount, appid: int) -> Path:
    """Host path for the shortcut's icon inside Steam's own `userdata/<id>/config/grid/`."""
    unsigned = appid & 0xFFFFFFFF
    return account.shortcuts_path.parent / "grid" / f"{unsigned}_icon.png"


def steam_visible_icon_path(
    account: SteamAccount,
    host_icon_path: Path,
    *,
    home: Path | None = None,
) -> str:
    """Translate `host_icon_path` into the path Steam itself sees at runtime."""
    base_home = (home if home is not None else Path.home()).resolve()
    try:
        resolved_icon = host_icon_path.resolve()
    except OSError:
        resolved_icon = host_icon_path

    if account.install_kind == "flatpak":
        flatpak_prefix = (base_home / ".var" / "app" / STEAM_FLATPAK_APP_ID).resolve()
        try:
            rel = resolved_icon.relative_to(flatpak_prefix)
            return str(base_home / rel)
        except ValueError:
            pass
    return str(resolved_icon)


def parse_flatpak_talk_permission(
    info_permissions: str,
    override_show: str,
    *,
    bus_name: str = "org.freedesktop.Flatpak",
) -> bool:
    """Determine whether `com.valvesoftware.Steam` has session-bus talk/own permission for `bus_name`.

    Evaluates base `flatpak info --show-permissions` first, then applies user overrides
    from `flatpak override --user --show`.
    """
    granted = False
    for text in (info_permissions, override_show):
        in_session_bus = False
        for raw_line in text.splitlines():
            line = raw_line.strip()
            if not line or line.startswith("#"):
                continue
            if line.startswith("[") and line.endswith("]"):
                in_session_bus = line.lower() == "[session bus policy]"
                continue
            if not in_session_bus or "=" not in line:
                continue
            key, val = (p.strip() for p in line.split("=", 1))
            if key == bus_name:
                granted = val.lower() in ("talk", "own")
    return granted


def grant_flatpak_steam_permission_command() -> HostCommand:
    """Build the user-level `flatpak override` command enabling Flatpak Steam -> host spawns."""
    return HostCommand(
        argv=(
            "flatpak",
            "override",
            "--user",
            "--talk-name=org.freedesktop.Flatpak",
            STEAM_FLATPAK_APP_ID,
        )
    )


# ---------------------------------------------------------------------------
# Shortcut launch spec & option validation
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class SteamShortcutOptions:
    """User-configurable options for creating or updating a Steam shortcut."""

    app_name: str = "VIctory-xmem"
    launch_mode: str = "play"  # "play" | "launcher"
    gamescope_mode: str = "auto"  # "auto" | "never" | "force"
    no_overlay: bool = False
    run_stale: bool = False
    extra_args: str = ""


@dataclass(frozen=True)
class SteamShortcutSpec:
    """Resolved Steam `shortcuts.vdf` fields plus preview strings."""

    app_name: str
    exe: str
    start_dir: str
    launch_options: str
    allow_overlay: int
    flatpak_app_id: str
    launch_mode: str
    uses_flatpak_launcher: bool
    uses_flatpak_steam_bridge: bool


def parse_extra_override_tokens(extra_args: str) -> tuple[list[str], str]:
    """Validate optional extra `KEY=VALUE` arguments entered in the Steam dialog."""
    raw = extra_args.strip()
    if not raw:
        return [], ""
    try:
        tokens = shlex.split(raw, posix=True)
    except ValueError as exc:
        return [], f"Invalid extra arguments syntax: {exc}"
    cleaned: list[str] = []
    for tok in tokens:
        if "=" not in tok:
            return [], f"Extra argument {tok!r} must be in KEY=VALUE format (for example MUTE=1)."
        key, _val = tok.split("=", 1)
        if not _ENV_KEY_RE.match(key):
            return [], f"Invalid variable name {key!r} in extra arguments."
        cleaned.append(tok)
    return cleaned, ""


def _quote_vdf_path(path_str: str) -> str:
    """Wrap `Exe` or `StartDir` in double quotes as Steam expects in `shortcuts.vdf`."""
    stripped = path_str.strip()
    if len(stripped) >= 2 and stripped[0] == '"' and stripped[-1] == '"':
        return stripped
    escaped = stripped.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def _quote_launch_arg(arg: str) -> str:
    """Format one LaunchOptions token with double quotes only when needed by Steam's tokenizer."""
    if arg and _SAFE_UNQUOTED_RE.match(arg):
        return arg
    escaped = arg.replace("\\", "\\\\").replace('"', '\\"')
    return f'"{escaped}"'


def build_steam_shortcut_spec(
    repo: Path,
    account: SteamAccount,
    options: SteamShortcutOptions,
    *,
    flatpak_launcher_installed: bool = True,
    flatpak_bin: str = "/usr/bin/flatpak",
    python_bin: str = "/usr/bin/python3",
) -> tuple[SteamShortcutSpec | None, str]:
    """Build exact `Exe`, `StartDir`, and `LaunchOptions` for `account` and `options`."""
    app_name = options.app_name.strip()
    if not app_name:
        return None, "Shortcut name cannot be empty."
    if options.launch_mode not in ("play", "launcher"):
        return None, f"Unsupported launch mode: {options.launch_mode!r}"
    if options.gamescope_mode not in ("auto", "never", "force"):
        return None, f"Unsupported Gamescope mode: {options.gamescope_mode!r}"

    extra_tokens: list[str] = []
    if options.launch_mode == "play":
        extra_tokens, err = parse_extra_override_tokens(options.extra_args)
        if err:
            return None, err

    resolved_repo = repo.expanduser().resolve()
    launcher_args: list[str] = []
    if options.launch_mode == "play":
        launcher_args.extend(["--play", "--steam"])
        if options.gamescope_mode == "never":
            launcher_args.append("--no-gamescope")
        elif options.gamescope_mode == "force":
            launcher_args.append("--gamescope")
        if options.no_overlay:
            launcher_args.append("--no-overlay")
        if options.run_stale:
            launcher_args.append("--run-stale")
        launcher_args.extend(["--repo", str(resolved_repo)])
        launcher_args.extend(extra_tokens)
    else:
        launcher_args.extend(["--repo", str(resolved_repo)])

    is_flatpak_steam = account.install_kind == "flatpak"
    # Always launch via `/usr/bin/env -u LD_LIBRARY_PATH -u LD_PRELOAD` so Steam's
    # runtime libraries never break host `flatpak` or `flatpak-spawn` with symbol errors,
    # while SteamGameId / SteamOverlayGameId / ENABLE_VK_LAYER_VALVE_steam_overlay_1 stay intact.
    exe = _quote_vdf_path("/usr/bin/env")
    # Flatpak Steam's sandbox may not have host access to `repo`, so keep StartDir inside `/usr/bin`.
    start_dir = _quote_vdf_path("/usr/bin" if is_flatpak_steam else str(resolved_repo))

    launch_parts: list[str] = ["-u", "LD_LIBRARY_PATH", "-u", "LD_PRELOAD"]
    if flatpak_launcher_installed:
        if is_flatpak_steam:
            launch_parts.extend(
                [
                    "/usr/bin/flatpak-spawn",
                    "--host",
                    "--",
                    "flatpak",
                    "run",
                    config.APP_ID,
                    *launcher_args,
                ]
            )
        else:
            fp_cmd = flatpak_bin.strip() or "/usr/bin/flatpak"
            launch_parts.extend([fp_cmd, "run", config.APP_ID, *launcher_args])
    else:
        launcher_dir = str(resolved_repo / "launcher")
        py_cmd = python_bin.strip() or "/usr/bin/python3"
        if is_flatpak_steam:
            launch_parts.extend(
                [
                    "/usr/bin/flatpak-spawn",
                    "--host",
                    f"--env=PYTHONPATH={launcher_dir}",
                    "--",
                    py_cmd,
                    "-m",
                    "victory_launcher",
                    *launcher_args,
                ]
            )
        else:
            launch_parts.extend(
                [
                    f"PYTHONPATH={launcher_dir}",
                    py_cmd,
                    "-m",
                    "victory_launcher",
                    *launcher_args,
                ]
            )

    launch_options = " ".join(_quote_launch_arg(tok) for tok in launch_parts)
    return (
        SteamShortcutSpec(
            app_name=app_name,
            exe=exe,
            start_dir=start_dir,
            launch_options=launch_options,
            allow_overlay=0 if options.no_overlay else 1,
            flatpak_app_id="",
            launch_mode=options.launch_mode,
            uses_flatpak_launcher=flatpak_launcher_installed,
            uses_flatpak_steam_bridge=is_flatpak_steam,
        ),
        "",
    )


def format_manual_command(spec: SteamShortcutSpec) -> str:
    """Format a readable copy-paste summary of Target, Start In, and Launch Options."""
    return (
        f"Target:         {spec.exe}\n"
        f"Start In:       {spec.start_dir}\n"
        f"Launch Options: {spec.launch_options}"
    )


# ---------------------------------------------------------------------------
# Safe atomic upsert & removal on `shortcuts.vdf`
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class SteamShortcutWriteResult:
    """Outcome of adding, updating, or removing a Steam shortcut."""

    ok: bool
    action: str  # "added" | "updated" | "removed" | "error"
    message: str
    shortcuts_path: Path
    appid: int = 0
    backup_path: Path | None = None


def _next_shortcut_index(table: Mapping[str, Any]) -> str:
    numeric = [int(k) for k in table if str(k).isdigit()]
    return str((max(numeric) + 1) if numeric else 0)


def _write_vdf_atomically(
    shortcuts_path: Path,
    root: Mapping[str, Any],
    *,
    had_existing: bool,
    original_bytes: bytes,
) -> Path | None:
    shortcuts_path.parent.mkdir(parents=True, exist_ok=True)
    backup_path: Path | None = None
    if had_existing and original_bytes:
        backup_path = shortcuts_path.with_name(f"{shortcuts_path.name}.xmemlauncher.bak")
        backup_tmp = shortcuts_path.with_name(f".{shortcuts_path.name}.bak.tmp")
        backup_tmp.write_bytes(original_bytes)
        os.replace(backup_tmp, backup_path)

    encoded = dumps_binary_vdf(root)
    # Sanity round-trip before touching the live file.
    loads_binary_vdf(encoded)

    tmp_path = shortcuts_path.with_name(f".{shortcuts_path.name}.xmemlauncher.tmp")
    tmp_path.write_bytes(encoded)
    os.replace(tmp_path, shortcuts_path)
    return backup_path


def upsert_steam_shortcut(
    account: SteamAccount,
    spec: SteamShortcutSpec,
    *,
    repo: Path,
    icon_host_path: Path | None = None,
    home: Path | None = None,
) -> SteamShortcutWriteResult:
    """Add or update the Xmemlauncher shortcut in `account.shortcuts_path` atomically."""
    shortcuts_path = account.shortcuts_path
    had_existing = shortcuts_path.is_file()
    original_bytes = b""

    if had_existing:
        try:
            original_bytes = shortcuts_path.read_bytes()
            root = loads_binary_vdf(original_bytes)
        except (OSError, VdfFormatError) as exc:
            return SteamShortcutWriteResult(
                ok=False,
                action="error",
                message=f"Refusing to modify {shortcuts_path}: could not parse existing file ({exc}).",
                shortcuts_path=shortcuts_path,
            )
    else:
        root = {"shortcuts": {}}

    skey = _shortcuts_root_key(root)
    table = root.get(skey)
    if not isinstance(table, dict):
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"Unexpected structure in {shortcuts_path}: 'shortcuts' root is not a map.",
            shortcuts_path=shortcuts_path,
        )

    target_repo = _normalize_repo_str(str(repo))
    matched_key: str | None = None
    for idx_key, entry in table.items():
        if not isinstance(entry, Mapping):
            continue
        found = inspect_managed_shortcut(str(idx_key), entry)
        if found is None:
            continue
        if found.launch_mode != spec.launch_mode:
            continue
        if found.repo_path and _normalize_repo_str(found.repo_path) != target_repo:
            continue
        matched_key = str(idx_key)
        break

    icon_str = (
        steam_visible_icon_path(account, icon_host_path, home=home)
        if icon_host_path is not None
        else ""
    )

    if matched_key is not None:
        existing_entry = dict(table[matched_key])
        raw_existing_id = _entry_get(existing_entry, "appid", 0)
        if isinstance(raw_existing_id, int) and raw_existing_id != 0:
            appid_unsigned = raw_existing_id & 0xFFFFFFFF
        else:
            appid_unsigned = compute_shortcut_appid(spec.exe, spec.app_name)
            _entry_set(existing_entry, "appid", to_signed_i32(appid_unsigned))

        _entry_set(existing_entry, "AppName", spec.app_name)
        _entry_set(existing_entry, "Exe", spec.exe)
        _entry_set(existing_entry, "StartDir", spec.start_dir)
        _entry_set(existing_entry, "LaunchOptions", spec.launch_options)
        _entry_set(existing_entry, "AllowOverlay", spec.allow_overlay)
        if not str(_entry_get(existing_entry, "icon", "") or "").strip() and icon_str:
            _entry_set(existing_entry, "icon", icon_str)
        table[matched_key] = existing_entry
        action = "updated"
    else:
        appid_unsigned = compute_shortcut_appid(spec.exe, spec.app_name)
        new_key = _next_shortcut_index(table)
        table[new_key] = {
            "appid": to_signed_i32(appid_unsigned),
            "AppName": spec.app_name,
            "Exe": spec.exe,
            "StartDir": spec.start_dir,
            "icon": icon_str,
            "ShortcutPath": "",
            "LaunchOptions": spec.launch_options,
            "IsHidden": 0,
            "AllowDesktopConfig": 1,
            "AllowOverlay": spec.allow_overlay,
            "OpenVR": 0,
            "Devkit": 0,
            "DevkitGameID": "",
            "DevkitOverrideAppID": 0,
            "LastPlayTime": 0,
            "FlatpakAppID": spec.flatpak_app_id,
            "tags": {},
        }
        action = "added"

    try:
        backup_path = _write_vdf_atomically(
            shortcuts_path,
            root,
            had_existing=had_existing,
            original_bytes=original_bytes,
        )
    except (OSError, VdfFormatError) as exc:
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"Could not write {shortcuts_path}: {exc}",
            shortcuts_path=shortcuts_path,
        )

    verb = "Updated" if action == "updated" else "Added"
    return SteamShortcutWriteResult(
        ok=True,
        action=action,
        message=f"{verb} {spec.app_name!r} in {account.display_label}.",
        shortcuts_path=shortcuts_path,
        appid=appid_unsigned,
        backup_path=backup_path,
    )


def remove_steam_shortcut(
    account: SteamAccount,
    *,
    repo: Path,
    launch_mode: str | None = None,
) -> SteamShortcutWriteResult:
    """Remove matching Xmemlauncher shortcut(s) from `account.shortcuts_path` cleanly."""
    shortcuts_path = account.shortcuts_path
    if not shortcuts_path.is_file():
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"No shortcuts.vdf found at {shortcuts_path}.",
            shortcuts_path=shortcuts_path,
        )

    try:
        original_bytes = shortcuts_path.read_bytes()
        root = loads_binary_vdf(original_bytes)
    except (OSError, VdfFormatError) as exc:
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"Refusing to modify {shortcuts_path}: could not parse existing file ({exc}).",
            shortcuts_path=shortcuts_path,
        )

    skey = _shortcuts_root_key(root)
    table = root.get(skey)
    if not isinstance(table, dict):
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"Unexpected structure in {shortcuts_path}.",
            shortcuts_path=shortcuts_path,
        )

    target_repo = _normalize_repo_str(str(repo))
    kept: list[Any] = []
    removed_names: list[str] = []

    for idx_key, entry in table.items():
        if isinstance(entry, Mapping):
            found = inspect_managed_shortcut(str(idx_key), entry)
            matches_mode = launch_mode is None or (found is not None and found.launch_mode == launch_mode)
            matches_repo = found is not None and (
                not found.repo_path or _normalize_repo_str(found.repo_path) == target_repo
            )
            if found is not None and matches_mode and matches_repo:
                removed_names.append(found.app_name or "VIctory-xmem")
                continue
        kept.append(entry)

    if not removed_names:
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"No matching Xmemlauncher shortcut found in {account.display_label}.",
            shortcuts_path=shortcuts_path,
        )

    root[skey] = {str(i): item for i, item in enumerate(kept)}
    try:
        backup_path = _write_vdf_atomically(
            shortcuts_path,
            root,
            had_existing=True,
            original_bytes=original_bytes,
        )
    except (OSError, VdfFormatError) as exc:
        return SteamShortcutWriteResult(
            ok=False,
            action="error",
            message=f"Could not write {shortcuts_path}: {exc}",
            shortcuts_path=shortcuts_path,
        )

    return SteamShortcutWriteResult(
        ok=True,
        action="removed",
        message=f"Removed {', '.join(repr(n) for n in removed_names)} from {account.display_label}.",
        shortcuts_path=shortcuts_path,
        backup_path=backup_path,
    )


def detect_host_flatpak_bin() -> str:
    """Locate `flatpak` outside Flatpak, falling back to `/usr/bin/flatpak`."""
    found = shutil.which("flatpak")
    return found if found else "/usr/bin/flatpak"
