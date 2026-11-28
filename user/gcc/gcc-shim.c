/* /system/commands/gcc.nxf: run GCC's driver, in its package, with the same
 * arguments.
 *
 * Commands are single files (docs/LAYOUT.md); GCC is a package of hundreds.
 * The driver works out where cc1, as and the headers are from the path it
 * was started as, so it has to run from inside its package, not from here. execve
 * keeps this process's console, working directory and environment, and
 * liblx passes the driver's exit status back as this program's. */
#include <errno.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define DRIVER "/system/packages/gcc/bin/gcc"

int main(int argc, char **argv)
{
	(void)argc;
	/* The console shows colour but not OSC 8 hyperlinks, which GCC would
	 * otherwise wrap around every option name in a diagnostic. */
	setenv("GCC_URLS", "no", 0);
	argv[0] = DRIVER;
	execv(DRIVER, argv);
	fprintf(stderr, "gcc: cannot run %s: %s\n", DRIVER, strerror(errno));
	return 127;
}
