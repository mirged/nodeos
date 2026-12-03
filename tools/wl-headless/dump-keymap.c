/* Write the default xkb keymap (evdev rules, us layout) as text: the keymap
 * liblx's compositor hands Wayland clients (scripts/build-linux-root.sh
 * installs it as /system/linux/usr/share/nodeos/keymap.xkb).
 *
 *   dump-keymap > keymap.xkb */
#include <stdio.h>
#include <stdlib.h>
#include <xkbcommon/xkbcommon.h>

int main(void)
{
	struct xkb_context *context = xkb_context_new(XKB_CONTEXT_NO_FLAGS);
	struct xkb_rule_names names = {.rules = "evdev", .model = "pc105", .layout = "us"};
	struct xkb_keymap *keymap = context ? xkb_keymap_new_from_names(context, &names, XKB_KEYMAP_COMPILE_NO_FLAGS) : NULL;
	if (!keymap) {
		fprintf(stderr, "dump-keymap: no keymap\n");
		return 1;
	}
	char *text = xkb_keymap_get_as_string(keymap, XKB_KEYMAP_FORMAT_TEXT_V1);
	fputs(text, stdout);
	free(text);
	return 0;
}
