/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * nice: a process's nice value changes the priority the time-sharing scheduler gives its
 * threads. Reads the user priority (`ki_pri.pri_user`) of this process through `kern.proc.pid`
 * at nice 0, at 10 and at 20 (raising the value needs no privilege), and of a child that
 * inherited nice 20. Higher nice means a worse (numerically larger) priority.
 *
 * Runs on FreeBSD too. Exits 0 on success; prints what failed otherwise.
 */

#include <sys/types.h>
#include <sys/param.h>
#include <sys/resource.h>
#include <sys/sysctl.h>
#include <sys/user.h>
#include <sys/wait.h>

#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int failed;

#define	CHECK(cond, ...) do {						\
	if (!(cond)) {							\
		printf("nice: line %d: %s: ", __LINE__, #cond);		\
		printf(__VA_ARGS__);					\
		printf("\n");						\
		failed = 1;						\
	}								\
} while (0)

static int
user_priority(pid_t pid)
{
	int mib[4] = { CTL_KERN, KERN_PROC, KERN_PROC_PID, pid };
	struct kinfo_proc kp;
	size_t len = sizeof(kp);

	if (sysctl(mib, 4, &kp, &len, NULL, 0) != 0 || len != sizeof(kp))
		return (-1);
	return (kp.ki_pri.pri_user);
}

int
main(void)
{
	int p0, p10, p20, pc;
	pid_t child;

	p0 = user_priority(getpid());
	CHECK(p0 > 0, "priority at nice 0: %d", p0);
	CHECK(setpriority(PRIO_PROCESS, 0, 10) == 0, "setpriority 10: %s", strerror(errno));
	CHECK(getpriority(PRIO_PROCESS, 0) == 10, "getpriority");
	p10 = user_priority(getpid());
	CHECK(setpriority(PRIO_PROCESS, 0, 20) == 0, "setpriority 20: %s", strerror(errno));
	p20 = user_priority(getpid());
	CHECK(p0 < p10 && p10 < p20, "priorities %d, %d, %d do not rise with nice", p0, p10, p20);

	child = fork();
	if (child == 0) {
		int p = user_priority(getpid());

		_exit(p > p0 ? 0 : 1);
	}
	CHECK(child > 0, "fork: %s", strerror(errno));
	pc = 0;
	CHECK(waitpid(child, &pc, 0) == child && WIFEXITED(pc) && WEXITSTATUS(pc) == 0,
	    "the child's priority did not follow its inherited nice 20 (status %#x)", pc);

	if (failed)
		return (1);
	printf("nice: ok\n");
	return (0);
}
