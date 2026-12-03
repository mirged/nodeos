/* NodeOS: free this thread's stack and exit.
 *
 * liblx's __lx_unmapself (user/lx/src/thread.rs) does the bookkeeping on the
 * stack while it still exists, then unmaps it, clears and wakes the thread's
 * ctid and exits using registers only. */
.text
.global __unmapself
.type   __unmapself,@function
__unmapself:
	jmp __lx_unmapself
