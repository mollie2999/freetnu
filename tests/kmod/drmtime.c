/*
 * The clock that the graphics drivers wait by, on drm.kmod
 * (tests/kmod/drmtime.py, tests/qemu/drmtime.txt): what is to take a
 * millisecond takes about one, and others run meanwhile.
 */
#include <sys/param.h>
#include <sys/systm.h>
#include <sys/kthread.h>

#include <linux/delay.h>
#include <linux/jiffies.h>
#include <linux/ktime.h>
#include <linux/sched.h>
#include <linux/wait.h>
#include <linux/workqueue.h>

static int bad;
static volatile int turns, stop, ran;
static wait_queue_head_t never;

static void
say(const char *what, uint64_t us, uint64_t lo, uint64_t hi)
{
	int ok = us >= lo && us <= hi;

	bad += !ok;
	printf("drmtime: %-34s %6llu us  %s\n", what, us, ok ? "ok" : "WRONG");
}

static void
other(void *arg)
{
	while (!stop) {
		turns++;
		tsleep_nsec(&turns, PWAIT, "other", MSEC_TO_NSEC(1));
	}
	stop = 2;
	kthread_exit(0);
}

static void
work_fn(struct work_struct *w)
{
	ran++;
}

#define EACH(n, what) ({						\
	uint64_t t0_ = getnsecuptime();					\
	int k_;								\
	for (k_ = 0; k_ < (n); k_++) { what; }				\
	(getnsecuptime() - t0_) / 1000 / (n);				\
})

int
kmod_init(void)
{
	struct delayed_work dw;
	unsigned long j;
	uint64_t us;

	init_waitqueue_head(&never);
	INIT_DELAYED_WORK(&dw, work_fn);

	/* a sleep is not shorter than asked, and not much longer */
	say("msleep(1)", EACH(50, drm_msleep(1)), 1000, 4000);
	say("fsleep(2000)", EACH(25, fsleep(2000)), 2000, 5000);
	say("schedule_timeout(1 ms)", EACH(50,
	    schedule_timeout_uninterruptible(msecs_to_jiffies(1))), 500, 4000);
	/* none at all is not for ever */
	say("schedule_timeout(0)", EACH(10,
	    schedule_timeout_uninterruptible(0)), 0, 4000);
	say("wait_event_timeout(2 ms)", EACH(25,
	    wait_event_timeout(never, 0, msecs_to_jiffies(2))), 1000, 5000);
	say("delays below a tick: 3 ms", jiffies_to_msecs(msecs_to_jiffies(3)) *
	    1000, 3000, 3000);

	/* jiffies go with the clock, also while this processor is busy */
	j = jiffies;
	us = EACH(1, mdelay(50));
	j = jiffies - j;
	say("50 ms by jiffies", jiffies_to_msecs(j) * 1000, us - 2000,
	    us + 2000);

	/* work for the next moment does not wait for a tick */
	us = EACH(20, ({
		int was = ran;
		uint64_t t = getnsecuptime();
		schedule_delayed_work(&dw, 0);
		while (ran == was && getnsecuptime() - t < SEC_TO_NSEC(1))
			drm_msleep(1);
	}));
	say("work without a delay", us, 0, 5000);

	/* with one processor: does another thread get its turn? */
	if (kthread_create(other, NULL, NULL, "drmtime") == 0) {
		drm_msleep(5);
		turns = 0;
		drm_msleep(100);
		say("turns of others in msleep(100)", turns, 20, 200);
		stop = 1;
		/* (not by what is tested here: that may never let it run) */
		while (stop != 2)
			tsleep_nsec(&stop, PWAIT, "drmtime", MSEC_TO_NSEC(5));
	}
	printf("drmtime: %s\n", bad ? "FAILED" : "passed");
	return (0);
}
