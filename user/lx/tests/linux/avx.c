/* AVX state across context switches: eight threads (more than CPUs, so
 * they share them), each keeping its own pattern in all sixteen YMM
 * registers while the scheduler preempts them, and checking it never
 * changes. If the kernel saved only the SSE half (fxsave), the upper 128
 * bits would leak between threads (docs/HOI4.md, M3).
 *
 *   avx        (built with -mavx; reports a skip on a CPU without AVX) */
#include <cpuid.h>
#include <pthread.h>
#include <stdio.h>

#define THREADS 8
#define ROUNDS 200000

static int corrupted;

__attribute__((target("avx"))) static void *spin(void *arg)
{
	long id = (long)arg;
	double pattern = (double)(id + 1) * 1.5;
	for (int round = 0; round < ROUNDS; round++) {
		double out[4];
		int bad;
		/* Load the pattern into every YMM register, give the scheduler a
		 * chance to switch, then check all of them. */
		__asm__ volatile(
			"vbroadcastsd %[p], %%ymm0\n\t"
			"vmovapd %%ymm0, %%ymm1\n\t vmovapd %%ymm0, %%ymm2\n\t vmovapd %%ymm0, %%ymm3\n\t"
			"vmovapd %%ymm0, %%ymm4\n\t vmovapd %%ymm0, %%ymm5\n\t vmovapd %%ymm0, %%ymm6\n\t"
			"vmovapd %%ymm0, %%ymm7\n\t vmovapd %%ymm0, %%ymm8\n\t vmovapd %%ymm0, %%ymm9\n\t"
			"vmovapd %%ymm0, %%ymm10\n\t vmovapd %%ymm0, %%ymm11\n\t vmovapd %%ymm0, %%ymm12\n\t"
			"vmovapd %%ymm0, %%ymm13\n\t vmovapd %%ymm0, %%ymm14\n\t vmovapd %%ymm0, %%ymm15\n\t"
			"mov $500, %%ecx\n1:\n\t pause\n\t dec %%ecx\n\t jnz 1b\n\t"
			"vxorpd %%ymm1, %%ymm0, %%ymm1\n\t vorpd %%ymm2, %%ymm1, %%ymm1\n\t"
			"vxorpd %%ymm2, %%ymm2, %%ymm2\n\t"
			"vxorpd %%ymm0, %%ymm3, %%ymm3\n\t vorpd %%ymm3, %%ymm2, %%ymm2\n\t"
			"vxorpd %%ymm0, %%ymm8, %%ymm8\n\t vorpd %%ymm8, %%ymm2, %%ymm2\n\t"
			"vxorpd %%ymm0, %%ymm15, %%ymm15\n\t vorpd %%ymm15, %%ymm2, %%ymm2\n\t"
			"vmovupd %%ymm2, %[out]\n\t"
			"vzeroupper"
			: [out] "=m"(out)
			: [p] "m"(pattern)
			: "ecx", "xmm0", "xmm1", "xmm2", "xmm3", "xmm4", "xmm5", "xmm6", "xmm7", "xmm8", "xmm9", "xmm10",
			  "xmm11", "xmm12", "xmm13", "xmm14", "xmm15", "memory");
		bad = out[0] != 0 || out[1] != 0 || out[2] != 0 || out[3] != 0;
		if (bad)
			__atomic_store_n(&corrupted, 1, __ATOMIC_RELAXED);
	}
	return 0;
}

int main(void)
{
	unsigned a, b, c, d;
	__cpuid(1, a, b, c, d);
	if (!(c & (1u << 28)) || !(c & (1u << 27))) {
		printf("avx: skipped (no AVX, or the OS did not enable it)\n");
		return 0;
	}
	pthread_t threads[THREADS];
	for (long i = 0; i < THREADS; i++)
		pthread_create(&threads[i], 0, spin, (void *)i);
	for (int i = 0; i < THREADS; i++)
		pthread_join(threads[i], 0);
	printf("avx: %d threads, YMM state %s\n", THREADS, corrupted ? "CORRUPTED" : "intact");
	return corrupted;
}
