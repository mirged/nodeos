/* collect-ld: the linker GCC runs on NodeOS.
 *
 * NodeOS loads NXF images, not ELF (docs/NXF.md), so a program GCC links has
 * to be packed before it can run. collect2 prefers a `collect-ld` in the
 * compiler's own directory to `ld`, which makes this the place to do it:
 *
 *   collect2 ... -o hello  -->  collect-ld ... -o hello
 *                                 ld ... -o hello            (ELF)
 *                                 nxfpack hello -o NXFPACK.TMP
 *                                 rename NXFPACK.TMP hello   (NXF)
 *
 * Relocatable and informational links (-r, --version, --help, -v) are only
 * passed through. The capabilities requested are the session set every
 * program the shell starts may be granted, the same as for the musl programs
 * built on the host (scripts/build-lx-apps.sh).
 */
#include <errno.h>
#include <libgen.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef PREFIX
#define PREFIX "/system/packages/gcc"
#endif
#define LD PREFIX "/x86_64-linux-musl/bin/ld"
#define NXFPACK PREFIX "/bin/nxfpack"

extern char **environ;

static int run(const char *path, char **argv)
{
	pid_t pid;
	int status, err = posix_spawn(&pid, path, 0, 0, argv, environ);
	if (err) {
		fprintf(stderr, "collect-ld: cannot run %s: %s\n", path, strerror(err));
		return 127;
	}
	if (waitpid(pid, &status, 0) != pid) {
		fprintf(stderr, "collect-ld: waitpid: %s\n", strerror(errno));
		return 127;
	}
	if (WIFSIGNALED(status)) {
		fprintf(stderr, "collect-ld: %s died with signal %d\n", path, WTERMSIG(status));
		return 128 + WTERMSIG(status);
	}
	return WEXITSTATUS(status);
}

int main(int argc, char **argv)
{
	const char *output = "a.out";
	int pack = 1;
	for (int i = 1; i < argc; i++) {
		const char *a = argv[i];
		if (!strcmp(a, "-o") && i + 1 < argc)
			output = argv[++i];
		else if (!strncmp(a, "-o", 2) && a[2])
			output = a + 2;
		else if (!strcmp(a, "-r") || !strcmp(a, "--relocatable") || !strcmp(a, "-v") ||
		         !strcmp(a, "--version") || !strcmp(a, "--help") || !strcmp(a, "-shared"))
			pack = 0;
	}

	argv[0] = LD;
	int status = run(LD, argv);
	if (status || !pack)
		return status;

	/* Pack next to the output, under an 8.3 name: the filesystem creates
	 * only those (docs/FILESYSTEM.md). */
	char *copy = strdup(output), *base = strdup(output);
	char temp[4096];
	snprintf(temp, sizeof temp, "%s/NXFPACK.TMP", dirname(copy));
	char *name = basename(base);
	char *pack_argv[] = {
		NXFPACK, (char *)output, "-o", temp, "--name", name,
		"--cap", "PROCESS", "--cap", "LOAD", "--cap", "CHANNEL", "--cap", "MEMORY",
		"--cap", "CLOCK", "--cap", "FILE_READ", "--cap", "FILE_WRITE", "--cap", "FILE_CREATE",
		"--stack", "1M", "--heap", "2M", "--max-memory", "256M", 0,
	};
	status = run(NXFPACK, pack_argv);
	if (status) {
		unlink(temp);
		return status;
	}
	if (rename(temp, output)) {
		fprintf(stderr, "collect-ld: cannot replace %s: %s\n", output, strerror(errno));
		unlink(temp);
		return 1;
	}
	return 0;
}
