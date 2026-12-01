/* NodeOS: __clone(func, stack, flags, arg, ptid, tls, ctid).
 *
 * liblx answers it (user/lx/src/spawn.rs and thread.rs). CLONE_THREAD, the
 * form pthread_create uses, becomes a NodeOS thread in this process that
 * sets its FS base to `tls` and runs func(arg) on `stack`.
 * CLONE_VM|CLONE_VFORK, the form posix_spawn uses, runs func(arg) on `stack`
 * as a borrowed child until it execs or exits. Anything else (a copying
 * fork) reports ENOSYS. */
.text
.global __clone
.hidden __clone
.type   __clone,@function
__clone:
	jmp __lx_clone
