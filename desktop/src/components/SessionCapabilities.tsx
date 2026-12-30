import { computed, linkedSignal, Text, View } from "nsh";
import { t } from "nsh/i18n";
import {
  agentsFileLabel, catalogLabel, featureLabel, needsNewSession, ontologyLabel, scriptLabel, skillRejectLabel, toolLabel,
} from "../capabilityLabels";
import { modeChipLabel } from "../harnessLabels";
import { activeSessionId, activeSessionExpired, refreshCapabilities, sessionCapabilities, sessionCapabilitiesLoading } from "../store";
import type { BuiltinCapabilities, SessionCapabilities as Snapshot, ToolRow } from "../types";
import { Button } from "./ui";

const row = (name: string, state: string) => t("inspector.capabilities.row", { name, state });
const tool = ({ name, state }: ToolRow) => row(name, toolLabel(state));
const access = (enabled: boolean) => enabled ? t("inspector.capabilities.enabled") : t("inspector.capabilities.disabled");

function summary({ agent, profile, ceiling, mode, memory }: Snapshot) {
  const name = "builtin" in agent ? t("inspector.capabilities.builtin")
    : t("inspector.capabilities.external", { profile: agent.external.profile });
  return [
    t("inspector.capabilities.profile", { agent: name, id: profile.id, revision: String(profile.revision) }),
    t("inspector.capabilities.mode", { ceiling: modeChipLabel(ceiling), mode: modeChipLabel(mode) }),
    t("inspector.capabilities.memory", { reads: access(memory.reads), learns: access(memory.learns) }),
  ];
}

function builtinDetails({ tools, skills, mcp, ontology }: BuiltinCapabilities) {
  const skillRows = skills.skills.length > 0 || skills.instructions !== "unavailable"
    ? [row(t("inspector.capabilities.instructions"), toolLabel(skills.instructions))]
    : [];
  for (const { name, source, described, catalog, scripts } of skills.skills) {
    skillRows.push(skills.instructions === "ungranted"
      ? row(name, source)
      : t("inspector.capabilities.skill", { name, source, catalog: catalogLabel(catalog) }));
    if (!described) skillRows.push(t("inspector.capabilities.undescribed"));
    for (const script of scripts) skillRows.push(row(script.name, scriptLabel(script.state)));
  }
  for (const { source, reason } of skills.rejected) {
    skillRows.push(t("inspector.capabilities.rejected", { source, reason: skillRejectLabel(reason) }));
  }
  const servers = mcp.flatMap(server => [
    row(server.server, server.connected ? t("inspector.capabilities.connected") : t("inspector.capabilities.disconnected")),
    ...server.tools.map(tool),
  ]);
  const ontologyRows = [ontologyLabel(ontology)];
  if (typeof ontology === "object" && "ready" in ontology) ontologyRows.push(...ontology.ready.map(tool));
  return [
    { title: t("inspector.capabilities.tools"), rows: tools.map(tool) },
    { title: t("inspector.capabilities.skills"), rows: skillRows },
    { title: t("inspector.capabilities.servers"), rows: servers },
    { title: t("inspector.capabilities.ontology"), rows: ontologyRows },
  ];
}

function sections(caps: Snapshot | null, expanded: boolean) {
  if (!caps) return [];
  const rows = summary(caps);
  if (needsNewSession(caps)) rows.push(t("inspector.capabilities.hint"));
  const groups = [{ title: "", rows }];
  if ("external" in caps.agent) {
    if (!caps.agent.external.configured) rows.push(t("inspector.capabilities.unconfigured"));
    rows.push(t("inspector.capabilities.notice"));
  } else {
    if (!caps.agent.builtin.bound) rows.push(t("inspector.capabilities.unbound"));
    if (!expanded) return groups;
    groups.push({
      title: t("inspector.capabilities.workspaceInstructions"),
      rows: caps.agent.builtin.agentsFiles.map(({ path, state }) => row(path, agentsFileLabel(state))),
    });
  }
  const grants = caps.features.filter(f => f.granted).map(f => featureLabel(f.feature));
  groups.push({ title: t("inspector.capabilities.grants"), rows: grants });
  if ("builtin" in caps.agent) groups.push(...builtinDetails(caps.agent.builtin));
  return groups;
}

export function SessionCapabilities() {
  const expanded = linkedSignal(() => { activeSessionId(); return false; });
  const groups = computed(() => sections(sessionCapabilities(), expanded()));
  return (
    <View class="gap-1.5">
      <View class="flex-row gap-3">
        <Button testID="inspector-capabilities-refresh"
          label={sessionCapabilitiesLoading() ? t("inspector.capabilities.loading") : t("inspector.capabilities.refresh")}
          textClass="text-[12px] text-primary"
          disabled={!activeSessionId() || activeSessionExpired() || sessionCapabilitiesLoading()}
          onPress={() => void refreshCapabilities()} />
        <If when={sessionCapabilities()?.agent && "builtin" in sessionCapabilities()!.agent}>
          <Button testID="inspector-capabilities-details"
            label={expanded() ? t("inspector.capabilities.collapse") : t("inspector.capabilities.details")}
            textClass="text-[12px] text-primary" onPress={() => expanded.set(!expanded())} />
        </If>
      </View>
      <Each of={groups()} key={group => group.title}>
        {group => (
          <View class="gap-1">
            <If when={group().title.length > 0}>
              <Text class="text-[12px] font-semibold text-sidebar-foreground mt-1">{group().title}</Text>
            </If>
            <Each of={group().rows.length ? group().rows : [t("inspector.capabilities.none")]} key={(_, i) => i}>
              {line => <Text class="text-[12px] text-sidebar-foreground">{line()}</Text>}
            </Each>
          </View>
        )}
      </Each>
    </View>
  );
}
