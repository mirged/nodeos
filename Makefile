# NodeOS build orchestration.
#
# Two commands are all you need:
#
#   make        Build the kernel, the userspace programs, the bootable ISO and
#               the disk image, laid out as docs/LAYOUT.md describes: commands
#               in /system/commands, your files in /home.
#   make run    Boot the full-screen shell in QEMU -- display, console and shell,
#               with the disk attached. Type `doom` at the shell.
#
# Everything below is for debugging and CI. `make help` lists it all.
#
# Common overrides (VAR=value):
#   PROFILE=debug      debug-build the kernel and userspace
#   QEMU_MEM=1G        give the guest more memory
#   DOOM_WAD=/path...  package a different IWAD (as /system/packages/doom/doom.wad)
#   DISK_SIZE_MB=512   larger filesystem image
#   AUDIODEV=none      keep the host quiet
#   QEMU_ACCEL="-accel tcg"  run without KVM
#
# Linux programs (docs/MUSL.md) are built separately, because building them
# fetches musl and Lua once: `make lx-apps` puts them in build/lx, and from
# then on `make` copies them onto the disk into /system/commands.

PROFILE      ?= release
QEMU         ?= qemu-system-x86_64
QEMU_MEM     ?= 512M
QEMU_CPU     ?= max
QEMU_SMP     ?= 4
# Hardware virtualization where the host offers it; QEMU falls back to TCG
# (full emulation) when /dev/kvm is missing or not accessible.
QEMU_ACCEL   ?= -accel kvm -accel tcg

BUILD        := build
ISODIR       := $(BUILD)/iso
ISO          := $(BUILD)/nodeos.iso
HOI4_ISO     := $(BUILD)/nodeos-hoi4.iso
HOI4_ISODIR  := $(BUILD)/iso-hoi4
ISODIR_TEST  := $(BUILD)/iso-test
ISO_TEST     := $(BUILD)/nodeos-test.iso
KERNEL       := target/kernel/$(PROFILE)/nodeos-kernel
CARGO_FLAGS  := $(if $(filter release,$(PROFILE)),--release,)
HOI4_MEM     ?= 8G
HOI4_SMP     ?= 8

# Audio. `sdl`/`pa`/`alsa` to hear it, `wav` to write build/audio.wav (what
# `make test-audio` uses), `none` to boot with a card and nothing behind it.
AUDIODEV     ?= sdl
comma        := ,
AUDIODEV_ARGS ?= $(if $(filter wav,$(AUDIODEV)),wav$(comma)path=$(BUILD)/audio.wav,$(AUDIODEV))

# Storage: a NodeFS image built on the host with tools/nodefs
# (docs/FILESYSTEM.md). DISK_FORMAT=fat builds a FAT image with mtools
# instead, which NodeOS still mounts. scripts/disk reads and writes either.
DISK         ?= $(BUILD)/disk.img
HOI4_DISK    ?= $(BUILD)/hoi4-disk.img
VM_FILES     := $(BUILD)/vm/vmlinuz $(BUILD)/vm/initrd.gz
DISK_SIZE_MB ?= 256
DISK_FORMAT  ?= nodefs
# The modules GRUB boots (grub/grub.cfg). On the disk they live in
# /system/boot; every other module is a command, in /system/commands.
BOOT_SET     := init display usb audio net fs console shell
DOOM_WAD     ?= DOOM.WAD
# Videos for `video`: the homebrew demo, generated at build time, and any .BAP
# files dropped in $(VIDEOS_DIR) (untracked; see videos/README.md). All of
# them land in /home/videos on the disk, with lower-case names.
VIDEOS_DIR   ?= videos
DEMO_BAP     := $(BUILD)/videos/DEMO.BAP

NXFPACK      := tools/target/release/nxfpack
NODEFS       := tools/target/release/nodefs
DISKTOOL     := scripts/disk
USER_DIR     := target/user/x86_64-unknown-linux-gnu/$(PROFILE)
MODULE_DIR   := $(BUILD)/modules

# Real hardware (docs/HARDWARE.md): a USB stick image with nodeboot, GRUB,
# the boot set and the disk image (which NodeOS keeps in RAM).
USB_IMG      ?= $(BUILD)/nodeos-usb.img
NODEBOOT     := tools/nodeboot/target/x86_64-unknown-uefi/release/nodeboot.efi
OVMF_CODE    ?= /usr/share/OVMF/OVMF_CODE_4M.fd
OVMF_VARS    ?= /usr/share/OVMF/OVMF_VARS_4M.fd

# musl and liblx: the Linux personality.
SYSROOT      := $(BUILD)/sysroot
LX_DIR       := $(BUILD)/lx
LIBLX        := $(LX_DIR)/liblx.a

# `-boot d` matters: the FAT image `make disk` builds has a boot signature of
# its own, and the BIOS would boot it instead of the CD.
QEMU_FLAGS   = -machine q35 -cpu $(QEMU_CPU) -smp $(QEMU_SMP) -m $(QEMU_MEM) \
                -no-reboot -no-shutdown -boot d \
                -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
                -audiodev $(AUDIODEV_ARGS),id=snd0 -device AC97,audiodev=snd0 \
                -netdev user,id=net0 -device e1000,netdev=net0 \
                -drive file=$(DISK),if=virtio,format=raw

.PHONY: all build kernel tools user modules iso disk run run-hoi4 hoi4-disk run-hollywood run-vm test-vm debug sysroot lx lx-apps curl kirc mlcde gcc demo-video \
        test test-fs test-apps test-video test-cc test-edit test-audio test-shell test-desktop test-shell-parser test-fat-read test-terminal test-doom-libc test-lua test-linux test-gl \
        test-net test-curl test-kirc test-gcc \
        test-shell-features test-editor test-nodefs test-snapshot test-restart test-httpd stress test-stress \
        fmt clippy clean help

# --- What you actually run --------------------------------------------------

all: build
build: iso disk

run: $(ISO) $(DISK)
	$(QEMU) $(QEMU_ACCEL) $(QEMU_FLAGS) -cdrom $(ISO) -serial stdio

hoi4-disk: $(ISO) lx-apps $(VM_FILES)
	scripts/build-hoi4-disk.sh --out "$(HOI4_DISK)"
	$(DISKTOOL) mkdir "$(HOI4_DISK)" /system/vm
	$(DISKTOOL) put "$(HOI4_DISK)" $(VM_FILES) /system/vm/
	$(DISKTOOL) put "$(HOI4_DISK)" tools/hoi4/hoi4 /home/hoi4

run-hoi4: QEMU_MEM = $(HOI4_MEM)
run-hoi4: QEMU_SMP = $(HOI4_SMP)
run-hoi4: DISK = $(HOI4_DISK)
run-hoi4: $(HOI4_ISO) lx-apps $(VM_FILES)
	@if [ ! -f "$(HOI4_DISK)" ]; then \
	  $(MAKE) --no-print-directory hoi4-disk || exit $$?; \
	fi
	$(DISKTOOL) mkdir "$(HOI4_DISK)" /system/vm
	$(DISKTOOL) put "$(HOI4_DISK)" $(LX_DIR)/*.nxf /system/commands/
	$(DISKTOOL) put "$(HOI4_DISK)" $(VM_FILES) /system/vm/
	$(DISKTOOL) put "$(HOI4_DISK)" tools/hoi4/hoi4 /home/hoi4
	$(QEMU) $(QEMU_ACCEL) $(QEMU_FLAGS) -cdrom $(HOI4_ISO) -serial stdio

# The same, with Debian's hollywood and what it runs (tmux, htop, cmatrix,
# ...) copied from this host into /system/linux (scripts/build-hollywood.sh;
# `sudo apt install hollywood apg atop bmon ccze cmatrix errno jp2a tree`).
# In NodeOS, start it with `source hollywood` (tools/hollywood/hollywood:
#   run /system/commands/linux.nxf /system/linux/usr/bin/env LANG=C.UTF-8 /usr/bin/bash /usr/bin/hollywood).
HOLLYWOOD_ROOT := $(BUILD)/linux-root-hollywood
# Its panes fork all the time, and fork copies a process whole (there is no
# copy-on-write yet): it uses about 800 MiB, more than `run`'s 512.
HOLLYWOOD_MEM  ?= 2G
run-hollywood: lx-apps $(ISO) $(DISK) $(HOLLYWOOD_ROOT)/usr/bin/hollywood
	$(DISKTOOL) put $(DISK) $(LX_DIR)/*.nxf /system/commands/
	$(DISKTOOL) mkdir $(DISK) /system/linux
	$(DISKTOOL) put $(DISK) $(HOLLYWOOD_ROOT)/* /system/linux/
	$(DISKTOOL) put $(DISK) tools/hollywood/hollywood /home/hollywood
	@echo 'run-hollywood: in NodeOS, type:  source hollywood'
	$(QEMU) $(QEMU_ACCEL) $(subst -m $(QEMU_MEM),-m $(HOLLYWOOD_MEM),$(QEMU_FLAGS)) -cdrom $(ISO) -serial stdio

# A Linux kernel as a guest under NodeOS's hypervisor (docs/VM.md): this
# host's kernel and a busybox initramfs in /system/vm; type `vm` at the
# shell. Needs KVM with nested virtualization on the host.
VM_MEM   ?= 2G
run-vm: $(ISO) $(DISK) $(VM_FILES)
	$(DISKTOOL) mkdir $(DISK) /system/vm
	$(DISKTOOL) put $(DISK) $(VM_FILES) /system/vm/
	$(QEMU) -accel kvm $(subst -m $(QEMU_MEM),-m $(VM_MEM),$(QEMU_FLAGS)) -cdrom $(ISO) -serial stdio
$(VM_FILES): scripts/build-vm-initrd.sh
	scripts/build-vm-initrd.sh

$(HOLLYWOOD_ROOT)/usr/bin/hollywood: scripts/build-hollywood.sh
	LINUX_ROOT=$(abspath $(HOLLYWOOD_ROOT)) scripts/build-hollywood.sh

# --- Build artifacts --------------------------------------------------------

kernel:
	cd kernel && cargo build $(CARGO_FLAGS)

tools:
	cd tools && cargo build --release

user:
	cd user && cargo build $(CARGO_FLAGS)

# Package each userspace program as an NXF, declaring the capability classes it
# requires. Boot services are `--strict`: the launcher refuses a module that
# asks for more than policy allows. The shell-launched programs need no launcher
# policy -- the shell hands them capabilities at runtime.
modules: tools user
	@mkdir -p $(MODULE_DIR)
	rm -f $(MODULE_DIR)/desktop.nxf $(MODULE_DIR)/compositor.nxf $(ISODIR)/boot/desktop.nxf $(ISODIR)/boot/compositor.nxf
	$(NXFPACK) $(USER_DIR)/init -o $(MODULE_DIR)/init.nxf --name init --service --strict \
		--cap PROCESS --cap CHANNEL --cap MEMORY --cap CLOCK --cap LOAD --cap DEBUG \
		--stack 256K --heap 4M --max-memory 64M
	$(NXFPACK) $(USER_DIR)/display -o $(MODULE_DIR)/display.nxf --name display --service --strict \
		--cap DISPLAY --cap INPUT --cap CHANNEL --cap MEMORY \
		--stack 256K --heap 4M --max-memory 512M
	$(NXFPACK) $(USER_DIR)/console -o $(MODULE_DIR)/console.nxf --name console --service --strict \
		--cap CHANNEL --cap MEMORY \
		--stack 256K --heap 4M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/shell -o $(MODULE_DIR)/shell.nxf --name shell --service --strict \
		--cap PROCESS --cap LOAD --cap DEBUG --cap CHANNEL --cap MEMORY --cap CLOCK \
		--cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE --cap AUDIO --cap NETWORK --cap VIRTUALIZE \
		--stack 256K --heap 4M --max-memory 16M
	$(NXFPACK) $(USER_DIR)/audio -o $(MODULE_DIR)/audio.nxf --name audio --service --strict \
		--cap AUDIO --cap DEVICE --cap CHANNEL --cap MEMORY --cap CLOCK \
		--stack 256K --heap 4M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/usb -o $(MODULE_DIR)/usb.nxf --name usb --service --strict \
		--cap DEVICE --cap INPUT --cap CLOCK --cap CHANNEL --cap MEMORY \
		--stack 256K --heap 4M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/net -o $(MODULE_DIR)/net.nxf --name net --service --strict \
		--cap NETWORK --cap DEVICE --cap CHANNEL --cap MEMORY \
		--stack 256K --heap 4M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/fs -o $(MODULE_DIR)/fs.nxf --name fs --service --strict \
		--cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE --cap DEVICE --cap CHANNEL --cap MEMORY \
		--stack 256K --heap 128M --max-memory 256M
	$(NXFPACK) $(USER_DIR)/doom -o $(MODULE_DIR)/doom.nxf --name doom \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap AUDIO \
		--stack 1M --heap 2M --max-memory 128M
	$(NXFPACK) $(USER_DIR)/video -o $(MODULE_DIR)/video.nxf --name video \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap AUDIO --cap FILE_READ \
		--stack 256K --heap 4M --max-memory 96M
	$(NXFPACK) $(USER_DIR)/sysinfo -o $(MODULE_DIR)/sysinfo.nxf --name sysinfo \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap FILE_READ \
		--stack 256K --heap 2M --max-memory 16M
	$(NXFPACK) $(USER_DIR)/top -o $(MODULE_DIR)/top.nxf --name top \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap DEBUG \
		--stack 256K --heap 2M --max-memory 16M
	$(NXFPACK) $(USER_DIR)/prof -o $(MODULE_DIR)/prof.nxf --name prof \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap DEBUG \
		--stack 256K --heap 8M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/tree -o $(MODULE_DIR)/tree.nxf --name tree \
		--cap CHANNEL --cap MEMORY --cap FILE_READ \
		--stack 256K --heap 2M --max-memory 16M
	$(NXFPACK) $(USER_DIR)/bench -o $(MODULE_DIR)/bench.nxf --name bench \
		--cap CHANNEL --cap MEMORY --cap CLOCK \
		--stack 256K --heap 2M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/edit -o $(MODULE_DIR)/edit.nxf --name edit \
		--cap CHANNEL --cap MEMORY --cap FILE_READ --cap FILE_WRITE --cap FILE_CREATE \
		--stack 256K --heap 8M --max-memory 32M
	$(NXFPACK) $(USER_DIR)/cc -o $(MODULE_DIR)/cc.nxf --name cc \
		--cap CHANNEL --cap MEMORY --cap FILE_READ \
		--stack 512K --heap 32M --max-memory 64M
	$(NXFPACK) $(USER_DIR)/netprobe -o $(MODULE_DIR)/netprobe.nxf --name netprobe \
		--cap CHANNEL --cap MEMORY --cap NETWORK \
		--stack 256K --heap 2M --max-memory 8M
	$(NXFPACK) $(USER_DIR)/httpd -o $(MODULE_DIR)/httpd.nxf --name httpd \
		--cap CHANNEL --cap MEMORY --cap NETWORK --cap FILE_READ \
		--stack 256K --heap 32M --max-memory 64M
	$(NXFPACK) $(USER_DIR)/vm -o $(MODULE_DIR)/vm.nxf --name vm \
		--cap CHANNEL --cap MEMORY --cap CLOCK --cap FILE_READ --cap VIRTUALIZE \
		--stack 256K --heap 64M --max-memory 4G

# --- Linux programs: musl over liblx -----------------------------------------

# musl 1.2.6 with liblx's seven-file overlay, installed as a sysroot.
sysroot: $(SYSROOT)/lib/libc.a
$(SYSROOT)/lib/libc.a: scripts/build-musl.sh $(shell find user/lx/musl -type f)
	scripts/build-musl.sh $(SYSROOT)

# liblx is built with the rest of userspace. C programs link this copy: one
# relocatable object in which only the entry points C calls stay global. The
# rest -- libnode, Rust's core, alloc and compiler builtins, and libnode's
# memcpy and friends -- is local, so musl's string functions win and a
# program with a Rust runtime of its own (a std program) links without
# duplicate symbols.
LX_EXPORTS := _start __lx_syscall __lx_clone __lx_clone_resume __lx_unmapself __lx_enter_linux \
  __nodeos_display __nodeos_handle_fd __nodeos_send __nodeos_call __nodeos_receive \
  __nodeos_map __nodeos_unmap __nodeos_close
lx: user
	@mkdir -p $(LX_DIR)
	ld -r --whole-archive $(USER_DIR)/liblx.a -o $(LX_DIR)/liblx.o
	objcopy $(foreach sym,$(LX_EXPORTS),--keep-global-symbol=$(sym)) $(LX_DIR)/liblx.o
	rm -f $(LIBLX)
	ar rcs $(LIBLX) $(LX_DIR)/liblx.o

# hello and Lua, compiled with scripts/lx-cc and packed as NXF.
lx-apps: sysroot lx tools
	scripts/build-lx-apps.sh $(NXFPACK)

# curl, from upstream source, built and packed the same way. Separate from
# `lx-apps` because it is a larger download and a longer build, and neither
# `make` nor `make lx-apps` needs it; once built, `make` puts it on the disk.
curl: sysroot lx tools
	scripts/build-curl.sh $(NXFPACK)

# kirc, the IRC client, built and packed the same way. Once built, `make` puts
# it on the disk as /system/commands/kirc.nxf.
kirc: sysroot lx tools
	scripts/build-kirc.sh $(NXFPACK)

# mlcde, the Lua-scriptable desktop, as NodeOS's window manager
# (docs/MLCDE.md), and the DejaVu fonts it draws with. Once built, `make` puts
# it on the disk as /system/commands/mlcde.nxf and the fonts in
# /system/packages/mlcde/fonts.
# MLCDE_SRC=/path/to/mlcde builds a local checkout.
mlcde: sysroot lx tools
	scripts/build-mlcde.sh $(NXFPACK)

# GCC 14 and binutils 2.43 that run on NodeOS, installed under /gcc on the
# disk (docs/GCC.md). Not part of `make`: the first build fetches GCC and
# compiles it twice, which takes a while. Once built, `make` puts it on the
# disk. Needs `rustup target add x86_64-unknown-linux-musl` for nxfpack.
GCC_TREE     := $(BUILD)/gcc/disk/gcc
gcc: sysroot lx tools
	scripts/build-gcc.sh

# The interactive ISO: every module, and a GRUB menu whose default entry boots
# the full-screen shell.
iso: $(ISO)
$(ISO): kernel modules grub/grub.cfg
	@test -f /usr/lib/grub/x86_64-efi/modinfo.sh || { \
	  echo "Missing GRUB UEFI modules. Install grub-efi-amd64-bin and rebuild." >&2; \
	  exit 1; \
	}
	@mkdir -p $(ISODIR)/boot/grub
	cp $(KERNEL) $(ISODIR)/boot/nodeos-kernel
	cp grub/grub.cfg $(ISODIR)/boot/grub/grub.cfg
	cp $(MODULE_DIR)/*.nxf $(ISODIR)/boot/
	grub-mkrescue -o $(ISO) $(ISODIR)

# HOI4 needs at least 1280x720. Keep the larger-mode boot default on its ISO
# only; unlike scripts/run-hoi4.sh, this target leaves the shell interactive.
$(HOI4_ISO): $(ISO)
	rm -rf $(HOI4_ISODIR)
	mkdir -p $(HOI4_ISODIR)
	cp -r $(ISODIR)/. $(HOI4_ISODIR)/
	sed -i 's/^set default=0/set default=1/; s/^set timeout=5/set timeout=1/' $(HOI4_ISODIR)/boot/grub/grub.cfg
	grub-mkrescue -o $(HOI4_ISO) $(HOI4_ISODIR)

# The headless self-test ISO: just enough to run `init` and exit. Built on
# demand by `make test`.
$(ISO_TEST): kernel modules grub/grub-test.cfg
	@test -f /usr/lib/grub/x86_64-efi/modinfo.sh || { \
	  echo "Missing GRUB UEFI modules. Install grub-efi-amd64-bin and rebuild." >&2; \
	  exit 1; \
	}
	@mkdir -p $(ISODIR_TEST)/boot/grub
	cp $(KERNEL) $(ISODIR_TEST)/boot/nodeos-kernel
	cp grub/grub-test.cfg $(ISODIR_TEST)/boot/grub/grub.cfg
	cp $(MODULE_DIR)/init.nxf $(ISODIR_TEST)/boot/
	grub-mkrescue -o $(ISO_TEST) $(ISODIR_TEST)

disk: $(DISK)
$(DISK): modules tools $(DEMO_BAP) $(wildcard docs/*.md) README.md $(wildcard user/gcc/tests/*.c)
	@mkdir -p $(BUILD)
ifeq ($(DISK_FORMAT),fat)
	dd if=/dev/zero of=$(DISK) bs=1M count=$(DISK_SIZE_MB) status=none
	mformat -i $(DISK) -v NODEOS ::
else
	$(NODEFS) mkfs $(DISK) $(DISK_SIZE_MB) NODEOS
endif
	@# The layout is docs/LAYOUT.md: four directories at the root, nothing else.
	$(DISKTOOL) mkdir $(DISK) /system/boot /system/commands /system/packages /system/docs \
	  /home/examples /home/videos /state /tmp
	$(DISKTOOL) put $(DISK) $(foreach m,$(BOOT_SET),$(MODULE_DIR)/$(m).nxf) /system/boot/
	$(DISKTOOL) put $(DISK) $(filter-out $(foreach m,$(BOOT_SET),$(MODULE_DIR)/$(m).nxf),$(wildcard $(MODULE_DIR)/*.nxf)) /system/commands/
	$(DISKTOOL) put $(DISK) README.md /system/docs/nodeos.md
	@for doc in docs/*.md; do \
	  name=$$(basename "$$doc" | tr 'A-Z' 'a-z'); \
	  $(DISKTOOL) put $(DISK) "$$doc" "/system/docs/$$name" || exit 1; \
	done
	$(DISKTOOL) put $(DISK) user/cc/tests/hello.c /home/examples/hello.c
	$(DISKTOOL) put $(DISK) user/lx/tests/hello.lua /home/examples/hello.lua
	$(DISKTOOL) put $(DISK) user/gcc/tests/sieve.c user/gcc/tests/main.c user/gcc/tests/util.c /home/examples/
	@if ls $(LX_DIR)/*.nxf >/dev/null 2>&1; then \
	  $(DISKTOOL) put $(DISK) $(LX_DIR)/*.nxf /system/commands/; \
	  echo "disk: packaged Linux programs: $$(cd $(LX_DIR) && echo *.nxf)"; \
	fi
	@if ls $(BUILD)/fonts/*.ttf >/dev/null 2>&1; then \
	  $(DISKTOOL) mkdir $(DISK) /system/packages/mlcde/fonts; \
	  $(DISKTOOL) put $(DISK) $(BUILD)/fonts/*.ttf /system/packages/mlcde/fonts/; \
	  echo "disk: packaged fonts: $$(cd $(BUILD)/fonts && echo *.ttf)"; \
	fi
	@if [ -f "$(DOOM_WAD)" ]; then \
	  $(DISKTOOL) mkdir $(DISK) /system/packages/doom; \
	  $(DISKTOOL) put $(DISK) "$(DOOM_WAD)" /system/packages/doom/doom.wad; \
	  echo "disk: packaged $(DOOM_WAD) as /system/packages/doom/doom.wad"; \
	else \
	  echo "disk: note: no $(DOOM_WAD); doom will have no IWAD to load"; \
	fi
	@if [ -d "$(GCC_TREE)" ]; then \
	  $(DISKTOOL) put $(DISK) "$(GCC_TREE)" /system/packages/; \
	  $(DISKTOOL) put $(DISK) "$(BUILD)/gcc/disk/gcc.nxf" /system/commands/gcc.nxf; \
	  echo "disk: packaged GCC under /system/packages/gcc"; \
	fi
	$(DISKTOOL) put $(DISK) $(DEMO_BAP) /home/videos/demo.bap
	@for video in $(wildcard $(VIDEOS_DIR)/*.bap $(VIDEOS_DIR)/*.BAP); do \
	  name=$$(basename "$$video" | tr 'A-Z' 'a-z'); \
	  $(DISKTOOL) put $(DISK) "$$video" "/home/videos/$$name" || exit 1; \
	  echo "disk: packaged video $$name"; \
	done
	@echo "disk: $(DISK) ready ($(DISK_SIZE_MB) MiB, $$($(DISKTOOL) format $(DISK)))"

# --- Real hardware ------------------------------------------------------------
# `make usb` writes $(USB_IMG); docs/HARDWARE.md says how to boot it.

nodeboot:
	cd tools/nodeboot && cargo build --release --target x86_64-unknown-uefi

usb: $(USB_IMG)
$(USB_IMG): nodeboot kernel modules $(DISK) grub/grub-usb.cfg scripts/build-usb-image.sh scripts/mkgpt.py
	scripts/build-usb-image.sh $(USB_IMG) $(KERNEL) $(DISK) $(NODEBOOT) grub/grub-usb.cfg \
	  $(foreach m,$(BOOT_SET),$(MODULE_DIR)/$(m).nxf)

# The stick, booted the way a laptop boots it: UEFI firmware (OVMF), the
# image as a USB mass-storage device, a USB keyboard and mouse on an xHCI
# controller and no PS/2 controller at all, and two GPUs -- the one OVMF
# starts on, and a second one behind a PCIe root port standing in for the
# discrete GPU an HDMI port is wired to. `nodeboot` picks the second one
# (DISPLAY.CFG says `external`, because QEMU's displays report no EDID).
USB_QEMU_FLAGS = -machine q35,i8042=off -cpu $(QEMU_CPU) -smp $(QEMU_SMP) -m 1G \
	-no-reboot -no-shutdown \
	-drive if=pflash,format=raw,readonly=on,file=$(OVMF_CODE) \
	-drive if=pflash,format=raw,file=$(BUILD)/ovmf-vars.fd \
	-device VGA,id=internal \
	-device pcie-root-port,id=rp1,chassis=1 -device bochs-display,id=external,bus=rp1 \
	-device qemu-xhci,id=xhci \
	-drive if=none,id=stick,format=raw,file=$(BUILD)/nodeos-usb-run.img \
	-device usb-storage,bus=xhci.0,drive=stick,bootindex=0 \
	-device usb-kbd,bus=xhci.0 -device usb-hub,bus=xhci.0,port=3 -device usb-mouse,bus=xhci.0,port=3.2

run-usb: $(USB_IMG)
	cp $(OVMF_VARS) $(BUILD)/ovmf-vars.fd
	NODEOS_DISPLAY=external scripts/build-usb-image.sh $(BUILD)/nodeos-usb-run.img $(KERNEL) $(DISK) $(NODEBOOT) grub/grub-usb.cfg \
	  $(foreach m,$(BOOT_SET),$(MODULE_DIR)/$(m).nxf) >/dev/null
	$(QEMU) $(QEMU_ACCEL) $(USB_QEMU_FLAGS) -serial stdio

# Boots the stick headless, types at the shell through the USB keyboard, and
# checks the result on the second GPU's screen (scripts/usb-test.py).
test-usb: $(USB_IMG)
	cp $(OVMF_VARS) $(BUILD)/ovmf-vars.fd
	NODEOS_DISPLAY=external scripts/build-usb-image.sh $(BUILD)/nodeos-usb-run.img $(KERNEL) $(DISK) $(NODEBOOT) grub/grub-usb.cfg \
	  $(foreach m,$(BOOT_SET),$(MODULE_DIR)/$(m).nxf) >/dev/null
	python3 scripts/usb-test.py "$(QEMU) $(QEMU_ACCEL) $(USB_QEMU_FLAGS)"

# The homebrew demo: an original 1-bit video and chiptune, generated by a C
# program rather than stored, so the tree carries no video at all.
demo-video: $(DEMO_BAP)
$(DEMO_BAP): user/video/tools/gen_demo.c user/video/tools/pack_bap.c
	@mkdir -p $(BUILD)/videos
	cc -O2 -o $(BUILD)/videos/gen_demo user/video/tools/gen_demo.c -lm
	cc -O2 -o $(BUILD)/videos/pack_bap user/video/tools/pack_bap.c
	$(BUILD)/videos/gen_demo $(BUILD)/videos/demo.gray $(BUILD)/videos/demo.pcm
	$(BUILD)/videos/pack_bap $(BUILD)/videos/demo.gray $(BUILD)/videos/demo.pcm $@
	@rm -f $(BUILD)/videos/demo.gray $(BUILD)/videos/demo.pcm

# --- Debug ------------------------------------------------------------------

debug: $(ISO) $(DISK)
	$(QEMU) $(QEMU_FLAGS) -cdrom $(ISO) -serial stdio -s -S

# --- Checks -----------------------------------------------------------------

# Headless self-tests: the kernel runs them on every boot and powers off with a
# status. This is the fast, no-display check.
test: $(ISO_TEST) $(DISK)
	@scripts/run-tests.sh

# Filesystem: type at the shell, then read the same disk back on the host.
test-fs: $(ISO) $(DISK)
	@scripts/run-fs-test.sh

# Listening sockets: httpd in the guest, curl on the host.
test-httpd: lx-apps $(ISO) $(DISK)
	@scripts/run-httpd-test.sh

# NodeFS snapshots: snapshot and roll back at the shell, check on the host.
test-snapshot: tools $(ISO) $(DISK)
	@scripts/run-snapshot-test.sh

# Kill services from the shell; the supervisor restarts them on the same channels.
test-restart: $(ISO) $(DISK)
	@scripts/run-restart-test.sh

# The console apps (sysinfo, tree, bench) run from the shell.
test-apps: $(ISO) $(DISK)
	@scripts/run-apps-test.sh

# The C compiler: run it on a program on the disk and check the output.
test-cc: $(ISO) $(DISK)
	@scripts/run-cc-test.sh

# Linux programs: a musl C test and Lua 5.4, run from the shell. Builds them
# first, which fetches musl and Lua the first time.
test-lua: lx-apps $(ISO) $(DISK)
	$(DISKTOOL) put $(DISK) $(LX_DIR)/*.nxf /system/commands/
	@scripts/run-lua-test.sh

# Unmodified Linux binaries, built on the host (static glibc, static PIE,
# dynamic glibc, C++, Debian's ls/sort/sha256sum, and Go when it is
# installed), run through the `linux` loader with a Linux root of the
# host's libraries at /system/linux.
test-linux: lx-apps $(ISO) $(DISK)
	scripts/build-linux-tests.sh
	$(DISKTOOL) put $(DISK) $(LX_DIR)/*.nxf /system/commands/
	$(DISKTOOL) mkdir $(DISK) /home/linux /system/linux
	$(DISKTOOL) put $(DISK) build/linux-root/lib64 build/linux-root/usr /system/linux/
	$(DISKTOOL) put $(DISK) build/linux-tests/* /home/linux/
	@scripts/run-linux-test.sh

# OpenGL in software: glvnd, Mesa's llvmpipe and EGL on liblx's Wayland
# compositor, from a Linux root with Mesa in it (docs/HOI4.md, M5). Mesa and
# LLVM are ~200 MiB, so this disk is larger.
test-gl: DISK_SIZE_MB = 1024
test-gl: lx-apps $(ISO) $(DISK)
	scripts/build-linux-tests.sh
	LINUX_ROOT=$(BUILD)/linux-root-gl scripts/build-linux-root.sh --gl build/linux-tests/eglgl
	$(DISKTOOL) put $(DISK) $(LX_DIR)/*.nxf /system/commands/
	$(DISKTOOL) mkdir $(DISK) /home/linux /system/linux
	$(DISKTOOL) put $(DISK) $(BUILD)/linux-root-gl/lib64 $(BUILD)/linux-root-gl/usr /system/linux/
	$(DISKTOOL) put $(DISK) build/linux-tests/eglgl /home/linux/
	@scripts/run-gl-test.sh

# The network stack, without curl in the way: DHCP, a TCP fetch from a server on
# the host, and a DNS lookup for a name on the internet, driven by `netprobe`.
test-net: $(ISO) $(DISK)
	@scripts/run-net-test.sh

# curl, built from upstream source: fetch a file over TCP, save it to the disk,
# read it back, then fetch a page from the internet.
test-curl: curl $(ISO) $(DISK)
	$(DISKTOOL) put $(DISK) $(LX_DIR)/curl.nxf /system/commands/
	@scripts/run-curl-test.sh

# kirc, built from upstream source: register with an IRC server on the host,
# join a channel, send a message, read the server's lines back, and quit.
test-kirc: kirc $(ISO) $(DISK)
	$(DISKTOOL) put $(DISK) $(LX_DIR)/kirc.nxf /system/commands/
	@scripts/run-kirc-test.sh

# GCC on NodeOS: compile a C program from the disk and run it, then compile
# two files separately and link them. Builds GCC first (`make gcc`).
test-gcc: gcc $(ISO) $(DISK)
	$(DISKTOOL) put $(DISK) "$(GCC_TREE)" /system/packages/
	$(DISKTOOL) put $(DISK) "$(BUILD)/gcc/disk/gcc.nxf" /system/commands/gcc.nxf
	$(DISKTOOL) put $(DISK) user/gcc/tests/sieve.c user/gcc/tests/main.c user/gcc/tests/util.c /home/examples/
	@scripts/run-gcc-test.sh

# The text editor: type, save, and read the file back on the host.
test-edit: $(ISO) $(DISK)
	@scripts/run-edit-test.sh

# Sound: boot, run Doom from the shell, and check the recorded WAV is not
# silence.
test-audio: $(ISO) $(DISK)
	@scripts/run-audio-test.sh

# The video player: browse to the demo, play it with the wav backend,
# screendump it mid-video, exercise its keys, and check picture, sound and exit.
test-video: $(ISO) $(DISK)
	@scripts/run-video-test.sh

# Shell workflows and fullscreen foreground applications, driven through QEMU.
# Boot Linux under the hypervisor and read its output back (docs/VM.md).
test-vm: $(ISO) $(DISK) $(VM_FILES)
	$(DISKTOOL) mkdir $(DISK) /system/vm
	$(DISKTOOL) put $(DISK) $(VM_FILES) /system/vm/
	@DISK=$(abspath $(DISK)) scripts/run-vm-test.sh

test-shell: $(ISO) $(DISK)
	@python3 scripts/shell-test.py

# The shell's variables, chaining, redirection and file commands, checked by
# reading the disk back.
test-shell-features: $(ISO) $(DISK)
	@scripts/run-shell-features-test.sh

# The editor's buffer, undo and syntax highlighting, on the host.
test-editor:
	@mkdir -p $(BUILD)
	rustc --edition=2021 --test user/edit/src/units.rs -o $(BUILD)/editor-test
	@$(BUILD)/editor-test

# mlcde as the window manager (docs/MLCDE.md): started from the shell with
# `&`, it tiles the console and doom, runs a program from its launcher and
# closes a window. Needs `make mlcde` first.
test-desktop: $(ISO) $(DISK)
	@test -f $(LX_DIR)/mlcde.nxf || { echo "test-desktop: run 'make mlcde' first" >&2; exit 1; }
	@python3 scripts/desktop-test.py $(DISK)

test-shell-parser:
	@mkdir -p $(BUILD)
	rustc --edition=2021 --test user/shell/src/syntax.rs -o $(BUILD)/shell-parser-test
	@$(BUILD)/shell-parser-test

# NodeFS on the host: the format, the tree, crash consistency at every write
# of a commit, and a random workload checked against a model.
test-nodefs:
	cd nodefs && cargo test --release

test-fat-read:
	@mkdir -p $(BUILD)
	rustc --edition=2021 --test user/fs/tests/read.rs -o $(BUILD)/fat-read-test
	@$(BUILD)/fat-read-test

test-terminal:
	@mkdir -p $(BUILD)
	rustc --edition=2021 --test user/libdraw/src/lib.rs -o $(BUILD)/terminal-test
	@$(BUILD)/terminal-test

# Doom's mini-libc, built for the host so it can be checked directly.
test-doom-libc:
	@mkdir -p $(BUILD)
	gcc -O2 -std=gnu99 -Wall -ffreestanding -nostdinc \
	    -isystem $$(gcc -print-file-name=include) -I user/doom/include \
	    -mno-red-zone -fno-pic -fno-stack-protector -mgeneral-regs-only \
	    -fno-asynchronous-unwind-tables -nostdlib -static -Wl,-e,_start \
	    -o $(BUILD)/doom-libc-test \
	    user/doom/tests/libc_test.c user/doom/tests/mem_shim.c user/doom/libc/*.c
	@$(BUILD)/doom-libc-test

# Hostile-userspace stress cases (tests/stress/README.md). The binary is
# packaged on its own, outside $(MODULE_DIR), so it never reaches the normal
# disk; the harness copies it onto a scratch copy of the disk for each boot.
# Its capability list is deliberately minimal: `caps-undeclared` checks that
# the kernel honours it. STRESS_CAPS overrides it, e.g. to give it CLOCK.
STRESS_DIR  := $(BUILD)/stress
STRESS_NXF  := $(STRESS_DIR)/stress.nxf
STRESS_CAPS ?= --cap CHANNEL --cap MEMORY

stress: tools user
	@mkdir -p $(STRESS_DIR)
	$(NXFPACK) $(USER_DIR)/stress -o $(STRESS_NXF) --name stress $(STRESS_CAPS) \
		--stack 256K --heap 2M --max-memory 16M

# One fresh QEMU boot per case. `make test-stress CASES="overflow-transfer
# chan-nest-drop"` runs a subset; `tests/stress/run.sh --list` names them all.
test-stress: stress $(ISO) $(DISK)
	@STRESS_BASE_DISK=$(abspath $(DISK)) tests/stress/run.sh $(CASES)

# --- Maintenance ------------------------------------------------------------

fmt:
	cd kernel && cargo fmt

clippy:
	cd kernel && cargo clippy $(CARGO_FLAGS)

clean:
	rm -rf $(BUILD) target tools/target

help:
	@printf '%s\n' \
	  'NodeOS' \
	  '' \
	  '  make          Build the kernel, userspace, ISO and disk' \
	  '  make run      Boot the full-screen shell in QEMU' \
	  '  make run-hoi4  Boot NodeOS; type source /home/hoi4 to start the game' \
	  '  make hoi4-disk Rebuild the HOI4 disk and bundle Linux guest files' \
	  '  make usb      Build a USB stick image for real machines (docs/HARDWARE.md)' \
	  '  make run-hollywood  Boot with Debian'"'"'s hollywood (tmux and its widgets) in /system/linux' \
	  '  make run-vm        Boot with a Linux guest ready: type vm (KVM with nesting; docs/VM.md)' \
	  '' \
	  'Debug and CI' \
	  '  make debug         Boot and wait for GDB on :1234' \
	  '  make test          Headless kernel self-tests' \
	  '  make test-usb      Boot the USB stick under UEFI with USB input and two GPUs' \
	  '  make run-usb       The same machine, interactively' \
	  '  make test-fs       Filesystem I/O through the shell' \
	  '  make test-snapshot NodeFS snapshot and rollback' \
	  '  make test-httpd    httpd in the guest, fetched from the host' \
	  '  make test-apps     Run the console apps from the shell' \
	  '  make test-cc       Compile and run a C program with cc' \
	  '  make test-lua      Run Lua 5.4 and a C program built against musl' \
	  '  make test-linux    Run unmodified Linux binaries (static and dynamic glibc, C++, Go)' \
	  '  make test-vm       Boot Linux as a guest under the hypervisor and type at its shell' \
	  '  make test-gl       Draw with OpenGL (Mesa llvmpipe) on Wayland and check the picture' \
	  '  make lx-apps       Build the Linux programs (musl + liblx) into build/lx' \
	  '  make curl          Build curl from upstream source into build/lx' \
	  '  make kirc          Build kirc from upstream source into build/lx' \
	  '  make gcc           Build GCC and binutils for NodeOS into build/gcc' \
	  '  make demo-video    Generate the homebrew demo video (build/videos/DEMO.BAP)' \
	  '  make test-net      Check the network stack: DHCP, TCP, DNS' \
	  '  make test-curl     Run curl against the host and the internet' \
	  '  make test-kirc     Run kirc against an IRC server on the host' \
	  '  make test-gcc      Compile, link and run C programs with GCC on NodeOS' \
	  '  make test-edit     Edit and save a file with the editor' \
	  '  make test-audio    Check sound using QEMU'"'"'s wav backend' \
	  '  make test-video    Play the demo video and check picture and sound' \
	  '  make test-shell    Check shell workflows and fullscreen apps' \
	  '  make test-shell-parser  Check quotes, escapes, variables and operators' \
	  '  make test-shell-features  Check variables, &&/||, redirection, file commands' \
	  '  make test-editor   Check the editor buffer and highlighting on the host' \
	  '  make test-fat-read Check batched and fragmented disk reads' \
	  '  make test-nodefs   Check NodeFS on the host, crashes included' \
	  '  make test-terminal Check cursor and bounded scrollback state' \
	  '  make test-doom-libc  Run the Doom mini-libc host test' \
	  '  make test-stress    Boot once per hostile-userspace case (tests/stress)' \
	  '  make fmt           Format the kernel' \
	  '  make clippy        Lint the kernel' \
	  '  make clean         Remove build artifacts' \
	  '' \
	  'Overrides: PROFILE=debug QEMU_MEM=1G QEMU_ACCEL="-accel tcg" DOOM_WAD=/path/to/doom.wad' \
	  '           DISK_SIZE_MB=512 AUDIODEV=none'
