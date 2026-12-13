# packaging/linux/VERSION is the single source; build-rpm.sh passes these two on the command line.
%global marzver 0.1.2
%global marzrel 12

Name:           marzvpn
Version:        %{marzver}
Release:        %{marzrel}
Summary:        MARZ VPN for Linux
License:        GPL-3.0-or-later
URL:            https://marzvpn.com
Source0:        %{name}-%{version}-%{release}-linux-x86_64.tar.gz
# The helper's own SELinux domain: compiled here from source, never generated from AVCs.
Source1:        marzvpn.te
Source2:        marzvpn.fc
# RPM only: the helper's capability set on Fedora, as a drop-in beside the DEB's unchanged unit.
Source3:        10-rpm-capabilities.conf
# RPM only: under SELinux the engine may not run /usr/bin/resolvectl; this drop-in puts marzvpn-resolvectl first
# on the helper's PATH, a program that makes the same D-Bus calls to systemd-resolved for marzvpn0 only.
Source4:        20-rpm-resolved.conf
Source5:        marzvpn-resolvectl.c
# RPM only: a firewalld zone for the tunnel interface, so a default zone such as Nobara's "public" does not
# reject the engine's own TCP hand-off inside the tunnel (see the file for exactly what it allows).
Source6:        marzvpn-firewalld-zone.xml
# RPM only: tun loaded at boot, because the helper's SELinux domain may not load it on demand (see the file).
Source7:        marzvpn-modules-load.conf
BuildArch:      x86_64
ExclusiveArch:  x86_64

# The payload is the released application, built from the same sources as the DEB: this package must not
# rebuild or post-process the binaries, or it would no longer be the same program.
%global debug_package %{nil}
%global __strip /bin/true
%global __brp_check_runpath %{nil}
%global _build_id_links none

# One package for Fedora, Nobara and openSUSE: each library is named as the distribution names it (Fedora first,
# openSUSE second). Rich dependencies are read by dnf and zypper alike; the libraries' sonames are required
# automatically as well, so either name brings the same files.
Requires:       (webkit2gtk4.1 or libwebkit2gtk-4_1-0)
Requires:       (gtk3 or libgtk-3-0)
Requires:       (libsoup3 or libsoup-3_0-0)
Requires:       (dbus-libs or libdbus-1-3)
Requires:       (iproute or iproute2)
Requires:       nftables
Requires:       xdg-utils
# The window aborts at startup when the tray library is absent: the app loads it with dlopen, so rpmbuild
# cannot see it and the dependency has to be stated here.
Requires:       libayatana-appindicator3.so.1()(64bit)
Requires:       systemd
# firewalld itself is not required (without it the zone is simply unused). Fedora's firewalld-filesystem does not
# exist on openSUSE, so the package owns the two directories of its zone file itself (see %files).
Recommends:     polkit
Recommends:     gnome-keyring

Requires(post):  systemd
Requires(preun): systemd
Requires(postun): systemd

BuildRequires:   checkpolicy
BuildRequires:   selinux-policy-devel
BuildRequires:   make
BuildRequires:   gcc
BuildRequires:   systemd-devel
Requires(post):   policycoreutils
Requires(postun): policycoreutils
Recommends:       selinux-policy-targeted

%description
MARZ VPN connects this computer to the MARZ VPN service with one button.
It uses your existing MARZ VPN account. The app manages a TUN device through a small system helper
that also runs the kill switch (nftables) and applies DNS settings. The app itself runs as an ordinary
user; the helper runs as a system service with only the capabilities a tunnel needs.

%prep
%setup -q -n %{name}-%{version}-%{release}
mkdir -p selinux
cp %{SOURCE1} %{SOURCE2} selinux/
cp %{SOURCE5} .

%build
# The binaries are the released MARZ VPN Desktop build (see NOTICE.md): only the SELinux module and the RPM's
# own small marzvpn-resolvectl are built here.
gcc %{optflags} %{build_ldflags} -s -o marzvpn-resolvectl marzvpn-resolvectl.c -lsystemd
# The package installs on openSUSE Leap 16.1 too (glibc 2.40, symbol versions up to GLIBC_2.39), like the app and
# helper (GLIBC_2.39): refuse a program that would need a newer glibc than that.
top=$(objdump -T marzvpn-resolvectl | grep -oE 'GLIBC_2\.[0-9]+' | sort -t. -k2 -n -u | tail -1)
case "$top" in GLIBC_2.[0-9]|GLIBC_2.[12][0-9]|GLIBC_2.3[0-9]) ;; *) echo "marzvpn-resolvectl needs $top, newer than openSUSE Leap 16.1"; exit 1;; esac
cd selinux
make -f /usr/share/selinux/devel/Makefile marzvpn.pp
cd - >/dev/null

%install
rm -rf %{buildroot}
install -d %{buildroot}/usr %{buildroot}/etc
cp -a usr/. %{buildroot}/usr/
cp -a etc/. %{buildroot}/etc/
install -D -m0644 selinux/marzvpn.pp %{buildroot}/usr/share/selinux/packages/marzvpn.pp
install -D -m0644 %{SOURCE3} %{buildroot}%{_unitdir}/marzvpn-helper.service.d/10-rpm-capabilities.conf
install -D -m0644 %{SOURCE4} %{buildroot}%{_unitdir}/marzvpn-helper.service.d/20-rpm-resolved.conf
install -D -m0755 marzvpn-resolvectl %{buildroot}/usr/lib/marzvpn/resolved/resolvectl
install -D -m0644 %{SOURCE6} %{buildroot}/usr/lib/firewalld/zones/marzvpn.xml
install -D -m0644 %{SOURCE7} %{buildroot}/usr/lib/modules-load.d/marzvpn.conf
# Tells the helper that firewalld is covered by the zone above: it then never runs firewall-cmd (and its SELinux
# domain needs nothing for firewalld). See crates/marz-helper/src/hostfw_linux.rs.
install -d %{buildroot}/usr/lib/marzvpn
echo 'marzvpn0 is in the package zone /usr/lib/firewalld/zones/marzvpn.xml' > %{buildroot}/usr/lib/marzvpn/firewalld-zone-shipped

%post
# SELinux first, before the unit starts: the module names the helper's domain and the files it may touch.
# With SELinux switched off the package still installs and the helper still runs, unconfined.
if command -v selinuxenabled >/dev/null 2>&1 && selinuxenabled; then
  semodule -i /usr/share/selinux/packages/marzvpn.pp >/dev/null 2>&1 || :
  restorecon -R /usr/bin/marzvpn-helper /usr/lib/marzvpn >/dev/null 2>&1 || :
fi
# firewalld reads zone files only when it starts or reloads. Reload only when the running firewalld does not know
# the zone yet (first install, or an upgrade from a release without it): a reload also drops runtime-only rules,
# so it is never done when it would change nothing. Without firewalld, or with it stopped, nothing is done.
if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
  firewall-cmd --get-zones 2>/dev/null | tr ' ' '\n' | grep -qx marzvpn || firewall-cmd --reload >/dev/null 2>&1 || :
fi
# The TUN driver now, as systemd-modules-load does at every boot from /usr/lib/modules-load.d/marzvpn.conf.
for m in tun nf_tables nft_ct nft_reject_inet; do modprobe $m >/dev/null 2>&1 || :; done
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload >/dev/null 2>&1 || :
  # Move an older unit's enablement from multi-user.target to sysinit.target, then enable and (re)start.
  systemctl disable marzvpn-helper.service >/dev/null 2>&1 || :
  systemctl enable marzvpn-helper.service >/dev/null 2>&1 || :
  # The helper restores the saved switch state, so a switch left ON stays ON across an upgrade.
  systemctl restart marzvpn-helper.service >/dev/null 2>&1 || :
fi

%preun
# Removing the app must give the internet back: no app would be left to turn the protection off.
# An upgrade keeps the helper running; this runs only on the final erase.
if [ $1 -eq 0 ]; then
  if [ -d /run/systemd/system ]; then
    systemctl disable --now marzvpn-helper.service >/dev/null 2>&1 || :
  fi
  /usr/bin/marzvpn-helper --recover >/dev/null 2>&1 || :
fi

%postun
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload >/dev/null 2>&1 || :
fi
# The helper's private state directory is not owned by this package; drop it on the final erase.
# User settings in ~/.local/share/marzvpn and the keyring entry are left alone, like the DEB's purge-free remove.
if [ $1 -eq 0 ]; then
  rm -rf /var/lib/marzvpn
  # The zone file is gone with the package: a running firewalld forgets the zone and its rules on reload.
  if command -v firewall-cmd >/dev/null 2>&1 && firewall-cmd --state >/dev/null 2>&1; then
    firewall-cmd --get-zones 2>/dev/null | tr ' ' '\n' | grep -qx marzvpn && firewall-cmd --reload >/dev/null 2>&1 || :
  fi
  # The module goes last: while it is loaded its file contexts still describe this package.
  if command -v semodule >/dev/null 2>&1; then
    semodule -r marzvpn >/dev/null 2>&1 || :
  fi
  if command -v restorecon >/dev/null 2>&1; then
    restorecon -R /usr/bin/marzvpn-helper /usr/lib/marzvpn >/dev/null 2>&1 || :
  fi
fi

%files
# Explicit modes: the payload is staged on a filesystem that may not carry Unix permissions.
%defattr(0644,root,root,0755)
%attr(0755,root,root) %{_bindir}/marzvpn
# /usr/bin/marzvpn-helper is labelled marzvpn_helper_exec_t by the module (marzvpn.fc): the entry point of the
# helper's domain. The app and the polkit action use the path under /usr/lib, a symlink to this binary.
%attr(0755,root,root) %{_bindir}/marzvpn-helper
%dir /usr/lib/marzvpn
/usr/lib/marzvpn/marzvpn-helper
%attr(0755,root,root) /usr/lib/marzvpn/sing-box
# Labelled marzvpn_resolved_exec_t by the module: the only "resolvectl" the engine can run (20-rpm-resolved.conf).
%dir /usr/lib/marzvpn/resolved
%attr(0755,root,root) /usr/lib/marzvpn/resolved/resolvectl
%dir /usr/lib/firewalld
%dir /usr/lib/firewalld/zones
/usr/lib/firewalld/zones/marzvpn.xml
/usr/lib/marzvpn/firewalld-zone-shipped
/usr/lib/modules-load.d/marzvpn.conf
%{_unitdir}/marzvpn-helper.service
# Owned by the package, so an erase removes it and an upgrade from a release without it adds it.
%dir %{_unitdir}/marzvpn-helper.service.d
%{_unitdir}/marzvpn-helper.service.d/10-rpm-capabilities.conf
%{_unitdir}/marzvpn-helper.service.d/20-rpm-resolved.conf
%config(noreplace) %{_sysconfdir}/xdg/autostart/marzvpn-resume.desktop
%{_datadir}/applications/marzvpn.desktop
%{_datadir}/icons/hicolor/16x16/apps/marzvpn.png
%{_datadir}/icons/hicolor/22x22/apps/marzvpn.png
%{_datadir}/icons/hicolor/24x24/apps/marzvpn.png
%{_datadir}/icons/hicolor/32x32/apps/marzvpn.png
%{_datadir}/icons/hicolor/48x48/apps/marzvpn.png
%{_datadir}/icons/hicolor/64x64/apps/marzvpn.png
%{_datadir}/icons/hicolor/128x128/apps/marzvpn.png
%{_datadir}/icons/hicolor/256x256/apps/marzvpn.png
%{_datadir}/icons/hicolor/512x512/apps/marzvpn.png
%{_datadir}/icons/hicolor/scalable/apps/marzvpn.svg
%{_datadir}/polkit-1/actions/com.marzvpn.helper.policy
/usr/share/selinux/packages/marzvpn.pp
%license %{_docdir}/marzvpn/copyright
%doc %{_docdir}/marzvpn/NOTICE.md
%doc %{_docdir}/marzvpn/RECOVERY.txt
%doc %{_docdir}/marzvpn/THIRD-PARTY-NOTICES.txt

%changelog
* Sat Dec 12 2026 MARZ VPN <support@marzvpn.com> - 0.1.2-12.1
- One package for Fedora, Nobara and openSUSE: library dependencies name both distributions' packages
  (rich dependencies), and the package owns its firewalld zone directory instead of requiring Fedora's
  firewalld-filesystem. marzvpn-resolvectl no longer needs glibc 2.42 (inet_pton without the fortify
  wrapper), so the package installs on openSUSE Leap 16.1. The app, helper and engine are the 0.1.2-12
  binaries, unchanged.
- The TUN driver is loaded at boot (/usr/lib/modules-load.d/marzvpn.conf) and on install: the helper's SELinux
  domain may not load kernel modules, and on openSUSE nothing else loads tun, so the engine could not start.
- The Kill Switch's nftables modules (nf_tables, nft_ct, nft_reject_inet) are loaded the same way: restoring the
  block after a reboot with the Kill Switch on failed where firewalld had not loaded them yet (openSUSE
  Tumbleweed) or where no firewalld runs, and the computer came up without the block.
- SELinux module 0.1.2: the kernel's request for a "netdev-marzvpn0" module, made when ip looks for the tunnel
  before it exists, stays denied but is no longer logged as an AVC.
* Fri Dec 11 2026 MARZ VPN <support@marzvpn.com> - 0.1.2-12
- ufw: while the VPN is on, the helper allows only the engine's TCP hand-off inside the tunnel (marzvpn0,
  172.19.0.2 -> 172.19.0.1 and fdfe:dcba:9876::2 -> ::1) as a runtime rule, restores it after ufw reload
  without racing ufw, and removes it on disconnect, service stop, removal and after a crash. ufw files are
  never written. firewalld stays covered by the package zone (the helper does not run firewall-cmd here).
- If the computer's firewall cannot be opened for the tunnel, the app says so instead of showing Connected.
- The helper's own messages go to the journal (journalctl -u marzvpn-helper).
* Fri Dec 11 2026 MARZ VPN <support@marzvpn.com> - 0.1.2-11
- systemd-resolved is pointed at the tunnel under SELinux: marzvpn-resolvectl makes the engine's four
  resolvectl calls over D-Bus for marzvpn0 only; the policy allows that one file, not /usr/bin.
- A firewalld zone for marzvpn0 accepts only the engine's TCP hand-off inside the tunnel, so a default
  zone such as Nobara's "public" no longer rejects all TCP through the VPN.
- The policy grants the helper only net_admin, the capability the unit leaves it.
* Fri Dec 11 2026 MARZ VPN <support@marzvpn.com> - 0.1.2-11
- The helper keeps only CAP_NET_ADMIN on Fedora (RPM drop-in; the unit itself is unchanged).
* Thu Dec 10 2026 MARZ VPN <support@marzvpn.com> - 0.1.2-11
- First RPM package: the published Linux 0.1.2-11 application, helper and sing-box engine,
  with the systemd helper unit, polkit recovery action, desktop entry and hicolor icons.
