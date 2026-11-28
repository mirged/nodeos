/* Compiled on NodeOS by GCC: make test-gcc. A little of everything a C
 * compiler has to get right -- loops, recursion, structs, function pointers,
 * floating point, the heap, varargs and stdio -- with output that is easy to
 * check from the host. */
#include <math.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

struct point { const char *name; double x, y; };

static int by_distance(const void *a, const void *b)
{
	const struct point *p = a, *q = b;
	double dp = hypot(p->x, p->y), dq = hypot(q->x, q->y);
	return (dp > dq) - (dp < dq);
}

static long fib(int n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }

static void say(const char *fmt, ...)
{
	char line[128];
	va_list ap;
	va_start(ap, fmt);
	vsnprintf(line, sizeof line, fmt, ap);
	va_end(ap);
	printf("gcc-test: %s\n", line);
}

int main(int argc, char **argv)
{
	int limit = argc > 1 ? atoi(argv[1]) : 100;
	char *composite = calloc(limit + 1, 1);
	int count = 0, last = 0;
	for (int i = 2; i <= limit; i++) {
		if (composite[i])
			continue;
		count++;
		last = i;
		for (int j = i * i; j <= limit; j += i)
			composite[j] = 1;
	}
	free(composite);
	say("%d primes up to %d, the last is %d", count, limit, last);
	say("fib(25) = %ld", fib(25));

	struct point points[] = {{"far", 3, 4}, {"near", 0.5, 0.5}, {"mid", 1, 2}};
	qsort(points, 3, sizeof points[0], by_distance);
	say("sorted: %s %s %s", points[0].name, points[1].name, points[2].name);
	say("sqrt(2) = %.6f, sin(1) = %.4f", sqrt(2.0), sin(1.0));

	char word[] = "nodeos";
	for (size_t i = 0, n = strlen(word); i < n / 2; i++) {
		char t = word[i];
		word[i] = word[n - 1 - i];
		word[n - 1 - i] = t;
	}
	say("reversed: %s", word);
	return 0;
}
