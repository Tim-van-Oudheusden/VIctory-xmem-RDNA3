"""Unit tests for installing from the launcher (checkout, host programs, container, self-update)."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from victory_launcher import config
from victory_launcher.core.install import (
    PROGRAM_PACKAGES,
    MESA_DEV_PACKAGES,
    clone_command,
    create_distrobox_command,
    distrobox_install_command,
    install_made_no_changes,
    install_script,
    is_immutable_os,
    is_newer,
    next_distrobox_name,
    packages_for,
    parse_install_first,
    read_checkout_launcher_version,
    valid_distrobox_name,
)

LAUNCHER_ROOT = Path(__file__).resolve().parents[1]
REPO_ROOT = LAUNCHER_ROOT.parent

# The programs setup.sh's step_tools checks for, read from setup.sh itself.
def setup_sh_programs() -> list[str]:
    text = (REPO_ROOT / "setup.sh").read_text(encoding="utf-8")
    for line in text.splitlines():
        if line.strip().startswith("for t in git curl"):
            return line.split("for t in", 1)[1].split(";", 1)[0].split()
    raise AssertionError("program list not found in setup.sh")


class InstallTests(unittest.TestCase):
    def test_parse_install_first_programs_and_modules(self) -> None:
        programs, modules = parse_install_first([
            "install first: git ninja x86_64-w64-mingw32-gcc",
            "install first: libdrm >= 2.4.133 libdrm_amdgpu >= 2.4.133 xcb xcb-randr wayland-protocols >= 1.49",
            "unrelated line",
        ])
        self.assertEqual(programs, ["git", "ninja", "x86_64-w64-mingw32-gcc"])
        self.assertEqual(modules, ["libdrm", "libdrm_amdgpu", "xcb", "xcb-randr", "wayland-protocols"])

    def test_outdated_modules_are_distinguished_from_missing(self) -> None:
        from victory_launcher.core.install import parse_outdated_modules

        lines = [
            "install first: libdrm >= 2.4.133 xcb-dri3 >= 1.13 wayland-protocols >= 1.49",
            "  libdrm >= 2.4.133 (installed: 2.4.132; does not satisfy requirement)",
            "  xcb-dri3 >= 1.13 (not found by pkg-config)",
            "  wayland-protocols >= 1.49 (installed: 1.47; does not satisfy requirement)",
            "  unrelated >= 5 (installed: 4; does not satisfy requirement)",
        ]
        programs, modules = parse_install_first(lines)
        self.assertEqual(programs, [])
        self.assertEqual(parse_outdated_modules(lines, modules), {
            "libdrm": "installed 2.4.132; requires >= 2.4.133",
            "wayland-protocols": "installed 1.47; requires >= 1.49",
        })
        self.assertEqual(parse_outdated_modules(["install first: xcb-dri3"], ["xcb-dri3"]), {})
        self.assertEqual(parse_outdated_modules(lines, []), {})

    def test_every_setup_program_has_a_package(self) -> None:
        progs = setup_sh_programs() + ["wine", "rustup", "python3-venv"]
        for manager, table in PROGRAM_PACKAGES.items():
            missing = [p for p in progs if p not in table]
            self.assertEqual(missing, [], manager)

    def test_packages_and_script(self) -> None:
        pkgs, unknown = packages_for("dnf", ["ninja", "cargo", "widl", "frob"], ["libdrm"])
        self.assertIn("ninja-build", pkgs)
        self.assertIn("rustup", pkgs)
        self.assertIn("mingw-w64-tools", pkgs)
        self.assertNotIn("wine-devel", pkgs)
        self.assertIn("libdrm-devel", pkgs)
        self.assertEqual(unknown, ["frob"])
        script = install_script(["ninja"], [])
        self.assertIn("dnf install -y ninja-build", script)
        self.assertIn("apt-get update || true", script)
        self.assertIn("DEBIAN_FRONTEND=noninteractive apt-get install -y ninja-build", script)
        self.assertIn("pacman -Syu --needed --noconfirm ninja", script)
        upgrade_script = install_script([], ["libdrm"], upgrade=True)
        self.assertIn("dnf upgrade -y --refresh libdrm-devel", upgrade_script)
        # Ubuntu 24.04 ships clang-cl in clang-tools, not clang (#951), and lightweight mingw-w64-tools for widl.
        apt_clang_pkgs, apt_unknown = packages_for("apt", ["clang-cl", "widl", "python3-venv"], [])
        self.assertIn("clang-tools", apt_clang_pkgs)
        self.assertIn("mingw-w64-tools", apt_clang_pkgs)
        self.assertIn("python3-venv", apt_clang_pkgs)
        self.assertEqual(apt_unknown, [])
        cmd = distrobox_install_command("development", script)
        self.assertEqual(cmd.argv[:6], ("distrobox", "enter", "--no-tty", "development", "--", "sudo"))

    def test_prefix_lib32_parse_and_no_change_detection(self) -> None:
        progs, mods = parse_install_first([
            "install first, before the prefix is made: 32-bit glibc 32-bit FreeType",
        ])
        self.assertEqual(progs, ["32-bit glibc", "32-bit FreeType"])
        self.assertEqual(mods, [])
        dnf_pkgs, dnf_unknown = packages_for("dnf", progs, [])
        self.assertEqual(dnf_pkgs, ["glibc.i686", "freetype.i686"])
        self.assertEqual(dnf_unknown, [])

        self.assertTrue(install_made_no_changes(["0 upgraded, 0 newly installed, 0 to remove and 5 not upgraded."]))
        self.assertTrue(install_made_no_changes(["Nothing to do."]))
        self.assertTrue(install_made_no_changes([" there is nothing to do"]))
        self.assertFalse(install_made_no_changes(["3 upgraded, 2 newly installed, 0 to remove."]))

    def test_create_additional_distrobox_and_name_validation(self) -> None:
        for containers, expected in (
            ([], "development"),
            (["ubuntu"], "development"),
            (["development"], "development-2"),
            (["development", "development-2", "development-4"], "development-3"),
        ):
            self.assertEqual(next_distrobox_name(containers), expected)
        for name in ("development", "my-build", "Fedora_45", "build.2"):
            self.assertTrue(valid_distrobox_name(name, ["existing"]))
            cmd = create_distrobox_command(name=name)
            self.assertIn("--pull", cmd.argv)
            self.assertEqual(cmd.argv[cmd.argv.index("--name") + 1], name)
        for bad in ("", "-", "--help", "../build", "two words", "a/b", "a;echo"):
            self.assertFalse(valid_distrobox_name(bad))
            with self.assertRaises(ValueError):
                create_distrobox_command(name=bad)
        self.assertFalse(valid_distrobox_name("existing", ["existing"]))

    def test_xcb_split_development_packages(self) -> None:
        _, modules = parse_install_first([
            "install first: xcb-randr xcb-dri3 >= 1.13 xcb-present >= 1.13 xcb-sync xcb-xfixes",
        ])
        self.assertEqual(modules, ["xcb-randr", "xcb-dri3", "xcb-present", "xcb-sync", "xcb-xfixes"])
        expected = {"libxcb-randr0-dev", "libxcb-dri3-dev", "libxcb-present-dev",
                    "libxcb-sync-dev", "libxcb-xfixes0-dev", "libxcb-shm0-dev"}
        pkgs, unknown = packages_for("apt", [], modules)
        self.assertEqual(unknown, [])
        self.assertTrue(expected.issubset(pkgs), sorted(expected.difference(pkgs)))
        script = install_script([], modules)
        apt_line = next(line for line in script.splitlines() if "exec env DEBIAN_FRONTEND=noninteractive apt-get " in line)
        self.assertTrue(expected.issubset(apt_line.split()))
        self.assertIn("libxcb-devel", packages_for("dnf", [], modules)[0])
        self.assertIn("libxcb", packages_for("pacman", [], modules)[0])

    def test_mesa_packages_match_setup_hints(self) -> None:
        text = (REPO_ROOT / "setup.sh").read_text(encoding="utf-8")
        for manager, label in (("apt", "Debian/Ubuntu"), ("dnf", "Fedora/Nobara"),
                               ("pacman", "Arch/CachyOS")):
            hint = next(line for line in text.splitlines()
                        if label + ":" in line and "libdrm" in line)
            pkgs = hint.split(label + ":", 1)[1].split('"', 1)[0].split()
            self.assertEqual(set(MESA_DEV_PACKAGES[manager]), set(pkgs), manager)

    def test_clone_command(self) -> None:
        cmd = clone_command(Path("/home/u/Games"), "VIctory-xmem")
        self.assertEqual(cmd.argv[-1], "/home/u/Games/VIctory-xmem")
        with self.assertRaises(ValueError):
            clone_command(Path("/x"), "../evil")

    def test_clone_rejects_nested_checkout(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "outer"
            root.mkdir()
            (root / ".victory-root").touch()
            with self.assertRaisesRegex(ValueError, "another VIctory checkout"):
                clone_command(root / "subdir")
            link = Path(tmp) / "alias"
            link.symlink_to(root, target_is_directory=True)
            with self.assertRaisesRegex(ValueError, "another VIctory checkout"):
                clone_command(link)
            clone_command(Path(tmp), "sibling")

    def test_versions(self) -> None:
        self.assertTrue(is_newer("0.2.0", "0.1.0"))
        self.assertTrue(is_newer("0.10.0", "0.9.9"))
        self.assertFalse(is_newer("0.2.0", "0.2.0"))
        self.assertFalse(is_newer("", "0.1.0"))
        self.assertEqual(read_checkout_launcher_version(REPO_ROOT), config.VERSION)
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(read_checkout_launcher_version(Path(tmp)), "")

    def test_build_script_version_matches_config(self) -> None:
        text = (LAUNCHER_ROOT / "build_flatpak.py").read_text(encoding="utf-8")
        self.assertIn(f'VERSION = "{config.VERSION}"', text)

    def test_immutable_detection(self) -> None:
        self.assertTrue(is_immutable_os('ID=bazzite\nID_LIKE="fedora"\n', False))
        self.assertTrue(is_immutable_os("ID=steamos\n", False))
        self.assertTrue(is_immutable_os("ID=fedora\n", True))
        self.assertFalse(is_immutable_os("ID=fedora\nVARIANT_ID=workstation\n", False))


if __name__ == "__main__":
    unittest.main()
