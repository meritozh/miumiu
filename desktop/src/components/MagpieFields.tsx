import { linkedSignal, Scroll, signal, Text, View } from "nsh";
import { Input } from "nsh/base";
import { t } from "nsh/i18n";
import { bridge } from "../bridge";
import { gatewayStatus, magpie, refreshModels, showError } from "../store";
import type { Gateway, MagpieOverride, SettingsSnapshot } from "../types";
import { Button, Field, INPUT_CLASS, PillOption } from "./ui";

export function magpieDraft(saved: () => SettingsSnapshot | null) {
  const baseUrl = linkedSignal(() => saved()?.magpie.baseUrl ?? "");
  const apiKey = linkedSignal(() => { saved(); return ""; });
  const clear = linkedSignal(() => { saved(); return false; });
  const model = linkedSignal(() => saved()?.chatRoute?.model ?? "");
  const changed = () => baseUrl().trim() !== (saved()?.magpie.baseUrl ?? "") || !!apiKey().trim() || clear();
  const patch = (): MagpieOverride => ({
    ...(baseUrl().trim() !== (saved()?.magpie.baseUrl ?? "") ? { baseUrl: baseUrl().trim() } : {}),
    ...(apiKey().trim() ? { apiKey: apiKey().trim() } : {}),
    ...(clear() ? { clearApiKey: true } : {}),
  });
  const preview = linkedSignal<Gateway | null>(() => {
    saved();
    baseUrl();
    apiKey();
    clear();
    return null;
  });
  const pending = signal(false);
  const report = () => preview() ?? (changed() ? null : magpie());
  const refresh = async () => {
    if (pending()) return;
    const request = patch();
    pending.set(true);
    try {
      // With no edits, publish new choices before the registry validates a save.
      if (saved() && !changed()) {
        await refreshModels();
        return;
      }
      const result = await bridge.probeMagpie(request);
      if (JSON.stringify(request) === JSON.stringify(patch())) preview.set(result);
    } catch (error) {
      showError(error);
    } finally {
      pending.set(false);
    }
  };
  return { baseUrl, apiKey, clear, model, changed, patch, report, refresh, pending, saved };
}

export function MagpieFields(props: { draft: ReturnType<typeof magpieDraft>; prefix: string }) {
  const d = props.draft;
  const masked = () => d.saved()?.magpie.apiKeyMasked;
  return (
    <View class="gap-3">
      <Field label={t("magpie.address")}>
        <Input
          testID={`${props.prefix}-baseurl-input`}
          placeholder={t("magpie.automatic")}
          class={INPUT_CLASS}
          value={d.baseUrl()}
          onChange={(e) => d.baseUrl.set(e.value)}
        />
      </Field>
      <Field label={t("magpie.apiKey")}>
        <Input
          testID={`${props.prefix}-apikey-input`}
          masked={true}
          placeholder={(!d.clear() && masked()) || t("magpie.optional")}
          class={INPUT_CLASS}
          value={d.apiKey()}
          onChange={(e) => { d.apiKey.set(e.value); d.clear.set(false); }}
        />
      </Field>
      <If when={masked()}>
        <Button
          testID="magpie-clear-key"
          textClass="text-[12px] text-muted-foreground"
          label={d.clear() ? t("magpie.keep") : t("magpie.clear")}
          onPress={() => { d.apiKey.set(""); d.clear.set(!d.clear()); }}
        />
      </If>
      <View class="flex-row gap-2 items-center">
        <View class="flex-1 gap-1">
          <Text class="text-[12px] text-muted-foreground">
            {d.pending() ? t("magpie.detecting") : !d.report() && d.changed() ? t("magpie.probe") : gatewayStatus(d.report())}
          </Text>
          <If when={d.report()?.baseUrl}>
            {(url) => <Text class="text-[11px] text-muted-foreground">{url()}</Text>}
          </If>
          <If when={d.report()?.detail}>
            {(detail) => <Text class="text-[11px] text-muted-foreground">{detail()}</Text>}
          </If>
        </View>
        <Button
          testID={`${props.prefix}-refresh`}
          label={t("magpie.refresh")}
          disabled={d.pending()}
          class="rounded-lg border border-border px-3 py-2 hover:bg-secondary"
          textClass="text-[13px] text-foreground"
          onPress={() => void d.refresh()}
        />
      </View>
      <Field label={t("magpie.model")}>
        <If when={d.model()}>
          {(id) => <Text class="text-[12px] text-muted-foreground">{id()}</Text>}
        </If>
        <Scroll class="max-h-[150px]" scrollbar={true}>
          <View class="flex-row flex-wrap gap-1.5">
            <Each of={d.report()?.models ?? []} key={(m) => m.id}>
              {(item) => (
                <PillOption
                  testID={`${props.prefix}-model-${item().id}`}
                  label={item().name}
                  accessibilityLabel={item().id}
                  active={d.model() === item().id}
                  onPress={() => d.model.set(item().id)}
                />
              )}
            </Each>
          </View>
        </Scroll>
      </Field>
    </View>
  );
}
