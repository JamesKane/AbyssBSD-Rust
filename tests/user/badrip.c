/* SPDX-License-Identifier: BSD-2-Clause */
/* badrip: a return to user mode at an address that is no address ends in a signal for the
 * process, not in a kernel fault. Three ways there: `setcontext` with such a program counter
 * (default action: the child dies of SIGBUS or SIGSEGV), the same with a handler installed
 * (the handler runs), and on amd64 a `syscall` instruction in the last bytes of the last user
 * page, whose return address is the first address past user memory (FreeBSD does not map that
 * page; where it cannot be mapped that case is skipped). */
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <signal.h>
#include <stdio.h>
#include <string.h>
#include <ucontext.h>
#include <unistd.h>

#if defined(__amd64__)
#define BAD 0x0000800000000000UL
#define PC(uc) ((uc).uc_mcontext.mc_rip)
#elif defined(__aarch64__)
#define BAD 0x0001000000000000UL
#define PC(uc) ((uc).uc_mcontext.mc_gpregs.gp_elr)
#endif

static void caught(int sig) { (void)sig; _exit(7); }

static void jump(void) {
	ucontext_t uc;
	if (getcontext(&uc)) _exit(1);
	PC(uc) = BAD;
	setcontext(&uc);
	_exit(2);
}

/* The child's status: its signal if it died of one, else minus its exit code minus 1. */
static int run(void (*f)(void)) {
	int st;
	pid_t pid = fork();
	if (pid < 0) { perror("fork"); return -100; }
	if (pid == 0) { f(); _exit(3); }
	if (waitpid(pid, &st, 0) != pid) { perror("waitpid"); return -100; }
	return WIFSIGNALED(st) ? WTERMSIG(st) : -WEXITSTATUS(st) - 1;
}

static void handled(void) {
	signal(SIGBUS, caught);
	signal(SIGSEGV, caught);
	jump();
}

#if defined(__amd64__)
static int mapped = 1;
static void top(void) {
	unsigned char *p = mmap((void *)0x7ffffffff000UL, 4096, PROT_READ | PROT_WRITE,
	    MAP_FIXED | MAP_EXCL | MAP_ANON | MAP_PRIVATE, -1, 0);
	if (p == MAP_FAILED) _exit(9);
	p[4094] = 0x0f; /* syscall */
	p[4095] = 0x05;
	if (mprotect(p, 4096, PROT_READ | PROT_EXEC)) _exit(4);
	__asm__ volatile("jmp *%%rcx" : : "a"((long)SYS_getpid), "c"(p + 4094));
	_exit(5);
}
#endif

int main(void) {
	int r = run(jump);
	if (r != SIGBUS && r != SIGSEGV) { printf("badrip: setcontext: %d\n", r); return 1; }
	r = run(handled);
	if (r != -8) { printf("badrip: with a handler: %d\n", r); return 1; }
#if defined(__amd64__)
	r = run(top);
	if (r == -10) mapped = 0;
	else if (r != SIGBUS && r != SIGSEGV) { printf("badrip: syscall at the top: %d\n", r); return 1; }
	printf("badrip: ok (the top page %s)\n", mapped ? "maps" : "does not map");
#else
	puts("badrip: ok");
#endif
	return 0;
}
