/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * ptrace: checks process tracing from user mode: PT_TRACE_ME and the
 * stop it reports, system call entry and exit stops with their
 * arguments and results, PT_IO and PT_GETREGS on a stopped child, a
 * signal handed on with PT_CONTINUE, PT_ATTACH to a sleeping process
 * (which sleeps on) and PT_DETACH, which hands it back to its real
 * parent, PT_KILL, and (on amd64 and arm64) hardware watchpoints and breakpoints through
 * PT_SETDBREGS and PT_GETDBREGS.
 *
 * Runs on FreeBSD too. Exits 0 on success; prints what failed otherwise.
 */

#include <sys/types.h>
#include <sys/ptrace.h>
#include <sys/procdesc.h>
#include <sys/syscall.h>
#include <sys/wait.h>

#include <machine/reg.h>

#include <sys/sysctl.h>

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sched.h>
#include <unistd.h>

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("ptrace: line %d: %s: ", __LINE__, #cond);	\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

/* What the child exits with when something fails in it. */
#define	CHILD_FAIL	77

static volatile int got_usr1;
static int peek_me = 0x5a5a1234;

static void
on_usr1(int sig)
{
	(void)sig;
	got_usr1++;
}

/* Waits for `pid` and checks it stopped with `sig`. */
static void
stopped_with(pid_t pid, int sig, int line)
{
	int status;
	pid_t w;

	w = waitpid(pid, &status, 0);
	if (w != pid || !WIFSTOPPED(status) || WSTOPSIG(status) != sig) {
		printf("ptrace: line %d: waitpid %d: got %d status %#x, want a stop with %d (%s)\n",
		    line, pid, w, status, sig, strerror(errno));
		failed = 1;
	}
}

/* Waits for `pid` and checks it exited with `code`. */
static void
exited_with(pid_t pid, int code, int line)
{
	int status;
	pid_t w;

	w = waitpid(pid, &status, 0);
	if (w != pid || !WIFEXITED(status) || WEXITSTATUS(status) != code) {
		printf("ptrace: line %d: waitpid %d: got %d status %#x, want exit %d (%s)\n",
		    line, pid, w, status, code, strerror(errno));
		failed = 1;
	}
}

/* PT_TRACE_ME, syscall stops, PT_IO, PT_GETREGS, a signal handed on. */
static void
trace_me(void)
{
	struct ptrace_lwpinfo pl;
	struct ptrace_io_desc io;
	struct ptrace_sc_ret sr;
	struct reg r;
	register_t args[8];
	pid_t child;
	int word;

	child = fork();
	if (child == 0) {
		signal(SIGUSR1, on_usr1);
		if (ptrace(PT_TRACE_ME, 0, NULL, 0) != 0)
			_exit(CHILD_FAIL);
		raise(SIGSTOP);
		(void)getppid();
		_exit(got_usr1 == 1 ? 0 : CHILD_FAIL);
	}
	CHECK(child > 0, "fork: %s", strerror(errno));
	stopped_with(child, SIGSTOP, __LINE__);
	CHECK(ptrace(PT_LWPINFO, child, (caddr_t)&pl, sizeof(pl)) == 0,
	    "PT_LWPINFO: %s", strerror(errno));
	CHECK(pl.pl_event == PL_EVENT_SIGNAL && (pl.pl_flags & PL_FLAG_SI) != 0 &&
	    pl.pl_siginfo.si_signo == SIGSTOP, "event %d flags %#x signo %d",
	    pl.pl_event, pl.pl_flags, pl.pl_siginfo.si_signo);

	/* Its memory and registers while stopped. */
	word = 0;
	CHECK((word = ptrace(PT_READ_D, child, (caddr_t)&peek_me, 0)) == 0x5a5a1234,
	    "PT_READ_D: %#x (%s)", word, strerror(errno));
	io.piod_op = PIOD_READ_D;
	io.piod_offs = &peek_me;
	io.piod_addr = &word;
	io.piod_len = sizeof(word);
	word = 0;
	CHECK(ptrace(PT_IO, child, (caddr_t)&io, 0) == 0 && io.piod_len == sizeof(word) &&
	    word == 0x5a5a1234, "PT_IO: len %zu word %#x (%s)", io.piod_len, word,
	    strerror(errno));
	CHECK(ptrace(PT_GETREGS, child, (caddr_t)&r, 0) == 0, "PT_GETREGS: %s",
	    strerror(errno));

	/* getppid's entry and exit. */
	CHECK(ptrace(PT_TO_SCE, child, (caddr_t)1, 0) == 0, "PT_TO_SCE: %s",
	    strerror(errno));
	for (;;) {
		stopped_with(child, SIGTRAP, __LINE__);
		CHECK(ptrace(PT_LWPINFO, child, (caddr_t)&pl, sizeof(pl)) == 0,
		    "PT_LWPINFO: %s", strerror(errno));
		if (failed || pl.pl_syscall_code == SYS_getppid)
			break;
		CHECK(ptrace(PT_TO_SCE, child, (caddr_t)1, 0) == 0, "PT_TO_SCE: %s",
		    strerror(errno));
	}
	CHECK((pl.pl_flags & PL_FLAG_SCE) != 0 && pl.pl_syscall_narg == 0,
	    "flags %#x narg %u", pl.pl_flags, pl.pl_syscall_narg);
	CHECK(ptrace(PT_GET_SC_ARGS, child, (caddr_t)args, sizeof(args)) == 0,
	    "PT_GET_SC_ARGS: %s", strerror(errno));
	CHECK(ptrace(PT_TO_SCX, child, (caddr_t)1, 0) == 0, "PT_TO_SCX: %s",
	    strerror(errno));
	stopped_with(child, SIGTRAP, __LINE__);
	CHECK(ptrace(PT_LWPINFO, child, (caddr_t)&pl, sizeof(pl)) == 0 &&
	    (pl.pl_flags & PL_FLAG_SCX) != 0, "flags %#x", pl.pl_flags);
	CHECK(ptrace(PT_GET_SC_RET, child, (caddr_t)&sr, sizeof(sr)) == 0 &&
	    sr.sr_error == 0 && sr.sr_retval[0] == (register_t)getpid(),
	    "PT_GET_SC_RET: error %d retval %ld (%s)", sr.sr_error,
	    (long)sr.sr_retval[0], strerror(errno));

	/* Hand it SIGUSR1 and let it finish, events off. */
	{
		int events = PTRACE_EXEC;

		CHECK(ptrace(PT_SET_EVENT_MASK, child, (caddr_t)&events,
		    sizeof(events)) == 0, "PT_SET_EVENT_MASK: %s", strerror(errno));
	}
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, SIGUSR1) == 0,
	    "PT_CONTINUE: %s", strerror(errno));
	exited_with(child, 0, __LINE__);
}

/*
 * PT_ATTACH to a sleeping child of ours from a debugger child, and
 * PT_DETACH: it goes back to us (ptrace_test's proc_reparent, with a
 * process descriptor).
 */
static void
attach_detach(void)
{
	pid_t traced, debugger;
	int pd, status;

	traced = pdfork(&pd, 0);
	if (traced == 0) {
		raise(SIGSTOP);
		_exit(0);
	}
	CHECK(traced > 0, "pdfork: %s", strerror(errno));
	debugger = fork();
	if (debugger == 0) {
		int step = 0;

		if (ptrace(PT_ATTACH, traced, 0, 0) != 0)
			_exit(10 + step);
		step++;
		if (waitpid(traced, &status, 0) != traced)
			_exit(10 + step);
		step++;
		if (!WIFSTOPPED(status) || WSTOPSIG(status) != SIGSTOP)
			_exit(10 + step);
		step++;
		if (close(pd) != 0)
			_exit(10 + step);
		step++;
		if (ptrace(PT_DETACH, traced, (caddr_t)1, 0) != 0)
			_exit(10 + step);
		step++;
		if (wait(&status) != -1 || errno != ECHILD)
			_exit(10 + step);
		_exit(0);
	}
	CHECK(debugger > 0, "fork: %s", strerror(errno));
	exited_with(debugger, 0, __LINE__);
	/* Ours again, and still stopped by its own SIGSTOP. */
	CHECK(kill(traced, SIGCONT) == 0, "kill: %s", strerror(errno));
	CHECK(waitpid(traced, &status, 0) == traced && WIFEXITED(status),
	    "waitpid: status %#x (%s)", status, strerror(errno));
	close(pd);
}

/* PT_KILL ends a stopped child. */
static void
kill_child(void)
{
	pid_t child;
	int status;

	child = fork();
	if (child == 0) {
		ptrace(PT_TRACE_ME, 0, NULL, 0);
		raise(SIGSTOP);
		_exit(CHILD_FAIL);
	}
	stopped_with(child, SIGSTOP, __LINE__);
	CHECK(ptrace(PT_KILL, child, NULL, 0) == 0, "PT_KILL: %s", strerror(errno));
	CHECK(waitpid(child, &status, 0) == child && WIFSIGNALED(status) &&
	    WTERMSIG(status) == SIGKILL, "status %#x", status);
}

#if defined(__amd64__) || defined(__aarch64__)
#define	HAVE_DBREGS
#endif

#ifdef HAVE_DBREGS
static volatile int watched;

/* A function to put a breakpoint on. */
static void __attribute__((noinline))
hit_here(void)
{
	__asm__ volatile("" ::: "memory");
}

/* Sets one watchpoint (a write of `watched`) in `d`, or one breakpoint at `hit_here`. */
static void
dbreg_watch(struct dbreg *d)
{
	memset(d, 0, sizeof(*d));
#ifdef __amd64__
	/* DR0, local enable, break on write (01), four bytes (11). */
	d->dr[0] = (uintptr_t)&watched;
	d->dr[7] = 1 | 1UL << 16 | 3UL << 18;
#else
	/* Enabled, EL0 only, stores, all four bytes. */
	d->db_watchregs[0].dbw_addr = (uintptr_t)&watched;
	d->db_watchregs[0].dbw_ctrl = 1 | 2 << 1 | 2 << 3 | 0xf << 5;
#endif
}

static void
dbreg_break(struct dbreg *d)
{
	memset(d, 0, sizeof(*d));
#ifdef __amd64__
	/* DR0, local enable, break on execution (00), one byte (00). */
	d->dr[0] = (uintptr_t)hit_here;
	d->dr[7] = 1;
#else
	/* Enabled, EL0 only, the instruction's four bytes. */
	d->db_breakregs[0].dbr_addr = (uintptr_t)hit_here;
	d->db_breakregs[0].dbr_ctrl = 1 | 2 << 1 | 0xf << 5;
#endif
}

/* Whether `d` holds no breakpoint or watchpoint. */
static int
dbreg_empty(const struct dbreg *d)
{
#ifdef __amd64__
	int i;

	for (i = 0; i < 16; i++)
		if (d->dr[i] != 0)
			return (0);
	return (1);
#else
	int i;

	for (i = 0; i < 16; i++)
		if (d->db_breakregs[i].dbr_addr != 0 || d->db_breakregs[i].dbr_ctrl != 0 ||
		    d->db_watchregs[i].dbw_addr != 0 || d->db_watchregs[i].dbw_ctrl != 0)
			return (0);
	return (1);
#endif
}

static uintptr_t
reg_pc(const struct reg *r)
{
#ifdef __amd64__
	return (r->r_rip);
#else
	return (r->elr);
#endif
}

/*
 * Hardware watchpoints and breakpoints: a write to `watched` stops the child with SIGTRAP, the
 * debug registers show it (amd64's %dr6), the address is the variable's on arm64, and a
 * breakpoint on `hit_here` stops it at the function. A debugger cannot set one on a kernel
 * address, and exec gives the new image none.
 */
static void
hw_debug(void)
{
	struct ptrace_lwpinfo pl;
	struct dbreg d, zero;
	struct reg r;
	pid_t child;
	int pfd[2], seven = 7, i;

	CHECK(pipe(pfd) == 0, "pipe: %s", strerror(errno));
	CHECK(write(pfd[1], &seven, sizeof(seven)) == sizeof(seven), "write: %s",
	    strerror(errno));
	child = fork();
	if (child == 0) {
		if (ptrace(PT_TRACE_ME, 0, NULL, 0) != 0)
			_exit(CHILD_FAIL);
		raise(SIGSTOP);
		/* The kernel writes `watched` (a read into it): no stop. */
		if (read(pfd[0], (void *)&watched, sizeof(watched)) != sizeof(watched) || watched != 7)
			_exit(CHILD_FAIL);
		watched = 1;
		hit_here();
		_exit(watched == 1 ? 0 : CHILD_FAIL);
	}
	CHECK(child > 0, "fork: %s", strerror(errno));
	stopped_with(child, SIGSTOP, __LINE__);

	/* None to begin with; a kernel address is refused. */
	memset(&d, 0xff, sizeof(d));
	CHECK(ptrace(PT_GETDBREGS, child, (caddr_t)&d, 0) == 0, "PT_GETDBREGS: %s",
	    strerror(errno));
	CHECK(dbreg_empty(&d), "debug registers not empty at the start");
	memset(&d, 0, sizeof(d));
#ifdef __amd64__
	d.dr[0] = ~(uint64_t)0 - 4095;
	d.dr[7] = 1;
#else
	d.db_watchregs[0].dbw_addr = ~(uint64_t)0 - 4095;
	d.db_watchregs[0].dbw_ctrl = 1 | 2 << 1 | 2 << 3 | 0xf << 5;
#endif
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&d, 0) == -1 && errno == EINVAL,
	    "PT_SETDBREGS of a kernel address: %s", strerror(errno));

	/* A watchpoint on a write. */
	dbreg_watch(&d);
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&d, 0) == 0, "PT_SETDBREGS: %s",
	    strerror(errno));
	memset(&zero, 0, sizeof(zero));
	CHECK(ptrace(PT_GETDBREGS, child, (caddr_t)&zero, 0) == 0, "PT_GETDBREGS: %s",
	    strerror(errno));
#ifdef __amd64__
	CHECK(zero.dr[0] == d.dr[0] && zero.dr[7] == d.dr[7], "dr0 %#lx dr7 %#lx", zero.dr[0],
	    zero.dr[7]);
#else
	CHECK(zero.db_watchregs[0].dbw_addr == d.db_watchregs[0].dbw_addr &&
	    zero.db_watchregs[0].dbw_ctrl == d.db_watchregs[0].dbw_ctrl, "watchpoint read back");
#endif
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	/*
	 * Here, on the same address in our own space, with the CPU going back and forth: the
	 * child's watchpoint is its thread's, not the CPU's or ours.
	 */
	for (i = 0; i < 2000; i++) {
		watched = i;
		sched_yield();
	}
	stopped_with(child, SIGTRAP, __LINE__);
	CHECK(ptrace(PT_LWPINFO, child, (caddr_t)&pl, sizeof(pl)) == 0 &&
	    (pl.pl_flags & PL_FLAG_SI) != 0 && pl.pl_siginfo.si_code == TRAP_TRACE,
	    "watchpoint stop: flags %#x si_code %d", pl.pl_flags, pl.pl_siginfo.si_code);
#ifdef __amd64__
	CHECK(ptrace(PT_GETDBREGS, child, (caddr_t)&zero, 0) == 0 && (zero.dr[6] & 1) != 0,
	    "dr6 %#lx after the hit", zero.dr[6]);
#else
	CHECK(pl.pl_siginfo.si_addr == (void *)&watched, "si_addr %p, want %p",
	    pl.pl_siginfo.si_addr, (void *)&watched);
#endif

	/* Off again (arm64 stops before the store, so the store must be allowed to finish). */
	memset(&zero, 0, sizeof(zero));
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&zero, 0) == 0, "PT_SETDBREGS clear: %s",
	    strerror(errno));

	/* A breakpoint at hit_here. */
	dbreg_break(&d);
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&d, 0) == 0, "PT_SETDBREGS: %s",
	    strerror(errno));
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	stopped_with(child, SIGTRAP, __LINE__);
	CHECK(ptrace(PT_GETREGS, child, (caddr_t)&r, 0) == 0 &&
	    reg_pc(&r) == (uintptr_t)hit_here, "pc %#lx, want %#lx", (unsigned long)reg_pc(&r),
	    (unsigned long)(uintptr_t)hit_here);
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&zero, 0) == 0, "PT_SETDBREGS clear: %s",
	    strerror(errno));
	CHECK(ptrace(PT_GETDBREGS, child, (caddr_t)&d, 0) == 0 && dbreg_empty(&d),
	    "debug registers not empty after clearing");
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	exited_with(child, 0, __LINE__);
}

#ifdef __amd64__
/*
 * A `mov ss` delays a debug exception by one instruction, so with a watchpoint on the operand
 * and a `syscall` right behind it, the exception arrives at the system call entry point, in
 * kernel mode with the user's stack pointer. The kernel must survive it (a stack of its own for
 * the exception); the child then stops with SIGTRAP or runs on, whichever the system does.
 */
static void
hw_debug_movss(void)
{
	struct dbreg d;
	pid_t child;
	int status;

	child = fork();
	if (child == 0) {
		long nr = 20; /* getpid */
		unsigned short ss;

		if (ptrace(PT_TRACE_ME, 0, NULL, 0) != 0)
			_exit(CHILD_FAIL);
		raise(SIGSTOP);
		__asm__ volatile("mov %%ss, %0" : "=r"(ss));
		watched = ss;
		__asm__ volatile("movw %1, %%ss\n\tsyscall" : "+a"(nr) : "m"(watched)
		    : "rcx", "r11", "memory");
		_exit(0);
	}
	CHECK(child > 0, "fork: %s", strerror(errno));
	stopped_with(child, SIGSTOP, __LINE__);
	memset(&d, 0, sizeof(d));
	/* DR0, local enable, break on read or write (11), four bytes (11). */
	d.dr[0] = (uintptr_t)&watched;
	d.dr[7] = 1 | 3UL << 16 | 3UL << 18;
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&d, 0) == 0, "PT_SETDBREGS: %s",
	    strerror(errno));
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	CHECK(waitpid(child, &status, 0) == child, "waitpid: %s", strerror(errno));
	if (WIFSTOPPED(status)) {
		/* Stopped (the watchpoint of the `mov ss`, or after it): end it. */
		CHECK(ptrace(PT_KILL, child, NULL, 0) == 0, "PT_KILL: %s", strerror(errno));
		CHECK(waitpid(child, &status, 0) == child, "waitpid: %s", strerror(errno));
	}
	CHECK(WIFEXITED(status) || WIFSIGNALED(status), "status %#x", status);
}
#endif

/* exec leaves the new image none of the old one's breakpoints. */
static void
hw_debug_exec(void)
{
	char path[1024], *argv[3];
	size_t len = sizeof(path);
	int mib[4] = { CTL_KERN, KERN_PROC, KERN_PROC_PATHNAME, -1 };
	struct dbreg d;
	pid_t child;

	CHECK(sysctl(mib, 4, path, &len, NULL, 0) == 0, "KERN_PROC_PATHNAME: %s",
	    strerror(errno));
	argv[0] = path;
	argv[1] = "exec-target";
	argv[2] = NULL;
	child = fork();
	if (child == 0) {
		if (ptrace(PT_TRACE_ME, 0, NULL, 0) != 0)
			_exit(CHILD_FAIL);
		raise(SIGSTOP);
		execv(path, argv);
		_exit(CHILD_FAIL);
	}
	CHECK(child > 0, "fork: %s", strerror(errno));
	stopped_with(child, SIGSTOP, __LINE__);
	dbreg_watch(&d);
	CHECK(ptrace(PT_SETDBREGS, child, (caddr_t)&d, 0) == 0, "PT_SETDBREGS: %s",
	    strerror(errno));
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	/* The stop after the exec. */
	stopped_with(child, SIGTRAP, __LINE__);
	CHECK(ptrace(PT_GETDBREGS, child, (caddr_t)&d, 0) == 0 && dbreg_empty(&d),
	    "debug registers kept across exec");
	CHECK(ptrace(PT_CONTINUE, child, (caddr_t)1, 0) == 0, "PT_CONTINUE: %s",
	    strerror(errno));
	exited_with(child, 0, __LINE__);
}
#endif /* HAVE_DBREGS */

int
main(int argc, char **argv)
{
	if (argc > 1 && strcmp(argv[1], "exec-target") == 0)
		return (0);
	trace_me();
	attach_detach();
	kill_child();
#ifdef HAVE_DBREGS
	hw_debug();
#ifdef __amd64__
	hw_debug_movss();
#endif
	hw_debug_exec();
#endif
	return (failed);
}
