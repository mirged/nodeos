/* Two translation units, compiled separately and linked: make test-gcc. */
#include <stdio.h>

int triangle(int n);
extern const char *greeting;

int main(void)
{
	printf("gcc-test: %s, triangle(100) = %d\n", greeting, triangle(100));
	return 3;
}
