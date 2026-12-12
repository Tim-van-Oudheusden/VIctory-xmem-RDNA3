#!/bin/bash
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
deps=$(mktemp -d)
trap 'rm -rf "$deps"' EXIT
mkdir -p "$deps/venv/bin"
printf '#!/bin/sh\nexit 0\n' > "$deps/venv/bin/meson"
chmod +x "$deps/venv/bin/meson"

# load only the preflight function, not the installer
source <(sed -n '/^step_tools() {$/,/^}$/p' "$root/setup.sh")
find_clang_cl() { return 0; }
PROTON_DIR=mock
widl_name=widl
bad_pc=0

command() {
  if [ "$1" = -v ]; then
    case "$2" in
      widl|widl-stable|x86_64-w64-mingw32-widl) [ "$2" = "$widl_name" ];;
      *) return 0;;
    esac
  else
    builtin command "$@"
  fi
}

pkg-config() {
  case "$1:$2" in
    '--exists:wayland-protocols >= 1.49'|'--exists:xcb-dri3 >= 1.13') [ "$bad_pc" = 0 ];;
    '--modversion:wayland-protocols') echo 1.47;;
    '--modversion:xcb-dri3') return 1;;
    *) return 0;;
  esac
}

for widl_name in widl widl-stable x86_64-w64-mingw32-widl; do
  (step_tools mesa)
done
widl_name=missing
if output=$(step_tools mesa 2>&1); then
  echo "missing WIDL incorrectly accepted" >&2
  exit 1
fi
grep -q 'install first: widl' <<<"$output"
grep -q 'executable names' <<<"$output"

widl_name=x86_64-w64-mingw32-widl
bad_pc=1
if output=$(step_tools mesa 2>&1); then
  echo "missing or outdated packages incorrectly accepted" >&2
  exit 1
fi
grep -q 'wayland-protocols >= 1.49 (installed: 1.47; does not satisfy requirement)' <<<"$output"
grep -q 'xcb-dri3 >= 1.13 (not found by pkg-config)' <<<"$output"
# a non-Mesa step does not require the Mesa packages
(step_tools sdk)
grep -q 'libxcb-dri3-dev' <<<"$output"
grep -q 'Fedora Distrobox' <<<"$output"

# When pkg-config and tools are both missing for mesa, report both in one pass
# so the launcher only needs a single Install click on fresh containers.
(
  widl_name=missing
  command() {
    if [ "$1" = -v ]; then
      case "$2" in
        pkg-config|widl|widl-stable|x86_64-w64-mingw32-widl) return 1;;
        *) return 0;;
      esac
    else
      builtin command "$@"
    fi
  }
  if both_out=$(step_tools mesa 2>&1); then
    echo "missing tools + pkg-config incorrectly accepted" >&2
    exit 1
  fi
  grep -q 'install first: pkg-config widl' <<<"$both_out"
  grep -q 'install first: libdrm >= 2.4.133' <<<"$both_out"
)

# Host-only lightweight steps (prefix/fsr4/xess/dlls) do not require build tools
# such as rustup, clang-cl, widl, or mingw compilers.
(
  find_clang_cl() { return 1; }
  command() {
    if [ "$1" = -v ]; then
      case "$2" in
        curl|xz|unzip|tar) return 0;;
        *) return 1;;
      esac
    else
      builtin command "$@"
    fi
  }
  step_tools prefix
  step_tools fsr4
  step_tools xess
  step_tools dlls
)

# Fedora's rustup package ships rustup-init; step_tools initializes it into
# CARGO_HOME/bin automatically instead of aborting without an install-first line.
(
  fake_cargo=$(mktemp -d)
  trap 'rm -rf "$fake_cargo"' EXIT
  export CARGO_HOME="$fake_cargo"
  rustup_init_called=0
  rustup-init() {
    rustup_init_called=1
    mkdir -p "$CARGO_HOME/bin"
    printf '#!/bin/sh\nexit 0\n' > "$CARGO_HOME/bin/rustup"
    printf '#!/bin/sh\nexit 0\n' > "$CARGO_HOME/bin/cargo"
    chmod +x "$CARGO_HOME/bin/rustup" "$CARGO_HOME/bin/cargo"
  }
  command() {
    if [ "$1" = -v ]; then
      case "$2" in
        rustup|cargo) [ -x "$CARGO_HOME/bin/$2" ];;
        rustup-init) return 0;;
        widl|widl-stable|x86_64-w64-mingw32-widl) [ "$2" = "x86_64-w64-mingw32-widl" ];;
        *) return 0;;
      esac
    else
      builtin command "$@"
    fi
  }
  bad_pc=0
  step_tools sdk >/dev/null
  [ "$rustup_init_called" -eq 1 ]
)

# Missing python3 venv/ensurepip is reported as python3-venv when meson venv is absent.
(
  rm -f "$deps/venv/bin/meson"
  python3() { return 1; }
  bad_pc=0
  widl_name=x86_64-w64-mingw32-widl
  if venv_out=$(step_tools vkd3d 2>&1); then
    echo "missing python3-venv incorrectly accepted" >&2
    exit 1
  fi
  grep -q 'install first: python3-venv' <<<"$venv_out"
)

echo "setup dependency checks passed"
