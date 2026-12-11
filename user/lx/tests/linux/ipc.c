/* Unix sockets and pseudo-terminals between processes, as tmux uses them
 * (docs/MUSL.md): a socketpair across fork, a named socket with a
 * descriptor passed in SCM_RIGHTS, openpty with a child on the slave, and
 * forkpty with bash exec'd on it. Built on the host like the other tests
 * (scripts/build-linux-tests.sh); each check prints one "ipc-test:" line
 * that scripts/run-linux-test.sh expects. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <pty.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>
#include <utmp.h>

/* Read from `fd` until `want` has arrived, it closes, or `ms` pass with
 * nothing new. */
static int read_until(int fd, char *buf, int cap, const char *want, int ms)
{
	int n = 0;
	buf[0] = 0;
	while (n < cap - 1) {
		struct pollfd p = { fd, POLLIN, 0 };
		if (poll(&p, 1, ms) <= 0)
			break;
		int got = read(fd, buf + n, cap - 1 - n);
		if (got <= 0)
			break;
		n += got;
		buf[n] = 0;
		if (strstr(buf, want))
			break;
	}
	return n;
}

static void socket_pair(void)
{
	char buf[64];
	int sv[2];
	if (socketpair(AF_UNIX, SOCK_STREAM, 0, sv)) {
		perror("ipc-test: socketpair");
		exit(1);
	}
	pid_t pid = fork();
	if (pid == 0) {
		close(sv[0]);
		write(sv[1], "ping", 4);
		int n = read(sv[1], buf, sizeof buf);
		write(sv[1], buf, n > 0 ? n : 0);
		_exit(0);
	}
	close(sv[1]);
	int n = read(sv[0], buf, sizeof buf);
	write(sv[0], "pong", 4);
	int m = read(sv[0], buf + n, sizeof buf - n);
	int eof = read(sv[0], buf + n + m, sizeof buf - n - m);
	buf[n + m] = 0;
	printf("ipc-test: pair=%s eof=%d\n", buf, eof);
	waitpid(pid, NULL, 0);
	close(sv[0]);
}

static void named_socket(void)
{
	const char *path = "/tmp/ipc-test.sock";
	char buf[64];
	struct stat st;
	unlink(path);
	int listener = socket(AF_UNIX, SOCK_STREAM, 0);
	struct sockaddr_un address = { .sun_family = AF_UNIX };
	strcpy(address.sun_path, path);
	if (bind(listener, (struct sockaddr *)&address, sizeof address) || listen(listener, 5)) {
		perror("ipc-test: bind");
		exit(1);
	}
	printf("ipc-test: socket file=%d\n", stat(path, &st) == 0 && S_ISSOCK(st.st_mode));
	pid_t pid = fork();
	if (pid == 0) {
		int c = accept(listener, NULL, NULL);
		char control[CMSG_SPACE(sizeof(int))];
		struct iovec iov = { buf, sizeof buf };
		struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control };
		recvmsg(c, &msg, 0);
		struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
		int passed = -1;
		if (cm && cm->cmsg_type == SCM_RIGHTS)
			memcpy(&passed, CMSG_DATA(cm), sizeof(int));
		if (passed >= 0)
			write(passed, "through-passed-pipe", 19);
		write(c, "ack", 3);
		_exit(0);
	}
	close(listener);
	int c = socket(AF_UNIX, SOCK_STREAM, 0);
	for (int tries = 0; connect(c, (struct sockaddr *)&address, sizeof address) != 0 && tries < 20; tries++)
		usleep(50000);
	int p[2];
	pipe(p);
	char control[CMSG_SPACE(sizeof(int))] = { 0 };
	struct iovec iov = { "x", 1 };
	struct msghdr msg = { .msg_iov = &iov, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof control };
	struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
	cm->cmsg_level = SOL_SOCKET;
	cm->cmsg_type = SCM_RIGHTS;
	cm->cmsg_len = CMSG_LEN(sizeof(int));
	memcpy(CMSG_DATA(cm), &p[1], sizeof(int));
	sendmsg(c, &msg, 0);
	close(p[1]);
	int n = read(c, buf, sizeof buf - 1);
	buf[n > 0 ? n : 0] = 0;
	printf("ipc-test: named=%s", buf);
	n = read(p[0], buf, sizeof buf - 1);
	buf[n > 0 ? n : 0] = 0;
	printf(" passed=%s", buf);
	waitpid(pid, NULL, 0);
	close(c);
	unlink(path);
	printf(" unlinked=%d\n", stat(path, &st) != 0);
}

static void open_pty(void)
{
	char buf[256];
	int master, slave;
	struct winsize size = { 30, 100, 0, 0 };
	if (openpty(&master, &slave, NULL, NULL, &size)) {
		perror("ipc-test: openpty");
		exit(1);
	}
	pid_t pid = fork();
	if (pid == 0) {
		close(master);
		login_tty(slave);
		struct winsize w;
		ioctl(0, TIOCGWINSZ, &w);
		printf("size %dx%d\n", w.ws_row, w.ws_col);
		char line[64];
		if (fgets(line, sizeof line, stdin))
			printf("<%s>\n", strtok(line, "\n"));
		_exit(0);
	}
	close(slave);
	read_until(master, buf, sizeof buf, "x100", 5000);
	printf("ipc-test: pty %s=%d", "size", strstr(buf, "size 30x100\r\n") != NULL);
	write(master, "typed\r", 6);
	read_until(master, buf, sizeof buf, "<typed>", 5000);
	/* The line discipline echoes the line, ending it with CR LF. */
	printf(" echo=%d line=%d", strstr(buf, "typed\r\n") != NULL, strstr(buf, "<typed>\r\n") != NULL);
	waitpid(pid, NULL, 0);
	int n = read(master, buf, sizeof buf);
	printf(" hangup=%d\n", n < 0 && errno == EIO);
	close(master);
}

static void fork_pty(void)
{
	char buf[256];
	int master, status;
	struct winsize size = { 30, 100, 0, 0 };
	pid_t pid = forkpty(&master, NULL, NULL, &size);
	if (pid == 0) {
		execl("/usr/bin/bash", "bash", "--norc", "-c", "echo cols=$(tput cols 2>/dev/null || echo 100); read x; echo got=$x", (char *)0);
		_exit(127);
	}
	read_until(master, buf, sizeof buf, "cols=", 5000);
	write(master, "abc\r", 4);
	read_until(master, buf, sizeof buf, "got=abc", 5000);
	waitpid(pid, &status, 0);
	printf("ipc-test: forkpty got=%d status=%d\n", strstr(buf, "got=abc") != NULL, WEXITSTATUS(status));
}

int main(void)
{
	setvbuf(stdout, NULL, _IONBF, 0);
	socket_pair();
	named_socket();
	open_pty();
	fork_pty();
	printf("ipc-test: done\n");
	return 0;
}
