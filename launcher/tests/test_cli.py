"""Unit tests for the headless `--play` direct-launch CLI."""

from __future__ import annotations

import contextlib
import io
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from victory_launcher.core.cli import (
    DirectPlayRequest,
    build_direct_play_command,
    in_gamescope_session,
    is_direct_play_invocation,
    is_stop_invocation,
    parse_direct_play_args,
    run_direct_play,
    run_headless_stop,
)
from victory_launcher.core.launcher_config import LauncherConfig


def _make_fake_repo(root: Path, *, run_conf: str = "") -> Path:
    root.mkdir(parents=True, exist_ok=True)
    (root / "run.sh").write_text("#!/bin/bash\nexit 0\n", encoding="utf-8")
    (root / "run.conf.default").write_text(
        "# label: Output Resolution\n"
        "# choices: 1920x1080|2560x1440|3840x2160\n"
        "VICTORY_OUTPUT=2560x1440\n",
        encoding="utf-8",
    )
    if run_conf:
        (root / "run.conf").write_text(run_conf, encoding="utf-8")
    return root


class DirectPlayDetectionTests(unittest.TestCase):
    def test_gui_invocations_are_not_direct_play(self) -> None:
        self.assertFalse(is_direct_play_invocation([]))
        self.assertFalse(is_direct_play_invocation(["--smoke"]))
        self.assertFalse(is_direct_play_invocation(["--help"]))
        self.assertFalse(is_direct_play_invocation(["--repo", "/tmp/repo"]))
        self.assertFalse(is_direct_play_invocation(["--", "--play"]))
        self.assertFalse(is_direct_play_invocation(["--", "play"]))

    def test_direct_play_flags_and_subcommand_detected(self) -> None:
        self.assertTrue(is_direct_play_invocation(["--play"]))
        self.assertTrue(is_direct_play_invocation(["-p"]))
        self.assertTrue(is_direct_play_invocation(["play"]))
        self.assertTrue(is_direct_play_invocation(["--repo", "/tmp/repo", "--play"]))
        self.assertTrue(is_direct_play_invocation(["--repo=/tmp/repo", "-p"]))
        self.assertTrue(is_direct_play_invocation(["--no-gamescope", "play"]))
        self.assertTrue(is_direct_play_invocation(["--play", "--help"]))
        self.assertTrue(is_direct_play_invocation(["--play", "--", "MUTE=1"]))


class DirectPlayParsingTests(unittest.TestCase):
    def test_parse_flags_and_overrides(self) -> None:
        req = parse_direct_play_args(
            [
                "--play",
                "--run-stale",
                "--no-gamescope",
                "--repo",
                "/tmp/my-repo",
                "--dry-run",
                "MUTE=1",
                "VICTORY_BENCH=rt",
            ]
        )
        self.assertTrue(req.run_stale)
        self.assertTrue(req.no_gamescope)
        self.assertEqual(req.repo, "/tmp/my-repo")
        self.assertTrue(req.dry_run)
        self.assertEqual(req.extra_vars, {"MUTE": "1", "VICTORY_BENCH": "rt"})

    def test_parse_play_subcommand_and_double_dash_overrides(self) -> None:
        req = parse_direct_play_args(["play", "--no-gamescope", "--", "MUTE=1", "CONSOLE=series-s"])
        self.assertTrue(req.no_gamescope)
        self.assertEqual(req.extra_vars, {"MUTE": "1", "CONSOLE": "series-s"})

    def test_parse_intermixed_flags_after_overrides(self) -> None:
        req = parse_direct_play_args(["--play", "MUTE=1", "--no-gamescope", "--run-stale"])
        self.assertTrue(req.no_gamescope)
        self.assertTrue(req.run_stale)
        self.assertEqual(req.extra_vars, {"MUTE": "1"})

    def test_help_flag_exits_zero(self) -> None:
        out = io.StringIO()
        with contextlib.redirect_stdout(out), self.assertRaises(SystemExit) as ctx:
            parse_direct_play_args(["--play", "--help"])
        self.assertEqual(ctx.exception.code, 0)
        self.assertIn("--no-gamescope", out.getvalue())

    def test_invalid_override_rejected(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
            parse_direct_play_args(["--play", "not-an-assignment"])
        self.assertEqual(ctx.exception.code, 2)
        self.assertIn("KEY=VALUE", err.getvalue())

    def test_invalid_override_key_rejected(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
            parse_direct_play_args(["--play", "123BAD=1"])
        self.assertEqual(ctx.exception.code, 2)

    def test_parse_steam_gamescope_and_no_overlay_flags(self) -> None:
        req = parse_direct_play_args(["--play", "--steam", "--gamescope", "--no-overlay"])
        self.assertTrue(req.steam)
        self.assertTrue(req.force_gamescope)
        self.assertFalse(req.no_gamescope)
        self.assertTrue(req.no_overlay)

    def test_gamescope_and_no_gamescope_mutually_exclusive(self) -> None:
        err = io.StringIO()
        with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as ctx:
            parse_direct_play_args(["--play", "--gamescope", "--no-gamescope"])
        self.assertEqual(ctx.exception.code, 2)

    def test_stop_invocation_detection(self) -> None:
        self.assertTrue(is_stop_invocation(["--stop"]))
        self.assertTrue(is_stop_invocation(["stop"]))
        self.assertTrue(is_stop_invocation(["--stop", "--dry-run"]))
        self.assertFalse(is_stop_invocation([]))
        self.assertFalse(is_stop_invocation(["--play"]))
        self.assertFalse(is_stop_invocation(["--", "--stop"]))


class DirectPlayCommandBuildTests(unittest.TestCase):
    def test_uses_saved_repo_and_plain_run_sh_play(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            cmd, err = build_direct_play_command(
                DirectPlayRequest(), cfg=cfg, environ={}
            )
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertEqual(cmd.cwd, repo.resolve())
            self.assertEqual(cmd.argv, ("bash", str(repo.resolve() / "run.sh"), "play"))
            self.assertEqual(cmd.env, {})

    def test_explicit_repo_overrides_saved_and_errors_when_invalid(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            saved = _make_fake_repo(root / "saved")
            other = _make_fake_repo(root / "other")
            cfg = LauncherConfig(repo_path=str(saved))

            cmd, err = build_direct_play_command(
                DirectPlayRequest(repo=str(other)), cfg=cfg, environ={}
            )
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertEqual(cmd.cwd, other.resolve())

            bad_cmd, bad_err = build_direct_play_command(
                DirectPlayRequest(repo=str(root / "missing")), cfg=cfg, environ={}
            )
            self.assertIsNone(bad_cmd)
            self.assertIn("Invalid --repo path", bad_err)

    def test_gamescope_enabled_matches_run_conf_and_cli_override(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(
                Path(tmp) / "VIctory-xmem",
                run_conf="VICTORY_OUTPUT=1920x1080\n",
            )
            cfg = LauncherConfig(
                repo_path=str(repo),
                gamescope={
                    "enabled": True,
                    "window_mode": "fullscreen",
                    "game_resolution": "match",
                },
            )
            cmd, err = build_direct_play_command(DirectPlayRequest(), cfg=cfg, environ={})
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertEqual(
                cmd.argv[:6],
                ("gamescope", "-w", "1920", "-h", "1080", "-f"),
            )
            self.assertIn("--", cmd.argv)

            # CLI VICTORY_OUTPUT override takes precedence over run.conf for Gamescope -w/-h.
            cmd_ov, err_ov = build_direct_play_command(
                DirectPlayRequest(extra_vars={"VICTORY_OUTPUT": "3840x2160"}),
                cfg=cfg,
                environ={},
            )
            self.assertEqual(err_ov, "")
            assert cmd_ov is not None
            self.assertEqual(cmd_ov.argv[:5], ("gamescope", "-w", "3840", "-h", "2160"))
            self.assertIn("VICTORY_OUTPUT=3840x2160", cmd_ov.argv)

            # --no-gamescope skips Gamescope wrapper cleanly.
            cmd_nogs, err_nogs = build_direct_play_command(
                DirectPlayRequest(no_gamescope=True), cfg=cfg, environ={}
            )
            self.assertEqual(err_nogs, "")
            assert cmd_nogs is not None
            self.assertEqual(cmd_nogs.argv[0], "bash")

    def test_nix_shell_run_stale_early_env_and_steam_passthrough(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(
                repo_path=str(repo),
                nix_shell_file="shell.nix",
            )
            cmd, err = build_direct_play_command(
                DirectPlayRequest(
                    run_stale=True,
                    extra_vars={"VERBOSE": "1", "VICTORY_BENCH": "rt"},
                ),
                cfg=cfg,
                environ={"SteamGameId": "12345", "UNRELATED": "ignored"},
            )
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertEqual(cmd.argv[0], "nix-shell")
            self.assertEqual(cmd.argv[1], str(repo.resolve() / "shell.nix"))
            self.assertEqual(cmd.argv[2], "--run")
            self.assertEqual(cmd.env["RUN_STALE"], "1")
            self.assertEqual(cmd.env["VERBOSE"], "1")
            self.assertEqual(cmd.env["SteamGameId"], "12345")
            self.assertNotIn("UNRELATED", cmd.env)
            self.assertNotIn("VICTORY_BENCH", cmd.env)
            self.assertIn("VICTORY_BENCH=rt", cmd.argv[3])

    def test_run_stale_override_in_extra_vars(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            cmd, err = build_direct_play_command(
                DirectPlayRequest(extra_vars={"RUN_STALE": "1"}),
                cfg=cfg,
                environ={},
            )
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertEqual(cmd.env.get("RUN_STALE"), "1")
            self.assertNotIn("RUN_STALE=1", cmd.argv)

    def test_steam_gaming_mode_auto_skips_nested_gamescope_unless_forced(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(
                repo_path=str(repo),
                gamescope={"enabled": True, "window_mode": "fullscreen"},
            )
            gaming_mode_env = {
                "SteamGameId": "9999",
                "SteamGamepadUI": "1",
                "GAMESCOPE_WAYLAND_DISPLAY": "gamescope-0",
                "ENABLE_VK_LAYER_VALVE_steam_overlay_1": "1",
                "SDL_GAMECONTROLLERCONFIG": "03000000:pad",
                "WAYLAND_DISPLAY": "wayland-0",
                "DISPLAY": ":99",
            }
            self.assertTrue(in_gamescope_session(gaming_mode_env))

            # Auto-skips nested Gamescope in Steam Gaming Mode, forwards safe Steam env vars,
            # and never leaks sandbox-remapped WAYLAND_DISPLAY/DISPLAY.
            cmd_auto, err = build_direct_play_command(
                DirectPlayRequest(steam=True),
                cfg=cfg,
                environ=gaming_mode_env,
            )
            self.assertEqual(err, "")
            assert cmd_auto is not None
            self.assertEqual(cmd_auto.argv[0], "bash")
            self.assertEqual(cmd_auto.env["SteamGamepadUI"], "1")
            self.assertEqual(cmd_auto.env["ENABLE_VK_LAYER_VALVE_steam_overlay_1"], "1")
            self.assertEqual(cmd_auto.env["SDL_GAMECONTROLLERCONFIG"], "03000000:pad")
            self.assertNotIn("WAYLAND_DISPLAY", cmd_auto.env)
            self.assertNotIn("DISPLAY", cmd_auto.env)

            # --gamescope forces Gamescope even inside Steam Gaming Mode.
            cmd_forced, err = build_direct_play_command(
                DirectPlayRequest(steam=True, force_gamescope=True),
                cfg=cfg,
                environ=gaming_mode_env,
            )
            self.assertEqual(err, "")
            assert cmd_forced is not None
            self.assertEqual(cmd_forced.argv[0], "gamescope")

            # Desktop Steam (no Gaming Mode / Gamescope session) keeps saved Gamescope active.
            cmd_desktop, err = build_direct_play_command(
                DirectPlayRequest(steam=True),
                cfg=cfg,
                environ={"SteamGameId": "9999", "XDG_CURRENT_DESKTOP": "GNOME"},
            )
            self.assertEqual(err, "")
            assert cmd_desktop is not None
            self.assertEqual(cmd_desktop.argv[0], "gamescope")

    def test_no_overlay_disables_steam_vulkan_layer(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            cmd, err = build_direct_play_command(
                DirectPlayRequest(steam=True, no_overlay=True),
                cfg=cfg,
                environ={"ENABLE_VK_LAYER_VALVE_steam_overlay_1": "1", "SteamGameId": "77"},
            )
            self.assertEqual(err, "")
            assert cmd is not None
            self.assertNotIn("ENABLE_VK_LAYER_VALVE_steam_overlay_1", cmd.env)
            self.assertEqual(cmd.env["DISABLE_VK_LAYER_VALVE_steam_overlay_1"], "1")


class DirectPlayExecutionTests(unittest.TestCase):
    def test_flatpak_exec_uses_flatpak_spawn_host(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            captured: list[tuple[list[str], Path | None, dict[str, str]]] = []

            def fake_exec(argv, cwd, env):
                captured.append((list(argv), cwd, dict(env)))
                return 0

            rc = run_direct_play(
                ["--play", "--run-stale", "MUTE=1"],
                in_flatpak=True,
                cfg=cfg,
                environ={},
                exec_fn=fake_exec,
            )
            self.assertEqual(rc, 0)
            self.assertEqual(len(captured), 1)
            argv, cwd, env = captured[0]
            self.assertEqual(
                argv,
                [
                    "flatpak-spawn",
                    "--host",
                    f"--directory={repo.resolve()}",
                    "--env=RUN_STALE=1",
                    "--",
                    "bash",
                    str(repo.resolve() / "run.sh"),
                    "play",
                    "MUTE=1",
                ],
            )
            self.assertIsNone(cwd)
            self.assertEqual(env, {})

    def test_host_exec_passes_cwd_and_env(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            captured: list[tuple[list[str], Path | None, dict[str, str]]] = []

            def fake_exec(argv, cwd, env):
                captured.append((list(argv), cwd, dict(env)))
                return 0

            rc = run_direct_play(
                ["--play", "--run-stale"],
                in_flatpak=False,
                cfg=cfg,
                environ={},
                exec_fn=fake_exec,
            )
            self.assertEqual(rc, 0)
            argv, cwd, env = captured[0]
            self.assertEqual(argv, ["bash", str(repo.resolve() / "run.sh"), "play"])
            self.assertEqual(cwd, repo.resolve())
            self.assertEqual(env, {"RUN_STALE": "1"})

    def test_dry_run_prints_command_without_executing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            cfg = LauncherConfig(repo_path=str(repo))
            out = io.StringIO()
            called = False

            def fake_exec(_argv, _cwd, _env):
                nonlocal called
                called = True
                return 0

            rc = run_direct_play(
                ["--play", "--dry-run", "MUTE=1"],
                in_flatpak=True,
                cfg=cfg,
                environ={},
                stdout=out,
                exec_fn=fake_exec,
            )
            self.assertEqual(rc, 0)
            self.assertFalse(called)
            self.assertIn("flatpak-spawn --host", out.getvalue())
            self.assertIn("MUTE=1", out.getvalue())

    def test_missing_repo_returns_exit_code_2(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            empty_home = Path(tmp)
            err = io.StringIO()
            cfg = LauncherConfig(repo_path="")
            # Run with cwd inside empty_home indirectly by passing a bogus saved path
            cfg_bad = LauncherConfig(repo_path=str(empty_home / "nonexistent"))
            rc = run_direct_play(
                ["--play"],
                in_flatpak=False,
                cfg=cfg_bad,
                home=empty_home,
                stderr=err,
            )
            self.assertEqual(rc, 2)
            self.assertIn("Saved repository is invalid", err.getvalue())
            self.assertEqual(cfg.repo_path, "")

    def test_application_main_direct_play_never_imports_gi(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            launcher_dir = Path(__file__).resolve().parents[1]
            code = (
                "import sys\n"
                "from victory_launcher.application import main\n"
                f"rc = main(['xmemlauncher', '--play', '--dry-run', '--repo', {str(repo)!r}])\n"
                "assert rc == 0, f'unexpected rc={rc}'\n"
                "assert 'gi' not in sys.modules, 'gi must not be imported for --play'\n"
            )
            proc = subprocess.run(
                [sys.executable, "-c", code],
                env={"PYTHONPATH": str(launcher_dir), "HOME": tmp},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn("run.sh play", proc.stdout)

    def test_headless_stop_lists_and_stops_active_scopes(self) -> None:
        calls: list[list[str]] = []

        def fake_run(argv: list[str]) -> tuple[int, str, str]:
            calls.append(list(argv))
            if "list-units" in argv:
                return 0, "um-play-4242.scope loaded active running\n", ""
            return 0, "", ""

        out = io.StringIO()
        rc = run_headless_stop(["--stop"], in_flatpak=True, stdout=out, run_fn=fake_run)
        self.assertEqual(rc, 0)
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0][:2], ["flatpak-spawn", "--host"])
        self.assertIn("um-play-4242.scope", calls[1])
        self.assertIn("Stopped um-play-4242.scope", out.getvalue())

    def test_headless_stop_handles_no_active_session_and_dry_run(self) -> None:
        out = io.StringIO()
        rc = run_headless_stop(
            ["--stop"],
            in_flatpak=False,
            stdout=out,
            run_fn=lambda _argv: (0, "", ""),
        )
        self.assertEqual(rc, 0)
        self.assertIn("No active VIctory session", out.getvalue())

        out_dry = io.StringIO()
        calls: list[list[str]] = []

        def fake_dry(argv: list[str]) -> tuple[int, str, str]:
            calls.append(list(argv))
            return 0, "um-play-9001.scope loaded active running\n", ""

        rc_dry = run_headless_stop(["--stop", "--dry-run"], in_flatpak=False, stdout=out_dry, run_fn=fake_dry)
        self.assertEqual(rc_dry, 0)
        self.assertEqual(len(calls), 1)
        self.assertIn("systemctl --user stop um-play-9001.scope", out_dry.getvalue())


if __name__ == "__main__":
    unittest.main()
