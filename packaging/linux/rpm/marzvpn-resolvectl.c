/*
 * marzvpn-resolvectl: the only "resolvectl" the MARZ VPN engine can run on an RPM system.
 *
 * Why it exists. After the engine (sing-box, through sing-tun) brings the tunnel up it looks up
 * "resolvectl" on PATH and runs it three times, then once more when the tunnel closes:
 *
 *     resolvectl domain marzvpn0 '~.'
 *     resolvectl default-route marzvpn0 true
 *     resolvectl dns marzvpn0 172.19.0.2 fdfe:dcba:9876::2
 *     resolvectl revert marzvpn0
 *
 * Under the helper's SELinux domain (marzvpn_helper_t) the engine may not execute /usr/bin/resolvectl
 * (bin_t), and allowing that would mean allowing every program in /usr/bin. Instead, the RPM's drop-in puts
 * this program's directory first on the helper's PATH, and the policy lets the domain execute this one file
 * (marzvpn_resolved_exec_t) and nothing else from /usr/bin.
 *
 * What it does: exactly those four calls, for the link marzvpn0 only, straight to systemd-resolved's
 * D-Bus API (org.freedesktop.resolve1.Manager: SetLinkDomains, SetLinkDefaultRoute, SetLinkDNS,
 * RevertLink), the same calls resolvectl itself makes. The DNS servers must be the engine's own addresses
 * inside the tunnel (crates/marz-engine/src/lib.rs: 172.19.0.1/30 and fdfe:dcba:9876::1/126, the engine
 * answers on the next address of each). Any other command, link or address is refused before the bus is
 * opened. It never changes another link and never points the tunnel's DNS anywhere else.
 */
#include <arpa/inet.h>
#include <net/if.h>
#include <stdio.h>
#include <string.h>
#include <systemd/sd-bus.h>

#define LINK "marzvpn0"
#define DEST "org.freedesktop.resolve1"
#define PATH "/org/freedesktop/resolve1"
#define IFACE "org.freedesktop.resolve1.Manager"

static int usage(void) {
	fprintf(stderr, "marzvpn-resolvectl: only 'domain " LINK " ~.', 'default-route " LINK " true|false', "
	                "'dns " LINK " <tunnel addresses>' and 'revert " LINK "' are supported\n");
	return 64;
}

/* The plain inet_pton@GLIBC_2.2.5, declared under its own name: with _FORTIFY_SOURCE, glibc 2.42 and later turn a
 * call to inet_pton into __inet_pton_chk@GLIBC_2.42, which openSUSE Leap 16.1 (and every older glibc) does not
 * have, and the package would not install there. The size check that wrapper adds gives nothing here: the
 * destination is always the 16-byte buffer below, enough for either family. */
extern int parse_address(int af, const char *src, void *dst) __asm__("inet_pton");

/* The engine's DNS address in the tunnel: 172.19.0.2 or fdfe:dcba:9876::2, nothing else. */
static int tunnel_dns(const char *s, int *family, unsigned char addr[16]) {
	static const unsigned char v4[4] = {172, 19, 0, 2};
	static const unsigned char v6[16] = {0xfd, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2};
	if (parse_address(AF_INET, s, addr) == 1 && memcmp(addr, v4, 4) == 0) {
		*family = AF_INET;
		return 4;
	}
	if (parse_address(AF_INET6, s, addr) == 1 && memcmp(addr, v6, 16) == 0) {
		*family = AF_INET6;
		return 16;
	}
	return 0;
}

int main(int argc, char **argv) {
	if (argc < 3 || strcmp(argv[2], LINK) != 0)
		return usage();
	const char *verb = argv[1];
	const char *method;
	if (strcmp(verb, "domain") == 0 && argc == 4 && strcmp(argv[3], "~.") == 0)
		method = "SetLinkDomains";
	else if (strcmp(verb, "default-route") == 0 && argc == 4 && (strcmp(argv[3], "true") == 0 || strcmp(argv[3], "false") == 0))
		method = "SetLinkDefaultRoute";
	else if (strcmp(verb, "dns") == 0 && argc >= 4 && argc <= 5)
		method = "SetLinkDNS";
	else if (strcmp(verb, "revert") == 0 && argc == 3)
		method = "RevertLink";
	else
		return usage();

	/* Check every address before touching the bus: a refused request changes nothing. */
	int families[2];
	unsigned char addrs[2][16];
	int lens[2];
	if (strcmp(method, "SetLinkDNS") == 0)
		for (int i = 3; i < argc; i++)
			if ((lens[i - 3] = tunnel_dns(argv[i], &families[i - 3], addrs[i - 3])) == 0) {
				fprintf(stderr, "marzvpn-resolvectl: %s is not the tunnel's DNS address\n", argv[i]);
				return 65;
			}

	unsigned idx = if_nametoindex(LINK);
	if (idx == 0) {
		fprintf(stderr, "marzvpn-resolvectl: no link " LINK "\n");
		return 1;
	}

	sd_bus *bus = NULL;
	sd_bus_message *m = NULL, *reply = NULL;
	sd_bus_error error = SD_BUS_ERROR_NULL;
	int r = sd_bus_open_system(&bus);
	if (r >= 0)
		r = sd_bus_message_new_method_call(bus, &m, DEST, PATH, IFACE, method);
	if (r >= 0)
		r = sd_bus_message_append(m, "i", (int) idx);
	if (r >= 0) {
		if (strcmp(method, "SetLinkDomains") == 0)
			/* "~." is the root domain, routing only: every query may go to this link. */
			r = sd_bus_message_append(m, "a(sb)", 1, ".", 1);
		else if (strcmp(method, "SetLinkDefaultRoute") == 0)
			r = sd_bus_message_append(m, "b", strcmp(argv[3], "true") == 0);
		else if (strcmp(method, "SetLinkDNS") == 0) {
			r = sd_bus_message_open_container(m, 'a', "(iay)");
			for (int i = 0; r >= 0 && i < argc - 3; i++) {
				r = sd_bus_message_open_container(m, 'r', "iay");
				if (r >= 0)
					r = sd_bus_message_append(m, "i", families[i]);
				if (r >= 0)
					r = sd_bus_message_append_array(m, 'y', addrs[i], lens[i]);
				if (r >= 0)
					r = sd_bus_message_close_container(m);
			}
			if (r >= 0)
				r = sd_bus_message_close_container(m);
		}
	}
	if (r >= 0)
		r = sd_bus_call(bus, m, 0, &error, &reply);
	if (r < 0)
		fprintf(stderr, "marzvpn-resolvectl: %s %s: %s\n", method, LINK, error.message ? error.message : strerror(-r));
	sd_bus_error_free(&error);
	sd_bus_message_unref(reply);
	sd_bus_message_unref(m);
	sd_bus_flush_close_unref(bus);
	return r < 0 ? 1 : 0;
}
