/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * jailnet: a jail's IP addresses (as root). jail_set(2) takes ip4.addr and ip6.addr, keeping the
 * first as the primary address and sorting the rest; refuses a list that is odd in length, has a
 * duplicate or a broadcast address, or comes with a network stack of the jail's own; refuses
 * addresses the parent does not have (EPERM) and ones another jail has (EADDRINUSE, unless each
 * jail has only that one); and a jail given none has no IPv4 or IPv6 at all (ip4 and ip6 read
 * back as "disable"; "inherit" if left so). jail_get(2) reads them back, and the length of the
 * list when given no buffer. The ip4 parameters cannot change after creation, the addresses can.
 *
 * Links with: -ljail
 */

#include <sys/param.h>
#include <sys/jail.h>
#include <sys/socket.h>
#include <sys/sockio.h>
#include <net/if.h>
#include <sys/ioctl.h>
#include <sys/uio.h>
#include <sys/wait.h>

#include <arpa/inet.h>
#include <netinet/in.h>

#include <errno.h>
#include <jail.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("jailnet: line %d: %s: ", __LINE__, #cond);	\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

static int
set(int flags, char *errmsg, size_t len, int n, ...)
{
	struct iovec iov[32];
	va_list ap;
	int i;

	va_start(ap, n);
	for (i = 0; i < 2 * n; i += 2) {
		iov[i].iov_base = va_arg(ap, char *);
		iov[i].iov_len = strlen(iov[i].iov_base) + 1;
		iov[i + 1].iov_base = va_arg(ap, void *);
		iov[i + 1].iov_len = va_arg(ap, size_t);
	}
	va_end(ap);
	iov[i].iov_base = __DECONST(char *, "errmsg");
	iov[i].iov_len = sizeof("errmsg");
	iov[i + 1].iov_base = errmsg;
	iov[i + 1].iov_len = len;
	errmsg[0] = '\0';
	return (jail_set(iov, i + 2, flags));
}

static int
get(int jid, char *errmsg, size_t len, int n, ...)
{
	struct iovec iov[32];
	va_list ap;
	int i;

	iov[0].iov_base = __DECONST(char *, "jid");
	iov[0].iov_len = sizeof("jid");
	iov[1].iov_base = &jid;
	iov[1].iov_len = sizeof(jid);
	va_start(ap, n);
	for (i = 2; i < 2 + 2 * n; i += 2) {
		iov[i].iov_base = va_arg(ap, char *);
		iov[i].iov_len = strlen(iov[i].iov_base) + 1;
		iov[i + 1].iov_base = va_arg(ap, void *);
		iov[i + 1].iov_len = va_arg(ap, size_t);
	}
	va_end(ap);
	iov[i].iov_base = __DECONST(char *, "errmsg");
	iov[i].iov_len = sizeof("errmsg");
	iov[i + 1].iov_base = errmsg;
	iov[i + 1].iov_len = len;
	errmsg[0] = '\0';
	return (jail_get(iov, i + 2, 0));
}

static struct in_addr
a4(const char *s)
{
	struct in_addr a;

	inet_pton(AF_INET, s, &a);
	return (a);
}


static int
list(int jid, struct in_addr *got, int n)
{
	char err[256];
	struct iovec iov[4];

	memset(got, 0, n * sizeof(*got));
	iov[0].iov_base = __DECONST(char *, "jid");
	iov[0].iov_len = sizeof("jid");
	iov[1].iov_base = &jid;
	iov[1].iov_len = sizeof(jid);
	iov[2].iov_base = __DECONST(char *, "ip4.addr");
	iov[2].iov_len = sizeof("ip4.addr");
	iov[3].iov_base = got;
	iov[3].iov_len = n * sizeof(*got);
	(void)err;
	if (jail_get(iov, 4, 0) != jid)
		return (-1);
	return ((int)(iov[3].iov_len / sizeof(*got)));
}

/* What a process in jail `jid` finds of the network; exits 0 if all is as expected. */
static int
inside(int jid, int addressed)
{
	struct sockaddr_in sin, got;
	socklen_t len;
	int s, l, c, bad = 0;

	if (jail_attach(jid) != 0) {
		printf("jailnet: attach: %s\n", strerror(errno));
		return (1);
	}
	s = socket(AF_INET, SOCK_STREAM, 0);
	if (!addressed) {
		if (s != -1 || errno != EPROTONOSUPPORT) {
			printf("jailnet: no addresses: socket gave %d, %s\n", s, strerror(errno));
			bad = 1;
		}
		return (bad);
	}
	if (s < 0) {
		printf("jailnet: socket: %s\n", strerror(errno));
		return (1);
	}
	memset(&sin, 0, sizeof(sin));
	sin.sin_len = sizeof(sin);
	sin.sin_family = AF_INET;
	sin.sin_addr = a4("10.1.2.3");
	if (bind(s, (struct sockaddr *)&sin, sizeof(sin)) != -1 || errno != EADDRNOTAVAIL) {
		printf("jailnet: bind outside: %s\n", strerror(errno));
		bad = 1;
	}
	sin.sin_addr.s_addr = htonl(INADDR_ANY);
	if (bind(s, (struct sockaddr *)&sin, sizeof(sin)) != 0) {
		printf("jailnet: bind any: %s\n", strerror(errno));
		return (1);
	}
	len = sizeof(got);
	getsockname(s, (struct sockaddr *)&got, &len);
	if (got.sin_addr.s_addr != a4("127.0.0.1").s_addr) {
		printf("jailnet: wildcard bind became %s\n", inet_ntoa(got.sin_addr));
		bad = 1;
	}
	if (listen(s, 1) != 0) {
		printf("jailnet: listen: %s\n", strerror(errno));
		return (1);
	}
	/* A connection to it, from the jail, comes from its address. */
	l = s;
	c = socket(AF_INET, SOCK_STREAM, 0);
	len = sizeof(got);
	getsockname(l, (struct sockaddr *)&got, &len);
	sin.sin_addr = a4("127.0.0.1");
	sin.sin_port = got.sin_port;
	if (connect(c, (struct sockaddr *)&sin, sizeof(sin)) != 0) {
		printf("jailnet: connect: %s\n", strerror(errno));
		return (1);
	}
	len = sizeof(got);
	getsockname(c, (struct sockaddr *)&got, &len);
	if (got.sin_addr.s_addr != a4("127.0.0.1").s_addr) {
		printf("jailnet: connect source %s\n", inet_ntoa(got.sin_addr));
		bad = 1;
	}
	/* The interface list holds only the jail's address. */
	{
		struct ifconf ifc;
		char buf[8192], *p;
		int n4 = 0, other = 0;

		ifc.ifc_len = sizeof(buf);
		ifc.ifc_buf = buf;
		if (ioctl(c, SIOCGIFCONF, &ifc) != 0) {
			printf("jailnet: SIOCGIFCONF: %s\n", strerror(errno));
			bad = 1;
		}
		for (p = buf; p < buf + ifc.ifc_len;) {
			struct ifreq *r = (struct ifreq *)p;
			struct sockaddr *sa = &r->ifr_addr;

			if (sa->sa_family == AF_INET) {
				if (((struct sockaddr_in *)sa)->sin_addr.s_addr ==
				    a4("127.0.0.1").s_addr)
					n4++;
				else
					other++;
			} else if (sa->sa_family == AF_INET6)
				other++;
			p += sizeof(r->ifr_name) + MAX(sa->sa_len, sizeof(*sa));
		}
		if (n4 < 1 || other != 0) {
			printf("jailnet: interface list: %d of its own, %d others\n", n4, other);
			bad = 1;
		}
	}
	/* A raw socket binds only the jail's addresses. */
	{
		int rs = socket(AF_INET, SOCK_RAW, IPPROTO_UDP);

		if (rs >= 0) {
			sin.sin_addr = a4("10.1.2.3");
			sin.sin_port = 0;
			if (bind(rs, (struct sockaddr *)&sin, sizeof(sin)) != -1 ||
			    errno != EADDRNOTAVAIL) {
				printf("jailnet: raw bind outside: %s\n", strerror(errno));
				bad = 1;
			}
		}
	}
	/* No IPv6 either. */
	if (socket(AF_INET6, SOCK_DGRAM, 0) != -1 || errno != EPROTONOSUPPORT) {
		printf("jailnet: inet6 socket: %s\n", strerror(errno));
		bad = 1;
	}
	return (bad);
}

/* A jail with only ::1: IPv6 sockets, no IPv4, the wildcard bound as ::1. */
static int
inside6(int jid)
{
	struct sockaddr_in6 sin, got;
	socklen_t len;
	int s, on = 1, bad = 0;

	if (jail_attach(jid) != 0) {
		printf("jailnet: attach: %s\n", strerror(errno));
		return (1);
	}
	if (socket(AF_INET, SOCK_DGRAM, 0) != -1 || errno != EPROTONOSUPPORT) {
		printf("jailnet: inet socket in an inet6 jail: %s\n", strerror(errno));
		bad = 1;
	}
	s = socket(AF_INET6, SOCK_STREAM, 0);
	if (s < 0) {
		printf("jailnet: inet6 socket: %s\n", strerror(errno));
		return (1);
	}
	setsockopt(s, IPPROTO_IPV6, IPV6_V6ONLY, &on, sizeof(on));
	memset(&sin, 0, sizeof(sin));
	sin.sin6_len = sizeof(sin);
	sin.sin6_family = AF_INET6;
	inet_pton(AF_INET6, "fd00::2", &sin.sin6_addr);
	if (bind(s, (struct sockaddr *)&sin, sizeof(sin)) != -1 || errno != EADDRNOTAVAIL) {
		printf("jailnet: bind outside: %s\n", strerror(errno));
		bad = 1;
	}
	sin.sin6_addr = in6addr_any;
	if (bind(s, (struct sockaddr *)&sin, sizeof(sin)) != 0) {
		printf("jailnet: bind any: %s\n", strerror(errno));
		return (1);
	}
	len = sizeof(got);
	getsockname(s, (struct sockaddr *)&got, &len);
	if (memcmp(&got.sin6_addr, &in6addr_loopback, sizeof(in6addr_loopback)) != 0) {
		printf("jailnet: wildcard bind did not become ::1\n");
		bad = 1;
	}
	return (bad);
}

static void
child6(int jid)
{
	int status;
	pid_t p;

	fflush(stdout);
	p = fork();
	if (p == 0) {
		status = inside6(jid);
		fflush(stdout);
		_exit(status);
	}
	CHECK(waitpid(p, &status, 0) == p && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	    "inside the inet6 jail: status %#x", status);
}

static void
child(int jid, int addressed)
{
	int status;
	pid_t p;

	fflush(stdout);
	p = fork();
	if (p == 0) {
		status = inside(jid, addressed);
		fflush(stdout);
		_exit(status);
	}
	CHECK(waitpid(p, &status, 0) == p && WIFEXITED(status) && WEXITSTATUS(status) == 0,
	    "inside the jail: status %#x", status);
}

int
main(void)
{
	char err[256];
	struct in_addr two[2], got[4], s1, bad, dup[2], bro;
	int jid, v4, v6, r, inh = 2, one = 1;
	struct iovec iov[4];

	two[0] = a4("127.0.0.3");
	two[1] = a4("127.0.0.2");
	jid = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn1", sizeof("jn1"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "ip4.addr", two, sizeof(two));
	CHECK(jid > 0, "two addresses: %s: %s", strerror(errno), err);
	if (jid > 0) {
		CHECK(list(jid, got, 4) == 2 && got[0].s_addr == two[0].s_addr &&
		    got[1].s_addr == two[1].s_addr, "the list comes back primary first");
		r = get(jid, err, sizeof(err), 2, "ip4", &v4, sizeof(v4), "ip6", &v6, sizeof(v6));
		CHECK(r == jid && v4 == JAIL_SYS_DISABLE && v6 == JAIL_SYS_DISABLE,
		    "ip4 %d ip6 %d (%s)", v4, v6, err);
		iov[0].iov_base = __DECONST(char *, "jid");
		iov[0].iov_len = sizeof("jid");
		iov[1].iov_base = &jid;
		iov[1].iov_len = sizeof(jid);
		iov[2].iov_base = __DECONST(char *, "ip4.addr");
		iov[2].iov_len = sizeof("ip4.addr");
		iov[3].iov_base = NULL;
		iov[3].iov_len = 0;
		CHECK(jail_get(iov, 4, 0) == jid && iov[3].iov_len == sizeof(two),
		    "length with no buffer: %zu", iov[3].iov_len);
		r = set(JAIL_UPDATE, err, sizeof(err), 2, "jid", &jid, sizeof(jid), "ip4", &one,
		    sizeof(one));
		CHECK(r == -1 && errno == EINVAL, "ip4 changed: %d %s", r, strerror(errno));
		r = set(JAIL_UPDATE, err, sizeof(err), 2, "jid", &jid, sizeof(jid), "ip4.addr", two,
		    sizeof(two));
		CHECK(r == jid, "the same addresses again: %s: %s", strerror(errno), err);
		bad = a4("10.9.9.9");
		r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn1.c", sizeof("jn1.c"),
		    "persist", NULL, 0, "ip4.addr", &bad, sizeof(bad), "path", "/", 2);
		CHECK(r == -1 && errno == EPERM, "outside the parent's: %d %s", r, strerror(errno));
		dup[0] = a4("127.0.0.2");
		dup[1] = a4("127.0.0.9");
		r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn2", sizeof("jn2"),
		    "persist", NULL, 0, "ip4.addr", dup, sizeof(dup), "path", "/", 2);
		CHECK(r == -1 && errno == EADDRINUSE, "a clash: %d %s", r, strerror(errno));
		CHECK(strcmp(err, "IPv4 addresses clash") == 0, "errmsg \"%s\"", err);
		s1 = a4("127.0.0.2");
		r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn3", sizeof("jn3"),
		    "persist", NULL, 0, "ip4.addr", &s1, sizeof(s1), "path", "/", 2);
		CHECK(r == -1 && errno == EADDRINUSE, "one against two: %d %s", r, strerror(errno));
		jail_remove(jid);
	}
	/* Two single-address jails may share the address. */
	s1 = a4("127.0.0.4");
	jid = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn10", sizeof("jn10"),
	    "persist", NULL, 0, "ip4.addr", &s1, sizeof(s1), "path", "/", 2);
	CHECK(jid > 0, "a single address: %s: %s", strerror(errno), err);
	r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn11", sizeof("jn11"),
	    "persist", NULL, 0, "ip4.addr", &s1, sizeof(s1), "path", "/", 2);
	CHECK(r > 0, "a second one with only it: %s: %s", strerror(errno), err);
	if (r > 0)
		jail_remove(r);
	if (jid > 0)
		jail_remove(jid);
	/* No address parameters: no IPv4 or IPv6 at all. */
	jid = set(JAIL_CREATE, err, sizeof(err), 3, "name", "jn4", sizeof("jn4"),
	    "path", "/", sizeof("/"), "persist", NULL, 0);
	CHECK(jid > 0, "no addresses: %s: %s", strerror(errno), err);
	if (jid > 0) {
		r = get(jid, err, sizeof(err), 2, "ip4", &v4, sizeof(v4), "ip6", &v6, sizeof(v6));
		CHECK(r == jid && v4 == JAIL_SYS_DISABLE && v6 == JAIL_SYS_DISABLE, "ip4 %d ip6 %d", v4,
		    v6);
		CHECK(list(jid, got, 4) == 0, "no list");
		jail_remove(jid);
	}
	jid = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn5", sizeof("jn5"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "ip4", &inh, sizeof(inh));
	CHECK(jid > 0, "ip4=inherit: %s: %s", strerror(errno), err);
	if (jid > 0) {
		r = get(jid, err, sizeof(err), 2, "ip4", &v4, sizeof(v4), "ip6", &v6, sizeof(v6));
		CHECK(r == jid && v4 == JAIL_SYS_INHERIT && v6 == JAIL_SYS_DISABLE, "ip4 %d ip6 %d", v4,
		    v6);
		jail_remove(jid);
	}
	r = set(JAIL_CREATE, err, sizeof(err), 5, "name", "jn6", sizeof("jn6"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "vnet", &one, sizeof(one),
	    "ip4.addr", two, sizeof(two));
	CHECK(r == -1 && errno == EINVAL, "vnet and addresses: %d %s", r, strerror(errno));
	CHECK(strstr(err, "vnet jails cannot have IP address restrictions") != NULL, "errmsg \"%s\"",
	    err);
	r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn7", sizeof("jn7"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "ip4.addr", two, 6);
	CHECK(r == -1 && errno == EINVAL, "an odd length: %d %s", r, strerror(errno));
	dup[0] = dup[1] = a4("127.0.0.5");
	r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn8", sizeof("jn8"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "ip4.addr", dup, sizeof(dup));
	CHECK(r == -1 && errno == EINVAL, "a duplicate: %d %s", r, strerror(errno));
	bro = a4("255.255.255.255");
	r = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn9", sizeof("jn9"),
	    "path", "/", sizeof("/"), "persist", NULL, 0, "ip4.addr", &bro, sizeof(bro));
	CHECK(r == -1 && errno == EINVAL, "a broadcast address: %d %s", r, strerror(errno));
	s1 = a4("127.0.0.1");
	jid = set(JAIL_CREATE, err, sizeof(err), 5, "name", "jn12", sizeof("jn12"),
	    "persist", NULL, 0, "ip4.addr", &s1, sizeof(s1), "path", "/", 2,
	    "allow.raw_sockets", &one, sizeof(one));
	CHECK(jid > 0, "a loopback jail: %s: %s", strerror(errno), err);
	if (jid > 0) {
		child(jid, 1);
		jail_remove(jid);
	}
	jid = set(JAIL_CREATE, err, sizeof(err), 3, "name", "jn13", sizeof("jn13"),
	    "persist", NULL, 0, "path", "/", 2);
	CHECK(jid > 0, "a jail with no addresses: %s: %s", strerror(errno), err);
	if (jid > 0) {
		child(jid, 0);
		jail_remove(jid);
	}
	{
		struct in6_addr l6 = in6addr_loopback;

		jid = set(JAIL_CREATE, err, sizeof(err), 4, "name", "jn14", sizeof("jn14"),
		    "persist", NULL, 0, "ip6.addr", &l6, sizeof(l6), "path", "/", 2);
		CHECK(jid > 0, "an inet6 jail: %s: %s", strerror(errno), err);
		if (jid > 0) {
			child6(jid);
			jail_remove(jid);
		}
	}
	if (failed)
		return (1);
	printf("jailnet: ok\n");
	return (0);
}
