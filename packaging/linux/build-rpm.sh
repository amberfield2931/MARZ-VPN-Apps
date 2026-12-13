#!/bin/bash
# Builds dist/marzvpn-<version>-<release>.x86_64.rpm with rpmbuild. No root needed.
#
# The payload is the released MARZ VPN Desktop application. Two ways to get it:
#   build-rpm.sh <sing-box binary>            # app and helper from target/release (same as build-deb.sh)
#   build-rpm.sh --from-deb <released .deb>   # app, helper and engine exactly as published in the DEB
#   build-rpm.sh --payload <directory>        # an already extracted payload tree (usr/, etc/)
# The last two modes release the RPM next to an already published DEB: they keep the two packages
# byte-identical, so the RPM cannot behave differently from the DEB.
#
# rpmbuild must exist (Fedora: dnf install rpm-build). RPM_TOPDIR selects the build tree.
# pipefail: a failing rpmbuild (or policy compile) must not be hidden by the tail that shortens its output.
set -euo pipefail
ROOT=$(cd "$(dirname "$0")/../.." && pwd); cd "$ROOT"
VERSION_FULL=$(tr -d '[:space:]' < packaging/linux/VERSION)
VERSION=${VERSION_FULL%-*}; RELEASE=${VERSION_FULL##*-}
# RPM-only packaging revision (packaging/linux/rpm/PACKAGE-REVISION): 0.1.2-12 + revision 1 = release 12.1.
# The app, helper and engine stay the published 0.1.2-12 binaries (VERSION is also the version the app shows);
# only the package's metadata changes, so the DEB keeps its own number.
# MARZ_RPM_REVISION overrides it for test builds only (e.g. 0, an older package to test an upgrade from).
REV=${MARZ_RPM_REVISION-$(tr -d '[:space:]' < packaging/linux/rpm/PACKAGE-REVISION 2>/dev/null || true)}
[ -z "$REV" ] || RELEASE="$RELEASE.$REV"
PAYLOAD_NAME="marzvpn-${VERSION}-${RELEASE}"
TOP=${RPM_TOPDIR:-$ROOT/.build/rpm}
command -v rpmbuild >/dev/null || { echo "rpmbuild is required (Fedora: dnf install rpm-build)"; exit 1; }

W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
P="$W/$PAYLOAD_NAME"; mkdir -p "$P"

if [ "${1:-}" = "--from-deb" ]; then
  DEB=$(realpath "$2")
  dpkg-deb -x "$DEB" "$P"
  echo "payload from $DEB"
  echo "$DEB" | sed 's#.*/##' > "$P/PAYLOAD-SOURCE.txt"
elif [ "${1:-}" = "--payload" ]; then
  SRC=$(realpath "$2")
  (cd "$SRC" && tar -cf - usr etc) | tar -C "$P" -xf -
  echo "payload from $SRC"
else
  ENGINE=$(realpath "${1:?usage: build-rpm.sh <sing-box binary> | --from-deb <released .deb>}")
  APP=target/release/marzvpn; HELPER=target/release/marzvpn-helper
  [ -x "$APP" ] && [ -x "$HELPER" ] || { echo "build release binaries first"; exit 1; }
  if strings "$APP" | grep -q 'MARZ_API_URL'; then echo "REFUSED: $APP is a lab build"; exit 1; fi
  install -Dm755 "$APP" "$P/usr/bin/marzvpn"
  install -Dm755 "$HELPER" "$P/usr/bin/marzvpn-helper"
  install -Dm755 "$ENGINE" "$P/usr/lib/marzvpn/sing-box"
  install -Dm644 packaging/linux/marzvpn-helper.service "$P/usr/lib/systemd/system/marzvpn-helper.service"
  install -Dm644 packaging/linux/marzvpn.desktop "$P/usr/share/applications/marzvpn.desktop"
  install -Dm644 packaging/linux/marzvpn-resume.desktop "$P/etc/xdg/autostart/marzvpn-resume.desktop"
  install -Dm644 RECOVERY-LINUX.txt "$P/usr/share/doc/marzvpn/RECOVERY.txt"
  install -Dm644 THIRD-PARTY-NOTICES.txt "$P/usr/share/doc/marzvpn/THIRD-PARTY-NOTICES.txt"
  for n in 16 22 24 32 48 64 128 256 512; do install -Dm644 "app/src-tauri/icons/${n}x${n}.png" "$P/usr/share/icons/hicolor/${n}x${n}/apps/marzvpn.png"; done
  install -Dm644 app/ui/logo.svg "$P/usr/share/icons/hicolor/scalable/apps/marzvpn.svg"
  install -Dm644 packaging/linux/com.marzvpn.helper.policy "$P/usr/share/polkit-1/actions/com.marzvpn.helper.policy"
  install -Dm644 LICENSE "$P/usr/share/doc/marzvpn/copyright"
  install -Dm644 NOTICE.md "$P/usr/share/doc/marzvpn/NOTICE.md"
fi

# The helper's real file is /usr/bin/marzvpn-helper: the SELinux module labels that path marzvpn_helper_exec_t,
# the entry point of the helper's own domain (selinux/marzvpn.fc). The app and the polkit action keep using the
# /usr/lib path, so it is a symlink to the one real binary. The unit file itself is unchanged.
if [ -f "$P/usr/lib/marzvpn/marzvpn-helper" ] && [ ! -L "$P/usr/lib/marzvpn/marzvpn-helper" ]; then
  install -Dm755 "$P/usr/lib/marzvpn/marzvpn-helper" "$P/usr/bin/marzvpn-helper"
  rm -f "$P/usr/lib/marzvpn/marzvpn-helper"
  ln -s ../../bin/marzvpn-helper "$P/usr/lib/marzvpn/marzvpn-helper"
fi

# The RPM must describe itself, not the build machine.
# The staging directory may live on a filesystem without Unix modes (exFAT/NTFS): set them explicitly, or
# every icon and policy file would be installed world-writable.
chmod 755 "$P"
find "$P" -type d -exec chmod 755 {} +
find "$P" -type f -exec chmod 644 {} +
chmod 755 "$P/usr/bin/marzvpn" "$P/usr/bin/marzvpn-helper" "$P/usr/lib/marzvpn/sing-box"
mkdir -p "$TOP"/{BUILD,BUILDROOT,RPMS,SOURCES,SPECS,SRPMS} dist
tar -C "$W" -czf "$TOP/SOURCES/${PAYLOAD_NAME}-linux-x86_64.tar.gz" "$PAYLOAD_NAME"
cp packaging/linux/marzvpn.spec "$TOP/SPECS/"
# The helper's SELinux module is package metadata, not payload: it comes from the packaging directory
# in every mode, so the policy and the unit that sets NoNewPrivileges can never drift apart.
cp packaging/linux/selinux/marzvpn.te packaging/linux/selinux/marzvpn.fc "$TOP/SOURCES/"
# The RPM narrows the helper's capabilities with its own drop-in; the DEB's unit stays byte-identical.
cp packaging/linux/rpm/10-rpm-capabilities.conf "$TOP/SOURCES/"
# The engine's resolvectl calls go to systemd-resolved over D-Bus through the RPM's own small program, and the
# tunnel interface gets its own firewalld zone: both RPM only, built and installed by the spec.
cp packaging/linux/rpm/20-rpm-resolved.conf packaging/linux/rpm/marzvpn-resolvectl.c packaging/linux/rpm/marzvpn-firewalld-zone.xml packaging/linux/rpm/marzvpn-modules-load.conf "$TOP/SOURCES/"
# The spec's defaults mirror VERSION; override them here so the two numbers can never disagree.
sed -i "s/^%global marzver .*/%global marzver $VERSION/; s/^%global marzrel .*/%global marzrel $RELEASE/" "$TOP/SPECS/marzvpn.spec"
# The full rpmbuild output, compiler included: nothing of it is cut off.
rpmbuild -bb --define "_topdir $TOP" --define "dist %{nil}" --define "_buildhost marzvpn.com" "$TOP/SPECS/marzvpn.spec"
RPM=$(ls "$TOP/RPMS/x86_64/marzvpn-${VERSION}-${RELEASE}.x86_64.rpm")
cp "$RPM" dist/
echo "built dist/$(basename "$RPM")"
sha256sum "dist/$(basename "$RPM")"
