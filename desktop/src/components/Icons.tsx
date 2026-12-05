import { colorScheme, Image } from "nsh";

interface IconProps {
  size?: number;
  color?: string;
}

function defaultStroke(): string {
  return colorScheme() === "dark" ? "#e5e7eb" : "#374151";
}

function mutedStroke(): string {
  return colorScheme() === "dark" ? "#9ca3af" : "#6b7280";
}

function svgDataUri(paths: string, stroke: string, size: number, fill = "none"): string {
  const svg =
    `<svg xmlns="http://www.w3.org/2000/svg" width="${size}" height="${size}" viewBox="0 0 24 24" ` +
    `fill="${fill}" stroke="${stroke}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">` +
    `${paths}</svg>`;
  return `data:image/svg+xml;base64,${btoa(svg)}`;
}

function SvgIcon(props: {
  size?: number;
  color?: string;
  muted?: boolean;
  paths: string;
}) {
  return (
    <Image
      src={svgDataUri(
        props.paths,
        props.color ?? (props.muted ? mutedStroke() : defaultStroke()),
        props.size ?? 16,
      )}
      style={{ width: props.size ?? 16, height: props.size ?? 16 }}
    />
  );
}

export function SidebarIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 16}
      color={props.color}
      muted
      paths='<rect width="18" height="18" x="3" y="3" rx="3"/><path d="M9 3v18"/>'
    />
  );
}

export function InspectorIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 16}
      color={props.color}
      muted
      paths='<rect width="18" height="18" x="3" y="3" rx="3"/><path d="M15 3v18"/>'
    />
  );
}

export function ComposeIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 16}
      color={props.color}
      muted
      paths='<path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.375 2.625a2.121 2.121 0 1 1 3 3L12 15l-4 1 1-4Z"/>'
    />
  );
}

export function FolderIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 15}
      color={props.color}
      muted
      paths='<path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/>'
    />
  );
}

export function PlusIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 15}
      color={props.color}
      muted
      paths='<path d="M5 12h14"/><path d="M12 5v14"/>'
    />
  );
}

export function SettingsIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 16}
      color={props.color}
      muted
      paths='<path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/>'
    />
  );
}

export function BotIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 16}
      color={props.color}
      paths='<path d="M12 8V4H8"/><rect width="16" height="12" x="4" y="8" rx="2"/><path d="M2 14h2"/><path d="M20 14h2"/><path d="M15 13v2"/><path d="M9 13v2"/>'
    />
  );
}

export function EditIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      muted
      paths='<path d="M17 3a2.85 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/>'
    />
  );
}

export function CopyIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      muted
      paths='<rect width="13" height="13" x="9" y="9" rx="2" ry="2"/><path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1"/>'
    />
  );
}

export function CheckIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      paths='<path d="M20 6 9 17l-5-5"/>'
    />
  );
}

export function ForkIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      muted
      paths='<circle cx="12" cy="18" r="2.5"/><circle cx="6" cy="6" r="2.5"/><circle cx="18" cy="6" r="2.5"/><path d="M18 8.5v1a3 3 0 0 1-3 3H9a3 3 0 0 1-3-3v-1"/><path d="M12 12.5v3"/>'
    />
  );
}

export function ChevronRightIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 13}
      color={props.color}
      muted
      paths='<path d="m9 18 6-6-6-6"/>'
    />
  );
}

export function ChevronDownIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 13}
      color={props.color}
      muted
      paths='<path d="m6 9 6 6 6-6"/>'
    />
  );
}

export function CloudModelIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      muted
      paths='<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/>'
    />
  );
}

export function ArrowUpIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 15}
      color={props.color ?? "#ffffff"}
      paths='<path d="m5 12 7-7 7 7"/><path d="M12 19V5"/>'
    />
  );
}

export function StopIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 13}
      color={props.color ?? "#ffffff"}
      paths='<rect width="12" height="12" x="6" y="6" rx="2"/>'
    />
  );
}

export function FileDocIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      paths='<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/>'
    />
  );
}

export function CloseIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 13}
      color={props.color}
      muted
      paths='<path d="M18 6 6 18"/><path d="m6 6 12 12"/>'
    />
  );
}

export function TrashIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 14}
      color={props.color}
      muted
      paths='<path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/>'
    />
  );
}

export function MoreIcon(props: IconProps) {
  return (
    <SvgIcon
      size={props.size ?? 13}
      color={props.color}
      muted
      paths='<circle cx="12" cy="12" r="1"/><circle cx="19" cy="12" r="1"/><circle cx="5" cy="12" r="1"/>'
    />
  );
}
