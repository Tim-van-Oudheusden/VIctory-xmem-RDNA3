"""Headless direct-launch CLI (`xmemlauncher --play`) with zero GTK dependencies.

Lets users boot VIctory straight from a terminal, desktop quick action, or Steam
Non-Steam Game launch option:

    flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --play

Reads the saved repository path, Gamescope wrapper options, and Nix shell
setting from `~/.config/xmemlauncher/launcher.json` (plus `VICTORY_OUTPUT` from
`run.conf` when Gamescope matches the game output) and hands off directly to
`./run.sh play` on the host via `flatpak-spawn --host` (inside Flatpak) or
directly (outside Flatpak) without ever importing GTK or opening a window.
"""

from __future__ import annotations

import argparse
import os
import re
import shlex
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import TextIO

from victory_launcher.core.commands import (
    HostCommand,
    list_active_scopes_command,
    parse_active_scopes,
    run_script_command,
    stop_scopes_command,
    wrap_nix_shell,
)
from victory_launcher.core.gamescope import GamescopeOptions, build_gamescope_argv
from victory_launcher.core.launcher_config import (
    LauncherConfig,
    detect_repo_candidates,
    validate_repo_dir,
)
from victory_launcher.core.run_conf import RunConfDocument

_ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")

# Variables inspected by env.sh / early run.sh before positional KEY=VALUE parsing.
EARLY_ENV_KEYS: frozenset[str] = frozenset(
    {
        "EXE",
        "VERBOSE",
        "PROTON",
        "GAME",
        "PATCHED_WINESERVER",
    }
)

# Steam, Gaming Mode, Vulkan overlay, and Steam Input env vars forwarded across
# `flatpak-spawn --host`. Intentionally omits sandbox-remapped DISPLAY/WAYLAND_DISPLAY.
STEAM_PASSTHROUGH_KEYS: tuple[str, ...] = (
    "SteamGameId",
    "SteamOverlayGameId",
    "SteamAppId",
    "SteamGamepadUI",
    "SteamTenfoot",
    "SteamDeck",
    "STEAM_DECK",
    "SteamOS",
    "GAMESCOPE_WAYLAND_DISPLAY",
    "ENABLE_VK_LAYER_VALVE_steam_overlay_1",
    "DISABLE_VK_LAYER_VALVE_steam_overlay_1",
    "SDL_GAMECONTROLLERCONFIG",
    "SDL_GAMECONTROLLER_IGNORE_DEVICES",
    "SDL_GAMECONTROLLER_IGNORE_DEVICES_EXCEPT",
    "SDL_GAMECONTROLLER_ALLOW_STEAM_VIRTUAL_GAMEPAD",
    "EnableConfiguratorSupport",
)


def in_gamescope_session(environ: Mapping[str, str]) -> bool:
    """Return True when already inside a Gamescope / Steam Gaming Mode compositor."""
    if environ.get("GAMESCOPE_WAYLAND_DISPLAY", "").strip():
        return True
    if environ.get("SteamGamepadUI", "").strip() == "1":
        return True
    desktop = environ.get("XDG_CURRENT_DESKTOP", "").strip().lower()
    return desktop == "gamescope" or "gamescope" in desktop.split(":")


@dataclass(frozen=True)
class DirectPlayRequest:
    """Parsed arguments for `xmemlauncher --play`."""

    run_stale: bool = False
    no_gamescope: bool = False
    force_gamescope: bool = False
    steam: bool = False
    no_overlay: bool = False
    repo: str = ""
    dry_run: bool = False
    extra_vars: dict[str, str] | None = None


def is_stop_invocation(argv: Sequence[str]) -> bool:
    """Return True when CLI args ask to stop active game sessions without opening GTK."""
    skip_next = False
    saw_positional = False
    for token in argv:
        if skip_next:
            skip_next = False
            continue
        if token == "--":
            break
        if token == "--stop":
            return True
        if token == "--repo":
            skip_next = True
            continue
        if token.startswith("-"):
            continue
        if not saw_positional:
            saw_positional = True
            if token == "stop":
                return True
    return False


def is_direct_play_invocation(argv: Sequence[str]) -> bool:
    """Return True when CLI args ask to directly launch the game without the GUI.

    Recognizes `--play`, `-p`, or a leading `play` positional token before `--`.
    """
    skip_next = False
    saw_positional = False
    for token in argv:
        if skip_next:
            skip_next = False
            continue
        if token == "--":
            break
        if token in ("--play", "-p"):
            return True
        if token == "--repo":
            skip_next = True
            continue
        if token.startswith("-"):
            continue
        if not saw_positional:
            saw_positional = True
            if token == "play":
                return True
    return False


def _strip_play_subcommand(argv: Sequence[str]) -> list[str]:
    """Normalize a leading `play` positional alias into `--play` before argparse."""
    out: list[str] = []
    skip_next = False
    replaced = False
    after_sep = False
    for token in argv:
        if after_sep:
            out.append(token)
            continue
        if skip_next:
            skip_next = False
            out.append(token)
            continue
        if token == "--":
            after_sep = True
            out.append(token)
            continue
        if token == "--repo":
            skip_next = True
            out.append(token)
            continue
        if not replaced and not token.startswith("-") and token == "play":
            replaced = True
            out.append("--play")
            continue
        out.append(token)
    return out


def build_arg_parser() -> argparse.ArgumentParser:
    """Build the argument parser for direct-play CLI invocations."""
    parser = argparse.ArgumentParser(
        prog="xmemlauncher",
        description=(
            "Launch VIctory-xmem directly using saved Xmemlauncher settings "
            "(repository, Gamescope, and Nix shell) without opening the launcher window."
        ),
        epilog=(
            "Examples:\n"
            "  flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --play\n"
            "  flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --play --steam\n"
            "  flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --play --no-gamescope\n"
            "  flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --play --run-stale MUTE=1\n"
            "  flatpak run --user io.github.tim_van_oudheusden.Xmemlauncher --stop\n"
        ),
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "-p",
        "--play",
        action="store_true",
        help="Immediately boot the game without opening the launcher window.",
    )
    parser.add_argument(
        "--steam",
        action="store_true",
        help=(
            "Steam shortcut launch mode: forwards Steam/overlay/controller env vars and "
            "skips nested Gamescope automatically inside Steam Gaming Mode."
        ),
    )
    parser.add_argument(
        "--run-stale",
        action="store_true",
        help="Start victory.exe even if it predates the current checkout (sets RUN_STALE=1).",
    )
    gs_group = parser.add_mutually_exclusive_group()
    gs_group.add_argument(
        "--no-gamescope",
        action="store_true",
        help="Bypass saved Gamescope wrapper settings for this launch.",
    )
    gs_group.add_argument(
        "--gamescope",
        action="store_true",
        help="Force saved Gamescope wrapper even when already inside Steam Gaming Mode.",
    )
    parser.add_argument(
        "--no-overlay",
        action="store_true",
        help="Disable the Steam Vulkan overlay layer for this launch.",
    )
    parser.add_argument(
        "--repo",
        default="",
        metavar="PATH",
        help="Use a specific VIctory-xmem repository checkout instead of the saved path.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the resolved host command and exit without starting the game.",
    )
    parser.add_argument(
        "overrides",
        nargs="*",
        metavar="KEY=VALUE",
        help="Optional KEY=VALUE overrides forwarded to ./run.sh play.",
    )
    return parser


def parse_direct_play_args(argv: Sequence[str]) -> DirectPlayRequest:
    """Parse CLI arguments for `--play` into a validated `DirectPlayRequest`."""
    parser = build_arg_parser()
    normalized = _strip_play_subcommand(argv)
    ns = parser.parse_intermixed_args(normalized)

    extra_vars: dict[str, str] = {}
    for token in ns.overrides:
        if "=" not in token:
            parser.error(f"unexpected argument {token!r}; pass overrides as KEY=VALUE")
        key, val = token.split("=", 1)
        if not _ENV_KEY_RE.match(key):
            parser.error(f"invalid override name {key!r}; expected KEY=VALUE")
        extra_vars[key] = val

    return DirectPlayRequest(
        run_stale=bool(ns.run_stale),
        no_gamescope=bool(ns.no_gamescope),
        force_gamescope=bool(ns.gamescope),
        steam=bool(ns.steam),
        no_overlay=bool(ns.no_overlay),
        repo=str(ns.repo or "").strip(),
        dry_run=bool(ns.dry_run),
        extra_vars=extra_vars,
    )


def resolve_play_repo(
    explicit_repo: str,
    cfg: LauncherConfig,
    *,
    home: Path | None = None,
) -> tuple[Path | None, str]:
    """Resolve and validate the VIctory-xmem checkout directory to launch from."""
    if explicit_repo:
        ok, msg = validate_repo_dir(explicit_repo)
        if not ok:
            return None, f"Invalid --repo path: {msg}"
        return Path(explicit_repo).expanduser().resolve(), ""

    if cfg.repo_path:
        ok, msg = validate_repo_dir(cfg.repo_path)
        if not ok:
            return (
                None,
                f"Saved repository is invalid ({msg}). "
                "Open Xmemlauncher to pick a checkout or pass --repo PATH.",
            )
        return Path(cfg.repo_path).expanduser().resolve(), ""

    candidates = detect_repo_candidates(home=home)
    if candidates:
        return candidates[0], ""

    return (
        None,
        "No VIctory-xmem repository configured. "
        "Open Xmemlauncher to select or download one, or pass --repo PATH.",
    )


def build_direct_play_command(
    request: DirectPlayRequest,
    *,
    cfg: LauncherConfig | None = None,
    home: Path | None = None,
    environ: Mapping[str, str] | None = None,
) -> tuple[HostCommand | None, str]:
    """Build the exact host `HostCommand` for a `--play` launch."""
    active_cfg = cfg if cfg is not None else LauncherConfig.load(home=home)
    repo, err = resolve_play_repo(request.repo, active_cfg, home=home)
    if repo is None:
        return None, err

    overrides = dict(request.extra_vars or {})
    run_stale = request.run_stale
    extra_env: dict[str, str] = {}
    script_vars: dict[str, str] = {}

    for key, val in overrides.items():
        if key == "RUN_STALE":
            if val == "1":
                run_stale = True
            else:
                run_stale = False
                extra_env["RUN_STALE"] = val
        elif key in EARLY_ENV_KEYS:
            extra_env[key] = val
            script_vars[key] = val
        else:
            script_vars[key] = val

    env_source = os.environ if environ is None else environ
    for steam_key in STEAM_PASSTHROUGH_KEYS:
        steam_val = env_source.get(steam_key, "")
        if steam_val and steam_key not in extra_env:
            extra_env[steam_key] = steam_val

    if request.no_overlay:
        extra_env.pop("ENABLE_VK_LAYER_VALVE_steam_overlay_1", None)
        extra_env["DISABLE_VK_LAYER_VALVE_steam_overlay_1"] = "1"

    wrapper: list[str] = []
    gs_opts = GamescopeOptions.from_mapping(active_cfg.gamescope)
    skip_nested_gamescope = (
        (request.steam or bool(env_source.get("SteamGameId")) or bool(env_source.get("SteamGamepadUI")))
        and in_gamescope_session(env_source)
        and not request.force_gamescope
    )
    if gs_opts.enabled and not request.no_gamescope and not skip_nested_gamescope:
        game_output = script_vars.get("VICTORY_OUTPUT", "")
        if not game_output:
            doc = RunConfDocument.load(repo)
            eff_output, _ = doc.effective_value("VICTORY_OUTPUT")
            game_output = eff_output or ""
        wrapper = build_gamescope_argv(gs_opts, game_output=game_output)

    base_cmd = run_script_command(
        repo,
        "play",
        extra_vars=script_vars or None,
        run_stale=run_stale,
        wrapper=wrapper,
    )
    merged_env = dict(extra_env)
    merged_env.update(base_cmd.env)
    cmd = HostCommand(argv=base_cmd.argv, cwd=base_cmd.cwd, env=merged_env)
    cmd = wrap_nix_shell(cmd, active_cfg.nix_shell_file)
    return cmd, ""


def format_dry_run_command(cmd: HostCommand, *, in_flatpak: bool) -> str:
    """Format a shell-copyable one-line preview of the resolved command."""
    spawn_argv = cmd.to_spawn_argv(in_flatpak=in_flatpak)
    if not in_flatpak and cmd.env:
        prefix = ["env", *(f"{k}={cmd.env[k]}" for k in sorted(cmd.env))]
        return shlex.join([*prefix, *spawn_argv])
    return shlex.join(spawn_argv)


def run_direct_play(
    argv: Sequence[str],
    *,
    in_flatpak: bool | None = None,
    cfg: LauncherConfig | None = None,
    home: Path | None = None,
    environ: Mapping[str, str] | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    exec_fn: Callable[[list[str], Path | None, Mapping[str, str]], int] | None = None,
) -> int:
    """Execute a `--play` CLI invocation. Returns an exit code (or execs in-place)."""
    out_stream = sys.stdout if stdout is None else stdout
    err_stream = sys.stderr if stderr is None else stderr

    try:
        request = parse_direct_play_args(argv)
    except SystemExit as exc:
        code = exc.code
        return code if isinstance(code, int) else 1

    cmd, err = build_direct_play_command(request, cfg=cfg, home=home, environ=environ)
    if cmd is None:
        print(f"xmemlauncher: {err}", file=err_stream)
        return 2

    flatpak = Path("/.flatpak-info").exists() if in_flatpak is None else in_flatpak
    if request.dry_run:
        print(format_dry_run_command(cmd, in_flatpak=flatpak), file=out_stream)
        return 0

    spawn_argv = cmd.to_spawn_argv(in_flatpak=flatpak)
    exec_cwd = None if flatpak else cmd.cwd
    exec_env: Mapping[str, str] = {} if flatpak else cmd.env

    if exec_fn is not None:
        return exec_fn(spawn_argv, exec_cwd, exec_env)

    try:
        if exec_cwd is not None:
            os.chdir(exec_cwd)
        if exec_env:
            os.environ.update(exec_env)
        os.execvp(spawn_argv[0], spawn_argv)
    except OSError as exc:
        print(f"xmemlauncher: failed to execute {spawn_argv[0]}: {exc}", file=err_stream)
        return 127
    return 0


def run_headless_stop(
    argv: Sequence[str],
    *,
    in_flatpak: bool | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
    run_fn: Callable[[list[str]], tuple[int, str, str]] | None = None,
) -> int:
    """Stop active `um-*.scope` VIctory sessions without importing GTK."""
    import subprocess

    out_stream = sys.stdout if stdout is None else stdout
    err_stream = sys.stderr if stderr is None else stderr

    dry_run = "--dry-run" in argv
    if "--help" in argv or "-h" in argv:
        print(
            "usage: xmemlauncher --stop [--dry-run]\n\n"
            "Stop active VIctory-xmem systemd user scopes (um-*.scope) without opening the launcher window.",
            file=out_stream,
        )
        return 0

    flatpak = Path("/.flatpak-info").exists() if in_flatpak is None else in_flatpak

    def _default_run(cmd_argv: list[str]) -> tuple[int, str, str]:
        try:
            proc = subprocess.run(
                cmd_argv,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                errors="replace",
                timeout=15.0,
                check=False,
            )
            return proc.returncode, proc.stdout, proc.stderr
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 127, "", str(exc)

    runner = _default_run if run_fn is None else run_fn
    list_argv = list_active_scopes_command().to_spawn_argv(in_flatpak=flatpak)
    rc, list_out, list_err = runner(list_argv)
    if rc != 0:
        detail = list_err.strip() or f"exit code {rc}"
        print(f"xmemlauncher: could not query active sessions ({detail})", file=err_stream)
        return 1

    units = parse_active_scopes(list_out)
    if not units:
        print("No active VIctory session running.", file=out_stream)
        return 0

    stop_cmd = stop_scopes_command(units)
    if dry_run:
        print(format_dry_run_command(stop_cmd, in_flatpak=flatpak), file=out_stream)
        return 0

    stop_argv = stop_cmd.to_spawn_argv(in_flatpak=flatpak)
    stop_rc, _stop_out, stop_err = runner(stop_argv)
    if stop_rc != 0:
        detail = stop_err.strip() or f"exit code {stop_rc}"
        print(f"xmemlauncher: failed to stop {', '.join(units)} ({detail})", file=err_stream)
        return 1

    print(f"Stopped {', '.join(units)}", file=out_stream)
    return 0
