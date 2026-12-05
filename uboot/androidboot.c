// SPDX-License-Identifier: GPL-2.0+
/*
 * Start an arm64 kernel with exactly the devicetree the previous bootloader
 * gave us, unmodified. booti cannot be used for this: it rewrites /chosen and
 * the memory node, and Android depends on what ABL put there.
 */

#include <command.h>
#include <cpu_func.h>
#include <init.h>
#include <irq_func.h>
#include <linux/kernel.h>
#include <linux/libfdt.h>
#include <mapmem.h>
#include <stdio.h>
#include <vsprintf.h>
#include <asm/u-boot-arm.h>

#define ARM64_IMAGE_MAGIC_OFFSET	56
#define ARM64_IMAGE_MAGIC		0x644d5241	/* "ARM\x64" */

static int do_androidboot(struct cmd_tbl *cmdtp, int flag, int argc, char *const argv[])
{
	void (*entry)(ulong fdt, ulong x1, ulong x2, ulong x3);
	phys_addr_t fdt = get_prev_bl_fdt_addr();
	char *endp = NULL;
	const u32 *magicp;
	void *fdt_ptr;
	ulong addr;

	if (argc != 2 || !argv[1] || !argv[1][0])
		return CMD_RET_USAGE;

	addr = hextoul(argv[1], &endp);
	if (!endp || endp == argv[1] || *endp != '\0' || addr == 0 ||
	    addr > ULONG_MAX - (ARM64_IMAGE_MAGIC_OFFSET + sizeof(u32))) {
		printf("androidboot: invalid kernel address %s\n", argv[1]);
		return CMD_RET_FAILURE;
	}
	if (addr & 0x1fffff) {
		printf("androidboot: %#lx is not 2 MiB aligned\n", addr);
		return CMD_RET_FAILURE;
	}
	magicp = map_sysmem(addr + ARM64_IMAGE_MAGIC_OFFSET, sizeof(u32));
	if (*magicp != ARM64_IMAGE_MAGIC) {
		printf("androidboot: no arm64 Image at %#lx\n", addr);
		return CMD_RET_FAILURE;
	}
	fdt_ptr = fdt ? map_sysmem(fdt, sizeof(struct fdt_header)) : NULL;
	if (!fdt_ptr || fdt_check_header(fdt_ptr)) {
		printf("androidboot: no valid devicetree from ABL (%#llx)\n", (u64)fdt);
		return CMD_RET_FAILURE;
	}

	printf("Starting kernel at %#lx, devicetree %#llx\n", addr, (u64)fdt);

	entry = map_sysmem(addr, 0);
	disable_interrupts();
	cleanup_before_linux();
	entry((ulong)fdt, 0, 0, 0);

	return CMD_RET_FAILURE;
}

U_BOOT_CMD(androidboot, 2, 0, do_androidboot,
	   "start an arm64 kernel with the previous bootloader's devicetree",
	   "<address>");
