"""Unit tests for Steam non-Steam shortcut discovery, binary VDF I/O, and command building."""

from __future__ import annotations

import os
import struct
import tempfile
import unittest
from pathlib import Path

from victory_launcher import config
from victory_launcher.core.steam import (
    STEAM_FLATPAK_APP_ID,
    STEAM_ID64_BASE,
    SteamAccount,
    SteamShortcutOptions,
    VdfFormatError,
    VdfTypedValue,
    build_steam_shortcut_spec,
    compute_shortcut_appid,
    discover_steam_accounts,
    dumps_binary_vdf,
    find_matching_shortcuts,
    grant_flatpak_steam_permission_command,
    grid_icon_host_path,
    inspect_steam_root,
    loads_binary_vdf,
    parse_extra_override_tokens,
    parse_flatpak_talk_permission,
    parse_loginusers_vdf,
    remove_steam_shortcut,
    steam_visible_icon_path,
    to_signed_i32,
    upsert_steam_shortcut,
)


def _make_fake_repo(root: Path) -> Path:
    root.mkdir(parents=True, exist_ok=True)
    (root / "run.sh").write_text("#!/bin/bash\nexit 0\n", encoding="utf-8")
    (root / "run.conf.default").write_text("VICTORY_OUTPUT=2560x1440\n", encoding="utf-8")
    return root


class BinaryVdfTests(unittest.TestCase):
    def test_empty_bytes_returns_empty_shortcuts_map(self) -> None:
        self.assertEqual(loads_binary_vdf(b""), {"shortcuts": {}})

    def test_roundtrip_preserves_all_types_order_and_casing(self) -> None:
        sample = {
            "shortcuts": {
                "0": {
                    "appid": to_signed_i32(0xDEADBEEF),
                    "appname": "Other Game",
                    "Exe": '"/usr/bin/other"',
                    "StartDir": '"/home/user"',
                    "icon": "",
                    "LaunchOptions": "--flag value",
                    "IsHidden": 0,
                    "AllowDesktopConfig": 1,
                    "AllowOverlay": 1,
                    "LastPlayTime": 1733800123,
                    "custom_float": VdfTypedValue(0x03, struct.pack("<f", 1.5)),
                    "custom_ptr": VdfTypedValue(0x04, struct.pack("<I", 42)),
                    "custom_wide": VdfTypedValue(0x05, "hi".encode("utf-16-le")),
                    "custom_color": VdfTypedValue(0x06, bytes([10, 20, 30, 255])),
                    "custom_u64": VdfTypedValue(0x07, struct.pack("<Q", 0x0102030405060708)),
                    "tags": {"0": "Favorites", "1": "Linux"},
                }
            }
        }
        encoded = dumps_binary_vdf(sample)
        decoded = loads_binary_vdf(encoded)
        self.assertEqual(decoded, sample)
        self.assertEqual(dumps_binary_vdf(decoded), encoded)

    def test_malformed_or_truncated_vdf_raises_error(self) -> None:
        with self.assertRaises(VdfFormatError):
            loads_binary_vdf(b"\x00shortcuts")  # missing NUL + closing bytes
        with self.assertRaises(VdfFormatError):
            loads_binary_vdf(b"\x00shortcuts\x00\x02appid\x00\x01\x02")  # truncated int32
        with self.assertRaises(VdfFormatError):
            loads_binary_vdf(b"\x00shortcuts\x00\x7fbad\x00\x08\x08")  # unknown tag
        with self.assertRaises(VdfFormatError):
            loads_binary_vdf(b"\x00shortcuts\x00\x08\x08EXTRA")  # trailing garbage


class LoginUsersAndDiscoveryTests(unittest.TestCase):
    def test_parse_loginusers_vdf_extracts_steam3_accounts(self) -> None:
        acc_alice = 12345678
        acc_bob = 87654321
        vdf_text = f'''
        // Steam loginusers
        "users"
        {{
            "{STEAM_ID64_BASE + acc_alice}"
            {{
                "AccountName"   "alice_acc"
                "PersonaName"   "Alice"
                "MostRecent"    "1"
                "Timestamp"     "1733800500"
            }}
            "{STEAM_ID64_BASE + acc_bob}"
            {{
                "AccountName"   "bob"
                "PersonaName"   "bob"
                "MostRecent"    "0"
                "Timestamp"     "1733700000"
            }}
        }}
        '''
        parsed = parse_loginusers_vdf(vdf_text)
        self.assertIn(str(acc_alice), parsed)
        self.assertEqual(parsed[str(acc_alice)].persona_name, "Alice")
        self.assertEqual(parsed[str(acc_alice)].account_name, "alice_acc")
        self.assertTrue(parsed[str(acc_alice)].most_recent)
        self.assertEqual(parsed[str(acc_bob)].timestamp, 1733700000)

    def test_discover_deduplicates_symlinks_ignores_zero_and_sorts_most_recent(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            native = home / ".local" / "share" / "Steam"
            (native / "userdata" / "0" / "config").mkdir(parents=True)
            (native / "userdata" / "anonymous" / "config").mkdir(parents=True)
            (native / "userdata" / "11111" / "config").mkdir(parents=True)
            (native / "userdata" / "22222" / "config").mkdir(parents=True)
            (native / "config").mkdir(parents=True)
            (native / "config" / "loginusers.vdf").write_text(
                f'"users"\n{{\n'
                f'  "{STEAM_ID64_BASE + 11111}" {{ "AccountName" "older" "PersonaName" "Older" "MostRecent" "0" "Timestamp" "100" }}\n'
                f'  "{STEAM_ID64_BASE + 22222}" {{ "AccountName" "newer_login" "PersonaName" "Newer" "MostRecent" "1" "Timestamp" "200" }}\n'
                f'}}\n',
                encoding="utf-8",
            )
            # Symlink ~/.steam/steam -> ~/.local/share/Steam (standard Linux setup)
            (home / ".steam").mkdir(parents=True)
            os.symlink(native, home / ".steam" / "steam")

            # Also add a Flatpak Steam installation
            fp_steam = home / ".var" / "app" / STEAM_FLATPAK_APP_ID / ".local" / "share" / "Steam"
            (fp_steam / "userdata" / "33333" / "config").mkdir(parents=True)

            accounts = discover_steam_accounts(home=home)
            self.assertEqual(len(accounts), 3)
            self.assertEqual(accounts[0].account_id, "22222")
            self.assertEqual(accounts[0].install_kind, "native")
            self.assertEqual(accounts[0].display_label, "Newer (newer_login) · Native Steam")
            self.assertEqual(accounts[1].account_id, "11111")
            self.assertEqual(accounts[1].display_label, "Older · Native Steam")
            self.assertEqual(accounts[2].account_id, "33333")
            self.assertEqual(accounts[2].install_kind, "flatpak")

    def test_inspect_steam_root_accepts_subfolders(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "CustomSteam"
            cfg_dir = root / "userdata" / "99999" / "config"
            cfg_dir.mkdir(parents=True)
            for pick in (root, root / "userdata", root / "userdata" / "99999", cfg_dir):
                found, err = inspect_steam_root(pick, kind="custom")
                self.assertEqual(err, "", f"failed on {pick}")
                self.assertEqual(len(found), 1)
                self.assertEqual(found[0].account_id, "99999")
                self.assertEqual(found[0].steam_root, root.resolve())


class CommandAndPermissionTests(unittest.TestCase):
    def _dummy_account(self, root: Path, kind: str) -> SteamAccount:
        return SteamAccount(
            install_kind=kind,
            steam_root=root,
            account_id="12345",
            shortcuts_path=root / "userdata" / "12345" / "config" / "shortcuts.vdf",
        )

    def test_native_steam_direct_play_spec_handles_spaces_and_flags(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "My Games" / "VIctory-xmem")
            acc = self._dummy_account(Path(tmp) / "Steam", "native")
            spec, err = build_steam_shortcut_spec(
                repo,
                acc,
                SteamShortcutOptions(
                    app_name="VIctory-xmem",
                    launch_mode="play",
                    gamescope_mode="never",
                    no_overlay=True,
                    run_stale=True,
                    extra_args="MUTE=1 CONSOLE=series-s",
                ),
                flatpak_launcher_installed=True,
                flatpak_bin="/usr/bin/flatpak",
            )
            self.assertEqual(err, "")
            assert spec is not None
            self.assertEqual(spec.exe, '"/usr/bin/env"')
            self.assertEqual(spec.start_dir, f'"{repo.resolve()}"')
            self.assertEqual(spec.allow_overlay, 0)
            self.assertIn("-u LD_LIBRARY_PATH -u LD_PRELOAD /usr/bin/flatpak run", spec.launch_options)
            self.assertIn(config.APP_ID, spec.launch_options)
            self.assertIn("--play --steam --no-gamescope --no-overlay --run-stale", spec.launch_options)
            self.assertIn(f'--repo "{repo.resolve()}"', spec.launch_options)
            self.assertIn("MUTE=1 CONSOLE=series-s", spec.launch_options)

    def test_flatpak_steam_uses_flatpak_spawn_host_and_safe_start_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            acc = self._dummy_account(
                Path(tmp) / ".var" / "app" / STEAM_FLATPAK_APP_ID / ".local" / "share" / "Steam",
                "flatpak",
            )
            spec, err = build_steam_shortcut_spec(
                repo,
                acc,
                SteamShortcutOptions(launch_mode="play", gamescope_mode="force"),
                flatpak_launcher_installed=True,
            )
            self.assertEqual(err, "")
            assert spec is not None
            self.assertEqual(spec.exe, '"/usr/bin/env"')
            self.assertEqual(spec.start_dir, '"/usr/bin"')
            self.assertTrue(spec.uses_flatpak_steam_bridge)
            self.assertIn("/usr/bin/flatpak-spawn --host -- flatpak run", spec.launch_options)
            self.assertIn("--play --steam --gamescope", spec.launch_options)

    def test_source_checkout_fallback_uses_python_module(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = _make_fake_repo(Path(tmp) / "VIctory-xmem")
            acc = self._dummy_account(Path(tmp) / "Steam", "native")
            spec, err = build_steam_shortcut_spec(
                repo,
                acc,
                SteamShortcutOptions(app_name="Xmemlauncher", launch_mode="launcher"),
                flatpak_launcher_installed=False,
                python_bin="/usr/bin/python3",
            )
            self.assertEqual(err, "")
            assert spec is not None
            self.assertFalse(spec.uses_flatpak_launcher)
            self.assertIn(f"PYTHONPATH={repo.resolve() / 'launcher'}", spec.launch_options)
            self.assertIn("-m victory_launcher --repo", spec.launch_options)
            self.assertNotIn("--play", spec.launch_options)

    def test_extra_override_validation_rejects_bad_tokens(self) -> None:
        toks, err = parse_extra_override_tokens("MUTE=1 CONSOLE=series-s")
        self.assertEqual(err, "")
        self.assertEqual(toks, ["MUTE=1", "CONSOLE=series-s"])

        _, bad_err = parse_extra_override_tokens("not-an-env")
        self.assertIn("KEY=VALUE", bad_err)

        _, bad_key = parse_extra_override_tokens("9BAD=1")
        self.assertIn("Invalid variable name", bad_key)

    def test_flatpak_permission_parser_respects_overrides(self) -> None:
        base_without = "[Context]\nshared=network;\n[Session Bus Policy]\norg.freedesktop.Notifications=talk\n"
        override_grant = "[Session Bus Policy]\norg.freedesktop.Flatpak=talk\n"
        override_deny = "[Session Bus Policy]\norg.freedesktop.Flatpak=none\n"

        self.assertFalse(parse_flatpak_talk_permission(base_without, ""))
        self.assertTrue(parse_flatpak_talk_permission(base_without, override_grant))
        self.assertFalse(parse_flatpak_talk_permission(override_grant, override_deny))

        cmd = grant_flatpak_steam_permission_command()
        self.assertEqual(
            cmd.argv,
            (
                "flatpak",
                "override",
                "--user",
                "--talk-name=org.freedesktop.Flatpak",
                STEAM_FLATPAK_APP_ID,
            ),
        )

    def test_steam_visible_icon_path_translates_flatpak_steam_home(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            fp_root = home / ".var" / "app" / STEAM_FLATPAK_APP_ID / ".local" / "share" / "Steam"
            acc = self._dummy_account(fp_root, "flatpak")
            appid = compute_shortcut_appid('"/usr/bin/env"', "VIctory-xmem")
            host_icon = grid_icon_host_path(acc, appid)
            visible = steam_visible_icon_path(acc, host_icon, home=home)
            self.assertEqual(
                visible,
                str(home.resolve() / ".local" / "share" / "Steam" / "userdata" / "12345" / "config" / "grid" / f"{appid}_icon.png"),
            )


class UpsertAndRemoveTests(unittest.TestCase):
    def test_add_update_preserve_metadata_and_remove(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = _make_fake_repo(root / "VIctory-xmem")
            steam_root = root / "Steam"
            cfg_dir = steam_root / "userdata" / "55555" / "config"
            cfg_dir.mkdir(parents=True)
            shortcuts_path = cfg_dir / "shortcuts.vdf"

            # Seed an existing unrelated non-Steam game so we verify it is never touched.
            existing_other = {
                "appid": to_signed_i32(0x81234567),
                "AppName": "RetroArch",
                "Exe": '"/usr/bin/retroarch"',
                "StartDir": '"/usr/bin"',
                "icon": "/tmp/retro.png",
                "ShortcutPath": "",
                "LaunchOptions": "",
                "IsHidden": 0,
                "AllowDesktopConfig": 1,
                "AllowOverlay": 1,
                "LastPlayTime": 1700000000,
                "tags": {"0": "Emulators"},
            }
            shortcuts_path.write_bytes(dumps_binary_vdf({"shortcuts": {"0": existing_other}}))

            acc = SteamAccount(
                install_kind="native",
                steam_root=steam_root,
                account_id="55555",
                shortcuts_path=shortcuts_path,
                persona_name="Tester",
            )
            spec1, err = build_steam_shortcut_spec(repo, acc, SteamShortcutOptions(app_name="VIctory-xmem"))
            self.assertEqual(err, "")
            assert spec1 is not None

            icon_path = grid_icon_host_path(acc, compute_shortcut_appid(spec1.exe, spec1.app_name))
            res_add = upsert_steam_shortcut(acc, spec1, repo=repo, icon_host_path=icon_path, home=root)
            self.assertTrue(res_add.ok)
            self.assertEqual(res_add.action, "added")
            self.assertIsNotNone(res_add.backup_path)
            assert res_add.backup_path is not None
            self.assertTrue(res_add.backup_path.is_file())

            # Simulate user playing it and adding it to Favorites in Steam.
            parsed = loads_binary_vdf(shortcuts_path.read_bytes())
            self.assertEqual(parsed["shortcuts"]["0"], existing_other)
            parsed["shortcuts"]["1"]["LastPlayTime"] = 1733900000
            parsed["shortcuts"]["1"]["tags"] = {"0": "Favorites"}
            saved_appid = parsed["shortcuts"]["1"]["appid"]
            shortcuts_path.write_bytes(dumps_binary_vdf(parsed))

            # Update shortcut with a new name and --no-gamescope; verify appid, playtime, tags preserved!
            spec2, err = build_steam_shortcut_spec(
                repo,
                acc,
                SteamShortcutOptions(app_name="GTA VI (VIctory)", gamescope_mode="never"),
            )
            self.assertEqual(err, "")
            assert spec2 is not None
            res_upd = upsert_steam_shortcut(acc, spec2, repo=repo, home=root)
            self.assertTrue(res_upd.ok)
            self.assertEqual(res_upd.action, "updated")

            parsed2 = loads_binary_vdf(shortcuts_path.read_bytes())
            self.assertEqual(len(parsed2["shortcuts"]), 2)
            self.assertEqual(parsed2["shortcuts"]["0"], existing_other)
            updated = parsed2["shortcuts"]["1"]
            self.assertEqual(updated["AppName"], "GTA VI (VIctory)")
            self.assertEqual(updated["appid"], saved_appid)
            self.assertEqual(updated["LastPlayTime"], 1733900000)
            self.assertEqual(updated["tags"], {"0": "Favorites"})
            self.assertIn("--no-gamescope", updated["LaunchOptions"])

            # Verify discovery sees our updated shortcut cleanly.
            matches = find_matching_shortcuts(shortcuts_path, repo=repo, launch_mode="play")
            self.assertEqual(len(matches), 1)
            self.assertEqual(matches[0].app_name, "GTA VI (VIctory)")

            # Remove our shortcut and confirm RetroArch stays untouched at index "0".
            res_rem = remove_steam_shortcut(acc, repo=repo, launch_mode="play")
            self.assertTrue(res_rem.ok)
            self.assertEqual(res_rem.action, "removed")
            parsed3 = loads_binary_vdf(shortcuts_path.read_bytes())
            self.assertEqual(list(parsed3["shortcuts"].keys()), ["0"])
            self.assertEqual(parsed3["shortcuts"]["0"], existing_other)

    def test_refuses_to_overwrite_corrupt_shortcuts_vdf(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = _make_fake_repo(root / "VIctory-xmem")
            shortcuts_path = root / "Steam" / "userdata" / "1" / "config" / "shortcuts.vdf"
            shortcuts_path.parent.mkdir(parents=True)
            corrupt = b"NOT_A_VALID_BINARY_VDF"
            shortcuts_path.write_bytes(corrupt)

            acc = SteamAccount(
                install_kind="native",
                steam_root=root / "Steam",
                account_id="1",
                shortcuts_path=shortcuts_path,
            )
            spec, _ = build_steam_shortcut_spec(repo, acc, SteamShortcutOptions())
            assert spec is not None
            res = upsert_steam_shortcut(acc, spec, repo=repo, home=root)
            self.assertFalse(res.ok)
            self.assertEqual(res.action, "error")
            self.assertEqual(shortcuts_path.read_bytes(), corrupt)


if __name__ == "__main__":
    unittest.main()
