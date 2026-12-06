/*-
 * SPDX-License-Identifier: BSD-2-Clause
 *
 * kbench: the FreeBSD side of AbyssBSD's in-kernel benchmarks.
 *
 * Test code. It runs only on FreeBSD, as the baseline that AbyssBSD's
 * kernel/src/bench.rs is compared against. Both follow the workload
 * specification in tests/perf/README.md; change them together.
 *
 *	kldload ./kbench.ko && sysctl debug.kbench.run=p2
 */

#include <sys/param.h>
#include <sys/systm.h>
#include <sys/callout.h>
#include <sys/kernel.h>
#include <sys/kthread.h>
#include <sys/lock.h>
#include <sys/malloc.h>
#include <sys/module.h>
#include <sys/mutex.h>
#include <sys/priority.h>
#include <sys/proc.h>
#include <sys/resourcevar.h>
#include <sys/rwlock.h>
#include <sys/sched.h>
#include <sys/smp.h>
#include <sys/sx.h>
#include <sys/sysctl.h>
#include <sys/timeet.h>
#include <sys/bio.h>
#include <sys/bus.h>
#include <sys/conf.h>
#include <sys/cons.h>

#include <machine/bus.h>

#include <geom/geom.h>

#include <contrib/dev/acpica/include/acpi.h>

#include "kb_ssdt.h"

#include <vm/vm.h>
#include <vm/pmap.h>
#include <vm/vm_extern.h>
#include <vm/vm_page.h>

#include <machine/atomic.h>
#include <machine/cpufunc.h>
#if defined(__amd64__)
#include <machine/clock.h>		/* tsc_freq */
#elif defined(__aarch64__)
#include <machine/armreg.h>		/* READ_SPECIALREG */
#endif

MALLOC_DEFINE(M_KBENCH, "kbench", "kbench benchmark buffers");

#define	KB_MAXT		8
#define	KB_ROUNDS	3	/* rounds per throughput benchmark; median */
#define	KB_NCPU		8
#define	KB_LAT_CALLOUT	1000
#define	KB_LAT_WAKEUP	10000
#define	KB_MISS_OBJS	4096
#define	KB_MISS_PAGES	1024

/*
 * The CPU counter (tests/perf/README.md): the TSC on amd64, the generic
 * timer's virtual count on arm64, as AbyssBSD's side reads them.
 */
#if defined(__amd64__)
#define	kb_ticks()	rdtsc()
#define	kb_freq		tsc_freq
#elif defined(__aarch64__)
static uint64_t kb_freq;

static inline uint64_t
kb_ticks(void)
{
	uint64_t v;

	__asm __volatile("isb\n\tmrs %0, cntvct_el0" : "=r" (v));
	return (v);
}
#else
#error "kbench: no CPU counter for this architecture"
#endif

static uint64_t
tsc_ns(uint64_t t)
{
	/* No 128-bit division in the kernel; this cannot overflow. */
	return (t / kb_freq * 1000000000 +
	    t % kb_freq * 1000000000 / kb_freq);
}

/* One benchmark run: workers, start/stop flags, and per-worker results. */
struct kb_run;
typedef void kb_body_t(struct kb_run *, int);

struct kb_slot {
	uint64_t	ops;
	char		pad[CACHE_LINE_SIZE - sizeof(uint64_t)];
} __aligned(CACHE_LINE_SIZE);

struct kb_run {
	kb_body_t	*body;
	int		nthreads;
	int		cpus[KB_MAXT];
	volatile int	ready;
	volatile int	go;
	volatile int	stop;
	volatile int	done;
	struct kb_slot	slot[KB_MAXT];
};

struct kb_arg {
	struct kb_run	*run;
	int		idx;
};

static struct kb_arg kb_args[KB_MAXT];
static struct mtx kb_go_mtx;

/*
 * debug.kbench.cpus, "c,w1,w2,...", as AbyssBSD's abyss.bench.cpus
 * (tests/perf/README.md, "Settings"): the coordinator's CPU, then the
 * workers'. The suite's CPU 0 is `c`, and its CPU i >= 1 is entry i - 1 of
 * the workers' list (modulo its length); empty, CPU i is CPU i. A
 * benchmark with more workers than the list has CPUs is left out
 * (kb_fits): a kernel-priority thread is not time-sliced, so two on one
 * CPU would measure that.
 */
static char kb_cpulist[64];

/*
 * debug.kbench.nvme, the NVMe namespace p3 reads, as AbyssBSD's
 * abyss.bench.nvme. The default, nda0, is the benchmark disk of the bhyve
 * guests; a machine names the one it may read.
 */
static char kb_nvme[16] = "nda0";

/* The list's CPUs into `ids`; how many (0 for none, or a bad list). */
static int
kb_cpus(int *ids)
{
	int n = 0;
	char *p = kb_cpulist, *end;

	while (*p != '\0' && n < MAXCPU) {
		long v = strtol(p, &end, 10);

		if (end == p || v < 0 || v > mp_maxid || CPU_ABSENT(v))
			return (0);
		ids[n++] = (int)v;
		p = *end == ',' ? end + 1 : end;
	}
	return (n < 2 ? 0 : n);
}

/* Whether debug.kbench.cpus holds a usable list. */
static bool
kb_cpus_listed(void)
{
	int ids[MAXCPU];

	return (kb_cpus(ids) != 0);
}

static int
kb_cpu(int i)
{
	int ids[MAXCPU], n = kb_cpus(ids);

	if (n == 0)
		return (i);
	return (i == 0 ? ids[0] : ids[1 + (i - 1) % (n - 1)]);
}

/* Whether `nthreads` workers each have a CPU of their own. */
static bool
kb_fits(int nthreads)
{
	int ids[MAXCPU], n = kb_cpus(ids);

	return (n == 0 || nthreads <= n - 1);
}

static void
kb_bind(int cpu)
{
	thread_lock(curthread);
	sched_prio(curthread, PRI_MIN_KERN);
	sched_bind(curthread, kb_cpu(cpu));
	thread_unlock(curthread);
}

static void
kb_worker(void *arg)
{
	struct kb_arg *a = arg;
	struct kb_run *r = a->run;

	kb_bind(r->cpus[a->idx]);
	/*
	 * Sleep until the start: kernel-priority threads are not time-sliced,
	 * so a spinning worker would keep another bound to its CPU from ever
	 * checking in.
	 */
	mtx_lock(&kb_go_mtx);
	r->ready++;
	while (r->go == 0)
		mtx_sleep(__DEVOLATILE(void *, &r->go), &kb_go_mtx, 0, "kbgo", 0);
	mtx_unlock(&kb_go_mtx);
	r->body(r, a->idx);
	atomic_add_rel_int(&r->done, 1);
	kthread_exit();
}

/* Default placement: worker i on CPU (i + 1) mod 8. */
static void
kb_default_cpus(struct kb_run *r)
{
	for (int i = 0; i < r->nthreads; i++)
		/*
		 * With a CPU list, worker i is the list's worker i: the
		 * wrap at KB_NCPU would put worker 7 on the coordinator's CPU.
		 */
		r->cpus[i] = kb_cpus_listed() ? i + 1 : (i + 1) % KB_NCPU;
}

/*
 * Starts the workers, lets them run for `ms` milliseconds (0: until they
 * finish by themselves), and returns the elapsed TSC ticks between go and
 * stop.
 */
static uint64_t
kb_launch(struct kb_run *r, int ms)
{
	struct thread *td;
	uint64_t t0, t1;

	r->ready = r->go = r->stop = r->done = 0;
	for (int i = 0; i < r->nthreads; i++) {
		r->slot[i].ops = 0;
		kb_args[i].run = r;
		kb_args[i].idx = i;
		if (kthread_add(kb_worker, &kb_args[i], NULL, &td, 0, 0,
		    "kbench%d", i) != 0)
			panic("kbench: kthread_add");
	}
	for (;;) {
		mtx_lock(&kb_go_mtx);
		if (r->ready == r->nthreads)
			break;
		mtx_unlock(&kb_go_mtx);
		pause("kbrdy", 1);
	}
	t0 = kb_ticks();
	r->go = 1;
	wakeup(__DEVOLATILE(void *, &r->go));
	mtx_unlock(&kb_go_mtx);
	if (ms > 0) {
		pause("kbrun", ms * hz / 1000);
		atomic_store_rel_int(&r->stop, 1);
		t1 = kb_ticks();
	}
	while (atomic_load_acq_int(&r->done) < r->nthreads)
		pause("kbdone", 1);
	if (ms == 0)
		t1 = kb_ticks();
	return (t1 - t0);
}

/* One round's result: thousandths of a nanosecond per operation. */
static uint64_t
kb_milli_per_op(struct kb_run *r, uint64_t ticks)
{
	uint64_t ops = 0;

	for (int i = 0; i < r->nthreads; i++)
		ops += r->slot[i].ops;
	if (ops == 0)
		ops = 1;
	return (tsc_ns(ticks) * 1000 / ops);
}

static int kb_cmp(const void *, const void *);

/* Runs KB_ROUNDS rounds of `r` and reports the median. */
static void
kb_report_median(const char *name, struct kb_run *r)
{
	uint64_t m[KB_ROUNDS], milli;

	for (int i = 0; i < KB_ROUNDS; i++)
		m[i] = kb_milli_per_op(r, kb_launch(r, 1000));
	qsort(m, KB_ROUNDS, sizeof(m[0]), kb_cmp);
	milli = m[KB_ROUNDS / 2];
	printf("kbench %s %ju.%03ju ns/op\n", name, (uintmax_t)(milli / 1000),
	    (uintmax_t)(milli % 1000));
}

static int
kb_cmp(const void *a, const void *b)
{
	uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;

	return (x < y ? -1 : x > y);
}

static void
kb_report_lat(const char *name, uint64_t *ns, int n)
{
	qsort(ns, n, sizeof(*ns), kb_cmp);
	printf("kbench %s.p50 %ju ns\n", name, (uintmax_t)ns[n / 2]);
	printf("kbench %s.p99 %ju ns\n", name, (uintmax_t)ns[n * 99 / 100]);
}

static int
kb_stopped(struct kb_run *r)
{
	return (atomic_load_acq_int(&r->stop));
}

/* Throughput benchmarks over T workers in the default placement. */
static void
kb_throughput(const char *name, kb_body_t *body, int nthreads)
{
	static struct kb_run r;

	if (!kb_fits(nthreads))
		return;
	r.body = body;
	r.nthreads = nthreads;
	kb_default_cpus(&r);
	kb_report_median(name, &r);
}

/* Locks. */

/*
 * Lock benchmarks run on KB_PLACEMENTS lock sets, each in its own page,
 * and report the mean: a contended lock's cost depends on where its cache
 * line lives (its L3 slice), by up to 2x on the build server.
 */
#define	KB_PLACEMENTS	8
#define	KB_PLACEMENT_MS	250

struct kb_lockset {
	struct mtx	m;
	uint64_t	mc;
	struct rwlock	rw;
	uint64_t	rwc;
	struct sx	sx;
	uint64_t	sxc;
};

static struct kb_lockset *kb_sets[KB_PLACEMENTS];
static struct kb_lockset *kb_ls;	/* the set in use */
static struct mtx kb_mtx;		/* for ctxsw and wakeup */

static void
kb_mtx_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		mtx_lock(&kb_ls->m);
		kb_ls->mc++;
		mtx_unlock(&kb_ls->m);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_rw_rd_body(struct kb_run *r, int idx)
{
	uint64_t n = 0, sink = 0;

	while (!kb_stopped(r)) {
		rw_rlock(&kb_ls->rw);
		sink += *(volatile uint64_t *)&kb_ls->rwc;
		rw_runlock(&kb_ls->rw);
		n++;
	}
	r->slot[idx].ops = n + (sink & 0);
}

static void
kb_rw_wr_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		rw_wlock(&kb_ls->rw);
		kb_ls->rwc++;
		rw_wunlock(&kb_ls->rw);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_sx_rd_body(struct kb_run *r, int idx)
{
	uint64_t n = 0, sink = 0;

	while (!kb_stopped(r)) {
		sx_slock(&kb_ls->sx);
		sink += *(volatile uint64_t *)&kb_ls->sxc;
		sx_sunlock(&kb_ls->sx);
		n++;
	}
	r->slot[idx].ops = n + (sink & 0);
}

static void
kb_sx_wr_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		sx_xlock(&kb_ls->sx);
		kb_ls->sxc++;
		sx_xunlock(&kb_ls->sx);
		n++;
	}
	r->slot[idx].ops = n;
}

/* A lock benchmark: the mean over the lock placements. */
static void
kb_lock_throughput(const char *name, kb_body_t *body, int nthreads)
{
	static struct kb_run r;
	uint64_t sum = 0, milli;

	if (!kb_fits(nthreads))
		return;
	r.body = body;
	r.nthreads = nthreads;
	kb_default_cpus(&r);
	for (int i = 0; i < KB_PLACEMENTS; i++) {
		kb_ls = kb_sets[i];
		sum += kb_milli_per_op(&r, kb_launch(&r, KB_PLACEMENT_MS));
	}
	milli = sum / KB_PLACEMENTS;
	printf("kbench %s %ju.%03ju ns/op\n", name, (uintmax_t)(milli / 1000),
	    (uintmax_t)(milli % 1000));
}

/* Allocators. */

static void
kb_malloc_hit_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		free(malloc(256, M_KBENCH, M_WAITOK), M_KBENCH);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_malloc_miss_body(struct kb_run *r, int idx)
{
	void **p;
	uint64_t n = 0;

	p = malloc(KB_MISS_OBJS * sizeof(*p), M_KBENCH, M_WAITOK);
	while (!kb_stopped(r)) {
		for (int i = 0; i < KB_MISS_OBJS; i++)
			p[i] = malloc(256, M_KBENCH, M_WAITOK);
		for (int i = 0; i < KB_MISS_OBJS; i++)
			free(p[i], M_KBENCH);
		n += KB_MISS_OBJS;
	}
	free(p, M_KBENCH);
	r->slot[idx].ops = n;
}

static void
kb_page_hit_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		vm_page_free(vm_page_alloc_noobj(VM_ALLOC_WAITOK));
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_page_miss_body(struct kb_run *r, int idx)
{
	vm_page_t *m;
	uint64_t n = 0;

	m = malloc(KB_MISS_PAGES * sizeof(*m), M_KBENCH, M_WAITOK);
	while (!kb_stopped(r)) {
		for (int i = 0; i < KB_MISS_PAGES; i++)
			m[i] = vm_page_alloc_noobj(VM_ALLOC_WAITOK);
		for (int i = 0; i < KB_MISS_PAGES; i++)
			vm_page_free(m[i]);
		n += KB_MISS_PAGES;
	}
	free(m, M_KBENCH);
	r->slot[idx].ops = n;
}

/* Context switches: strict alternation between two workers. */

static volatile int kb_turn;

static void
kb_ctxsw_body(struct kb_run *r, int idx)
{
	int other = 1 - idx;
	uint64_t n = 0;

	for (;;) {
		mtx_lock(&kb_mtx);
		while (kb_turn != idx && !kb_stopped(r))
			mtx_sleep(__DEVOLATILE(void *, &kb_turn), &kb_mtx, 0,
			    "kbcs", 0);
		kb_turn = other;
		if (kb_stopped(r)) {
			wakeup(__DEVOLATILE(void *, &kb_turn));
			mtx_unlock(&kb_mtx);
			break;
		}
		n++;
		wakeup_one(__DEVOLATILE(void *, &kb_turn));
		mtx_unlock(&kb_mtx);
	}
	r->slot[idx].ops = n;
}

static void
kb_ctxsw(const char *name, int cpu0, int cpu1)
{
	static struct kb_run r;

	kb_turn = 0;
	r.body = kb_ctxsw_body;
	r.nthreads = 2;
	r.cpus[0] = cpu0;
	r.cpus[1] = cpu1;
	kb_report_median(name, &r);
}

/* Callouts. */

static struct callout kb_callout;
static struct mtx kb_spin;
static volatile int kb_fired;
static volatile uint64_t kb_fire_tsc;

static void
kb_nop_callout(void *arg __unused)
{
}

static void
kb_armcancel_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		callout_reset_sbt(&kb_callout, SBT_1S, 0, kb_nop_callout, NULL,
		    0);
		callout_stop(&kb_callout);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_fire(void *arg __unused)
{
	kb_fire_tsc = kb_ticks();
	mtx_lock_spin(&kb_spin);
	kb_fired = 1;
	wakeup(__DEVOLATILE(void *, &kb_fired));
	mtx_unlock_spin(&kb_spin);
}

static uint64_t *kb_samples;

/* The callout latency's interval and sample count (suite "callout"). */
static int kb_iv_us = 1000;
static int kb_iv_n = KB_LAT_CALLOUT;

static void
kb_callout_lat_body(struct kb_run *r __unused, int idx __unused)
{
	uint64_t one_ms = kb_freq / 1000 * kb_iv_us / 1000;

	for (int i = 0; i < kb_iv_n; i++) {
		uint64_t t0;
		sbintime_t s0;

		mtx_lock_spin(&kb_spin);
		kb_fired = 0;
		t0 = kb_ticks();
		s0 = sbinuptime();
		callout_reset_sbt_on(&kb_callout, s0 + kb_iv_us * SBT_1US, 0,
		    kb_fire,
		    NULL, curcpu, C_ABSOLUTE | C_DIRECT_EXEC);
		while (!kb_fired)
			msleep_spin(__DEVOLATILE(void *, &kb_fired), &kb_spin,
			    "kbco", 0);
		mtx_unlock_spin(&kb_spin);
		kb_samples[i] = tsc_ns(kb_fire_tsc - t0 > one_ms ?
		    kb_fire_tsc - t0 - one_ms : 0);
	}
}

/* Wakeup latency. */

static volatile int kb_asleep;
static volatile uint64_t kb_seq;
static volatile uint64_t kb_wake_tsc;

static void
kb_wakeup_body(struct kb_run *r __unused, int idx)
{
	if (idx == 0) {
		/* Sleeper. */
		for (int i = 0; i < KB_LAT_WAKEUP; i++) {
			uint64_t t1;

			mtx_lock(&kb_mtx);
			kb_asleep = i + 1;
			while (kb_seq == (uint64_t)i)
				mtx_sleep(__DEVOLATILE(void *, &kb_seq),
				    &kb_mtx, 0, "kbwl", 0);
			t1 = kb_ticks();
			mtx_unlock(&kb_mtx);
			kb_samples[i] = tsc_ns(t1 - kb_wake_tsc);
		}
	} else {
		/* Waker. */
		uint64_t spin = kb_freq / 20000;	/* 50 us */

		for (int i = 0; i < KB_LAT_WAKEUP; i++) {
			uint64_t t;

			/* The sleeper announces each iteration it sleeps for. */
			while (atomic_load_acq_int(&kb_asleep) != i + 1)
				cpu_spinwait();
			t = kb_ticks();
			while (kb_ticks() - t < spin)
				cpu_spinwait();
			mtx_lock(&kb_mtx);
			kb_wake_tsc = kb_ticks();
			kb_seq = i + 1;
			wakeup(__DEVOLATILE(void *, &kb_seq));
			mtx_unlock(&kb_mtx);
		}
	}
}

/* IPIs and TLB shootdowns. */

static void
kb_ipi_nop(void *arg __unused)
{
}

static void
kb_ipi_body(struct kb_run *r, int idx)
{
	cpuset_t map;
	uint64_t n = 0;

	CPU_SETOF(kb_cpu(2), &map);
	while (!kb_stopped(r)) {
		smp_rendezvous_cpus(map, smp_no_rendezvous_barrier, kb_ipi_nop,
		    smp_no_rendezvous_barrier, NULL);
		n++;
	}
	r->slot[idx].ops = n;
}

/* What kva_alloc returns: vm_offset_t in 15.1, a pointer in 16. */
static __typeof(kva_alloc(PAGE_SIZE)) kb_va;

/*
 * Invalidates kernel page `va` on every CPU: amd64's pmap_invalidate_page
 * (an IPI to each), arm64's broadcast TLBI, as its pmap_s1_invalidate_page
 * does it for the kernel pmap (that one is not exported).
 */
static void
kb_invalidate(vm_offset_t va)
{
#if defined(__amd64__)
	pmap_invalidate_page(kernel_pmap, va);
#elif defined(__aarch64__)
	__asm __volatile(
	    "dsb ishst\n\t"
	    "tlbi vaae1is, %0\n\t"
	    "dsb ish\n\t"
	    "isb" : : "r" (va >> PAGE_SHIFT) : "memory");
#endif
}

static void
kb_tlb_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;

	while (!kb_stopped(r)) {
		kb_invalidate((vm_offset_t)kb_va);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_suite_p2(void)
{
	static const int threads[] = { 1, 2, 4, 8 };
	static struct kb_run r;
	char name[32];
	vm_page_t m;

	kb_ctxsw("ctxsw.same", 1, 1);
	kb_ctxsw("ctxsw.cross", 1, 2);

	for (int i = 0; i < nitems(threads); i++) {
		int t = threads[i];

		snprintf(name, sizeof(name), "mtx.t%d", t);
		kb_lock_throughput(name, kb_mtx_body, t);
		snprintf(name, sizeof(name), "rw.rd.t%d", t);
		kb_lock_throughput(name, kb_rw_rd_body, t);
		snprintf(name, sizeof(name), "rw.wr.t%d", t);
		kb_lock_throughput(name, kb_rw_wr_body, t);
		snprintf(name, sizeof(name), "sx.rd.t%d", t);
		kb_lock_throughput(name, kb_sx_rd_body, t);
		snprintf(name, sizeof(name), "sx.wr.t%d", t);
		kb_lock_throughput(name, kb_sx_wr_body, t);
	}

	kb_throughput("malloc.hit.t1", kb_malloc_hit_body, 1);
	kb_throughput("malloc.hit.t8", kb_malloc_hit_body, 8);
	kb_throughput("malloc.miss.t1", kb_malloc_miss_body, 1);
	kb_throughput("malloc.miss.t8", kb_malloc_miss_body, 8);
	kb_throughput("page.hit.t1", kb_page_hit_body, 1);
	kb_throughput("page.hit.t8", kb_page_hit_body, 8);
	kb_throughput("page.miss.t1", kb_page_miss_body, 1);

	kb_throughput("callout.armcancel", kb_armcancel_body, 1);

	kb_samples = malloc(KB_LAT_WAKEUP * sizeof(*kb_samples), M_KBENCH,
	    M_WAITOK | M_ZERO);
	r.body = kb_callout_lat_body;
	r.nthreads = 1;
	kb_default_cpus(&r);
	kb_launch(&r, 0);
	kb_report_lat("callout.latency", kb_samples, KB_LAT_CALLOUT);

	kb_asleep = 0;
	kb_seq = 0;
	r.body = kb_wakeup_body;
	r.nthreads = 2;
	r.cpus[0] = 1;
	r.cpus[1] = 2;
	kb_launch(&r, 0);
	kb_report_lat("wakeup.latency", kb_samples, KB_LAT_WAKEUP);
	free(kb_samples, M_KBENCH);

	kb_throughput("ipi.rtt", kb_ipi_body, 1);

	m = vm_page_alloc_noobj(VM_ALLOC_WAITOK | VM_ALLOC_WIRED);
	kb_va = kva_alloc(PAGE_SIZE);
	pmap_qenter(kb_va, &m, 1);
	kb_throughput("tlb.shootdown", kb_tlb_body, 1);
	pmap_qremove(kb_va, 1);
	kva_free(kb_va, PAGE_SIZE);
	vm_page_unwire_noq(m);
	vm_page_free(m);
}

/*
 * Suite p3: block reads through GEOM, and AML evaluation.
 */
#define	KB_BLK_RANGE	(16 << 20)
#define	KB_BLK_LAT	10000
#define	KB_QD		32
#define	KB_SEQ		(128 << 10)

static void
kb_orphan(struct g_consumer *cp __unused)
{
}

static struct g_class kb_class = {
	.name = "KBENCH",
	.version = G_VERSION,
	.orphan = kb_orphan,
};

static struct g_consumer *kb_cp;
static off_t kb_range;
static uint64_t kb_seed;

static uint64_t
kb_rand(void)
{
	kb_seed ^= kb_seed << 13;
	kb_seed ^= kb_seed >> 7;
	kb_seed ^= kb_seed << 17;
	return (kb_seed);
}

static off_t
kb_rand_off(void)
{
	return ((off_t)(kb_rand() % (kb_range / 4096)) * 4096);
}

/* Opens provider `name` for reading; 0 on success. */
static int
kb_open(const char *name)
{
	struct g_provider *pp;
	struct g_geom *gp;
	int error;

	g_topology_lock();
	pp = g_provider_by_name(name);
	if (pp == NULL) {
		g_topology_unlock();
		return (ENXIO);
	}
	gp = g_new_geomf(&kb_class, "kbench.%s", name);
	kb_cp = g_new_consumer(gp);
	/* Direct dispatch both ways, as g_vfs and geom_dev consumers use. */
	kb_cp->flags |= G_CF_DIRECT_SEND | G_CF_DIRECT_RECEIVE;
	error = g_attach(kb_cp, pp);
	if (error == 0)
		error = g_access(kb_cp, 1, 0, 0);
	kb_range = MIN(pp->mediasize, KB_BLK_RANGE);
	g_topology_unlock();
	kb_seed = 1;
	return (error);
}

static void
kb_close(void)
{
	struct g_geom *gp = kb_cp->geom;

	g_topology_lock();
	g_access(kb_cp, -1, 0, 0);
	g_detach(kb_cp);
	g_destroy_consumer(kb_cp);
	g_destroy_geom(gp);
	g_topology_unlock();
}

static void
kb_read_sync(void *buf, off_t off, int len)
{
	struct bio *bp = g_alloc_bio();

	bp->bio_cmd = BIO_READ;
	bp->bio_offset = off;
	bp->bio_length = len;
	bp->bio_data = buf;
	g_io_request(bp, kb_cp);
	if (biowait(bp, "kbrd") != 0)
		panic("kbench: read of %d bytes at %jd failed: error %d", len,
		    (intmax_t)off, bp->bio_error);
	g_destroy_bio(bp);
}

static uint64_t *kb_starts;

/*
 * Diagnostics for a latency run (not compared): the tail, and how often
 * samples over 3x the median come (periodic ones point at a timer).
 */
static void
kb_tail(const char *name, const uint64_t *ns, const uint64_t *starts, int n)
{
	uint64_t *s = malloc(n * sizeof(*s), M_KBENCH, M_WAITOK);
	uint64_t *gaps = malloc(n * sizeof(*gaps), M_KBENCH, M_WAITOK);
	uint64_t p50, last = 0;
	int over = 0, ngaps = 0;

	memcpy(s, ns, n * sizeof(*s));
	qsort(s, n, sizeof(*s), kb_cmp);
	p50 = s[n / 2];
	for (int i = 0; i < n; i++) {
		if (ns[i] <= 3 * p50)
			continue;
		if (over++ > 0)
			gaps[ngaps++] = starts[i] - last;
		last = starts[i];
	}
	qsort(gaps, ngaps, sizeof(*gaps), kb_cmp);
	printf("kbench: tail %s p50 %ju p90 %ju p999 %ju max %ju over3x %d "
	    "gap %ju ns\n", name, (uintmax_t)p50, (uintmax_t)s[n * 9 / 10],
	    (uintmax_t)s[n * 999 / 1000], (uintmax_t)s[n - 1], over,
	    (uintmax_t)(ngaps > 0 ? gaps[ngaps / 2] : 0));
	free(gaps, M_KBENCH);
	free(s, M_KBENCH);
}

static void
kb_qd1_body(struct kb_run *r __unused, int idx __unused)
{
	void *buf = malloc(4096, M_KBENCH, M_WAITOK);
	uint64_t base = kb_ticks();

	for (int i = 0; i < KB_BLK_LAT; i++) {
		off_t off = kb_rand_off();
		uint64_t t0 = kb_ticks();

		kb_starts[i] = tsc_ns(t0 - base);

		kb_read_sync(buf, off, 4096);
		kb_samples[i] = tsc_ns(kb_ticks() - t0);
	}
	free(buf, M_KBENCH);
}

/*
 * QD32: each completion hands its bio to the worker, which issues the next
 * read until the stop. With direct dispatch the completion runs in the
 * driver's interrupt thread, and resubmitting there never lets it sleep;
 * AbyssBSD's bench takes the same one hop.
 */
static struct kb_run *kb_qd_run;
static struct mtx kb_qd_mtx;
static struct bio_queue_head kb_qd_q;
static int kb_inflight;

static void
kb_qd_done(struct bio *bp)
{
	if (bp->bio_error != 0)
		panic("kbench: read failed");
	mtx_lock(&kb_qd_mtx);
	kb_qd_run->slot[0].ops++;
	bioq_insert_tail(&kb_qd_q, bp);
	wakeup(&kb_qd_q);
	mtx_unlock(&kb_qd_mtx);
}

static void
kb_qd_issue(struct bio *bp, void *buf, off_t off)
{
	g_reset_bio(bp);
	bp->bio_cmd = BIO_READ;
	bp->bio_offset = off;
	bp->bio_length = 4096;
	bp->bio_data = buf;
	bp->bio_done = kb_qd_done;
	g_io_request(bp, kb_cp);
}

static void
kb_qd32_body(struct kb_run *r, int idx __unused)
{
	struct bio *bp;
	off_t off;

	kb_qd_run = r;
	bioq_init(&kb_qd_q);
	kb_inflight = KB_QD;
	for (int i = 0; i < KB_QD; i++) {
		mtx_lock(&kb_qd_mtx);
		off = kb_rand_off();
		mtx_unlock(&kb_qd_mtx);
		kb_qd_issue(g_alloc_bio(), malloc(4096, M_KBENCH, M_WAITOK),
		    off);
	}
	mtx_lock(&kb_qd_mtx);
	while (kb_inflight > 0) {
		bp = bioq_takefirst(&kb_qd_q);
		if (bp == NULL) {
			mtx_sleep(&kb_qd_q, &kb_qd_mtx, 0, "kbqd", 0);
			continue;
		}
		if (kb_stopped(r)) {
			kb_inflight--;
			mtx_unlock(&kb_qd_mtx);
			free(bp->bio_data, M_KBENCH);
			g_destroy_bio(bp);
		} else {
			off = kb_rand_off();
			mtx_unlock(&kb_qd_mtx);
			kb_qd_issue(bp, bp->bio_data, off);
		}
		mtx_lock(&kb_qd_mtx);
	}
	mtx_unlock(&kb_qd_mtx);
}

static void
kb_seq_body(struct kb_run *r, int idx)
{
	void *buf = malloc(KB_SEQ, M_KBENCH, M_WAITOK);
	off_t off = 0;

	while (!kb_stopped(r)) {
		kb_read_sync(buf, off, KB_SEQ);
		off = (off + KB_SEQ) % kb_range;
		r->slot[idx].ops++;
	}
	free(buf, M_KBENCH);
}

static void
kb_blk(const char *dev, const char *name)
{
	static struct kb_run r;
	char n[32];

	if (kb_open(dev) != 0) {
		printf("kbench: no disk %s\n", dev);
		return;
	}
	r.nthreads = 1;
	kb_default_cpus(&r);
	kb_samples = malloc(KB_BLK_LAT * sizeof(*kb_samples), M_KBENCH,
	    M_WAITOK | M_ZERO);
	kb_starts = malloc(KB_BLK_LAT * sizeof(*kb_starts), M_KBENCH,
	    M_WAITOK | M_ZERO);
	r.body = kb_qd1_body;
	kb_launch(&r, 0);
	snprintf(n, sizeof(n), "blk.%s.qd1", name);
	kb_tail(n, kb_samples, kb_starts, KB_BLK_LAT);
	free(kb_starts, M_KBENCH);
	kb_report_lat(n, kb_samples, KB_BLK_LAT);
	free(kb_samples, M_KBENCH);
	r.body = kb_qd32_body;
	snprintf(n, sizeof(n), "blk.%s.qd32", name);
	kb_report_median(n, &r);
	r.body = kb_seq_body;
	snprintf(n, sizeof(n), "blk.%s.seq", name);
	kb_report_median(n, &r);
	kb_close();
}

static ACPI_STATUS
kb_aml_one(ACPI_HANDLE h, UINT32 level __unused, void *ctx, void **ret __unused)
{
	ACPI_BUFFER buf = { ACPI_ALLOCATE_BUFFER, NULL };
	int *n = ctx;

	if (ACPI_SUCCESS(AcpiEvaluateObjectTyped(h, "_STA", NULL, &buf,
	    ACPI_TYPE_INTEGER)))
		AcpiOsFree(buf.Pointer);
	buf.Length = ACPI_ALLOCATE_BUFFER;
	buf.Pointer = NULL;
	if (ACPI_SUCCESS(AcpiGetCurrentResources(h, &buf)))
		AcpiOsFree(buf.Pointer);
	(*n)++;
	return (AE_OK);
}

static ACPI_STATUS
kb_aml_count(ACPI_HANDLE h __unused, UINT32 level __unused, void *ctx,
    void **ret __unused)
{
	(*(int *)ctx)++;
	return (AE_OK);
}

static void
kb_aml(void)
{
	uint64_t m[KB_ROUNDS], milli;

	for (int i = 0; i < KB_ROUNDS; i++) {
		int n = 0;
		uint64_t t0 = kb_ticks();

		AcpiWalkNamespace(ACPI_TYPE_DEVICE, ACPI_ROOT_OBJECT, 100,
		    kb_aml_one, NULL, &n, NULL);
		m[i] = tsc_ns(kb_ticks() - t0) * 1000 / MAX(n, 1);
	}
	qsort(m, KB_ROUNDS, sizeof(m[0]), kb_cmp);
	milli = m[KB_ROUNDS / 2];
	{
		int n = 0;

		AcpiWalkNamespace(ACPI_TYPE_DEVICE, ACPI_ROOT_OBJECT, 100,
		    kb_aml_count, NULL, &n, NULL);
		printf("kbench: aml devices %d\n", n);
	}
	printf("kbench aml.sta_crs %ju.%03ju ns/op\n",
	    (uintmax_t)(milli / 1000), (uintmax_t)(milli % 1000));
}

/* DMA: load, sync for a read, and unload one page-aligned 4 KiB buffer. */
static bus_dma_tag_t kb_dtag;
static bus_dmamap_t kb_dmap;
static void *kb_dbuf;

static void
kb_dma_cb(void *arg, bus_dma_segment_t *segs, int nseg, int error)
{
	if (error != 0 || nseg != 1)
		panic("kbench: dma load: error %d, %d segments", error, nseg);
	*(bus_addr_t *)arg = segs[0].ds_addr;
}

static void
kb_dma_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;
	bus_addr_t pa;

	while (!kb_stopped(r)) {
		if (bus_dmamap_load(kb_dtag, kb_dmap, kb_dbuf, PAGE_SIZE,
		    kb_dma_cb, &pa, BUS_DMA_NOWAIT) != 0)
			panic("kbench: bus_dmamap_load");
		bus_dmamap_sync(kb_dtag, kb_dmap, BUS_DMASYNC_PREREAD);
		bus_dmamap_sync(kb_dtag, kb_dmap, BUS_DMASYNC_POSTREAD);
		bus_dmamap_unload(kb_dtag, kb_dmap);
		n++;
	}
	r->slot[idx].ops = n;
}

static void
kb_dma(void)
{
	if (bus_dma_tag_create(NULL, 1, 0, BUS_SPACE_MAXADDR,
	    BUS_SPACE_MAXADDR, NULL, NULL, PAGE_SIZE, 1, PAGE_SIZE, 0, NULL,
	    NULL, &kb_dtag) != 0)
		panic("kbench: bus_dma_tag_create");
	if (bus_dmamap_create(kb_dtag, 0, &kb_dmap) != 0)
		panic("kbench: bus_dmamap_create");
	kb_dbuf = malloc(PAGE_SIZE, M_KBENCH, M_WAITOK);
	kb_throughput("dma.map", kb_dma_body, 1);
	free(kb_dbuf, M_KBENCH);
	bus_dmamap_destroy(kb_dtag, kb_dmap);
	bus_dma_tag_destroy(kb_dtag);
}

/*
 * Gate cost: AbyssBSD's gate keeps calls out of a detaching driver; the
 * FreeBSD counterpart is the reference devfs takes around each cdevsw call
 * against destroy_dev.
 */
static struct cdevsw kb_cdevsw = {
	.d_version = D_VERSION,
	.d_name = "kbench",
};
static struct cdev *kb_cdev;

static void
kb_gate_body(struct kb_run *r, int idx)
{
	uint64_t n = 0;
	int ref;

	while (!kb_stopped(r)) {
		if (dev_refthread(kb_cdev, &ref) == NULL)
			panic("kbench: dev_refthread");
		dev_relthread(kb_cdev, ref);
		n++;
	}
	r->slot[idx].ops = n;
}

/*
 * Attach and detach: vtblk1's transport, detached and probed again, each
 * until GEOM is idle (the disk gone, or tasted), with the console muted.
 * Median of the cycles.
 */
#define	KB_DEV_CYCLES	16

static void
kb_dev(void)
{
	uint64_t attach[KB_DEV_CYCLES], cycle[KB_DEV_CYCLES];
	devclass_t dc = devclass_find("vtblk");
	device_t dev = dc != NULL ? devclass_get_device(dc, 1) : NULL;
	device_t parent;

	if (dev == NULL) {
		printf("kbench: no vtblk1\n");
		return;
	}
	parent = device_get_parent(dev);
	/* Freeing MSI-X vectors binds the thread (apic_free_vector). */
	thread_lock(curthread);
	sched_unbind(curthread);
	thread_unlock(curthread);
	/* Muted: an emulated UART is slower than the attach. */
	cn_mute = 1;
	for (int i = 0; i < KB_DEV_CYCLES; i++) {
		uint64_t t0, t1, t2;

		t0 = kb_ticks();
		bus_topo_lock();
		if (device_detach(parent) != 0)
			panic("kbench: detach");
		bus_topo_unlock();
		g_waitidle(curthread);
		t1 = kb_ticks();
		bus_topo_lock();
		if (device_probe_and_attach(parent) != 0)
			panic("kbench: attach");
		bus_topo_unlock();
		g_waitidle(curthread);
		t2 = kb_ticks();
		attach[i] = tsc_ns(t2 - t1);
		cycle[i] = tsc_ns(t2 - t0);
	}
	cn_mute = 0;
	kb_bind(0);
	qsort(attach, KB_DEV_CYCLES, sizeof(attach[0]), kb_cmp);
	qsort(cycle, KB_DEV_CYCLES, sizeof(cycle[0]), kb_cmp);
	printf("kbench dev.vtblk.attach %ju ns\n",
	    (uintmax_t)attach[KB_DEV_CYCLES / 2]);
	printf("kbench dev.vtblk.cycle %ju ns\n",
	    (uintmax_t)cycle[KB_DEV_CYCLES / 2]);
}

/*
 * AML namespace load: QEMU q35's DSDT, moved under \KBNS (ssdt-q35.dsl),
 * loaded as an SSDT and unloaded again. Each load gets its own OEM
 * revision so no two copies are the same table. Median of the loads.
 */
#define	KB_AML_LOADS	16

static void
kb_aml_load(void)
{
	uint64_t m[KB_AML_LOADS];
	ACPI_TABLE_HEADER *t;

	t = malloc(sizeof(kb_ssdt), M_KBENCH, M_WAITOK);
	for (int i = 0; i < KB_AML_LOADS; i++) {
		ACPI_STATUS st;
		UINT32 idx;
		uint8_t sum = 0;
		uint64_t t0;

		memcpy(t, kb_ssdt, sizeof(kb_ssdt));
		t->OemRevision = i + 1;
		t->Checksum = 0;
		for (size_t j = 0; j < sizeof(kb_ssdt); j++)
			sum += ((uint8_t *)t)[j];
		t->Checksum = -sum;
		t0 = kb_ticks();
		st = AcpiLoadTable(t, &idx);
		m[i] = tsc_ns(kb_ticks() - t0);
		if (ACPI_FAILURE(st))
			panic("kbench: AcpiLoadTable: %s", AcpiFormatException(st));
		st = AcpiUnloadTable(idx);
		if (ACPI_FAILURE(st))
			panic("kbench: AcpiUnloadTable: %s",
			    AcpiFormatException(st));
	}
	free(t, M_KBENCH);
	qsort(m, KB_AML_LOADS, sizeof(m[0]), kb_cmp);
	printf("kbench aml.load %ju ns\n", (uintmax_t)m[KB_AML_LOADS / 2]);
}

/*
 * Interrupt latency: an HPET comparator delivered as an MSI to CPU 0 (the
 * per-CPU HPET event timer), from the counter reaching it to the event
 * callback, which runs in the HPET filter. CPU 0 spins meanwhile, so no
 * vCPU wake-up is in the way.
 */
#define	KB_INTR_SAMPLES		1000
#define	KB_INTR_AHEAD_NS	20000

static volatile uint64_t kb_intr_fired;

static void
kb_et_cb(struct eventtimer *et __unused, void *arg __unused)
{
	atomic_store_rel_64(&kb_intr_fired, kb_ticks());
}

static void
kb_intr(void)
{
	struct eventtimer *et;
	uint64_t *ns, ahead;
	int n = 0;

	et = et_find("HPET", ET_FLAGS_ONESHOT, ET_FLAGS_ONESHOT);
	if (et == NULL || et_init(et, kb_et_cb, NULL, NULL) != 0) {
		printf("kbench: no free HPET event timer\n");
		return;
	}
	ns = malloc(KB_INTR_SAMPLES * sizeof(*ns), M_KBENCH, M_WAITOK);
	ahead = kb_freq * KB_INTR_AHEAD_NS / 1000000000;
	for (int i = 0; i < KB_INTR_SAMPLES; i++) {
		uint64_t t0, f, deadline;

		atomic_store_rel_64(&kb_intr_fired, 0);
		t0 = kb_ticks();
		et_start(et, nstosbt(KB_INTR_AHEAD_NS), 0);
		deadline = t0 + kb_freq / 100;
		while ((f = atomic_load_acq_64(&kb_intr_fired)) == 0 &&
		    kb_ticks() < deadline)
			cpu_spinwait();
		if (f == 0)
			break;
		ns[n++] = f > t0 + ahead ? tsc_ns(f - t0 - ahead) : 0;
	}
	et_stop(et);
	et_free(et);
	if (n == KB_INTR_SAMPLES)
		kb_report_lat("intr.latency", ns, n);
	else
		printf("kbench: the HPET did not fire\n");
	free(ns, M_KBENCH);
}

static void
kb_suite_p3(void)
{
	kb_blk("vtbd1", "vtbd");
	kb_blk(kb_nvme, "nda");
	kb_aml();
	kb_aml_load();
	kb_intr();
	kb_dma();
	kb_throughput("gate.t1", kb_gate_body, 1);
	kb_throughput("gate.t8", kb_gate_body, 8);
	/* Last: it re-creates vtbd1. */
	kb_dev();
}

/* Diagnostics: IPI round trips to an idle and to a busy CPU 2. */
static volatile int kb_spinning;

static void
kb_spinner(void *arg __unused)
{
	kb_bind(2);
	while (atomic_load_acq_int((volatile u_int *)&kb_spinning))
		cpu_spinwait();
	kthread_exit();
}

static void
kb_suite_diag(void)
{
	struct thread *td;

	kb_throughput("diag.ping_idle", kb_ipi_body, 1);
	kb_spinning = 1;
	if (kthread_add(kb_spinner, NULL, NULL, &td, 0, 0, "kbspin") != 0)
		panic("kbench: kthread_add");
	pause("kbsp", hz / 100);
	kb_throughput("diag.ping_busy", kb_ipi_body, 1);
	atomic_store_rel_int((volatile u_int *)&kb_spinning, 0);
	pause("kbsp", hz / 100);
}

/*
 * Suite "callout" (investigation, not gating): the callout latency at
 * other intervals, as AbyssBSD's callout.after probes: a CPU that sleeps
 * longer between callouts may be woken from a deeper state.
 */
static void
kb_suite_callout(void)
{
	static const int ivs[] = { 250, 1000, 2000, 5000 };
	struct kb_run r;
	char name[32];

	memset(&r, 0, sizeof(r));
	kb_samples = malloc(KB_LAT_WAKEUP * sizeof(*kb_samples), M_KBENCH,
	    M_WAITOK | M_ZERO);
	for (int i = 0; i < nitems(ivs); i++) {
		kb_iv_us = ivs[i];
		kb_iv_n = 200;
		pause("kbq", hz / 3);
		r.body = kb_callout_lat_body;
		r.nthreads = 1;
		kb_default_cpus(&r);
		kb_launch(&r, 0);
		snprintf(name, sizeof(name), "callout.iv%dus", ivs[i]);
		kb_report_lat(name, kb_samples, kb_iv_n);
	}
	kb_iv_us = 1000;
	kb_iv_n = KB_LAT_CALLOUT;
	free(kb_samples, M_KBENCH);
}

static int
kb_sysctl_run(SYSCTL_HANDLER_ARGS)
{
	char suite[16] = "";
	int error;

	error = sysctl_handle_string(oidp, suite, sizeof(suite), req);
	if (error != 0 || req->newptr == NULL)
		return (error);
	if (strcmp(suite, "p2") != 0 && strcmp(suite, "p3") != 0 &&
	    strcmp(suite, "diag") != 0 && strcmp(suite, "callout") != 0)
		return (EINVAL);
#ifndef __amd64__
	/* p3 and diag read bhyve's disks, HPET, and q35 SSDT. */
	if (strcmp(suite, "p2") != 0)
		return (EOPNOTSUPP);
#endif
	if (mp_ncpus < KB_NCPU) {
		printf("kbench: needs %d CPUs, have %d\n", KB_NCPU, mp_ncpus);
		return (ENXIO);
	}
	kb_bind(0);
	/* A fresh line, in case other console output is mid-line. */
	printf("\nkbench begin %s cpus=%d\n", suite, mp_ncpus);
	if (strcmp(suite, "p2") == 0)
		kb_suite_p2();
	else if (strcmp(suite, "callout") == 0)
		kb_suite_callout();
	else if (strcmp(suite, "p3") == 0)
		kb_suite_p3();
	else
		kb_suite_diag();
	printf("kbench end %s\n", suite);
	thread_lock(curthread);
	sched_unbind(curthread);
	thread_unlock(curthread);
	return (0);
}

static SYSCTL_NODE(_debug, OID_AUTO, kbench, CTLFLAG_RW | CTLFLAG_MPSAFE, 0,
    "In-kernel benchmarks");
SYSCTL_STRING(_debug_kbench, OID_AUTO, cpus, CTLFLAG_RW, kb_cpulist,
    sizeof(kb_cpulist), "The suites' CPUs, a,b,...: the suite's CPU i is "
    "entry i modulo the list's length (empty: CPU i)");
SYSCTL_STRING(_debug_kbench, OID_AUTO, nvme, CTLFLAG_RW, kb_nvme,
    sizeof(kb_nvme), "The NVMe namespace p3 reads (default nda0)");
SYSCTL_PROC(_debug_kbench, OID_AUTO, run,
    CTLTYPE_STRING | CTLFLAG_RW | CTLFLAG_MPSAFE, NULL, 0, kb_sysctl_run, "A",
    "Run a benchmark suite (p2, p3, diag)");

static int
kb_modevent(module_t mod __unused, int type, void *data __unused)
{
	switch (type) {
	case MOD_LOAD:
#ifdef __aarch64__
		kb_freq = READ_SPECIALREG(cntfrq_el0);
#endif
		mtx_init(&kb_mtx, "kbench mtx", NULL, MTX_DEF);
		mtx_init(&kb_go_mtx, "kbench go", NULL, MTX_DEF);
		mtx_init(&kb_spin, "kbench spin", NULL, MTX_SPIN);
		for (int i = 0; i < KB_PLACEMENTS; i++) {
			kb_sets[i] = malloc(PAGE_SIZE, M_KBENCH,
			    M_WAITOK | M_ZERO);
			mtx_init(&kb_sets[i]->m, "kbench mtx", NULL, MTX_DEF);
			rw_init(&kb_sets[i]->rw, "kbench rw");
			sx_init(&kb_sets[i]->sx, "kbench sx");
		}
		callout_init(&kb_callout, 1);
		mtx_init(&kb_qd_mtx, "kbench qd", NULL, MTX_DEF);
		kb_cdev = make_dev(&kb_cdevsw, 0, UID_ROOT, GID_WHEEL, 0600,
		    "kbench");
		return (g_modevent(NULL, MOD_LOAD, &kb_class));
	case MOD_UNLOAD:
		g_modevent(NULL, MOD_UNLOAD, &kb_class);
		destroy_dev(kb_cdev);
		mtx_destroy(&kb_qd_mtx);
		callout_drain(&kb_callout);
		for (int i = 0; i < KB_PLACEMENTS; i++) {
			sx_destroy(&kb_sets[i]->sx);
			rw_destroy(&kb_sets[i]->rw);
			mtx_destroy(&kb_sets[i]->m);
			free(kb_sets[i], M_KBENCH);
		}
		mtx_destroy(&kb_spin);
		mtx_destroy(&kb_go_mtx);
		mtx_destroy(&kb_mtx);
		return (0);
	default:
		return (EOPNOTSUPP);
	}
}

static moduledata_t kb_mod = { "kbench", kb_modevent, NULL };
DECLARE_MODULE(kbench, kb_mod, SI_SUB_DRIVERS, SI_ORDER_ANY);
MODULE_VERSION(kbench, 1);
MODULE_DEPEND(kbench, acpi, 1, 1, 1);
