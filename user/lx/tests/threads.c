/* Threads, the way musl's pthreads use NodeOS: clone becomes thread_create,
 * mutexes and condition variables become futex_wait/futex_wake, a thread's
 * stack guard is a PROT_NONE page widened with mprotect, and a joiner waits
 * for the thread-list lock that the exiting thread's ctid clears.
 *
 *   threads              run the checks below */
#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define THREADS 4
#define ROUNDS 20000

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static long counter;
static int ready;

static void *add(void *arg)
{
	for (int i = 0; i < ROUNDS; i++) {
		pthread_mutex_lock(&lock);
		counter++;
		pthread_mutex_unlock(&lock);
		if (i % 1000 == 0)
			sched_yield();
	}
	return arg;
}

static void *signal_later(void *arg)
{
	(void)arg;
	struct timespec ts = {0, 20 * 1000 * 1000};
	nanosleep(&ts, 0);
	pthread_mutex_lock(&lock);
	ready = 1;
	pthread_cond_signal(&cond);
	pthread_mutex_unlock(&lock);
	return 0;
}

static volatile int detached_ran;

static void *detached(void *arg)
{
	(void)arg;
	detached_ran = 1;
	return 0;
}

int main(void)
{
	pthread_t threads[THREADS];
	for (long i = 0; i < THREADS; i++) {
		int err = pthread_create(&threads[i], 0, add, (void *)i);
		if (err) {
			printf("pthread_create: %s\n", strerror(err));
			return 1;
		}
	}
	long sum = 0;
	for (int i = 0; i < THREADS; i++) {
		void *result;
		pthread_join(threads[i], &result);
		sum += (long)result;
	}
	printf("mutex: counter=%ld (expected %d), results=%ld\n", counter, THREADS * ROUNDS, sum);

	pthread_t waker;
	pthread_create(&waker, 0, signal_later, 0);
	pthread_mutex_lock(&lock);
	while (!ready)
		pthread_cond_wait(&cond, &lock);
	pthread_mutex_unlock(&lock);
	pthread_join(waker, 0);
	printf("condvar: woken\n");

	/* A timed wait that nobody signals ends with ETIMEDOUT. */
	struct timespec deadline;
	clock_gettime(CLOCK_REALTIME, &deadline);
	deadline.tv_nsec += 30 * 1000 * 1000;
	if (deadline.tv_nsec >= 1000000000) {
		deadline.tv_sec++;
		deadline.tv_nsec -= 1000000000;
	}
	pthread_mutex_lock(&lock);
	int timed = pthread_cond_timedwait(&cond, &lock, &deadline);
	pthread_mutex_unlock(&lock);
	printf("timedwait: %s\n", timed == ETIMEDOUT ? "ETIMEDOUT" : strerror(timed));

	pthread_t loose;
	pthread_attr_t attr;
	pthread_attr_init(&attr);
	pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
	pthread_create(&loose, &attr, detached, 0);
	for (int i = 0; i < 1000 && !detached_ran; i++)
		sched_yield();
	printf("detached: %s\n", detached_ran ? "ran" : "did not run");

	/* Page-granular memory: unmap the middle of a mapping, then make a
	 * PROT_NONE page usable. */
	long page = sysconf(_SC_PAGESIZE);
	char *map = mmap(0, 3 * page, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	map[0] = 'a';
	map[2 * page] = 'c';
	int unmapped = munmap(map + page, page);
	char *none = mmap(0, page, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	int widened = mprotect(none, page, PROT_READ | PROT_WRITE);
	none[0] = 'n';
	printf("mm: munmap middle=%d ends=%c%c mprotect=%d wrote=%c\n", unmapped, map[0], map[2 * page], widened, none[0]);

	printf("threads done\n");
	return 0;
}
