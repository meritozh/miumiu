import { colorScheme, Image, View } from "nsh";
import miumiuIcon from "../../../assets/icon.png";

interface IconProps {
  size?: number;
  color?: string;
}

const defaultStroke = () => (colorScheme() === "dark" ? "#e5e7eb" : "#374151");
const mutedStroke = () => (colorScheme() === "dark" ? "#9ca3af" : "#6b7280");

function SvgIcon(props: { size?: number; color?: string; muted?: boolean; paths: string }) {
  const size = props.size ?? 16;
  const stroke = props.color ?? (props.muted ? mutedStroke() : defaultStroke());
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 24 24" ` +
    `fill="none" stroke="${stroke}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">` +
    `${props.paths}</svg>`;
  return <Image src={`data:image/svg+xml;base64,${btoa(svg)}`} style={{ width: size, height: size }} />;
}

function icon(paths: string, defaultSize: number, opts?: { muted?: boolean; defaultColor?: string }) {
  return (props: IconProps) => (
    <SvgIcon
      size={props.size ?? defaultSize}
      color={props.color ?? opts?.defaultColor}
      muted={opts?.muted}
      paths={paths}
    />
  );
}

export const SidebarIcon = icon('<rect width="18" height="18" x="3" y="3" rx="3"/><path d="M9 3v18"/>', 16, { muted: true });
export const InspectorIcon = icon('<rect width="18" height="18" x="3" y="3" rx="3"/><path d="M15 3v18"/>', 16, { muted: true });
export const ComposeIcon = icon('<path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.375 2.625a2.121 2.121 0 1 1 3 3L12 15l-4 1 1-4Z"/>', 16, { muted: true });
export const FolderIcon = icon('<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>', 15, { muted: true });
export const PlusIcon = icon('<path d="M5 12h14"/><path d="M12 5v14"/>', 15, { muted: true });
export const SettingsIcon = icon('<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>', 16, { muted: true });
export function MiuMiuIcon(props: { size?: number }) {
  const size = props.size ?? 20;
  const radius = Math.max(4, Math.round(size * 0.22));
  return (
    <View
      class="overflow-hidden border border-border/60 bg-white"
      style={{ width: size, height: size, borderRadius: radius }}
    >
      <Image src={miumiuIcon} style={{ width: size, height: size, objectFit: "cover" }} />
    </View>
  );
}
export const EditIcon = icon('<path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/>', 14, { muted: true });
export const CopyIcon = icon('<rect width="13" height="13" x="9" y="9" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>', 14, { muted: true });
export const CheckIcon = icon('<path d="M20 6 9 17l-5-5"/>', 14);
export const ForkIcon = icon('<circle cx="12" cy="18" r="2.5"/><circle cx="6" cy="6" r="2.5"/><circle cx="18" cy="6" r="2.5"/><path d="M18 8.5v1a3 3 0 0 1-3 3H9a3 3 0 0 1-3-3v-1"/><path d="M12 12.5v3"/>', 14, { muted: true });
export const ChevronRightIcon = icon('<path d="m9 18 6-6-6-6"/>', 13, { muted: true });
export const ChevronDownIcon = icon('<path d="m6 9 6 6 6-6"/>', 13, { muted: true });
export const CloudModelIcon = icon('<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/>', 14, { muted: true });
export const ArrowUpIcon = icon('<path d="m5 12 7-7 7 7"/><path d="M12 19V5"/>', 15, { defaultColor: "#ffffff" });
export const StopIcon = icon('<rect width="12" height="12" x="6" y="6" rx="2"/>', 13, { defaultColor: "#ffffff" });
export const FileDocIcon = icon('<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>', 14);
export const CloseIcon = icon('<path d="M18 6 6 18"/><path d="m6 6 12 12"/>', 13, { muted: true });
export const TrashIcon = icon('<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/>', 14, { muted: true });
export const MoreIcon = icon('<circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/><circle cx="5" cy="12" r="1"/>', 13, { muted: true });
export const IncognitoIcon = icon('<path d="M2 11h20M5 11l2.5-7 4.5 1 4.5-1 2.5 7"/><circle cx="6.5" cy="17" r="3.5"/><circle cx="17.5" cy="17" r="3.5"/><path d="M10 17q2-2 4 0"/>', 16, { muted: true });
export const MemoryIcon = icon('<path d="M9 18h6"/><path d="M10 22h4"/><path d="M15.1 14c.2-1 .7-1.7 1.4-2.5A4.6 4.6 0 0 0 18 8 6 6 0 0 0 6 8c0 1 .2 2.2 1.5 3.5.7.7 1.3 1.5 1.4 2.5"/>', 16);
