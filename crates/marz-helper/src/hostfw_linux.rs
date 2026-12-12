//! The computer's own firewall (ufw or firewalld) and the tunnel.
//!
//! With the TUN stack "mixed" the engine hands TCP to the kernel: every connection of every program arrives as a
//! NEW connection on the tunnel interface, from the tunnel's peer address to its local one (172.19.0.2 ->
//! 172.19.0.1, fdfe:dcba:9876::2 -> ::1), to a port the engine picks at random. A firewall that refuses incoming
//! connections refuses these too, and the VPN shows "connected" with no web. A drop in any base chain is final,
//! so an accept in a table of ours cannot help: the permission has to be inside that firewall.
//!
//! While the VPN is on, exactly that flow is allowed, and nothing else:
//! - ufw: one rule per family at the top of ufw's own user chain, through the same iptables ufw uses, bound to
//!   the tunnel interface and both exact addresses, TCP only, tagged with [`TAG`]. Runtime only: ufw's files are
//!   never written, so a reboot, a crash or `ufw reload` cannot leave anything behind in them.
//! - firewalld: one runtime rich rule per family in the zone that handles the tunnel interface, both exact
//!   addresses, TCP only. Never --permanent, never a zone change, an interface binding, a target or a reload.
//! A firewall reload drops runtime rules; the watchdog puts ours back. Ours are removed on OFF, on service stop,
//! by `--recover` and when the helper starts, and only ours: they are found by their exact text.
use marz_engine::TUN_NAME;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const TAG: &str = "marzvpn-tunnel";
pub const PEER4: &str = "172.19.0.2";
pub const LOCAL4: &str = "172.19.0.1";
pub const PEER6: &str = "fdfe:dcba:9876::2";
pub const LOCAL6: &str = "fdfe:dcba:9876::1";

const IPTABLES: [&str; 2] = ["/usr/sbin/iptables", "/sbin/iptables"];
const IP6TABLES: [&str; 2] = ["/usr/sbin/ip6tables", "/sbin/ip6tables"];
const FIREWALL_CMD: [&str; 2] = ["/usr/bin/firewall-cmd", "/bin/firewall-cmd"];
const FIREWALLD: [&str; 3] = ["/usr/sbin/firewalld", "/usr/bin/firewalld", "/sbin/firewalld"];
const NFT: [&str; 3] = ["/usr/sbin/nft", "/sbin/nft", "/usr/bin/nft"];
const UFW_CHAIN4: &str = "ufw-user-input";
const UFW_CHAIN6: &str = "ufw6-user-input";
const CMD_TIMEOUT: Duration = Duration::from_secs(15);
/// The zone that handles the tunnel can be changed by a person during a session: looked at again this often.
const ZONE_RECHECK: Duration = Duration::from_secs(30);

fn first(paths: &[&'static str]) -> Option<&'static str> {
    paths.iter().copied().find(|p| std::path::Path::new(p).exists())
}

/// Absolute path, fixed arguments, no shell, bounded in time. (exit code, stdout); None if it could not run.
/// Output is read while the program runs, so a long listing cannot fill the pipe and stall it. A failure's first
/// words of stderr go to the log: that is the diagnosis a user or support needs.
fn run(path: &str, args: &[&str]) -> Option<(i32, String)> {
    use std::io::Read;
    let mut child = Command::new(path)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env("LC_ALL", "C")
        .spawn()
        .ok()?;
    let mut so = child.stdout.take()?;
    let mut se = child.stderr.take()?;
    let t_out = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = (&mut so).take(4 << 20).read_to_string(&mut out);
        out
    });
    let t_err = std::thread::spawn(move || {
        let mut err = String::new();
        let _ = (&mut se).take(64 << 10).read_to_string(&mut err);
        err
    });
    let deadline = Instant::now() + CMD_TIMEOUT;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.code().unwrap_or(-1)),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    let code = code?;
    if code != 0 && !err.trim().is_empty() && !QUIET_FAIL.with(|q| q.get()) {
        LAST_ERR.with(|e| *e.borrow_mut() = err.trim().chars().take(200).collect());
    }
    Some((code, out))
}

thread_local! {
    /// The last failing command's stderr, for the next log line that reports a failure.
    static LAST_ERR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// Checks that are expected to fail (is our rule there?) do not overwrite it.
    static QUIET_FAIL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn last_err() -> String {
    LAST_ERR.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

fn probing<T>(f: impl FnOnce() -> T) -> T {
    QUIET_FAIL.with(|q| q.set(true));
    let r = f();
    QUIET_FAIL.with(|q| q.set(false));
    r
}

fn ok(path: &str, args: &[&str]) -> bool {
    matches!(run(path, args), Some((0, _)))
}

/// One line for the system journal (the unit sends the helper's stderr there). Never panics: a log that cannot be
/// written must not take the VPN down with it.
pub fn log(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "marzvpn-helper: host firewall: {text}");
}

// ---- ufw ------------------------------------------------------------------------------------------

struct Ufw {
    bin: &'static str,
    chain: &'static str,
    peer: &'static str,
    local: &'static str,
    family: &'static str,
}

const UFW: [&str; 2] = ["/usr/sbin/ufw", "/sbin/ufw"];
const UFW_CONF: &str = "/etc/ufw/ufw.conf";

/// ufw is installed and switched on (its own setting, read from its file): only then is iptables ever run. A
/// computer without ufw never sees an iptables call from MARZ VPN.
fn ufw_enabled() -> bool {
    first(&UFW).is_some() && std::fs::read_to_string(UFW_CONF).map(|t| conf_enabled(&t)).unwrap_or(false)
}

pub fn conf_enabled(text: &str) -> bool {
    text.lines().map(str::trim).any(|l| {
        let v = l.strip_prefix("ENABLED=").map(|v| v.trim().trim_matches('"').trim_matches('\'').to_ascii_lowercase());
        v.as_deref() == Some("yes")
    })
}

/// ufw is rebuilding its rules right now (ufw, ufw-init or an iptables-restore of theirs is running). Touching its
/// chains in that moment can make ufw's own restore fail and leave the computer's firewall half loaded: wait.
fn ufw_busy() -> bool {
    let Ok(dir) = std::fs::read_dir("/proc") else { return false };
    dir.flatten().any(|e| {
        let name = e.file_name();
        let Some(pid) = name.to_str().filter(|n| n.bytes().all(|b| b.is_ascii_digit())) else { return false };
        std::fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| is_firewall_tool(c.trim())).unwrap_or(false)
    })
}

pub fn is_firewall_tool(comm: &str) -> bool {
    matches!(comm, "ufw" | "ufw-init" | "iptables" | "ip6tables" | "iptables-restor" | "ip6tables-resto" | "iptables-nft-re" | "ip6tables-nft-r"
        | "iptables-legacy" | "ip6tables-legac" | "iptables-legacy-" | "ip6tables-legacy")
}

/// Waits until ufw has been quiet for a moment, at most `limit`. False: it stayed busy.
fn ufw_settled(limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        if !ufw_busy() {
            std::thread::sleep(Duration::from_millis(300));
            if !ufw_busy() {
                return true;
            }
        }
        if Instant::now() >= end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn ufw_families() -> Vec<Ufw> {
    let mut v = Vec::new();
    if let Some(bin) = first(&IPTABLES) {
        v.push(Ufw { bin, chain: UFW_CHAIN4, peer: PEER4, local: LOCAL4, family: "IPv4" });
    }
    if let Some(bin) = first(&IP6TABLES) {
        v.push(Ufw { bin, chain: UFW_CHAIN6, peer: PEER6, local: LOCAL6, family: "IPv6" });
    }
    v
}

impl Ufw {
    fn spec(&self) -> Vec<String> {
        let (p, l) = if self.family == "IPv4" { (format!("{}/32", self.peer), format!("{}/32", self.local)) } else { (format!("{}/128", self.peer), format!("{}/128", self.local)) };
        ["-i", TUN_NAME, "-s", &p, "-d", &l, "-p", "tcp", "-m", "comment", "--comment", TAG, "-j", "ACCEPT"].iter().map(|s| s.to_string()).collect()
    }
    fn args<'a>(&self, op: &'a str, extra: &'a [String]) -> Vec<String> {
        let mut a = vec!["-w".to_string(), "5".to_string(), op.to_string(), self.chain.to_string()];
        a.extend(extra.iter().cloned());
        a
    }
    fn call(&self, op: &str, extra: &[String]) -> bool {
        let a = self.args(op, extra);
        ok(self.bin, &a.iter().map(String::as_str).collect::<Vec<_>>())
    }
    /// ufw is loaded: its user chain exists (it is removed when ufw is disabled).
    fn active(&self) -> bool {
        probing(|| self.call("-S", &[]))
    }
    fn present(&self) -> bool {
        probing(|| self.call("-C", &self.spec()))
    }
    fn add(&self) -> bool {
        let mut spec = vec!["1".to_string()];
        spec.extend(self.spec());
        self.call("-I", &spec) && self.present()
    }
    /// Every copy of exactly our rule, nothing else.
    fn remove(&self) -> u32 {
        let mut n = 0;
        while n < 50 && probing(|| self.call("-D", &self.spec())) {
            n += 1;
        }
        n
    }
}

// ---- firewalld ------------------------------------------------------------------------------------

fn rich(family: &str, peer: &str, local: &str) -> String {
    let (fam, bits) = if family == "ipv4" { ("ipv4", 32) } else { ("ipv6", 128) };
    format!("rule family=\"{fam}\" source address=\"{peer}/{bits}\" destination address=\"{local}/{bits}\" protocol value=\"tcp\" accept")
}

pub fn rich_rules() -> [String; 2] {
    [rich("ipv4", PEER4, LOCAL4), rich("ipv6", PEER6, LOCAL6)]
}

fn fwcmd(args: &[&str]) -> Option<(i32, String)> {
    run(first(&FIREWALL_CMD)?, args)
}

/// Installed by packages that ship their own firewalld zone for the tunnel (the RPM: /usr/lib/firewalld/zones/
/// marzvpn.xml binds marzvpn0 and allows the same flow, kept by firewalld itself across reloads). There the helper
/// leaves firewalld alone and never runs firewall-cmd, so its SELinux domain needs nothing more.
pub const ZONE_MARKER: &str = "/usr/lib/marzvpn/firewalld-zone-shipped";

fn firewalld_installed() -> bool {
    !std::path::Path::new(ZONE_MARKER).exists() && first(&FIREWALLD).is_some() && first(&FIREWALL_CMD).is_some()
}

fn firewalld_running() -> bool {
    firewalld_installed() && probing(|| matches!(fwcmd(&["--state"]), Some((0, _))))
}

/// The zone that decides about the tunnel's incoming traffic: its own binding if a person made one, else the
/// default zone. Read only.
fn firewalld_zone() -> Option<String> {
    let bound = format!("--get-zone-of-interface={TUN_NAME}");
    if let Some((0, out)) = fwcmd(&[&bound]) {
        let z = out.trim();
        if !z.is_empty() {
            return Some(z.to_string());
        }
    }
    match fwcmd(&["--get-default-zone"]) {
        Some((0, out)) if !out.trim().is_empty() => Some(out.trim().to_string()),
        _ => None,
    }
}

fn zone_arg(zone: &str) -> String {
    format!("--zone={zone}")
}

fn firewalld_has(zone: &str, rule: &str) -> bool {
    let r = format!("--query-rich-rule={rule}");
    probing(|| matches!(fwcmd(&[&zone_arg(zone), &r]), Some((0, _))))
}

fn firewalld_add(zone: &str, rule: &str) -> bool {
    let r = format!("--add-rich-rule={rule}");
    matches!(fwcmd(&[&zone_arg(zone), &r]), Some((0, _))) && firewalld_has(zone, rule)
}

fn firewalld_remove(zone: &str, rule: &str) -> bool {
    let r = format!("--remove-rich-rule={rule}");
    matches!(fwcmd(&[&zone_arg(zone), &r]), Some((0, _)))
}

/// Zones whose runtime configuration holds one of our rules: one listing, parsed. For the cleanup after a crash,
/// when the zone we used is no longer known.
fn firewalld_zones_with_ours() -> Vec<String> {
    let Some((0, out)) = fwcmd(&["--list-all-zones"]) else { return Vec::new() };
    zones_holding(&out, &rich_rules())
}

pub fn zones_holding(listing: &str, rules: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    let mut zone: Option<String> = None;
    for line in listing.lines() {
        if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            zone = line.split_whitespace().next().map(str::to_string);
            continue;
        }
        let t = line.trim();
        if let Some(z) = &zone {
            if rules.iter().any(|r| r == t) && !found.contains(z) {
                found.push(z.clone());
            }
        }
    }
    found
}

/// Cheap check for the watchdog, without starting firewall-cmd: with the nftables backend firewalld's table
/// exists while it runs, and our rules appear in it with both addresses. Some(true): firewalld runs and ours are
/// there. Some(false): it runs and ours are missing (a reload). None: cannot tell this way.
fn firewalld_nft_view() -> Option<(bool, bool)> {
    let nft = first(&NFT)?;
    match run(nft, &["list", "table", "inet", "firewalld"]) {
        Some((0, out)) => Some((true, nft_has_ours(&out))),
        Some(_) => Some((false, false)),
        None => None,
    }
}

/// firewalld's nftables rendering, whatever order it writes the two addresses in.
pub fn nft_has_ours(listing: &str) -> bool {
    let line_with = |a: &str, b: &str| listing.lines().any(|l| format!("{l} ").contains(&format!("{a} ")) && format!("{l} ").contains(&format!("{b} ")));
    line_with(&format!("saddr {PEER4}"), &format!("daddr {LOCAL4}")) && line_with(&format!("saddr {PEER6}"), &format!("daddr {LOCAL6}"))
}

// ---- the state the supervisor keeps ---------------------------------------------------------------

#[derive(Default)]
pub struct HostFw {
    /// The firewalld zone our rules are in, while they are.
    zone: Option<String>,
    zone_checked: Option<Instant>,
    ufw_on: Vec<&'static str>,
}

impl HostFw {
    /// Makes our permissions exist in every firewall that is on. Idempotent; called at Start and by the watchdog.
    /// Err: a firewall is on and our permission could not be put in place, so new connections would be refused.
    pub fn ensure(&mut self, quiet: bool) -> Result<(), &'static str> {
        let mut failed = false;
        let mut on = Vec::new();
        let families = if ufw_enabled() { ufw_families() } else { Vec::new() };
        let mut settled = false;
        for f in families {
            if f.present() {
                on.push(f.family);
                continue;
            }
            // Missing: after a reload, ufw may still be writing its chains. Wait for it rather than race it; a
            // watchdog tick gives up quietly and tries again in a second, a Start waits up to 10 s.
            if !settled {
                if !ufw_settled(if quiet { Duration::from_millis(500) } else { Duration::from_secs(10) }) {
                    if quiet {
                        on.extend(self.ufw_on.iter().copied().filter(|x| *x == f.family));
                        continue;
                    }
                    failed = true;
                    log("ufw stayed busy (reloading?) for 10 s: the tunnel's rule was not added");
                    continue;
                }
                settled = true;
            }
            if f.present() {
                on.push(f.family);
                continue;
            }
            if !f.active() {
                continue;
            }
            if f.add() {
                on.push(f.family);
                log(&format!("ufw {}: allowed TCP {} -> {} on {TUN_NAME}{}", f.family, f.peer, f.local, if self.ufw_on.contains(&f.family) { " again (ufw was reloaded)" } else { "" }));
            } else {
                failed = true;
                log(&format!("ufw {}: could not add the rule for the tunnel: {}", f.family, last_err()));
            }
        }
        self.ufw_on = on;
        if firewalld_installed() {
            failed |= self.ensure_firewalld(quiet).is_err();
        }
        if failed {
            Err("host_firewall_failed")
        } else {
            Ok(())
        }
    }

    fn ensure_firewalld(&mut self, quiet: bool) -> Result<(), ()> {
        let zone_due = self.zone_checked.map_or(true, |t| t.elapsed() >= ZONE_RECHECK);
        if quiet {
            // Every second: one nft listing, no firewall-cmd, unless something changed or the zone is due.
            match firewalld_nft_view() {
                Some((false, _)) => {
                    if self.zone.take().is_some() {
                        log("firewalld stopped: its runtime rules are gone with it");
                    }
                    return Ok(());
                }
                Some((true, true)) if self.zone.is_some() && !zone_due => return Ok(()),
                Some((true, _)) => {}
                // No nftables view (iptables backend): firewall-cmd, but only as often as the zone check.
                None if !zone_due => return Ok(()),
                None => {}
            }
        }
        self.zone_checked = Some(Instant::now());
        if !firewalld_running() {
            self.zone = None;
            return Ok(());
        }
        let Some(zone) = firewalld_zone() else {
            log("firewalld runs but the zone for the tunnel could not be read");
            return Err(());
        };
        if let Some(old) = self.zone.clone().filter(|z| *z != zone) {
            for r in rich_rules() {
                firewalld_remove(&old, &r);
            }
            log(&format!("firewalld: the tunnel is now handled by zone {zone} (was {old})"));
        }
        let mut added = false;
        for r in rich_rules() {
            if firewalld_has(&zone, &r) {
                continue;
            }
            if !firewalld_add(&zone, &r) {
                log(&format!("firewalld: could not add the runtime rule for the tunnel in zone {zone}: {}", last_err()));
                self.zone = None;
                return Err(());
            }
            added = true;
        }
        if added {
            log(&format!("firewalld zone {zone}: allowed TCP {PEER4} -> {LOCAL4} and {PEER6} -> {LOCAL6} (runtime){}", if self.zone.is_some() { " again (firewalld was reloaded)" } else { "" }));
        }
        self.zone = Some(zone);
        Ok(())
    }

    /// Removes ours, wherever they are, and nothing else.
    pub fn remove_all(&mut self) {
        remove_all();
        *self = HostFw::default();
    }
}

/// Also without a state: helper start after a crash, `--recover`, package removal.
pub fn remove_all() {
    let ufw_families = if first(&UFW).is_some() { ufw_families() } else { Vec::new() };
    if !ufw_families.is_empty() && !ufw_settled(Duration::from_secs(10)) {
        log("ufw stayed busy for 10 s; removing our rule anyway");
    }
    for f in ufw_families {
        let n = f.remove();
        if n > 0 {
            log(&format!("ufw {}: removed our rule ({n})", f.family));
        }
    }
    if firewalld_running() {
        for zone in firewalld_zones_with_ours() {
            for r in rich_rules() {
                if firewalld_remove(&zone, &r) {
                    log(&format!("firewalld zone {zone}: removed our runtime rule"));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_name_only_the_tunnel_flow() {
        let [r4, r6] = rich_rules();
        assert_eq!(r4, "rule family=\"ipv4\" source address=\"172.19.0.2/32\" destination address=\"172.19.0.1/32\" protocol value=\"tcp\" accept");
        assert_eq!(r6, "rule family=\"ipv6\" source address=\"fdfe:dcba:9876::2/128\" destination address=\"fdfe:dcba:9876::1/128\" protocol value=\"tcp\" accept");
        let u = Ufw { bin: "/x", chain: UFW_CHAIN4, peer: PEER4, local: LOCAL4, family: "IPv4" };
        assert_eq!(u.spec().join(" "), "-i marzvpn0 -s 172.19.0.2/32 -d 172.19.0.1/32 -p tcp -m comment --comment marzvpn-tunnel -j ACCEPT");
    }

    #[test]
    fn addresses_match_the_engine_config() {
        let route = marz_engine::Route {
            tag: "r1".into(), server: "203.0.113.5".into(), port: 443, uuid: "00000000-0000-4000-8000-000000000001".into(),
            flow: "xtls-rprx-vision".into(), server_name: "example.com".into(), fingerprint: "chrome".into(),
            public_key: "x".into(), short_id: String::new(),
        };
        let req = marz_engine::EngineRequest { routes: vec![route], selected: "r1".into() };
        let c = marz_engine::build_config(&req, &marz_engine::Controller { port: 1, secret: "s".into() });
        let addr = c["inbounds"][0]["address"].to_string();
        assert!(addr.contains(&format!("{LOCAL4}/30")) && addr.contains(&format!("{LOCAL6}/126")), "{addr}");
    }

    #[test]
    fn only_zones_holding_exactly_our_rule() {
        let [r4, r6] = rich_rules();
        let listing = format!(
            "block\n  target: %%REJECT%%\n  rich rules: \n\npublic (active)\n  target: default\n  interfaces: ens2\n  rich rules: \n\t{r4}\n\t{r6}\n\n\
             work\n  rich rules: \n\trule family=\"ipv4\" source address=\"172.19.0.2/32\" accept\n"
        );
        assert_eq!(zones_holding(&listing, &rich_rules()), vec!["public".to_string()]);
    }

    #[test]
    fn nft_view_needs_both_families_in_any_order() {
        assert!(nft_has_ours("ip saddr 172.19.0.2 ip daddr 172.19.0.1 meta l4proto tcp accept\nip6 saddr fdfe:dcba:9876::2 ip6 daddr fdfe:dcba:9876::1 meta l4proto tcp accept"));
        // firewalld 2.1 writes the destination first
        assert!(nft_has_ours("\t\tip daddr 172.19.0.1 ip saddr 172.19.0.2 meta l4proto tcp accept\n\t\tip6 daddr fdfe:dcba:9876::1 ip6 saddr fdfe:dcba:9876::2 meta l4proto tcp accept"));
        assert!(!nft_has_ours("ip saddr 172.19.0.2 ip daddr 172.19.0.1 meta l4proto tcp accept"));
        assert!(!nft_has_ours("ip saddr 172.19.0.2 ip daddr 172.19.0.10 accept\nip6 saddr fdfe:dcba:9876::2 ip6 daddr fdfe:dcba:9876::1 accept"));
    }

    #[test]
    fn ufw_setting_and_tools() {
        assert!(conf_enabled("# comment\nENABLED=yes\nLOGLEVEL=low\n"));
        assert!(conf_enabled("ENABLED=\"yes\""));
        assert!(!conf_enabled("ENABLED=no\n"));
        assert!(!conf_enabled("#ENABLED=yes\n"));
        assert!(is_firewall_tool("ufw") && is_firewall_tool("ip6tables-resto") && !is_firewall_tool("marzvpn-helper"));
    }
}
