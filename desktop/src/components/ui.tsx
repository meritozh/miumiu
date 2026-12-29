import { colorScheme, type JSX, type ViewRef, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";

export const INPUT_CLASS =
  "rounded-lg border border-input bg-background px-3 py-2 text-[13px] text-foreground";

export function accentBlue(): string {
  return colorScheme() === "dark" ? "#0A84FF" : "#007AFF";
}

export function ErrorBanner(props: {
  message: string;
  onDismiss: () => void;
  class?: string;
}) {
  return (
    <View
      class={`flex-row items-center justify-between rounded-xl border border-destructive/40 bg-destructive/10 py-2 ${props.class ?? "px-3"}`}
    >
      <Text class="text-[12px] text-destructive flex-1 pr-3">{props.message}</Text>
      <View role="button" accessibilityLabel={t("common.dismissErrorA11y")} onPress={props.onDismiss}>
        <Text class="text-[12px] font-medium text-destructive">{t("common.dismiss")}</Text>
      </View>
    </View>
  );
}

export function CenteredErrorView(props: {
  title: string;
  message: string;
  buttonLabel: string;
  accessibilityLabel: string;
  testID?: string;
  onRetry: () => void;
}) {
  return (
    <View class="flex-1 items-center justify-center bg-background p-8 gap-3">
      <Text class="text-[16px] font-semibold text-destructive">{props.title}</Text>
      <Text class="text-[13px] text-muted-foreground">{props.message}</Text>
      <View
        testID={props.testID}
        role="button"
        accessibilityLabel={props.accessibilityLabel}
        class="rounded-lg bg-primary px-4 py-2"
        onPress={props.onRetry}
      >
        <Text class="text-[13px] font-medium text-white">{props.buttonLabel}</Text>
      </View>
    </View>
  );
}

export function Button(props: {
  buttonRef?: (node: ViewRef) => void;
  testID?: string;
  label: string;
  accessibilityLabel?: string;
  class?: string;
  textClass?: string;
  disabled?: boolean;
  onPress: () => void;
}) {
  return (
    <View
      ref={node => { props.buttonRef?.(node); }}
      testID={props.testID}
      role="button"
      accessibilityLabel={props.accessibilityLabel ?? props.label}
      class={props.class}
      disabled={props.disabled}
      onPress={props.onPress}
    >
      <Text class={props.textClass}>{props.label}</Text>
    </View>
  );
}

export function IconButton(props: {
  testID?: string;
  accessibilityLabel: string;
  class?: string;
  disabled?: boolean;
  onPress: () => void;
  children?: JSX.Element;
}) {
  return (
    <View
      testID={props.testID}
      role="button"
      accessibilityLabel={props.accessibilityLabel}
      class={props.class ?? "p-1.5 rounded-md hover:bg-secondary active:bg-secondary"}
      disabled={props.disabled}
      onPress={props.onPress}
    >
      {props.children}
    </View>
  );
}

export function Field(props: { label: string; class?: string; children?: JSX.Element }) {
  return (
    <View class={props.class ?? "gap-1.5"}>
      <Text class="text-[12px] font-medium text-muted-foreground">{props.label}</Text>
      {props.children}
    </View>
  );
}

export function FolderField(props: {
  label: string;
  testID: string;
  browseTestID: string;
  browseLabel: string;
  placeholder?: string;
  value: string;
  onChange: (value: string) => void;
  onBrowse: () => void;
}) {
  return (
    <Field label={props.label}>
      <View class="flex-row items-center gap-2">
        <Input
          testID={props.testID}
          placeholder={props.placeholder}
          value={props.value}
          onChange={(e) => props.onChange(e.value)}
          class={`flex-1 ${INPUT_CLASS}`}
        />
        <Button
          testID={props.browseTestID}
          label={t("common.browse")}
          accessibilityLabel={props.browseLabel}
          class="rounded-lg border border-border bg-secondary px-3 py-2 hover:bg-accent"
          textClass="text-[12px] font-medium text-foreground"
          onPress={props.onBrowse}
        />
      </View>
    </Field>
  );
}

export function PillOption(props: {
  testID: string;
  label: string;
  accessibilityLabel?: string;
  active: boolean;
  class?: string;
  idleClass?: string;
  textSize?: string;
  onPress: () => void;
}) {
  return (
    <Button
      testID={props.testID}
      label={props.label}
      accessibilityLabel={props.accessibilityLabel ?? props.label}
      class={`${props.class ?? "rounded-lg border px-3 py-1.5"} ${
        props.active
          ? "border-primary bg-primary"
          : props.idleClass ?? "border-border bg-background hover:bg-secondary"
      }`}
      textClass={`${props.textSize ?? "text-[12px]"} font-medium ${
        props.active ? "text-white" : "text-foreground"
      }`}
      onPress={props.onPress}
    />
  );
}
