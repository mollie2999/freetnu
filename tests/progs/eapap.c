/* What a company's access point does for networks with 802.1X: it passes what the
 * station says to a RADIUS server and back, and gets the key from it. For the
 * simulated access point FreeTNU-EAP (kernel option `wlaneap`), on its interface.
 *   eapap ap0 127.0.0.1 1812 SECRET          (hostapd with driver=none is a server)
 * RFC 2865, 2869, 3579, 2548. */
#include <arpa/inet.h>
#include <linux/if_packet.h>
#include <net/if.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/random.h>
#include <sys/socket.h>
#include <unistd.h>

typedef unsigned char u8;
static void md5(const u8 *m, size_t n, u8 out[16]) {
	static const uint32_t K[64] = {
		0xd76aa478,0xe8c7b756,0x242070db,0xc1bdceee,0xf57c0faf,0x4787c62a,0xa8304613,0xfd469501,0x698098d8,0x8b44f7af,0xffff5bb1,0x895cd7be,0x6b901122,0xfd987193,0xa679438e,0x49b40821,
		0xf61e2562,0xc040b340,0x265e5a51,0xe9b6c7aa,0xd62f105d,0x02441453,0xd8a1e681,0xe7d3fbc8,0x21e1cde6,0xc33707d6,0xf4d50d87,0x455a14ed,0xa9e3e905,0xfcefa3f8,0x676f02d9,0x8d2a4c8a,
		0xfffa3942,0x8771f681,0x6d9d6122,0xfde5380c,0xa4beea44,0x4bdecfa9,0xf6bb4b60,0xbebfbc70,0x289b7ec6,0xeaa127fa,0xd4ef3085,0x04881d05,0xd9d4d039,0xe6db99e5,0x1fa27cf8,0xc4ac5665,
		0xf4292244,0x432aff97,0xab9423a7,0xfc93a039,0x655b59c3,0x8f0ccc92,0xffeff47d,0x85845dd1,0x6fa87e4f,0xfe2ce6e0,0xa3014314,0x4e0811a1,0xf7537e82,0xbd3af235,0x2ad7d2bb,0xeb86d391 };
	static const u8 R[16] = { 7,12,17,22, 5,9,14,20, 4,11,16,23, 6,10,15,21 };
	uint32_t h[4] = { 0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476 };
	size_t len = (n + 8) / 64 * 64 + 64;
	u8 *p = calloc(1, len);
	memcpy(p, m, n); p[n] = 0x80;
	for (int i = 0; i < 8; i++) p[len - 8 + i] = (uint64_t)n * 8 >> 8 * i;
	for (size_t o = 0; o < len; o += 64) {
		uint32_t w[16], a = h[0], b = h[1], c = h[2], d = h[3];
		memcpy(w, p + o, 64);
		for (int i = 0; i < 64; i++) {
			uint32_t f, t; int g;
			if (i < 16) f = (b & c) | (~b & d), g = i;
			else if (i < 32) f = (d & b) | (~d & c), g = (5 * i + 1) % 16;
			else if (i < 48) f = b ^ c ^ d, g = (3 * i + 5) % 16;
			else f = c ^ (b | ~d), g = 7 * i % 16;
			t = a + f + K[i] + w[g]; a = d; d = c; c = b;
			int r = R[i / 16 * 4 + i % 4];
			b += t << r | t >> (32 - r);
		}
		h[0] += a; h[1] += b; h[2] += c; h[3] += d;
	}
	memcpy(out, h, 16); free(p);
}
static void hmac(const char *key, const u8 *m, size_t n, u8 out[16]) {
	static u8 b[5000]; u8 in[16]; size_t k = strlen(key);
	memset(b, 0x36, 64); for (size_t i = 0; i < k; i++) b[i] ^= key[i];
	memcpy(b + 64, m, n); md5(b, 64 + n, in);
	memset(b, 0x5c, 64); for (size_t i = 0; i < k; i++) b[i] ^= key[i];
	memcpy(b + 64, in, 16); md5(b, 80, out);
}

static int air, idx;
static u8 sta[6];
static void send_air(unsigned type, const void *d, size_t n) {
	struct sockaddr_ll to = { .sll_family = AF_PACKET, .sll_protocol = htons(type), .sll_ifindex = idx, .sll_halen = 6 };
	memcpy(to.sll_addr, sta, 6);
	if (sendto(air, d, n, 0, (void *)&to, sizeof to) < 0) perror("ap0");
}
static void send_eap(const u8 *e, size_t n) {
	u8 b[2000] = { 2, 0, n >> 8, n };
	memcpy(b + 4, e, n); send_air(0x888e, b, n + 4);
}

int main(int c, char **v) {
	static u8 q[4096], r[4096], eap[4096], state[256], tmp[512];
	u8 id = 0, auth[16], user[256]; int nstate = 0, nuser = 0;
	if (c < 5) return 2;
	const char *secret = v[4]; size_t ns = strlen(secret);
	setvbuf(stdout, 0, _IOLBF, 0);
	air = socket(AF_PACKET, SOCK_DGRAM, htons(3)); idx = if_nametoindex(v[1]);
	struct sockaddr_ll at = { .sll_family = AF_PACKET, .sll_protocol = htons(3), .sll_ifindex = idx };
	if (air < 0 || !idx || bind(air, (void *)&at, sizeof at)) { perror(v[1]); return 1; }
	int udp = socket(AF_INET, SOCK_DGRAM, 0);
	struct sockaddr_in srv = { .sin_family = AF_INET, .sin_port = htons(atoi(v[3])) };
	inet_aton(v[2], &srv.sin_addr); connect(udp, (void *)&srv, sizeof srv);
	for (;;) {
		struct pollfd p[2] = { { air, POLLIN, 0 }, { udp, POLLIN, 0 } };
		poll(p, 2, -1);
		if (p[0].revents) {
			struct sockaddr_ll from; socklen_t l = sizeof from;
			int n = recvfrom(air, eap, sizeof eap, 0, (void *)&from, &l);
			if (n < 1 || from.sll_pkttype == PACKET_OUTGOING) continue;
			unsigned type = ntohs(from.sll_protocol);
			if ((type == 0x88b5 && eap[0] == 'A') || (type == 0x888e && n >= 4 && eap[1] == 1)) {
				u8 ask[5] = { 1, ++id, 0, 5, 1 };       /* who are you? */
				memcpy(sta, from.sll_addr, 6); nstate = 0;
				printf("a station came, asking who it is\n"); send_eap(ask, 5); continue;
			}
			if (type != 0x888e || n < 9 || eap[1] != 0) continue;
			int len = eap[6] << 8 | eap[7];
			u8 *e = eap + 4, *o = q + 20;
			if (len > n - 4 || len < 5) continue;
			if (e[4] == 1) { nuser = len - 5; if (nuser > 250) nuser = 250; memcpy(user, e + 5, nuser); printf("it says: %.*s\n", nuser, user); }
			getrandom(auth, 16, 0);
			q[0] = 1; q[1] = ++id; memcpy(q + 4, auth, 16);
#define ATTR(t, d, k) (o[0] = t, o[1] = (k) + 2, memcpy(o + 2, d, k), o += (k) + 2)
			ATTR(1, user, nuser);
			ATTR(32, "wlsim", 5);
			ATTR(61, "\0\0\0\23", 4);
			for (int k = 0; k < len; k += 250) ATTR(79, e + k, len - k < 250 ? len - k : 250);
			if (nstate) ATTR(24, state, nstate);
			u8 *mic = o + 2; ATTR(80, (u8[16]){ 0 }, 16);
			int total = o - q; q[2] = total >> 8; q[3] = total;
			hmac(secret, q, total, mic);
			send(udp, q, total, 0);
		}
		if (p[1].revents) {
			int n = recv(udp, r, sizeof r, 0), len = 0; u8 pmk[33] = "K"; int have = 0;
			if (n < 20) { if (n < 0) { perror("server"); sleep(1); } continue; }
			nstate = 0;
			for (u8 *a = r + 20; a + 2 <= r + n && a[1] >= 2 && a + a[1] <= r + n; a += a[1]) {
				if (a[0] == 79) { memcpy(eap + len, a + 2, a[1] - 2); len += a[1] - 2; }
				if (a[0] == 24) { nstate = a[1] - 2; memcpy(state, a + 2, nstate); }
				if (a[0] == 26 && a[1] >= 26 && !memcmp(a + 2, "\0\0\1\67", 4) && a[6] == 17) {
					/* MS-MPPE-Recv-Key: salt, then the key under a chain of MD5 */
					u8 *s = a + 8, *x = s + 2, b[16], plain[256]; int k = a[7] - 4;
					memcpy(tmp, secret, ns); memcpy(tmp + ns, auth, 16); memcpy(tmp + ns + 16, s, 2);
					md5(tmp, ns + 18, b);
					for (int i = 0; i + 16 <= k; i += 16) {
						for (int j = 0; j < 16; j++) plain[i + j] = x[i + j] ^ b[j];
						memcpy(tmp + ns, x + i, 16); md5(tmp, ns + 16, b);
					}
					if (plain[0] >= 32) { memcpy(pmk + 1, plain + 1, 32); have = 1; }
				}
			}
			if (len) send_eap(eap, len);
			if (r[0] == 2) { printf("accepted%s\n", have ? "" : ", but no key came"); if (have) send_air(0x88b5, pmk, 33); }
			if (r[0] == 3) { printf("refused\n"); usleep(100000); send_air(0x88b5, "R", 1); }
		}
	}
}
