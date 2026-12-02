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
 * Static executables (ET_EXEC) load at their link address; static PIEs
 * (ET_DYN without PT_INTERP) wherever mmap puts them. Dynamically linked
 * programs need their interpreter loaded too: not yet (docs/HOI4.md, M2). */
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

int main(int argc, char **argv)
{
	if (argc < 2) {
		fprintf(stderr, "usage: linux <program> [args...]\n");
		return 2;
	}
	const char *path = argv[1];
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
	for (int i = 0; i < eh.e_phnum; i++) {
		if (ph[i].p_type == PT_INTERP) {
			errno = 0;
			fail("is dynamically linked; only static programs run yet", path);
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

	/* A static PIE goes wherever a reservation of its whole span lands. */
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

	/* The stack, top down: strings, the random bytes, then (aligned)
	 * auxv, envp, argv and argc, as a Linux kernel lays them out. */
	char *stack = mmap(0, STACK_SIZE, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (stack == MAP_FAILED)
		fail("cannot map a stack", path);
	char *top = stack + STACK_SIZE;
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
		{AT_PHDR, phdr},
		{AT_PHENT, sizeof(Elf64_Phdr)},
		{AT_PHNUM, eh.e_phnum},
		{AT_PAGESZ, PAGE},
		{AT_BASE, 0},
		{AT_FLAGS, 0},
		{AT_ENTRY, eh.e_entry + bias},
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
	__lx_enter_linux(eh.e_entry + bias, (uint64_t)sp, path);
}
