/* Allocate and touch more memory than fits below 4 GiB, from several
 * threads, and check every page kept what was written: physical memory
 * above 4 GiB and SMP at once (docs/HOI4.md, M3; the game holds ~5 GB).
 *
 *   bigmem [MiB]          (default 5120) */
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

#define CHUNK (64UL << 20)
#define THREADS 4

static size_t chunks;
static unsigned char **blocks;

static void *fill(void *arg)
{
	long id = (long)arg;
	for (size_t c = id; c < chunks; c += THREADS)
		for (size_t off = 0; off < CHUNK; off += 4096)
			blocks[c][off] = (unsigned char)(c * 31 + off / 4096);
	return 0;
}

int main(int argc, char **argv)
{
	size_t mib = argc > 1 ? strtoul(argv[1], 0, 10) : 5120;
	chunks = (mib << 20) / CHUNK;
	blocks = calloc(chunks, sizeof *blocks);
	for (size_t c = 0; c < chunks; c++) {
		blocks[c] = malloc(CHUNK);
		if (!blocks[c]) {
			printf("bigmem: malloc failed after %zu MiB\n", c * (CHUNK >> 20));
			return 1;
		}
	}
	pthread_t threads[THREADS];
	for (long i = 0; i < THREADS; i++)
		pthread_create(&threads[i], 0, fill, (void *)i);
	for (int i = 0; i < THREADS; i++)
		pthread_join(threads[i], 0);
	size_t bad = 0;
	for (size_t c = 0; c < chunks; c++)
		for (size_t off = 0; off < CHUNK; off += 4096)
			bad += blocks[c][off] != (unsigned char)(c * 31 + off / 4096);
	printf("bigmem: %zu MiB touched by %d threads, %zu bad pages\n", chunks * (CHUNK >> 20), THREADS, bad);
	return bad != 0;
}
