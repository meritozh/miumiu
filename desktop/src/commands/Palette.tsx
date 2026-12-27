import { Overlay, Text } from "nsh";
import { Command, MenuButton } from "nsh/base";
import { t } from "nsh/i18n";
import { COMMANDS, dispatch, paletteOpen } from "./registry";

function items() {
  return COMMANDS.filter(c => !("enabled" in c) || c.enabled())
    .map(c => ({ id: c.id, label: t(c.titleKey) }));
}

export function CommandMenu() {
  return (
    <MenuButton
      testID="commands-menu"
      items={items().filter(c => ["miumiu::OpenPalette", "miumiu::ResetLayout", "miumiu::ClearCustomKeymap"].includes(c.id))}
      onSelect={({ id }) => dispatch(id)}
    >
      <Text class="px-2 py-1 text-[12px] text-primary">{t("commands.menu")}</Text>
    </MenuButton>
  );
}

export function Palette() {
  const close = () => paletteOpen.set(false);
  return (
    <If when={paletteOpen()}>
      <Overlay onPressOutside={close} onCancel={close} class="inset-0 items-center justify-center bg-black/30 p-4">
        <Command
          testID="command-palette"
          autoFocus={true}
          accessibilityLabel={t("commands.palette")}
          placeholder={t("commands.placeholder")}
          items={items().filter(c => c.id !== "miumiu::OpenPalette")}
          onSelect={({ id }) => dispatch(id)}
          onCancel={close}
          class="w-full max-w-[480px] rounded-xl border border-border bg-card p-2 shadow-xl"
          searchClass="p-3 text-foreground"
          listClass="max-h-[340px]"
          itemClass="p-2 rounded-md text-foreground focus:bg-secondary hover:bg-secondary"
        />
      </Overlay>
    </If>
  );
}
