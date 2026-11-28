/* NodeOS: __clone(func, stack, flags, arg, ptid, tls, ctid).
 *
 * liblx answers it (user/lx/src/spawn.rs): CLONE_VM|CLONE_VFORK, the form
 * posix_spawn uses, runs func(arg) on `stack` as a borrowed child until it
 * execs or exits. Threads are not wired up yet (docs/MUSL.md, K2), so any
 * other flags report ENOSYS and pthread_create fails cleanly with EAGAIN. */
.text
.global __clone
.hidden __clone
.type   __clone,@function
__clone:
	jmp __lx_clone
