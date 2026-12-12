#!/bin/bash
# Linux 0.1.2-12 from the published 0.1.2-11 package: app and helper rebuilt from this tree (host firewall
# integration), the helper unit changed (journal, xtables lock). Engine, maintainer scripts, notices, icons and the
# rest stay byte-identical, and the script refuses otherwise.
# Usage: repack-deb-0.1.2-12.sh <published 0.1.2-11 deb> <app binary> <helper binary> <output dir>
set -eu
IN=$(realpath "$1"); APP=$(realpath "$2"); HELPER=$(realpath "$3"); OUTDIR=$(realpath "$4")
ROOT=$(cd "$(dirname "$0")/../.." && pwd); cd "$ROOT"
FROM=0.1.2-11; TO=$(tr -d '[:space:]' < packaging/linux/VERSION)
[ "$TO" = 0.1.2-12 ] || { echo "REFUSED: VERSION is $TO"; exit 1; }
dpkg-deb -f "$IN" Version | grep -qx "$FROM" || { echo "REFUSED: input is not $FROM"; exit 1; }
strings "$APP" | grep -q -- "$TO" || { echo "REFUSED: the app was not built for $TO"; exit 1; }
if strings "$APP" | grep -q 'MARZ_API_URL'; then echo "REFUSED: lab build"; exit 1; fi
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
dpkg-deb -R "$IN" "$W/n"; dpkg-deb -R "$IN" "$W/o"
install -m755 "$APP" "$W/n/usr/bin/marzvpn"
install -m755 "$HELPER" "$W/n/usr/lib/marzvpn/marzvpn-helper"
install -m644 packaging/linux/marzvpn-helper.service "$W/n/usr/lib/systemd/system/marzvpn-helper.service"
sed -i "s/^Version: ${FROM}\$/Version: ${TO}/" "$W/n/DEBIAN/control"
SIZE=$(du -sk "$W/n/usr" | cut -f1); sed -i "s/^Installed-Size: .*/Installed-Size: $SIZE/" "$W/n/DEBIAN/control"
chmod 755 "$W/n"
OUT="$OUTDIR/marzvpn_${TO}_amd64.deb"
dpkg-deb --root-owner-group --build -Zxz "$W/n" "$OUT" | tail -1
dpkg-deb -R "$OUT" "$W/c"
diff -r --exclude=DEBIAN --exclude=marzvpn --exclude=marzvpn-helper --exclude=marzvpn-helper.service "$W/o" "$W/c" && echo "everything but app, helper and unit is byte-identical"
diff <(cd "$W/o/DEBIAN"; cat prerm postinst postrm) <(cd "$W/c/DEBIAN"; cat prerm postinst postrm) && echo "same maintainer scripts"
diff "$W/o/DEBIAN/control" "$W/c/DEBIAN/control" || true
diff "$W/o/usr/lib/systemd/system/marzvpn-helper.service" "$W/c/usr/lib/systemd/system/marzvpn-helper.service" || true
[ "$(dpkg-deb -c "$OUT" | awk '$NF=="./"{print $1; exit}')" = drwxr-xr-x ] || { echo "bad root mode"; rm -f "$OUT"; exit 1; }
(cd "$W/c/usr"; sha256sum bin/marzvpn lib/marzvpn/marzvpn-helper lib/marzvpn/sing-box)
sha256sum "$OUT"; stat -c '%s bytes' "$OUT"
