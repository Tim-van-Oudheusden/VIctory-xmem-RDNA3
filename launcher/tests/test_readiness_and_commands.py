"""Unit tests for readiness checks (`victory.source`), host-spawn argv, and distrobox wrapping."""

from __future__ import annotations

import hashlib
import json
import os
import tempfile
import unittest
from pathlib import Path

from victory_launcher.core.commands import (
    HELPER_REJECTED_ARGS,
    PROFILE_DIR_REL,
    build_script_command,
    host_access_granted,
    open_path_command,
    parse_active_scopes,
    parse_distrobox_list,
    profile_dir_path,
    run_script_command,
    setup_script_command,
    stop_scopes_command,
)
from victory_launcher.core.readiness import (
    compute_patch_stamp,
    compute_source_id_from_rev_parse,
    inspect_readiness,
    record_completed_step_stamp,
    snapshot_stamps_before_checkout,
)
from victory_launcher.core.run_conf import RunConfDocument


class ReadinessAndCommandsTests(unittest.TestCase):
    def test_flatpak_spawn_argv_never_uses_watch_bus(self) -> None:
        repo = Path("/var/home/tim/Git/VIctory-xmem")
        cmd = run_script_command(repo, "play", run_stale=True)
        flatpak_argv = cmd.to_spawn_argv(in_flatpak=True)
        self.assertEqual(flatpak_argv[:3], ["flatpak-spawn", "--host", f"--directory={repo}"])
        self.assertIn("--env=RUN_STALE=1", flatpak_argv)
        self.assertNotIn("--watch-bus", flatpak_argv)
        sep = flatpak_argv.index("--")
        self.assertEqual(flatpak_argv[sep + 1 :], ["bash", str(repo / "run.sh"), "play"])

        native_argv = cmd.to_spawn_argv(in_flatpak=False)
        self.assertEqual(native_argv, ["bash", str(repo / "run.sh"), "play"])

    def test_distrobox_build_and_setup_wrapping(self) -> None:
        repo = Path("/var/home/tim/Git/VIctory-xmem")
        cmd = build_script_command(repo, distrobox_name="development", use_distrobox=True)
        self.assertEqual(
            cmd.argv[:5],
            ("distrobox", "enter", "--no-tty", "development", "--"),
        )
        setup_cmd = setup_script_command(repo, ["fsr4"], distrobox_name="development", use_distrobox=False)
        self.assertEqual(setup_cmd.argv, ("bash", str(repo / "setup.sh"), "fsr4"))

    def test_profile_dir_path_and_open_path_command(self) -> None:
        repo = Path("/var/home/tim/Git/VIctory-xmem")
        pdir = profile_dir_path(repo)
        self.assertEqual(pdir, repo / PROFILE_DIR_REL)
        self.assertTrue(str(pdir).endswith("local/data/7952987A/saves/0009000000000001/00000000-0000-0000-0000-00007952987a"))

        cmd = open_path_command(pdir)
        self.assertEqual(cmd.to_spawn_argv(in_flatpak=False), ["xdg-open", str(pdir)])
        self.assertEqual(
            cmd.to_spawn_argv(in_flatpak=True),
            ["flatpak-spawn", "--host", "--", "xdg-open", str(pdir)],
        )

    def test_scope_and_distrobox_parsers_and_host_probe(self) -> None:
        scopes_out = (
            "um-play-12345.scope loaded active running /var/home/tim/Git/VIctory-xmem/tools/play-wine.sh\n"
            "other.scope loaded active running something\n"
        )
        units = parse_active_scopes(scopes_out)
        self.assertEqual(units, ["um-play-12345.scope"])
        stop_cmd = stop_scopes_command(units)
        self.assertEqual(stop_cmd.argv, ("systemctl", "--user", "stop", "um-play-12345.scope"))

        db_out = (
            "ID           | NAME                 | STATUS             | IMAGE\n"
            "a40fcbc990b1 | development          | Up 7 hours         | quay.io/fedora/fedora:rawhide\n"
            "a218b560aa4b | fedora               | Exited             | ghcr.io/ublue-os/fedora-toolbox:latest\n"
        )
        self.assertEqual(parse_distrobox_list(db_out), ["development", "fedora"])

        self.assertTrue(host_access_granted(HELPER_REJECTED_ARGS))
        self.assertFalse(host_access_granted("org.freedesktop.DBus.Error.ServiceUnknown"))
        self.assertFalse(host_access_granted(None))

    def test_source_id_and_readiness_staleness(self) -> None:
        lines = ["1" * 40, "2" * 40, "3" * 40, "4" * 40, "5" * 40]
        expected = hashlib.sha256(("\n".join(lines) + "\n").encode()).hexdigest()[:16]
        self.assertEqual(compute_source_id_from_rev_parse("\n".join(lines) + "\n"), expected)

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            game = root / "game"
            repo.mkdir()
            game.mkdir()
            (game / "game_scarlett_master.exe").write_bytes(b"stub")
            (repo / "run.conf.default").write_text("VICTORY_FSR=\n", encoding="utf-8")
            (repo / "run.conf").write_text(f"GAME={game}\nVICTORY_FSR=quality\n", encoding="utf-8")
            (repo / "deps" / "msvc" / "VC").mkdir(parents=True)
            (repo / "deps" / "dxc").mkdir(parents=True)
            (repo / "deps" / "dxc" / "dxil.dll").write_bytes(b"stub")
            (repo / "deps" / "mesa-inst" / "share" / "vulkan" / "icd.d").mkdir(parents=True)
            (
                repo / "deps" / "mesa-inst" / "share" / "vulkan" / "icd.d" / "radeon_icd.x86_64.json"
            ).write_text("{}", encoding="utf-8")
            (repo / "local" / "prefix" / "drive_c" / "windows" / "system32").mkdir(parents=True)
            (repo / "local" / "prefix" / "drive_c" / "windows" / "system32" / "d3d12.dll").write_bytes(b"stub")

            rel = repo / "target" / "x86_64-pc-windows-msvc" / "release"
            rel.mkdir(parents=True)
            (rel / "victory.exe").write_bytes(b"stub")
            (rel / "victory.source").write_text("0000000000000000\n", encoding="utf-8")

            doc = RunConfDocument.load(repo)
            stale = inspect_readiness(repo, doc, expected_source_id=expected)
            self.assertTrue(stale.binary.is_stale)
            self.assertFalse(stale.can_play)
            self.assertIn("build", stale.missing_prepare_steps)
            self.assertIn("fsr4", stale.missing_prepare_steps)

            # Update victory.source to match HEAD -> ready!
            (rel / "victory.source").write_text(expected + "\n", encoding="utf-8")
            fresh = inspect_readiness(repo, doc, expected_source_id=expected)
            self.assertFalse(fresh.binary.is_stale)
            self.assertTrue(fresh.can_play)

    def test_setup_freshness_detects_mesa_vkd3d_dlls_prefix_fsr4_and_cache_staleness(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            game = root / "game"
            repo.mkdir()
            game.mkdir()
            (game / "game_scarlett_master.exe").write_bytes(b"game")

            d3dcomp_bytes = b"d3dcompiler-v1"
            dxgi_bytes = b"dxgi-v1"
            fsr4_up_bytes = b"fsr4-upscaler-v1"
            fsr4_fg_bytes = b"fsr4-fg-v1"
            fsr4_drv_bytes = b"fsr4-driver-v1"
            sha = lambda b: hashlib.sha256(b).hexdigest()

            radv_id_v1 = "1111111111111111111111111111111111111111"
            radv_id_v2 = "2222222222222222222222222222222222222222"

            def _write_setup_sh(radv_id: str = radv_id_v1, fsr4_hash: str | None = None) -> None:
                (repo / "setup.sh").write_text(
                    "\n".join(
                        [
                            "MESA=(https://example.invalid/mesa.git mesa-26.3.1)",
                            f"RADV_BUILD_ID=({radv_id} 5906d27644569075)",
                            "VKD3D=(https://example.invalid/vkd3d.git 71cae091b06571e51446cf2a937f0b04c237c04d)",
                            "XWIN=(https://example.invalid/xwin.tar.gz aaaa)",
                            "DXC=(https://example.invalid/dxc.zip bbbb)",
                            "DXVK=(https://example.invalid/dxvk.tar.gz cccc)",
                            f"D3DCOMPILER=(https://example.invalid/d3d.dll {sha(d3dcomp_bytes)})",
                            f"FSR4=(https://example.invalid/up.dll {fsr4_hash or sha(fsr4_up_bytes)})",
                            f"FSR4_FG=(https://example.invalid/fg.dll {sha(fsr4_fg_bytes)})",
                            f"FSR4_DRIVER=(https://example.invalid/drv.xz {sha(fsr4_drv_bytes)})",
                        ]
                    )
                    + "\n",
                    encoding="utf-8",
                )

            _write_setup_sh()
            (repo / "run.conf.default").write_text("VICTORY_FSR=\nVICTORY_FIDELITYFX_FRAMEGEN=0\n", encoding="utf-8")
            (repo / "run.conf").write_text(f"GAME={game}\nVICTORY_FSR=quality\n", encoding="utf-8")

            # Patches & Rust revision constants
            (repo / "patches").mkdir()
            (repo / "patches" / "mesa.patch").write_text("mesa-patch-v1\n", encoding="utf-8")
            (repo / "patches" / "vkd3d.patch").write_text("vkd3d-patch-v1\n", encoding="utf-8")
            (repo / "crates" / "victory-shader" / "src" / "emit").mkdir(parents=True)
            (repo / "crates" / "victory-shader" / "src" / "lib.rs").write_text(
                "pub const TRANSLATOR_VERSION: u32 = 20;\n",
                encoding="utf-8",
            )
            (repo / "crates" / "victory-shader" / "src" / "fork.rs").write_text(
                "pub const FORK_TRANSLATOR_REVISION: u32 = 14;\n",
                encoding="utf-8",
            )
            (repo / "crates" / "victory-shader" / "src" / "emit" / "shader.rs").write_text(
                "pub const RECORDS_REVISION: u32 = 10;\n",
                encoding="utf-8",
            )
            (repo / "crates" / "victory-gpu" / "src" / "pipeline").mkdir(parents=True)
            (repo / "crates" / "victory-gpu" / "src" / "pipeline" / "known.rs").write_text(
                'pub const SHADOW_REVISION: &str = "shadow-bounds-1+cull-write-pages-1";\n'
                "const DESCRIPTOR_ABI: u32 = 1;\n",
                encoding="utf-8",
            )

            # SDK, DLLs, Mesa, vkd3d, prefix, FSR 4, binary, caches
            (repo / "deps" / "msvc" / "VC").mkdir(parents=True)
            (repo / "deps" / "dxc").mkdir(parents=True)
            (repo / "deps" / "dxc" / "dxil.dll").write_bytes(b"dxil")
            (repo / "deps" / "dxgi.dll").write_bytes(dxgi_bytes)
            (repo / "deps" / "d3dcompiler_47.dll").write_bytes(d3dcomp_bytes)

            (repo / "deps" / "mesa" / ".git").mkdir(parents=True)
            mesa_stamp = repo / "deps" / "mesa" / ".git" / "um-stamp"
            mesa_stamp.write_text(compute_patch_stamp(repo, "mesa", "mesa-26.3.1") + "\n", encoding="utf-8")
            (repo / "deps" / "mesa" / "build" / "meson-info").mkdir(parents=True)
            (repo / "deps" / "mesa" / "build" / "meson-info" / "intro-buildoptions.json").write_text(
                json.dumps([{"name": "radv-build-id", "value": radv_id_v1}]),
                encoding="utf-8",
            )
            (repo / "deps" / "mesa-inst" / "share" / "vulkan" / "icd.d").mkdir(parents=True)
            (repo / "deps" / "mesa-inst" / "share" / "vulkan" / "icd.d" / "radeon_icd.x86_64.json").write_text(
                "{}",
                encoding="utf-8",
            )
            (repo / "deps" / "mesa-inst" / "lib64").mkdir(parents=True)
            radv_so = repo / "deps" / "mesa-inst" / "lib64" / "libvulkan_radeon.so"
            radv_so.write_bytes(b"so")

            (repo / "deps" / "vkd3d" / ".git").mkdir(parents=True)
            vkd3d_stamp = repo / "deps" / "vkd3d" / ".git" / "um-stamp"
            vkd3d_stamp.write_text(
                compute_patch_stamp(repo, "vkd3d", "71cae091b06571e51446cf2a937f0b04c237c04d") + "\n",
                encoding="utf-8",
            )
            sys32 = repo / "local" / "prefix" / "drive_c" / "windows" / "system32"
            sys32.mkdir(parents=True)
            (sys32 / "d3d12.dll").write_bytes(b"d3d12")
            (sys32 / "d3d12core.dll").write_bytes(b"d3d12core")
            (sys32 / "dxgi.dll").write_bytes(dxgi_bytes)
            (sys32 / "d3dcompiler_47.dll").write_bytes(d3dcomp_bytes)
            (sys32 / "amdxcffx64.dll").write_bytes(fsr4_drv_bytes)

            (repo / "deps" / "fsr4" / "system32").mkdir(parents=True)
            (repo / "deps" / "fsr4" / "amd_fidelityfx_upscaler_dx12.dll").write_bytes(fsr4_up_bytes)
            (repo / "deps" / "fsr4" / "amd_fidelityfx_framegeneration_dx12.dll").write_bytes(fsr4_fg_bytes)
            (repo / "deps" / "fsr4" / "system32" / "amdxcffx64.dll").write_bytes(fsr4_drv_bytes)

            rel = repo / "target" / "x86_64-pc-windows-msvc" / "release"
            rel.mkdir(parents=True)
            (rel / "victory.exe").write_bytes(b"exe")
            (rel / "victory.source").write_text("0123456789abcdef\n", encoding="utf-8")

            (repo / "local" / "cache" / "shaders").mkdir(parents=True)
            (repo / "local" / "cache" / "shaders" / "s1.bin").write_bytes(b"shader")
            pso_dir = repo / "local" / "cache" / "pipelines" / "native-shadow-bounds-1+cull-write-pages-1-041bbafa9512138c" / "aa"
            pso_dir.mkdir(parents=True)
            (pso_dir / "p1.pso").write_bytes(b"p" * 128)

            doc = RunConfDocument.load(repo)
            ok_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(ok_rep.can_play)
            self.assertEqual(ok_rep.missing_prepare_steps, [])
            self.assertFalse(ok_rep.mesa_stale)
            self.assertFalse(ok_rep.vkd3d_stale)
            self.assertFalse(ok_rep.prefix_stale)
            self.assertFalse(ok_rep.dlls_stale)
            self.assertFalse(ok_rep.fsr4_stale)

            # A. Mutating patches/mesa.patch flags Mesa rebuild
            (repo / "patches" / "mesa.patch").write_text("mesa-patch-v2\n", encoding="utf-8")
            mesa_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(mesa_rep.mesa_stale)
            self.assertFalse(mesa_rep.can_play)
            self.assertEqual(mesa_rep.missing_prepare_steps, ["mesa"])
            (repo / "patches" / "mesa.patch").write_text("mesa-patch-v1\n", encoding="utf-8")

            # B. Changing RADV_BUILD_ID flags BOTH Mesa AND pipeline warm
            _write_setup_sh(radv_id=radv_id_v2)
            radv_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(radv_rep.mesa_stale)
            self.assertTrue(radv_rep.mesa_radv_id_stale)
            self.assertTrue(radv_rep.warm_stale)
            self.assertEqual(radv_rep.missing_prepare_steps, ["mesa", "warm"])
            _write_setup_sh(radv_id=radv_id_v1)

            # C. Mutating patches/vkd3d.patch flags vkd3d rebuild
            (repo / "patches" / "vkd3d.patch").write_text("vkd3d-patch-v2\n", encoding="utf-8")
            vkd3d_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(vkd3d_rep.vkd3d_stale)
            self.assertFalse(vkd3d_rep.can_play)
            self.assertEqual(vkd3d_rep.missing_prepare_steps, ["vkd3d"])
            (repo / "patches" / "vkd3d.patch").write_text("vkd3d-patch-v1\n", encoding="utf-8")

            # D. Out-of-sync prefix dxgi.dll flags prefix refresh
            (sys32 / "dxgi.dll").write_bytes(b"old-dxgi")
            pref_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(pref_rep.prefix_stale)
            self.assertFalse(pref_rep.can_play)
            self.assertEqual(pref_rep.missing_prepare_steps, ["prefix"])
            (sys32 / "dxgi.dll").write_bytes(dxgi_bytes)

            # E. Mismatched d3dcompiler_47.dll hash flags dlls + prefix
            (repo / "deps" / "d3dcompiler_47.dll").write_bytes(b"tampered")
            dll_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(dll_rep.dlls_stale)
            self.assertIn("dlls", dll_rep.missing_prepare_steps)
            (repo / "deps" / "d3dcompiler_47.dll").write_bytes(d3dcomp_bytes)

            # F. Bumping FSR4 hash in setup.sh flags fsr4 update
            _write_setup_sh(fsr4_hash="f" * 64)
            fsr_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(fsr_rep.fsr4_stale)
            self.assertEqual(fsr_rep.missing_prepare_steps, ["fsr4"])
            _write_setup_sh()

            # G. Snapshot before checkout + translator revision change flags shaders + warm, then clears on completion
            snapshot_stamps_before_checkout(repo, ok_rep, now=1_000_000.0)
            os.utime(pso_dir.parent, (900_000.0, 900_000.0))
            os.utime(pso_dir, (900_000.0, 900_000.0))
            os.utime(pso_dir / "p1.pso", (900_000.0, 900_000.0))
            (repo / "crates" / "victory-shader" / "src" / "fork.rs").write_text(
                "pub const FORK_TRANSLATOR_REVISION: u32 = 15;\n",
                encoding="utf-8",
            )
            rev_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertTrue(rev_rep.shaders_stale)
            self.assertTrue(rev_rep.warm_stale)
            self.assertEqual(rev_rep.missing_prepare_steps, ["shaders", "warm"])

            # Simulate ./run.sh warm creating a new folder for rev 15
            pso_dir_15 = repo / "local" / "cache" / "pipelines" / "native-shadow-bounds-1+cull-write-pages-1-1515151515151515" / "bb"
            pso_dir_15.mkdir(parents=True)
            (pso_dir_15 / "p2.pso").write_bytes(b"q" * 128)
            record_completed_step_stamp(repo, "shaders")
            record_completed_step_stamp(repo, "warm")
            after_warm = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertFalse(after_warm.shaders_stale)
            self.assertFalse(after_warm.warm_stale)
            self.assertEqual(after_warm.missing_prepare_steps, [])

            # H. Returning to revision 14 (whose folder is still on disk) recognizes it is still cached
            (repo / "crates" / "victory-shader" / "src" / "fork.rs").write_text(
                "pub const FORK_TRANSLATOR_REVISION: u32 = 14;\n",
                encoding="utf-8",
            )
            back_rep = inspect_readiness(repo, doc, expected_source_id="0123456789abcdef")
            self.assertFalse(back_rep.shaders_stale)
            self.assertFalse(back_rep.warm_stale)
            self.assertEqual(back_rep.missing_prepare_steps, [])


if __name__ == "__main__":
    unittest.main()
