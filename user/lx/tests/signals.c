/* Signals on NodeOS: handlers, masks, faults, interrupting blocked and
 * running threads, and signals between processes. The kernel only raises
 * interrupt bits and diverts a thread to liblx (an "upcall"); everything
 * Linux-shaped about it is liblx.
 *
 *   signals              run the checks below
 *   signals catch        wait for SIGTERM, then exit 3
 *   signals sleep        sleep a minute (to be interrupted) */
#include <errno.h>
#include <pthread.h>
#include <setjmp.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

static volatile sig_atomic_t hits, last_signal;
static volatile pthread_t handler_thread;

static void on_signal(int signal)
{
	hits++;
	last_signal = signal;
	handler_thread = pthread_self();
}

static sigjmp_buf recover;
static void *volatile fault_address;

static void on_fault(int signal, siginfo_t *info, void *context)
{
	(void)context;
	last_signal = signal;
	fault_address = info->si_addr;
	siglongjmp(recover, 1);
}

static volatile int spinning_done;

static void *spin(void *arg)
{
	(void)arg;
	/* No syscalls: only a timer interrupt and an upcall can stop this. */
	while (!spinning_done)
		;
	return 0;
}

static void stop_spinning(int signal)
{
	(void)signal;
	spinning_done = 1;
}

static void *sleeper(void *arg)
{
	(void)arg;
	struct timespec ts = {60, 0}, left = {0, 0};
	int rc = nanosleep(&ts, &left);
	printf("nanosleep: rc=%d errno=%s left>50s=%d\n", rc, rc ? strerror(errno) : "-", left.tv_sec > 50);
	return 0;
}

static pthread_t main_thread;

static void *poke_main(void *arg)
{
	(void)arg;
	struct timespec ts = {0, 20 * 1000 * 1000};
	nanosleep(&ts, 0);
	pthread_kill(main_thread, SIGUSR1);
	return 0;
}

static void on_term(int signal)
{
	(void)signal;
	static const char message[] = "child: caught SIGTERM\n";
	write(1, message, sizeof message - 1);
	_exit(3);
}

static int start(const char *self, char *mode, pid_t *pid)
{
	char *argv[] = {(char *)self, mode, 0};
	return posix_spawn(pid, self, 0, 0, argv, environ);
}

int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "catch")) {
		signal(SIGTERM, on_term);
		for (;;)
			pause();
	}
	if (argc == 2 && !strcmp(argv[1], "sleep")) {
		sleep(60);
		return 0;
	}

	struct sigaction sa = {0};
	sa.sa_handler = on_signal;
	sigaction(SIGUSR1, &sa, 0);
	sigaction(SIGUSR2, &sa, 0);

	/* A signal to yourself runs before raise returns. */
	raise(SIGUSR1);
	printf("raise: hits=%d signal=%d\n", hits, last_signal);

	/* Blocked, it waits; unblocked, it runs. */
	sigset_t usr2, pending;
	sigemptyset(&usr2);
	sigaddset(&usr2, SIGUSR2);
	sigprocmask(SIG_BLOCK, &usr2, 0);
	kill(getpid(), SIGUSR2);
	sigpending(&pending);
	int was_pending = sigismember(&pending, SIGUSR2), before = hits;
	sigprocmask(SIG_UNBLOCK, &usr2, 0);
	printf("mask: pending=%d ran-after-unblock=%d\n", was_pending, hits == before + 1 && last_signal == SIGUSR2);

	/* Faults become signals, with the address, and handlers can recover. */
	struct sigaction fault = {0};
	fault.sa_sigaction = on_fault;
	fault.sa_flags = SA_SIGINFO;
	sigaction(SIGSEGV, &fault, 0);
	sigaction(SIGFPE, &fault, 0);
	int *volatile bad = (int *)16;
	if (!sigsetjmp(recover, 1))
		*bad = 1;
	printf("segv: signal=%d address=%p\n", last_signal, fault_address);
	volatile int zero = 0, seven = 7;
	if (!sigsetjmp(recover, 1))
		printf("%d", seven / zero);
	printf("fpe: signal=%d\n", last_signal);

	/* Another thread's handler runs on that thread. */
	pthread_t sleeping;
	pthread_create(&sleeping, 0, sleeper, 0);
	struct timespec moment = {0, 30 * 1000 * 1000};
	nanosleep(&moment, 0);
	pthread_kill(sleeping, SIGUSR1);
	pthread_join(sleeping, 0);
	printf("pthread_kill: on target thread=%d\n", pthread_equal(handler_thread, sleeping));

	/* A thread in a loop with no syscalls is still interrupted. */
	signal(SIGUSR2, stop_spinning);
	pthread_t spinner;
	pthread_create(&spinner, 0, spin, 0);
	nanosleep(&moment, 0);
	pthread_kill(spinner, SIGUSR2);
	pthread_join(spinner, 0);
	printf("busy loop: interrupted=%d\n", spinning_done);

	/* sigsuspend: wait with the signal unblocked, then block it again. */
	sigset_t usr1, none;
	sigemptyset(&usr1);
	sigaddset(&usr1, SIGUSR1);
	sigemptyset(&none);
	sigprocmask(SIG_BLOCK, &usr1, 0);
	main_thread = pthread_self();
	pthread_t poker;
	pthread_create(&poker, 0, poke_main, 0);
	before = hits;
	int rc = sigsuspend(&none);
	pthread_join(poker, 0);
	sigset_t now;
	sigprocmask(SIG_BLOCK, 0, &now);
	printf("sigsuspend: rc=%d eintr=%d ran=%d blocked-again=%d\n", rc, errno == EINTR, hits == before + 1,
	       sigismember(&now, SIGUSR1));

	/* Between processes: a handler in the child, and a default action. */
	pid_t child;
	int status;
	start(argv[0], "catch", &child);
	nanosleep(&moment, 0);
	kill(child, SIGTERM);
	waitpid(child, &status, 0);
	printf("child handler: exited=%d code=%d\n", WIFEXITED(status), WEXITSTATUS(status));
	start(argv[0], "sleep", &child);
	nanosleep(&moment, 0);
	kill(child, SIGINT);
	waitpid(child, &status, 0);
	printf("child default: signaled=%d signal=%d\n", WIFSIGNALED(status), WTERMSIG(status));

	printf("signals done\n");
	return 0;
}
