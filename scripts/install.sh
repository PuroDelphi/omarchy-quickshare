#!/usr/bin/env bash
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/service-common.sh"
ACTION=${1:-install}
[[ $ACTION == install || $ACTION == update ]] || { printf 'Usage: %s [install|update]\n' "$0" >&2; exit 2; }
install_verified_package() {
  # Keep this fixed program in the sudo command; root must not run a helper
  # loaded from a desktop-user-writable checkout or open the original path.
  /usr/bin/sudo -- /usr/bin/bash -p -c '
    set -euo pipefail
    export LC_ALL=C
    umask 077
    cd /
    [[ $EUID == 0 && ${SUDO_UID:-} =~ ^[1-9][0-9]*$ && ${SUDO_GID:-} =~ ^[0-9]+$ ]] || exit 1
    source_path=$1 expected_digest=$2 expected_identity=$3
    protected=$(/usr/bin/mktemp -d /var/cache/omarchy-quickshare.XXXXXXXX)
    package=$protected/package.pkg.tar
    cleanup() {
      /usr/bin/rm -f -- "$package"
      /usr/bin/rmdir -- "$protected"
    }
    trap cleanup EXIT
    trap "exit 129" HUP
    trap "exit 130" INT
    trap "exit 143" TERM
    # The unprivileged reader receives only a pipe, never a writable descriptor
    # for the protected copy. The root writer alone opens that destination.
    # Leave the terminal on stdin for the usual pacman confirmation prompt.
    /usr/bin/setpriv --reuid "$SUDO_UID" --regid "$SUDO_GID" --clear-groups --no-new-privs \
      -- /usr/bin/dd "if=$source_path" iflag=nofollow,nonblock status=none |
      /usr/bin/dd "of=$package" oflag=nofollow status=none
    actual_digest=$(/usr/bin/sha256sum < "$package")
    [[ ${actual_digest%% *} == "$expected_digest" ]] || exit 1
    [[ $(/usr/bin/pacman -Qp -- "$package") == "$expected_identity" ]] || exit 1
    /usr/bin/pacman -U -- "$package"
  ' quickshare-package-install "$1" "$2" "$3"
}
initialize
check_checkout
check_resources
check_idle
MODE=source
STAGE=$(mktemp -d "$STATE_DIR/.build.XXXXXXXX")
trap 'rm -rf -- "$STAGE"' EXIT
if package_installed; then
  MODE=package
  require_commands pacman
  if [[ $ACTION == update ]] || ! backend_supported "$SYSTEM_BINARY"; then
    require_commands makepkg cargo rustc protoc pkg-config sudo setpriv
    confirm \
      'Build this checkout and authorize a root-owned, verified Quick Share package installation? Pacman will ask for confirmation; shared dependencies will not be removed. [y/N]' \
      '¿Compilar este checkout y autorizar la instalación verificada de Quick Share desde una copia propiedad de root? Pacman pedirá confirmación; no se retirarán dependencias compartidas. [s/N]' || exit 2
    QUICKSHARE_PACKAGE_OUTPUT="$STAGE/packages" bash "$ROOT/scripts/build-package.sh" --noconfirm
    shopt -s nullglob
    PACKAGES=("$STAGE/packages/"omarchy-quickshare-[0-9]*.pkg.tar{,.*})
    shopt -u nullglob
    [[ ${#PACKAGES[@]} == 1 && -f ${PACKAGES[0]} && ! -L ${PACKAGES[0]} ]] || fail \
      'Expected exactly one regular Quick Share package artifact.' 'Se esperaba exactamente un archivo de paquete Quick Share normal.'
    EXPECTED_VERSION=$(jq -er '.version | strings' "$ROOT/manifest.json")
    PACKAGE_RELEASE=$(sed -n 's/^pkgrel=//p' "$ROOT/packaging/PKGBUILD")
    [[ $EXPECTED_VERSION =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && $PACKAGE_RELEASE =~ ^[0-9]+(\.[0-9]+)?$ ]] || fail \
      'Cannot determine the expected package version.' 'No se puede determinar la versión esperada del paquete.'
    PACKAGE_DIGEST=$(sha256sum < "${PACKAGES[0]}")
    check_resources
    pause_service
    install_verified_package "${PACKAGES[0]}" "${PACKAGE_DIGEST%% *}" "omarchy-quickshare $EXPECTED_VERSION-$PACKAGE_RELEASE" || fail \
      'Package verification or installation failed.' 'Falló la verificación o instalación del paquete.'
    backend_supported "$SYSTEM_BINARY" &&
      [[ $("$SYSTEM_BINARY" --version) == "omarchy-quickshare $EXPECTED_VERSION" ]] || fail \
      'Installed backend is unsupported or does not match the checkout.' 'El servicio instalado no es compatible o no coincide con el checkout.'
  else
    pause_service
  fi
  # A previous recorded source backend must not linger as a PATH shadow of the package.
  if owned_file "$BINARY" "$STATE_DIR/binary.sha256"; then
    rm -- "$BINARY"
    rm -f -- "$STATE_DIR/binary.sha256"
  fi
  if [[ -f $BACKEND_DATA/.service-owned ]] && cmp -s "$BACKEND_DATA/.service-owned" <(printf 'omarchy-quickshare-service\n'); then
    rm -rf -- "$BACKEND_DATA"
  fi
else
  require_commands cargo rustc protoc pkg-config tar gzip
  [[ -x /usr/bin/cargo && -x /usr/bin/rustc ]] || fail \
    'Install the Arch rust and cargo packages before building the service.' \
    'Instala los paquetes rust y cargo de Arch antes de compilar el servicio.'
  if [[ $ACTION == update && ! -f $STATE_DIR/binary.sha256 ]]; then
    fail 'No owned source service is installed. Choose Install service first.' 'No hay un servicio de código fuente propio instalado. Elige primero Instalar servicio.'
  fi
  say 'Building the locked Rust backend from this native plugin checkout…' 'Compilando el servicio Rust bloqueado de este plugin Git nativo…'
  # Keep a reusable compiler cache outside the watched Git plugin checkout.
  BUILD_CACHE="$STATE_DIR/build-cache"
  if [[ -e $BUILD_CACHE || -L $BUILD_CACHE ]]; then
    [[ -d $BUILD_CACHE && ! -L $BUILD_CACHE ]] &&
      cmp -s "$BUILD_CACHE/.compiler-owned" <(printf 'omarchy-quickshare-build\n') ||
      fail 'Compiler cache is not owned by this service.' 'La caché de compilación no pertenece a este servicio.'
  else
    install -d -m700 "$BUILD_CACHE"
    printf 'omarchy-quickshare-build\n' > "$BUILD_CACHE/.compiler-owned"
  fi
  BUILT_BINARY=$(RUSTC=/usr/bin/rustc /usr/bin/cargo build --manifest-path "$ROOT/Cargo.toml" --target-dir "$BUILD_CACHE" --release --locked \
    --package omarchy-quickshare --message-format=json-render-diagnostics |
    jq -er 'select(.reason == "compiler-artifact" and .target.name == "omarchy-quickshare" and (.target.kind | index("bin")) != null) | .executable | select(. != null)')
  [[ -x $BUILT_BINARY ]] || fail 'Cargo did not produce the backend executable.' 'Cargo no produjo el ejecutable del servicio.'
  backend_supported "$BUILT_BINARY" || fail \
    'The built backend is not a supported stable version.' 'El servicio compilado no es una versión estable compatible.'
  # Preserve matching GPL corresponding source alongside all notices, not a mutable Git URL alone.
  tar --exclude=target --exclude=.git --exclude=__pycache__ --exclude='*.pyc' -czf "$STAGE/source.tar.gz" -C "$ROOT" \
    Cargo.toml Cargo.lock src vendor scripts tests packaging manifest.json Service.qml BarWidget.qml Panel.qml TransferEffects.qml TransferEffectsArt.qml nautilus LICENSE
  check_resources
  pause_service
  install -Dm755 "$BUILT_BINARY" "$BINARY"
  record_file "$BINARY" "$STATE_DIR/binary.sha256"
  install -d -m700 "$BACKEND_DATA"
  printf 'omarchy-quickshare-service\n' > "$BACKEND_DATA/.service-owned"
  install -Dm644 "$STAGE/source.tar.gz" "$BACKEND_DATA/source/source.tar.gz"
  install -Dm644 "$ROOT/LICENSE" "$BACKEND_DATA/licenses/LICENSE"
  for NOTICE in LICENSE LICENSE-APACHE LICENSE-CHROMIUM NOTICE; do
    DEST=$NOTICE
    [[ $NOTICE != LICENSE ]] || DEST=LICENSE-GPL
    install -Dm644 "$ROOT/vendor/rquickshare/$NOTICE" "$BACKEND_DATA/licenses/$DEST"
  done
  install -Dm644 "$ROOT/vendor/THIRD_PARTY_NOTICES.txt" "$BACKEND_DATA/licenses/THIRD_PARTY_NOTICES.txt"
fi
install_unit "$MODE"
say 'Service installed and running. The native Git plugin, preferences and received files were left intact. Visibility starts off.' \
  'Servicio instalado y activo. El plugin Git nativo, las preferencias y los archivos recibidos permanecen intactos. La visibilidad empieza desactivada.'
if $NAUTILUS_REGISTERED; then
  say 'Nautilus: select one or several local files → Send via Quick Share. Reopen Nautilus if the menu has not loaded yet.' \
    'Nautilus: selecciona uno o varios archivos locales → Enviar por Quick Share. Reabre Nautilus si el menú aún no aparece.'
else
  say 'Nautilus integration is unavailable; no file-manager menu was installed. Use Choose files… in the Quick Share panel (desktop portal) to send files.' \
    'La integración Nautilus no está disponible; no se instaló ningún menú de archivos. Usa Elegir archivos… en el panel Quick Share (portal del escritorio) para enviar archivos.'
  say 'To enable the Nautilus menu, install nautilus nautilus-python python python-gobject gtk4, then run Install service or Update service again.' \
    'Para activar el menú Nautilus, instala nautilus nautilus-python python python-gobject gtk4 y repite Instalar servicio o Actualizar servicio.'
fi
