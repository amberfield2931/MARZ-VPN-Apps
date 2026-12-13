# MARZ VPN apps

Official client apps of [MARZ VPN](https://marzvpn.com) for Android, Windows and Linux.
Downloads are in [Releases](../../releases).

## Current versions

| Platform | Version | Channel | Release | File | SHA-256 |
|---|---|---|---|---|---|
| Android 7.0+ (arm64-v8a) | 1.0.5 (versionCode 1000500) | **Stable** | [stable-2026-12-13](../../releases/tag/stable-2026-12-13) | `MARZ-VPN-Android-1.0.5.apk` | `e463fb85a14ccca3f32e8106a140758622dad1498ceceac1237a1145bfe29eac` |
| Linux amd64 (.deb: Debian, Ubuntu, Linux Mint) | 0.1.2-12 | **Stable** | [stable-2026-12-13](../../releases/tag/stable-2026-12-13) | `MARZ-VPN-0.1.2-12-amd64.deb` | `70de729901ba9dc0269a0e42add23707bae2431d04cf3f6bbac3d95367b04b6e` |
| Linux x86_64 (.rpm: Fedora, Nobara, openSUSE Leap 16.1, openSUSE Tumbleweed) | 0.1.2-12.1 (app 0.1.2-12) | **Stable** | [stable-2026-12-13](../../releases/tag/stable-2026-12-13) | `MARZ-VPN-0.1.2-12.1-x86_64.rpm` | `e811e7aeb8ba588a9eaa21bbd5ab9e7cb884650517551e86a8a0e270bdf18dd9` |
| Windows 11 x64 | 0.1.11 | **Beta** | [stable-2026-12-13](../../releases/tag/stable-2026-12-13) | `MARZ-VPN-Setup-0.1.11.exe` | `3688535c235ebf35f790cef67835abe3c38a042703004a757c6aa8d06102fa35` |

New in Linux .rpm 0.1.2-12.1: the same app as 0.1.2-12 in one .rpm for Fedora, Nobara, openSUSE Leap 16.1 and openSUSE Tumbleweed. Only the packaging changed: dependencies named for Fedora and openSUSE, the TUN driver and the nftables modules of the Kill Switch loaded at install and at boot (so the block is restored after a restart even before firewalld loads them), and a quieter SELinux policy. openSUSE: `sudo zypper install --allow-unsigned-rpm ./MARZ-VPN-0.1.2-12.1-x86_64.rpm` (that option applies to this one file; repository signature checks stay on). Tested in virtual machines with SELinux enforcing and firewalld (Fedora 45, openSUSE Leap 16.1, openSUSE Tumbleweed) and on Nobara 44 against the real servers; not yet on a physical computer. Known limit on all Linux builds: with the Kill Switch turned off, NetworkManager's own connectivity check goes directly, not through the VPN. The .rpm 0.1.2-12 stays in [stable-2026-12-12](../../releases/tag/stable-2026-12-12).

New in Linux 0.1.2-12: the VPN works on computers whose own firewall blocks incoming connections (ufw "deny incoming" on Ubuntu, Linux Mint and Debian; firewalld on Fedora and Nobara). While the VPN is on, the app allows only its own connection inside the VPN interface `marzvpn0`; nothing else is opened and your firewall rules and files are not changed. If the firewall cannot be opened, the app says so instead of showing "Connected". "Connected" now appears only once traffic really goes through the VPN, and internal VPN packets no longer leave through the network card when the VPN stops. New `.rpm` package for Fedora and Nobara (same app, own SELinux policy and a firewalld zone for `marzvpn0` only). Installs over 0.1.2-11 and keeps sign-in, plan and settings. Tested in virtual machines (Ubuntu 24.04 with ufw and firewalld, Fedora 45 with SELinux enforcing, Nobara 44, no firewall), not yet on a physical computer. The Linux packages have no digital signature; check the SHA-256.

New in Windows 0.1.11: the same four-tier encrypted DNS as Linux 0.1.2-11 and Android, and the main screen says "DNS is unavailable" when no DNS tier answers while the VPN stays on. It installs over 0.1.10 and keeps sign-in, plan, route and settings.

New in Linux 0.1.2-11 and Android 1.0.5: encrypted DNS has four tiers through the VPN (DoH 1.1.1.1, 1.0.0.1, 8.8.8.8, 9.9.9.10, each with certificate checks); if all fail, the lookup ends with an error instead of hanging; no unencrypted fallback, Kill Switch unchanged. Android 1.0.5 also says on the main screen when DNS through the VPN is not working. 

New in Linux 0.1.2-10: if the encrypted DNS server (DoH 1.1.1.1) fails, DNS switches to a second encrypted server (DoH 1.0.0.1) through the same VPN.

New in Android 1.0.4, Linux 0.1.2-9 and Windows 0.1.10: sign in with a 6-digit code that @MarzReality_bot sends in Telegram.
On a computer the app opens a page on marzvpn.com with a QR code; the code can be typed there or in the app.

Windows 0.1.11 is a **Beta**: it was tested on Windows 11 in a virtual machine (update, routes, Kill Switch,
DNS/IPv4/IPv6 leaks, DNS failover and recovery, network outage), but not yet on a physical Windows computer.
Windows 0.1.10 (Beta) stays available in [stable-2026-12-06](../../releases/tag/stable-2026-12-06). The Windows installer
has no digital signature yet, so SmartScreen may warn you. The Android app has no Kill Switch of its own.
There is no MARZ VPN app for iPhone or macOS; the subscription works there in compatible third-party clients.

The same files are on [marzvpn.com](https://marzvpn.com) and on the official SourceForge mirror,
https://sourceforge.net/projects/marz-vpn/. Each release lists its SHA-256 sums in `SHA256SUMS.txt`.

## Installing and updating

Instructions: [Android](https://marzvpn.com/android), [Windows](https://marzvpn.com/windows),
[Linux](https://marzvpn.com/linux).

- **Android:** install the APK. A new version installs over the old one and keeps your sign-in and
  settings (all releases are signed with the same certificate,
  SHA-256 `341f9b40054fafe26ce3afd2cd633f727d0aef1045d641b96c4c59990a10ff6a`).
- **Linux:** `sudo apt install ./MARZ-VPN-0.1.2-12-amd64.deb` (Debian, Ubuntu, Linux Mint) or
  `sudo dnf install ./MARZ-VPN-0.1.2-12.1-x86_64.rpm` (Fedora, Nobara) or
  `sudo zypper install --allow-unsigned-rpm ./MARZ-VPN-0.1.2-12.1-x86_64.rpm` (openSUSE Leap 16.1, Tumbleweed) installs or updates. If you ever lose the
  internet after a crash: `sudo /usr/lib/marzvpn/marzvpn-helper --recover` (`RECOVERY-LINUX.txt`).
- **Windows:** run the installer; it updates an existing install. Recovery: `RECOVERY-WINDOWS.txt`.

The apps look for new versions only at `https://marzvpn.com/updates/manifest.json` (at most once a day,
or from the button in Settings). They show a notice and never download or install anything by themselves.

## Source code

All apps are free software under **GPL-3.0-or-later** and come with ABSOLUTELY NO WARRANTY.

| What | Where |
|---|---|
| **Complete corresponding source** of every published build | the `*-corresponding-source.tar` files in each release (also on marzvpn.com and SourceForge). They hold the app source, the sing-box engine and every Go module it links, the Rust crates, the LGPL sources (WinDivert), license texts and build instructions |
| MARZ VPN Desktop (Windows and Linux): app, helper, engine overlay, packaging | this repository. `main` and tag [`desktop-0.1.10-linux-0.1.2-12.1`](../../tree/desktop-0.1.10-linux-0.1.2-12.1) are the source of the Linux 0.1.2-12 app and helper, of the DEB 0.1.2-12 and of the RPM 0.1.2-12.1 packaging; tag [`desktop-0.1.10-linux-0.1.2-12`](../../tree/desktop-0.1.10-linux-0.1.2-12) — RPM 0.1.2-12 packaging; tag [`desktop-0.1.11-linux-0.1.2-11`](../../tree/desktop-0.1.11-linux-0.1.2-11) is the source of Windows 0.1.11; tag [`desktop-0.1.10-linux-0.1.2-11`](../../tree/desktop-0.1.10-linux-0.1.2-11) — Linux 0.1.2-11; tag [`desktop-0.1.10-linux-0.1.2-10`](../../tree/desktop-0.1.10-linux-0.1.2-10) — Linux 0.1.2-10; tag [`desktop-0.1.10-linux-0.1.2-9`](../../tree/desktop-0.1.10-linux-0.1.2-9) — Linux 0.1.2-9; tag [`desktop-0.1.9-linux-0.1.2-8`](../../tree/desktop-0.1.9-linux-0.1.2-8) is Windows 0.1.9 / Linux 0.1.2-8 |
| MARZ VPN for Android | [MARZ-VPN-Android](https://github.com/amberfield2931/MARZ-VPN-Android) (`main` = 1.0.5, one tag per version) |

Notes on the desktop source:
- The `main` tree is the Linux part of `MARZ-VPN-Desktop-0.1.2-12.1-0.1.11-corresponding-source.tar`, unchanged,
  plus this README and the Windows build files and notes kept from Windows 0.1.11 (`packaging/windows`, `BUILD-INSTRUCTIONS.md`, `RECOVERY-WINDOWS.txt`).
  The Linux 0.1.2-12 app is built with `cargo build --release -p marzvpn -p marz-helper` and the helper with `cargo build --release -p marz-helper` on its own; both reproduce the shipped binaries byte for byte.
- Since 0.1.2-10 the Linux helper `marzvpn-helper` is built from `main` together with the app. The Linux package 0.1.2-9 carried the helper built from the 0.1.2-2 helper tree. That
  helper has been byte-identical since 0.1.2-2. Its source is `marzvpn-desktop-0.1.2-2-linux-helper.tar.gz`
  inside the same tar; it is not the helper code on `main`.
- The git tag `stable-2026-11-16` points to an earlier documentation commit whose tree is still the
  0.1.8 / 0.1.2-7 source. The source of the stable-2026-11-16 builds is the tar in that release and the
  commit tagged `desktop-0.1.9-linux-0.1.2-8`. The tag `stable-2026-11-19` points to the
  `desktop-0.1.10-linux-0.1.2-9` commit; `stable-2026-12-05` points to `desktop-0.1.10-linux-0.1.2-10`, `stable-2026-12-06` to `desktop-0.1.10-linux-0.1.2-11`, `stable-2026-12-07` to `desktop-0.1.11-linux-0.1.2-11`, `stable-2026-12-12` to `desktop-0.1.10-linux-0.1.2-12`, `stable-2026-12-13` to `desktop-0.1.10-linux-0.1.2-12.1`.
- Build instructions: [`BUILD-INSTRUCTIONS.md`](BUILD-INSTRUCTIONS.md) and `README.txt` in the tar.

Third-party components and their licenses: [`NOTICE.md`](NOTICE.md),
[`THIRD-PARTY-NOTICES.txt`](THIRD-PARTY-NOTICES.txt). The Android app is a modified version of
sing-box-for-android by nekohasekai. The Windows app uses Wintun (prebuilt, signed DLL under its own
license) and the WinDivert driver (LGPL-3.0). MARZ VPN is not affiliated with or endorsed by SagerNet,
the sing-box project, WireGuard LLC or the Wintun project.

The server side of the service is not part of these apps.
