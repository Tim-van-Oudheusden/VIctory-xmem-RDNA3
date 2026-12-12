"""Install everything from the launcher: the checkout itself, host build programs, a distrobox
container, and newer launcher versions found in the checkout.

Pure helpers only (argv builders and parsers); the window runs them as streaming host tasks.
"""

from __future__ import annotations

import re
import shlex
from collections.abc import Iterable, Mapping, Sequence
from pathlib import Path

from victory_launcher.core.commands import HostCommand

# Where the code lives. `git clone` of this URL gives a checkout the launcher can use.
CLONE_URL = "https://github.com/lobomfz/VIctory-xmem.git"
DEFAULT_CHECKOUT_NAME = "VIctory-xmem"
DEFAULT_DISTROBOX_NAME = "development"
DEFAULT_DISTROBOX_IMAGE = "registry.fedoraproject.org/fedora:latest"


# --- Checkout ---------------------------------------------------------------------------------


def clone_command(parent: Path, name: str = DEFAULT_CHECKOUT_NAME, url: str = CLONE_URL) -> HostCommand:
    """`git clone <url> <parent>/<name>`, run from `parent`."""
    if not name or "/" in name or name in (".", ".."):
        raise ValueError(f"Invalid folder name: {name!r}")
    try:
        resolved = (parent / name).resolve()
    except (OSError, RuntimeError) as exc:
        raise ValueError(f"Cannot resolve installation path: {exc}") from exc
    for ancestor in resolved.parents:
        if (ancestor / ".victory-root").is_file():
            raise ValueError(
                f"Installation is inside another VIctory checkout ({ancestor}). "
                "Choose a folder beside it, not inside it."
            )
    return HostCommand(argv=("git", "clone", "--progress", url, str(parent / name)), cwd=parent)


# --- Launcher self-update ---------------------------------------------------------------------

_VERSION_RE = re.compile(r'^VERSION\s*=\s*["\']([0-9][0-9A-Za-z.\-+]*)["\']', re.MULTILINE)


def read_checkout_launcher_version(repo: Path) -> str:
    """The launcher version the checkout would install (from launcher/victory_launcher/config.py)."""
    try:
        text = (repo / "launcher" / "victory_launcher" / "config.py").read_text(encoding="utf-8")
    except OSError:
        return ""
    m = _VERSION_RE.search(text)
    return m.group(1) if m else ""


def version_tuple(version: str) -> tuple[int, ...]:
    nums = re.findall(r"\d+", version.split("+", 1)[0])
    return tuple(int(n) for n in nums[:4]) or (0,)


def is_newer(candidate: str, installed: str) -> bool:
    return bool(candidate) and version_tuple(candidate) > version_tuple(installed)


def reinstall_launcher_command(repo: Path) -> HostCommand:
    """Run the checkout's `install-launcher.sh` on the host (downloads the release bundle)."""
    return HostCommand(argv=("bash", str(repo / "install-launcher.sh"), "--repo", str(repo)), cwd=repo)


# --- Host build programs (setup.sh's "install first:" lines) -----------------------------------

_INSTALL_FIRST_RE = re.compile(r"install first:\s*(.+)$")
_INSTALL_PREFIX_LIB32_RE = re.compile(r"install first,\s*before the prefix is made:\s*(.+)$")
_PC_MODULE_RE = re.compile(r"^[a-z0-9_+\-]+$")
_DISTROBOX_NAME_RE = re.compile(r"^[a-zA-Z0-9][a-zA-Z0-9_.-]*$")

# Programs setup.sh checks for, by package manager. Names are best-effort [inference] where the
# distribution splits a tool differently; a missing name only makes that one package fail.
PROGRAM_PACKAGES: Mapping[str, Mapping[str, Sequence[str]]] = {
    "dnf": {
        "rustup": ["rustup"], "cargo": ["rustup"], "git": ["git"], "curl": ["curl"], "unzip": ["unzip"],
        "tar": ["tar"], "xz": ["xz"], "python3": ["python3"], "python3-venv": ["python3"],
        "pkg-config": ["pkgconf-pkg-config"],
        "ninja": ["ninja-build"], "glslangValidator": ["glslang"], "clang-cl": ["clang"], "lld-link": ["lld"],
        "llvm-lib": ["llvm"], "x86_64-w64-mingw32-gcc": ["mingw64-gcc"],
        "x86_64-w64-mingw32-g++": ["mingw64-gcc-c++"], "x86_64-w64-mingw32-strip": ["mingw64-binutils"],
        "widl": ["mingw-w64-tools"], "make": ["make"], "flex": ["flex"], "bison": ["bison"],
        "systemd-run": ["systemd"], "unshare": ["util-linux"], "wine": ["wine"],
        "32-bit glibc": ["glibc.i686"], "32-bit FreeType": ["freetype.i686"],
    },
    "apt": {
        "rustup": ["rustup"], "cargo": ["rustup"], "git": ["git"], "curl": ["curl"], "unzip": ["unzip"],
        "tar": ["tar"], "xz": ["xz-utils"], "python3": ["python3", "python3-venv"],
        "python3-venv": ["python3-venv"], "pkg-config": ["pkg-config"],
        "ninja": ["ninja-build"], "glslangValidator": ["glslang-tools"], "clang-cl": ["clang", "clang-tools"], "lld-link": ["lld"],
        "llvm-lib": ["llvm"], "x86_64-w64-mingw32-gcc": ["gcc-mingw-w64-x86-64"],
        "x86_64-w64-mingw32-g++": ["g++-mingw-w64-x86-64"], "x86_64-w64-mingw32-strip": ["binutils-mingw-w64-x86-64"],
        "widl": ["mingw-w64-tools"], "make": ["make"], "flex": ["flex"], "bison": ["bison"],
        "systemd-run": ["systemd"], "unshare": ["util-linux"], "wine": ["wine"],
    },
    "pacman": {
        "rustup": ["rustup"], "cargo": ["rustup"], "git": ["git"], "curl": ["curl"], "unzip": ["unzip"],
        "tar": ["tar"], "xz": ["xz"], "python3": ["python"], "python3-venv": ["python"], "pkg-config": ["pkgconf"],
        "ninja": ["ninja"], "glslangValidator": ["glslang"], "clang-cl": ["clang"], "lld-link": ["lld"],
        "llvm-lib": ["llvm"], "x86_64-w64-mingw32-gcc": ["mingw-w64-gcc"],
        "x86_64-w64-mingw32-g++": ["mingw-w64-gcc"], "x86_64-w64-mingw32-strip": ["mingw-w64-binutils"],
        "widl": ["wine"], "make": ["make"], "flex": ["flex"], "bison": ["bison"],
        "systemd-run": ["systemd"], "unshare": ["util-linux"], "wine": ["wine"],
    },
}

# The Mesa build's libraries, as setup.sh lists them per distribution.
MESA_DEV_PACKAGES: Mapping[str, Sequence[str]] = {
    "dnf": ["libdrm-devel", "libxcb-devel", "libX11-devel", "libXrandr-devel", "libxshmfence-devel",
            "wayland-devel", "wayland-protocols-devel"],
    "apt": ["libdrm-dev", "libxcb1-dev", "libxcb-randr0-dev", "libxcb-dri3-dev", "libxcb-present-dev",
            "libxcb-shm0-dev", "libxcb-sync-dev", "libxcb-xfixes0-dev", "libx11-dev", "libx11-xcb-dev",
            "libxrandr-dev", "libxshmfence-dev",
            "libwayland-dev", "wayland-protocols"],
    "pacman": ["libdrm", "libxcb", "libx11", "libxrandr", "libxshmfence", "wayland", "wayland-protocols"],
}

INSTALL_ARGV: Mapping[str, Sequence[str]] = {
    "dnf": ("dnf", "install", "-y"),
    "apt": ("apt-get", "install", "-y"),
    "pacman": ("pacman", "-Syu", "--needed", "--noconfirm"),
}


def parse_install_first(lines: Iterable[str]) -> tuple[list[str], list[str]]:
    """Programs and pkg-config modules named on setup.sh's `install first:` lines.

    The program line is plain names (`git ninja`); the Mesa line is pkg-config requirements such
    as `libdrm >= 2.4.133 xcb-dri3 >= 1.13`, of which only the module names are kept.
    Also parses `install first, before the prefix is made: 32-bit glibc 32-bit FreeType`.
    """
    programs: list[str] = []
    modules: list[str] = []
    for line in lines:
        stripped = line.strip()
        m32 = _INSTALL_PREFIX_LIB32_RE.search(stripped)
        if m32:
            tail = m32.group(1)
            for label in ("32-bit glibc", "32-bit FreeType"):
                if label in tail and label not in programs:
                    programs.append(label)
            continue
        m = _INSTALL_FIRST_RE.search(stripped)
        if not m:
            continue
        tokens = m.group(1).split()
        is_pc = any(t in (">=", "<=", "=") for t in tokens) or any(
            t.startswith(("xcb", "x11-", "wayland-", "libdrm", "xshmfence", "xrandr")) for t in tokens
        )
        skip_next = False
        for tok in tokens:
            if skip_next:
                skip_next = False
                continue
            if tok in (">=", "<=", "="):
                skip_next = True
                continue
            target = modules if is_pc else programs
            if (not is_pc or _PC_MODULE_RE.match(tok)) and tok not in target:
                target.append(tok)
    return programs, modules


_OUTDATED_MODULE_RE = re.compile(
    r"^\s*([a-z0-9_+\-]+)\s+(>=|<=|=|>|<)\s+([^\s()]+)"
    r"\s+\(installed: ([^\s();]+); does not satisfy requirement\)\s*$"
)


def parse_outdated_modules(lines: Iterable[str], modules: Sequence[str]) -> dict[str, str]:
    """Version details from setup.sh, restricted to the reported pkg-config modules."""
    wanted = set(modules)
    outdated: dict[str, str] = {}
    for line in lines:
        match = _OUTDATED_MODULE_RE.fullmatch(line)
        if match and match[1] in wanted:
            outdated[match[1]] = f"installed {match[4]}; requires {match[2]} {match[3]}"
    return outdated


def packages_for(manager: str, programs: Sequence[str], modules: Sequence[str]) -> tuple[list[str], list[str]]:
    """(packages, programs with no known package) for one package manager."""
    table = PROGRAM_PACKAGES.get(manager, {})
    pkgs: list[str] = []
    unknown: list[str] = []
    for prog in programs:
        names = table.get(prog)
        if not names:
            unknown.append(prog)
            continue
        for n in names:
            if n not in pkgs:
                pkgs.append(n)
    if modules:
        for n in MESA_DEV_PACKAGES.get(manager, ()):
            if n not in pkgs:
                pkgs.append(n)
    return pkgs, unknown


def install_script(programs: Sequence[str], modules: Sequence[str], *, upgrade: bool = False) -> str:
    """A POSIX sh script that picks the package manager it finds and installs the right names."""
    branches: list[str] = []
    for manager, probe in (("dnf", "dnf"), ("apt", "apt-get"), ("pacman", "pacman")):
        pkgs, _unknown = packages_for(manager, programs, modules)
        if not pkgs:
            continue
        quoted_pkgs = " ".join(shlex.quote(a) for a in pkgs)
        cmd = " ".join(shlex.quote(a) for a in (*INSTALL_ARGV[manager], *pkgs))
        if manager == "dnf":
            lines = []
            if upgrade:
                up_cmd = f"dnf upgrade -y --refresh {quoted_pkgs}"
                lines.append(f"  echo '+ {up_cmd}'")
                lines.append(f"  {up_cmd} || true")
            lines.append(f"  echo '+ {cmd}'")
            lines.append(f"  exec {cmd}")
            branches.append(f"command -v {probe} >/dev/null 2>&1; then\n" + "\n".join(lines))
        elif manager == "apt":
            lines = [
                "  echo '+ apt-get update'",
                "  apt-get update || true",
                f"  echo '+ {cmd}'",
                f"  exec env DEBIAN_FRONTEND=noninteractive {cmd}",
            ]
            branches.append(f"command -v {probe} >/dev/null 2>&1; then\n" + "\n".join(lines))
        else:
            branches.append(f"command -v {probe} >/dev/null 2>&1; then\n  echo '+ {cmd}'\n  exec {cmd}")
    if not branches:
        return "echo 'Nothing to install.'"
    body = "if " + "\nelif ".join(branches)
    body += "\nelse\n  echo 'No supported package manager (dnf, apt-get, pacman) found.' >&2\n  exit 1\nfi"
    return body


_NO_CHANGES_RE = re.compile(
    r"(?:0 upgraded,\s*0 newly installed|Nothing to do\.|there is nothing to do)",
    re.IGNORECASE,
)


def install_made_no_changes(lines: Iterable[str]) -> bool:
    """Return True when the package manager exited cleanly without installing or upgrading anything."""
    return any(_NO_CHANGES_RE.search(line) for line in lines)


def host_install_command(script: str) -> HostCommand:
    """Run the install script as root on the host through polkit (`pkexec`)."""
    return HostCommand(argv=("pkexec", "sh", "-c", script))


def distrobox_install_command(container: str, script: str) -> HostCommand:
    """Run the install script inside a distrobox container (its sudo needs no password)."""
    return HostCommand(argv=("distrobox", "enter", "--no-tty", container, "--", "sudo", "sh", "-c", script))


def next_distrobox_name(containers: Iterable[str]) -> str:
    """Pick the default unused build container name (`development`, `development-2`, ...)."""
    names = set(containers)
    if DEFAULT_DISTROBOX_NAME not in names:
        return DEFAULT_DISTROBOX_NAME
    suffix = 2
    while f"{DEFAULT_DISTROBOX_NAME}-{suffix}" in names:
        suffix += 1
    return f"{DEFAULT_DISTROBOX_NAME}-{suffix}"


def valid_distrobox_name(name: str, containers: Iterable[str] = ()) -> bool:
    """Return True when `name` is a safe container name not already present in `containers`."""
    return bool(_DISTROBOX_NAME_RE.fullmatch(name)) and name not in set(containers)


def create_distrobox_command(
    name: str = DEFAULT_DISTROBOX_NAME, image: str = DEFAULT_DISTROBOX_IMAGE
) -> HostCommand:
    if not valid_distrobox_name(name):
        raise ValueError(f"Invalid container name: {name!r}")
    return HostCommand(argv=("distrobox", "create", "--yes", "--pull", "--name", name, "--image", image))


def is_immutable_os(os_release_text: str, ostree_booted: bool) -> bool:
    """Bazzite, Silverblue, Kinoite, SteamOS and friends: packages go into a distrobox instead."""
    if ostree_booted:
        return True
    fields = {}
    for line in os_release_text.splitlines():
        if "=" in line:
            k, v = line.split("=", 1)
            fields[k.strip()] = v.strip().strip('"').lower()
    ident = " ".join(fields.get(k, "") for k in ("ID", "ID_LIKE", "VARIANT_ID"))
    return any(word in ident for word in ("steamos", "silverblue", "kinoite", "bazzite", "ublue", "aurora", "bluefin"))
