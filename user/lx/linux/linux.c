/* linux: run an unmodified Linux x86-64 ELF on NodeOS.
 *
 *   linux <program> [args...]
 *
 * A NodeOS program (musl + liblx, linked high in the program window so that
 * 0x400000 is free) that maps a static Linux binary into its own process,
 * builds the stack a Linux kernel would -- argc, argv, envp, the auxiliary
 * vector -- and hands over with __lx_enter_linux, which confines NodeOS
 * syscalls to this image's code. The binary's own `syscall` instructions
 * then reach liblx as upcalls (user/lx/src/linux.rs).
 *
 * Executables (ET_EXEC) load at their link address, PIEs (ET_DYN)
 * wherever mmap puts them. A dynamically linked program's interpreter
 * (PT_INTERP, glibc's ld.so) is loaded too, from under /system/linux, and
 * started instead; it finds the program through AT_PHDR and AT_ENTRY and
 * maps the libraries itself (docs/HOI4.md, M2). */
#include <elf.h>
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/random.h>
#include <unistd.h>

extern char **environ;
_Noreturn void __lx_enter_linux(uint64_t entry, uint64_t sp, const char *exe);

#define PAGE 4096UL
#define STACK_SIZE (8UL << 20)
#define FLOOR(x) ((x) & ~(PAGE - 1))
#define CEIL(x) (((x) + PAGE - 1) & ~(PAGE - 1))

static void fail(const char *what, const char *path)
{
	fprintf(stderr, "linux: %s: %s%s%s\n", path, what, errno ? ": " : "", errno ? strerror(errno) : "");
	exit(127);
}

static int prot_of(uint32_t flags)
{
	return (flags & PF_R ? PROT_READ : 0) | (flags & PF_W ? PROT_WRITE : 0) | (flags & PF_X ? PROT_EXEC : 0);
}

/* Where Linux paths live on NodeOS: liblx maps /lib, /usr, /etc ... under
 * this prefix once the program runs (user/lx/src/fs.rs); the loader does
 * the same for the interpreter it opens itself. */
#define LINUX_ROOT "/system/linux"

struct image {
	uint64_t bias, entry, phdr;
	int phnum;
	char interp[256];
};

/* Map an ELF executable or shared object: at its link address (ET_EXEC),
 * or wherever a reservation of its whole span lands (ET_DYN). */
static void load(const char *path, struct image *img)
{
	int fd = open(path, O_RDONLY);
	if (fd < 0)
		fail("cannot open", path);

	Elf64_Ehdr eh;
	errno = 0;
	if (pread(fd, &eh, sizeof eh, 0) != sizeof eh || memcmp(eh.e_ident, ELFMAG, SELFMAG) != 0 ||
	    eh.e_ident[EI_CLASS] != ELFCLASS64 || eh.e_machine != EM_X86_64 || eh.e_phentsize != sizeof(Elf64_Phdr))
		fail("not an x86-64 ELF program", path);
	if (eh.e_type != ET_EXEC && eh.e_type != ET_DYN)
		fail("not an executable", path);

	Elf64_Phdr *ph = calloc(eh.e_phnum, sizeof *ph);
	if (pread(fd, ph, eh.e_phnum * sizeof *ph, eh.e_phoff) != (ssize_t)(eh.e_phnum * sizeof *ph))
		fail("truncated program headers", path);

	uint64_t lo = UINT64_MAX, hi = 0;
	img->interp[0] = 0;
	for (int i = 0; i < eh.e_phnum; i++) {
		if (ph[i].p_type == PT_INTERP) {
			size_t n = ph[i].p_filesz < sizeof img->interp - 1 ? ph[i].p_filesz : sizeof img->interp - 1;
			if (pread(fd, img->interp, n, ph[i].p_offset) != (ssize_t)n)
				fail("cannot read the interpreter's name", path);
			img->interp[n] = 0;
		}
		if (ph[i].p_type != PT_LOAD)
			continue;
		if (FLOOR(ph[i].p_vaddr) < lo)
			lo = FLOOR(ph[i].p_vaddr);
		if (CEIL(ph[i].p_vaddr + ph[i].p_memsz) > hi)
			hi = CEIL(ph[i].p_vaddr + ph[i].p_memsz);
	}
	if (hi <= lo)
		fail("has nothing to load", path);

	uint64_t bias = 0;
	if (eh.e_type == ET_DYN) {
		void *at = mmap(0, hi - lo, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
		if (at == MAP_FAILED)
			fail("cannot reserve address space", path);
		bias = (uint64_t)at - lo;
	}

	uint64_t phdr = 0;
	for (int i = 0; i < eh.e_phnum; i++) {
		if (ph[i].p_type == PT_PHDR)
			phdr = ph[i].p_vaddr + bias;
		if (ph[i].p_type != PT_LOAD)
			continue;
		uint64_t start = FLOOR(ph[i].p_vaddr + bias), end = CEIL(ph[i].p_vaddr + bias + ph[i].p_memsz);
		/* Writable while it is filled; its own permissions after. */
		if (mmap((void *)start, end - start, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) ==
		    MAP_FAILED)
			fail("cannot map a segment", path);
		if (ph[i].p_filesz && pread(fd, (void *)(ph[i].p_vaddr + bias), ph[i].p_filesz, ph[i].p_offset) !=
		                          (ssize_t)ph[i].p_filesz)
			fail("cannot read a segment", path);
		if (mprotect((void *)start, end - start, prot_of(ph[i].p_flags)) != 0)
			fail("cannot protect a segment", path);
		if (!phdr && ph[i].p_offset == 0)
			phdr = ph[i].p_vaddr + bias + eh.e_phoff;
	}
	close(fd);
	free(ph);
	img->bias = bias;
	img->entry = eh.e_entry + bias;
	img->phdr = phdr;
	img->phnum = eh.e_phnum;
}

int main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: linux <program> [args...]\n");
		return 2;
	}
	const char *path = argv[1];
	struct image prog, interp = {0};
	load(path, &prog);
	/* A dynamically linked program starts in its interpreter (glibc's
	 * ld.so), which maps everything else itself. */
	uint64_t start = prog.entry;
	if (prog.interp[0]) {
		char where[sizeof LINUX_ROOT + sizeof prog.interp];
		snprintf(where, sizeof where, "%s%s", prog.interp[0] == '/' ? LINUX_ROOT : "", prog.interp);
		load(where, &interp);
		if (interp.interp[0]) {
			errno = 0;
			fail("has an interpreter that needs an interpreter", where);
		}
		start = interp.entry;
	}

	/* The stack, top down: strings, the random bytes, then (aligned)
	 * auxv, envp, argv and argc, as a Linux kernel lays them out. */
	char *stack = mmap(0, STACK_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (stack == MAP_FAILED)
		fail("cannot map a stack", path);
	char *top = stack + STACK_SIZE;
	/* Where a Wayland client finds the display: liblx's own compositor
	 * (user/lx/src/wl.rs), unless the environment says otherwise. */
	if (!getenv("XDG_RUNTIME_DIR"))
		setenv("XDG_RUNTIME_DIR", "/run/nodeos", 0);
	if (!getenv("WAYLAND_DISPLAY"))
		setenv("WAYLAND_DISPLAY", "wayland-0", 0);
	/* A Linux program looks for programs where Linux keeps them: the
	 * NodeOS PATH (/system/commands) has none of the Linux root's. A PATH
	 * that already names /usr/bin was set by someone who meant it. */
	const char *old_path = getenv("PATH");
	if (!old_path || !strstr(old_path, "/usr/bin")) {
		static char linux_path[1024];
		snprintf(linux_path, sizeof linux_path, "/usr/local/bin:/usr/bin:/bin%s%s",
			old_path && *old_path ? ":" : "", old_path ? old_path : "");
		setenv("PATH", linux_path, 1);
	}
	/* SHELL is the shell a program starts for the user (tmux's panes, an
	 * editor's shell escape): NodeOS's own shell is not a Linux program,
	 * so a Linux one stands in for it. */
	const char *shell = getenv("SHELL");
	if (!shell || strstr(shell, ".nxf") || strncmp(shell, "/system/", 8) == 0)
		setenv("SHELL", access(LINUX_ROOT "/bin/bash", X_OK) == 0 ? "/bin/bash" : "/bin/sh", 1);
	int nargs = argc - 1, nenv = 0;
	while (environ[nenv])
		nenv++;
#define PUSH_STRING(s) (top -= strlen(s) + 1, strcpy(top, s), top)
	char *execfn = PUSH_STRING(path);
	char *platform = PUSH_STRING("x86_64");
	char **args = calloc(nargs, sizeof *args), **envs = calloc(nenv + 1, sizeof *envs);
	for (int i = nargs - 1; i >= 0; i--)
		args[i] = PUSH_STRING(argv[i + 1]);
	for (int i = nenv - 1; i >= 0; i--)
		envs[i] = PUSH_STRING(environ[i]);
	top -= 16;
	unsigned char *random = (unsigned char *)top;
	getrandom(random, 16, 0);

	unsigned eax = 1, ebx, ecx, edx;
	__asm__("cpuid" : "+a"(eax), "=b"(ebx), "=c"(ecx), "=d"(edx));
	uint64_t aux[][2] = {
		{AT_PHDR, prog.phdr},
		{AT_PHENT, sizeof(Elf64_Phdr)},
		{AT_PHNUM, prog.phnum},
		{AT_PAGESZ, PAGE},
		{AT_BASE, interp.bias},
		{AT_FLAGS, 0},
		{AT_ENTRY, prog.entry},
		{AT_UID, getuid()},
		{AT_EUID, geteuid()},
		{AT_GID, getgid()},
		{AT_EGID, getegid()},
		{AT_SECURE, 0},
		{AT_RANDOM, (uint64_t)random},
		{AT_HWCAP, edx},
		{AT_HWCAP2, 0},
		{AT_CLKTCK, 100},
		{AT_PLATFORM, (uint64_t)platform},
		{AT_EXECFN, (uint64_t)execfn},
		{51 /* AT_MINSIGSTKSZ */, 2048},
		{AT_NULL, 0},
	};
	size_t naux = sizeof aux / sizeof aux[0];
	size_t words = 1 + nargs + 1 + nenv + 1 + naux * 2;
	uint64_t *sp = (uint64_t *)(((uintptr_t)top - words * 8) & ~15UL);
	uint64_t *w = sp;
	*w++ = nargs;
	for (int i = 0; i < nargs; i++)
		*w++ = (uint64_t)args[i];
	*w++ = 0;
	for (int i = 0; i < nenv; i++)
		*w++ = (uint64_t)envs[i];
	*w++ = 0;
	for (size_t i = 0; i < naux; i++) {
		*w++ = aux[i][0];
		*w++ = aux[i][1];
	}
	fflush(0);
	__lx_enter_linux(start, (uint64_t)sp, path);
}
