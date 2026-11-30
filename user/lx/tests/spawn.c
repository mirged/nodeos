/* Starting programs the way GCC's driver does: posix_spawn, then waitpid.
 *
 *   spawn                run the checks below
 *   spawn child N ARG    print ARG and the working directory, exit with N */
#include <errno.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

static int run(const char *path, char *const argv[])
{
	pid_t pid;
	int err = posix_spawn(&pid, path, 0, 0, argv, environ);
	if (err) {
		printf("spawn %s: %s\n", path, strerror(err));
		return -1;
	}
	int status;
	if (waitpid(pid, &status, 0) != pid) {
		printf("waitpid: %s\n", strerror(errno));
		return -1;
	}
	return WIFEXITED(status) ? WEXITSTATUS(status) : 128 + WTERMSIG(status);
}

int main(int argc, char **argv)
{
	if (argc == 4 && !strcmp(argv[1], "child")) {
		char cwd[256];
		printf("child says %s from %s\n", argv[3], getcwd(cwd, sizeof cwd) ? cwd : "?");
		return atoi(argv[2]);
	}
	char *child[] = {argv[0], "child", "7", "hello", 0};
	printf("child exit: %d\n", run(argv[0], child));
	char *missing[] = {"/system/commands/nothere.nxf", 0};
	printf("missing: %d\n", run("/system/commands/nothere.nxf", missing));
	/* Descriptors survive the borrowed child: the pipe and stdout still work. */
	int p[2];
	if (pipe(p) == 0 && write(p[1], "ok", 2) == 2) {
		char buf[3] = {0};
		close(p[1]);
		ssize_t first = read(p[0], buf, 2);
		ssize_t after = read(p[0], buf + 2, 1);
		printf("pipe: %s %zd\n", first == 2 ? buf : "bad", after);
	}
	printf("ECHILD: %d\n", waitpid(-1, 0, 0) < 0 && errno == ECHILD);
	printf("spawn done\n");
	return 0;
}
