root=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
[ -f "$root/run.conf" ] && source "$root/run.conf"
# Non-login invocations (e.g. `distrobox enter --no-tty` or `flatpak-spawn --host`)
# do not source shell profiles, so ~/.cargo/bin is missing from PATH even after
# rustup-init has run. Prepend it whenever it exists.
_victory_cargo_bin="${CARGO_HOME:-$HOME/.cargo}/bin"
if [ -d "$_victory_cargo_bin" ] && [[ ":$PATH:" != *":$_victory_cargo_bin:"* ]]; then
  export PATH="$_victory_cargo_bin:$PATH"
fi
unset _victory_cargo_bin
state=$root/local
export WINEPREFIX=$state/prefix
export WINEDEBUG=${WINEDEBUG:--all}
export WINEFSYNC=${WINEFSYNC:-1}
export GLIBC_TUNABLES=${GLIBC_TUNABLES:-glibc.pthread.rseq=0}
export VK_DRIVER_FILES=$root/deps/mesa-inst/share/vulkan/icd.d/radeon_icd.x86_64.json
export MESA_SHADER_CACHE_DIR=$state/mesa-cache
export MESA_SHADER_CACHE_MAX_SIZE=${MESA_SHADER_CACHE_MAX_SIZE:-32G}
export VKD3D_SHADER_CACHE_PATH=$state/vkd3d-cache

# A Proton build is compatible with victory.exe only when it ships Windows 10
# bcryptprimitives.dll (ProcessPrng, Wine 9.0+; api-ms-win-core-memory-l1-1-6
# is routed via apisetschema.dll to kernelbase.dll in Wine 9+). Old builds like
# GE-Proton7-20 / Proton 8.0 lack bcryptprimitives.dll and fail with exit code
# 53 (STATUS_DLL_NOT_FOUND) when WINEDEBUG=-all hides Wine's loader message (#954).
proton_compatible() {
  local d=$1 lib
  [ -x "$d/files/bin/wine" ] || return 1
  for lib in lib lib64; do
    if [ -f "$d/files/$lib/wine/x86_64-windows/bcryptprimitives.dll" ]; then
      return 0
    fi
  done
  return 1
}

# Auto-detect Proton (matches the tested Proton-CachyOS / GE-Proton setup) unless
# USE_SYSTEM_WINE=1 is set. Users can also set PROTON=/path/to/proton in run.conf.
PROTON_DIR=""
if [ -n "${PROTON:-}" ]; then
  if [ ! -x "$PROTON/files/bin/wine" ]; then echo "no proton at $PROTON"; exit 1; fi
  if ! proton_compatible "$PROTON"; then
    echo "warning: PROTON=$PROTON lacks bcryptprimitives.dll (Wine 9+/Proton 9+ required) and may exit with code 53" >&2
  fi
  PROTON_DIR="$PROTON"
  if [ "${USE_SYSTEM_WINE:-0}" = 1 ]; then export WINEPREFIX=$state/prefix-proton; fi
elif [ "${USE_SYSTEM_WINE:-0}" != 1 ]; then
  # Version-sort GE-Proton and Steam Proton builds newest first so e.g.
  # GE-Proton11-16 beats 11-15 and Proton 10 beats Proton 7 (#949, #954).
  mapfile -t sys_ge < <(printf '%s\n' \
    /usr/share/steam/compatibilitytools.d/proton-ge-custom* \
    /usr/share/steam/compatibilitytools.d/GE-Proton* | sort -rV)
  mapfile -t user_ge < <(printf '%s\n' "$HOME/.local/share/Steam/compatibilitytools.d"/GE-Proton* | sort -rV)
  mapfile -t steam_protons < <(printf '%s\n' "$HOME/.local/share/Steam/steamapps/common"/Proton* | sort -rV)
  fallback_proton=""
  for cand in \
    /usr/share/steam/compatibilitytools.d/proton-cachyos-slr \
    "${sys_ge[@]}" \
    "${user_ge[@]}" \
    "$HOME/.local/share/Steam/steamapps/common/Proton - Experimental" \
    "$HOME/.local/share/Steam/steamapps/common/Proton Hotfix" \
    "${steam_protons[@]}"; do
    if proton_compatible "$cand"; then
      PROTON_DIR="$cand"
      break
    elif [ -z "$fallback_proton" ] && [ -x "$cand/files/bin/wine" ]; then
      fallback_proton="$cand"
    fi
  done
  if [ -z "$PROTON_DIR" ] && [ -n "$fallback_proton" ]; then
    echo "warning: only outdated Proton found ($fallback_proton, missing Windows 10 DLLs); install a newer GE-Proton or Proton Experimental, or set PROTON= in run.conf" >&2
    PROTON_DIR="$fallback_proton"
  fi
fi

if [ -n "$PROTON_DIR" ]; then
  export PROTON_DIR
  export WINE_BIN="$PROTON_DIR/files/bin/wine"
  export WINESERVER_BIN="${PATCHED_WINESERVER:-$PROTON_DIR/files/bin/wineserver}"
  export WINE_LIB_DIR="$PROTON_DIR/files/lib/x86_64-linux-gnu"
  if [ -d "$WINE_LIB_DIR" ]; then
    export LD_LIBRARY_PATH="$WINE_LIB_DIR${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  fi
else
  export WINE_BIN="$(command -v wine 2>/dev/null || echo wine)"
  export WINESERVER_BIN="${PATCHED_WINESERVER:-$(command -v wineserver 2>/dev/null || echo wineserver)}"
fi

win() { printf 'Z:%s' "${1//\//\\}"; }

patched() {
  git -C "$1" diff "${2:---full-index}" --ignore-submodules=dirty HEAD
  git -C "$1" submodule -q foreach --recursive "git diff ${2:---full-index} --ignore-submodules=dirty HEAD"
}

submodule_of() {
  local name=${2##*/}
  name=${name#*.}
  git -C "$1" submodule -q foreach --recursive 'echo "$displaypath"' | awk -F/ -v name="${name%.patch}" '$NF == name && !found { print; found = 1 }'
}
