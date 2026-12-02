/* An ordinary Linux program, built on the host with the host's glibc and
 * nothing NodeOS-specific (scripts/build-linux-tests.sh), as a static
 * executable and a static PIE. NodeOS runs it unmodified through `linux`:
 * every `syscall` instruction in glibc becomes an upcall into liblx.
 *
 *   hello [args...] */
#include <errno.h>
#include <gnu/libc-version.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static pthread_mutex_t lock = PTHREAD_MUTEX_INITIALIZER;
static long counter;

static void *work(void *arg)
{
	for (int i = 0; i < 10000; i++) {
		pthread_mutex_lock(&lock);
		counter++;
		pthread_mutex_unlock(&lock);
	}
	return arg;
}

static volatile sig_atomic_t caught;
static void on_usr1(int signal) { caught = signal; }

int main(int argc, char **argv)
{
	printf("glibc: hello from an unmodified Linux binary (glibc %s)\n", gnu_get_libc_version());
	printf("glibc: argc=%d argv[1]=%s\n", argc, argc > 1 ? argv[1] : "-");

	char *block = malloc(64 << 20);
	memset(block, 0x5a, 64 << 20);
	printf("glibc: malloc 64 MiB: %s\n", block[(64 << 20) - 1] == 0x5a ? "ok" : "bad");
	free(block);

	pthread_t threads[4];
	for (long i = 0; i < 4; i++)
		pthread_create(&threads[i], 0, work, (void *)i);
	long sum = 0;
	for (int i = 0; i < 4; i++) {
		void *result;
		pthread_join(threads[i], &result);
		sum += (long)result;
	}
	printf("glibc: threads counter=%ld results=%ld\n", counter, sum);

	struct timespec t0, t1, nap = {0, 20 * 1000 * 1000};
	clock_gettime(CLOCK_MONOTONIC, &t0);
	nanosleep(&nap, 0);
	clock_gettime(CLOCK_MONOTONIC, &t1);
	long ms = (t1.tv_sec - t0.tv_sec) * 1000 + (t1.tv_nsec - t0.tv_nsec) / 1000000;
	printf("glibc: slept >=20ms: %d, wall clock after 2024: %d\n", ms >= 20, time(0) > 1704067200);

	FILE *f = fopen("glibc-test.txt", "w");
	fprintf(f, "written by glibc\n");
	fclose(f);
	char line[64] = "";
	f = fopen("glibc-test.txt", "r");
	fgets(line, sizeof line, f);
	fclose(f);
	unlink("glibc-test.txt");
	printf("glibc: file: %s", line);

	char exe[256] = "";
	ssize_t n = readlink("/proc/self/exe", exe, sizeof exe - 1);
	printf("glibc: /proc/self/exe=%s\n", n > 0 ? exe : strerror(errno));

	signal(SIGUSR1, on_usr1);
	raise(SIGUSR1);
	printf("glibc: signal caught=%d\n", caught);

	printf("glibc: done\n");
	return 0;
}
