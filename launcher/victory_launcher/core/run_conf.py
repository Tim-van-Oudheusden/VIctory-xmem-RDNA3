"""Non-destructive parser and atomic editor for `run.conf` and `run.conf.default`.

Matches the exact syntax and editing rules of `crates/victory-core/src/menu.rs`
while also supporting path-valued keys like `GAME=` and `PROTON=`:
- Loading NEVER modifies `run.conf`.
- Saving ONLY edits keys whose explicit value actually changed compared to what
  was on disk.
- All comments, blank lines, ordering, unknown keys, and unrelated lines remain
  byte-for-byte intact.
- Setting a key replaces its last active assignment, uncomments a `#KEY=...`
  template line if present, or appends a new `KEY=value` line at the end.
- Unsetting a key comments out its active assignment line(s) with `#`, preserving
  user history.
"""

from __future__ import annotations

import os
import re
import shlex
from dataclasses import dataclass, field
from pathlib import Path

_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_PLAIN_VAL_RE = re.compile(r"^[A-Za-z0-9._:/+-]+$")
CUSTOM_PRESET = "custom"


@dataclass(frozen=True)
class SettingDef:
    """One setting definition parsed from `run.conf.default`."""

    name: str
    label: str
    group: str
    help_text: str
    choices: tuple[str, ...]
    default: str


def parse_defaults(text: str) -> list[SettingDef]:
    """Parse `run.conf.default` into ordered `SettingDef` entries.

    Follows `crates/victory-core/src/menu.rs::parse_defs`.
    """
    out: list[SettingDef] = []
    help_lines: list[str] = []
    choices: list[str] | None = None
    label: str | None = None
    group = ""

    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("#"):
            comment = line[1:].strip()
            if comment.startswith("label:"):
                label = comment[len("label:") :].strip()
            elif comment.startswith("group:"):
                group = comment[len("group:") :].strip()
            elif comment.startswith("choices:"):
                raw_choices = comment[len("choices:") :].strip()
                choices = [item.strip() for item in raw_choices.split("|") if item.strip()]
            elif comment:
                help_lines.append(comment)
        elif "=" in line:
            name, default = line.split("=", 1)
            name = name.strip()
            default = default.strip()
            if _KEY_RE.match(name) and all(c.isalnum() or c in "-_." for c in default):
                out.append(
                    SettingDef(
                        name=name,
                        label=label or name,
                        group=group,
                        help_text=" ".join(help_lines),
                        choices=tuple(choices) if choices is not None else ("0", "1"),
                        default=default,
                    )
                )
            help_lines.clear()
            choices = None
            label = None
        else:
            help_lines.clear()
            choices = None
            label = None
    return out


def _parse_assignment_line(line: str) -> tuple[str, str] | None:
    """Return `(key, raw_rhs)` if `line` is an active shell assignment, else None."""
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        return None
    if stripped.startswith("export "):
        stripped = stripped[len("export ") :].lstrip()
    if "=" not in stripped:
        return None
    key, rhs = stripped.split("=", 1)
    key = key.strip()
    if not _KEY_RE.match(key):
        return None
    return key, rhs


def _parse_commented_key(line: str) -> str | None:
    """Return `key` if `line` is a commented assignment like `#KEY=...` or `# KEY=...`."""
    stripped = line.lstrip()
    if not stripped.startswith("#"):
        return None
    after_hash = stripped[1:].lstrip()
    if after_hash.startswith("export "):
        after_hash = after_hash[len("export ") :].lstrip()
    if "=" not in after_hash:
        return None
    key, _ = after_hash.split("=", 1)
    key = key.strip()
    if not _KEY_RE.match(key):
        return None
    return key


def _unquote_shell_value(raw_rhs: str) -> str:
    """Extract the effective value from a shell assignment RHS."""
    rhs = raw_rhs.strip()
    if not rhs:
        return ""
    # Strip trailing inline comment preceded by whitespace when outside quotes.
    try:
        tokens = shlex.split(rhs, comments=True, posix=True)
        if len(tokens) == 1:
            return tokens[0]
        if len(tokens) > 1:
            return " ".join(tokens)
    except ValueError:
        pass
    # Fallback matching menu.rs
    rhs = rhs.split(" #", 1)[0].strip()
    if len(rhs) >= 2 and rhs[0] == rhs[-1] and rhs[0] in ("'", '"'):
        return rhs[1:-1]
    return rhs


def format_shell_value(value: str) -> str:
    """Format a setting value cleanly for shell sourcing in `run.conf`."""
    if not value:
        return ""
    if _PLAIN_VAL_RE.match(value):
        return value
    return shlex.quote(value)


def parse_conf_values(text: str) -> dict[str, str]:
    """Return the last active value for every assigned variable in `run.conf` text."""
    values: dict[str, str] = {}
    for line in text.splitlines():
        parsed = _parse_assignment_line(line)
        if parsed is None:
            continue
        key, rhs = parsed
        val = _unquote_shell_value(rhs)
        if val != "":
            values[key] = val
        else:
            # Explicit empty assignment `FOO=` unsets it semantically for run.sh defaults.
            values.pop(key, None)
    return values


def load_presets(repo: Path) -> dict[str, dict[str, str]]:
    """Load `presets/<name>.conf` mappings if present."""
    presets_dir = repo / "presets"
    if not presets_dir.is_dir():
        return {}
    result: dict[str, dict[str, str]] = {}
    for conf_file in sorted(presets_dir.glob("*.conf")):
        try:
            text = conf_file.read_text(encoding="utf-8")
        except OSError:
            continue
        result[conf_file.stem] = parse_conf_values(text)
    return result


def read_attention(repo: Path) -> dict[str, str]:
    """Read `local/attention` written by the game when it auto-disabled a setting."""
    attention_path = repo / "local" / "attention"
    if not attention_path.is_file():
        return {}
    out: dict[str, str] = {}
    try:
        for line in attention_path.read_text(encoding="utf-8", errors="replace").splitlines():
            if "=" in line:
                name, reason = line.split("=", 1)
                name = name.strip()
                if name:
                    out[name] = reason.strip()
    except OSError:
        return {}
    return out


def apply_edits(original_text: str, changes: dict[str, str | None]) -> str:
    """Return updated `run.conf` text with only `changes` applied.

    - `changes[key] = "val"` sets/updates `key` to `"val"`.
    - `changes[key] = None` unsets `key` by commenting out active lines for `key`.
    - Keys whose requested value already matches the current effective value in
      `original_text` are NOT touched at all, keeping diffs minimal and comments
      intact.
    """
    current = parse_conf_values(original_text)
    effective_changes: dict[str, str | None] = {}
    for key, desired in changes.items():
        if not _KEY_RE.match(key):
            raise ValueError(f"Invalid variable name: {key!r}")
        normalized = None if (desired is None or desired == "") else str(desired)
        if current.get(key) != normalized:
            effective_changes[key] = normalized

    if not effective_changes:
        return original_text

    lines = original_text.splitlines()
    for key, value in effective_changes.items():
        _edit_lines(lines, key, value)

    if not lines:
        return ""
    return "\n".join(lines) + "\n"


def _edit_lines(lines: list[str], key: str, value: str | None) -> None:
    """Mutate `lines` in place for a single key change, mirroring `menu.rs::edit`."""
    active_indices = [
        idx
        for idx, line in enumerate(lines)
        if (parsed := _parse_assignment_line(line)) is not None and parsed[0] == key
    ]

    if value is None:
        for idx in active_indices:
            lines[idx] = "#" + lines[idx]
        return

    rendered = f"{key}={format_shell_value(value)}"
    if active_indices:
        # Preserve any earlier duplicate lines untouched or replace last active assignment
        # (matches menu.rs: `rposition(sets)`).
        lines[active_indices[-1]] = rendered
        return

    # Look for a commented template line `#KEY=...` or `# KEY=...` to uncomment in place.
    for idx, line in enumerate(lines):
        if _parse_commented_key(line) == key:
            lines[idx] = rendered
            return

    lines.append(rendered)


@dataclass
class RunConfDocument:
    """In-memory view of a repository's `run.conf`, `run.conf.default`, and presets."""

    repo: Path
    raw_text: str = ""
    exists: bool = False
    defaults: list[SettingDef] = field(default_factory=list)
    presets: dict[str, dict[str, str]] = field(default_factory=dict)
    explicit: dict[str, str] = field(default_factory=dict)
    attention: dict[str, str] = field(default_factory=dict)

    @property
    def conf_path(self) -> Path:
        return self.repo / "run.conf"

    @property
    def defaults_path(self) -> Path:
        return self.repo / "run.conf.default"

    @classmethod
    def load(cls, repo: Path) -> RunConfDocument:
        """Read `run.conf.default`, `presets/*.conf`, and `run.conf` without modifying disk."""
        defaults_path = repo / "run.conf.default"
        conf_path = repo / "run.conf"

        defaults_text = defaults_path.read_text(encoding="utf-8") if defaults_path.is_file() else ""
        defaults = parse_defaults(defaults_text)
        presets = load_presets(repo)
        exists = conf_path.is_file()
        raw_text = conf_path.read_text(encoding="utf-8") if exists else ""
        explicit = parse_conf_values(raw_text)
        attention = read_attention(repo)
        return cls(
            repo=repo,
            raw_text=raw_text,
            exists=exists,
            defaults=defaults,
            presets=presets,
            explicit=explicit,
            attention=attention,
        )

    def active_preset_name(self, pending: dict[str, str | None] | None = None) -> str | None:
        """Return currently selected `VICTORY_PRESET` name, considering pending edits."""
        if pending and "VICTORY_PRESET" in pending:
            val = pending["VICTORY_PRESET"]
            return val if val else None
        return self.explicit.get("VICTORY_PRESET")

    def preset_owned_keys(self) -> set[str]:
        """Return the union of setting keys controlled by any `presets/*.conf` file."""
        owned: set[str] = set()
        for values in self.presets.values():
            owned.update(k for k in values if k != "VICTORY_PRESET")
        return owned

    def default_for(self, key: str) -> str | None:
        """Return the `run.conf.default` fallback value for `key`, or None if unset."""
        for setting in self.defaults:
            if setting.name == key:
                return setting.default or None
        return None

    def _resolved_value(self, key: str, raw: str | None) -> str | None:
        """Normalize an optional setting value against its `run.conf.default` fallback."""
        if raw is not None and raw != "":
            return raw
        return self.default_for(key)

    def is_named_preset(self, name: str | None) -> bool:
        """Return True if `name` refers to a concrete `presets/<name>.conf` bundle."""
        return bool(name and name in self.presets)

    def current_explicit(
        self,
        key: str,
        pending: dict[str, str | None] | None = None,
    ) -> str | None:
        """Return the active explicit value for `key` (pending edit over disk `run.conf`)."""
        if pending and key in pending:
            val = pending[key]
            return val if (val is not None and val != "") else None
        return self.explicit.get(key)

    def _effective_explicit_or_preset(
        self,
        key: str,
        pending: dict[str, str | None] | None = None,
    ) -> str | None:
        """Return explicit value or inherited preset value for `key`, or None if neither sets it."""
        explicit_val = self.current_explicit(key, pending)
        if explicit_val is not None:
            return explicit_val
        preset_name = self.active_preset_name(pending)
        if preset_name and key != "VICTORY_PRESET":
            return self.presets.get(preset_name, {}).get(key)
        return None

    def matching_named_preset(self, values_by_key: dict[str, str | None]) -> str | None:
        """Return the named preset whose settings match `values_by_key` exactly, else None."""
        owned = self.preset_owned_keys()
        if not owned:
            return None
        for name, preset_map in self.presets.items():
            if all(
                self._resolved_value(k, values_by_key.get(k)) == self._resolved_value(k, preset_map.get(k))
                for k in owned
            ):
                return name
        return None

    def preset_diverged_from(self, pending: dict[str, str | None] | None = None) -> str | None:
        """If a named preset is active but explicit overrides diverge from it, return that preset name."""
        preset_name = self.active_preset_name(pending)
        if not self.is_named_preset(preset_name):
            return None
        assert preset_name is not None
        owned = self.preset_owned_keys()
        preset_map = self.presets[preset_name]
        for key in owned:
            cur_val = self._effective_explicit_or_preset(key, pending)
            if self._resolved_value(key, cur_val) != self._resolved_value(key, preset_map.get(key)):
                return preset_name
        return None

    def display_preset_name(self, pending: dict[str, str | None] | None = None) -> str | None:
        """Return the preset label to show in UI: named preset, `'custom'` if customized, or None."""
        raw = self.active_preset_name(pending)
        if raw == CUSTOM_PRESET:
            return CUSTOM_PRESET
        if self.preset_diverged_from(pending) is not None:
            return CUSTOM_PRESET
        return raw

    def _set_pending(self, pending: dict[str, str | None], key: str, value: str | None) -> None:
        """Write `key -> value` into `pending`, pruning entries that match disk `self.explicit`."""
        normalized = None if (value is None or value == "") else str(value)
        if normalized == self.explicit.get(key):
            pending.pop(key, None)
        else:
            pending[key] = normalized

    def record_setting_edit(
        self,
        pending: dict[str, str | None],
        key: str,
        value: str | None,
    ) -> bool:
        """Apply a UI edit for `key` into `pending`, maintaining preset / `custom` invariants.

        - Selecting a named preset or clearing `VICTORY_PRESET` resets all preset-owned keys.
        - Explicitly selecting `VICTORY_PRESET=custom` materializes the current preset-owned values.
        - Editing any preset-owned key while a preset is active materializes the other preset keys,
          applies the override (including `None` / Off), and switches `VICTORY_PRESET` to `custom`
          — or collapses cleanly back to a named preset when all preset-owned keys match it again.
        - Editing non-preset keys (or editing when no preset is active) leaves `VICTORY_PRESET` alone.

        Returns True when the caller should rebuild setting rows (preset or preset-owned rows changed).
        """
        normalized = None if (value is None or value == "") else str(value)
        owned = self.preset_owned_keys()

        if key == "VICTORY_PRESET":
            if normalized == CUSTOM_PRESET:
                snapshot = {k: self._effective_explicit_or_preset(k, pending) for k in owned}
                for k, val in snapshot.items():
                    self._set_pending(pending, k, val)
                self._set_pending(pending, "VICTORY_PRESET", CUSTOM_PRESET)
                return True
            for k in owned:
                self._set_pending(pending, k, None)
            self._set_pending(pending, "VICTORY_PRESET", normalized)
            return True

        if key in owned:
            cur_preset = self.active_preset_name(pending)
            if cur_preset is not None:
                snapshot = {k: self._effective_explicit_or_preset(k, pending) for k in owned}
                snapshot[key] = normalized
                matched = self.matching_named_preset(snapshot)
                if matched is not None:
                    for k in owned:
                        self._set_pending(pending, k, None)
                    self._set_pending(pending, "VICTORY_PRESET", matched)
                    return True
                for k, val in snapshot.items():
                    self._set_pending(pending, k, val)
                self._set_pending(pending, "VICTORY_PRESET", CUSTOM_PRESET)
                return cur_preset != CUSTOM_PRESET

        self._set_pending(pending, key, normalized)
        return False

    def effective_value(
        self,
        key: str,
        *,
        pending: dict[str, str | None] | None = None,
    ) -> tuple[str | None, str]:
        """Return `(value, source)` where source is `'explicit'`, `'preset:<name>'`, or `'default'`."""
        if pending and key in pending:
            val = pending[key]
            if val is not None and val != "":
                return val, "explicit"
        elif key in self.explicit:
            return self.explicit[key], "explicit"

        preset_name = self.active_preset_name(pending)
        if preset_name and key != "VICTORY_PRESET":
            preset_map = self.presets.get(preset_name, {})
            if key in preset_map:
                return preset_map[key], f"preset:{preset_name}"

        for setting in self.defaults:
            if setting.name == key:
                return (setting.default or None), "default"
        return None, "default"

    def save_changes(self, changes: dict[str, str | None]) -> bool:
        """Atomically apply `changes` to `run.conf`. Returns True if file was written.

        Re-reads current disk text first so concurrent edits (e.g. from the F1
        in-game menu or a text editor) are never clobbered.
        """
        disk_text = self.conf_path.read_text(encoding="utf-8") if self.conf_path.is_file() else ""
        new_text = apply_edits(disk_text, changes)
        if new_text == disk_text:
            # Refresh local snapshot without touching disk.
            self.raw_text = disk_text
            self.exists = self.conf_path.is_file()
            self.explicit = parse_conf_values(disk_text)
            return False

        self.conf_path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self.conf_path.with_name("run.conf.launcher.tmp")
        tmp.write_text(new_text, encoding="utf-8")
        os.replace(tmp, self.conf_path)
        self.raw_text = new_text
        self.exists = True
        self.explicit = parse_conf_values(new_text)
        return True
