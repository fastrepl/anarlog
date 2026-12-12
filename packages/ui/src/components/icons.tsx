import {
  AlertCircleIcon,
  ArrowDown01Icon,
  ArrowExpandIcon,
  ArrowLeft02Icon,
  ArrowRight01Icon,
  ArrowRight02Icon,
  ArrowUp02Icon,
  ArrowUpRight02Icon,
  BanIcon,
  BookOpen01Icon,
  Building03Icon,
  Calendar03Icon,
  CancelCircleIcon,
  CheckIcon,
  CheckmarkCircle02Icon,
  Clock01Icon,
  CloudIcon,
  CodeIcon,
  CopyIcon,
  CpuIcon,
  Download01Icon,
  ElectricPlugsIcon,
  ExternalLinkIcon,
  File01Icon,
  FileSpreadsheetIcon,
  FileTextIcon,
  Folder01Icon,
  GlobeIcon,
  Heading01Icon,
  Heading02Icon,
  Heading03Icon,
  HighlighterIcon,
  Image01Icon,
  InfoIcon,
  Key01Icon,
  LaptopPhoneSyncIcon,
  LayoutGridIcon,
  LayoutTwoColumnIcon,
  LeftToRightListBulletIcon,
  LeftToRightListNumberIcon,
  ListChecksIcon,
  LoaderCircleIcon,
  LockPasswordIcon,
  Login03Icon,
  Mail01Icon,
  Mail02Icon,
  MailOpen01Icon,
  Message01Icon,
  MessageSquareMoreIcon,
  MinusIcon,
  MoreHorizontalIcon,
  NoteIcon,
  PackageIcon,
  PauseIcon,
  PlayIcon,
  Plug01Icon,
  PuzzleIcon,
  QuotesIcon,
  RefreshIcon,
  RocketIcon,
  RotateCcwIcon,
  Search01Icon,
  Share08Icon,
  ShieldCheckIcon,
  SparkleIcon,
  TextBoldIcon,
  TextIcon,
  TextItalicIcon,
  TextStrikethroughIcon,
  TextUnderlineIcon,
  UserIcon,
  UsersIcon,
  VolumeHighIcon,
  XIcon,
  ZoomInIcon,
  ZoomOutIcon,
} from "@hugeicons/core-free-icons";
import {
  HugeiconsIcon,
  type HugeiconsIconProps,
  type IconSvgElement,
} from "@hugeicons/react";
import {
  forwardRef,
  type ForwardRefExoticComponent,
  type PropsWithoutRef,
  type RefAttributes,
} from "react";

export type IconWeight = "thin" | "light" | "regular" | "bold";

export type IconProps = Omit<
  HugeiconsIconProps,
  "icon" | "strokeWidth" | "fill"
> & {
  mirrored?: boolean;
  strokeWidth?: number;
  weight?: IconWeight;
};

export type Icon = ForwardRefExoticComponent<
  PropsWithoutRef<IconProps> & RefAttributes<SVGSVGElement>
>;

const strokeWidthByWeight: Record<IconWeight, number> = {
  thin: 1,
  light: 1.25,
  regular: 1.5,
  bold: 2,
};

function createIcon(icon: IconSvgElement, displayName: string): Icon {
  const Component = forwardRef<SVGSVGElement, IconProps>(
    (
      { mirrored = false, strokeWidth, style, weight = "regular", ...props },
      ref,
    ) => (
      <HugeiconsIcon
        {...props}
        ref={ref}
        fill="none"
        icon={icon}
        strokeWidth={strokeWidth ?? strokeWidthByWeight[weight]}
        style={
          mirrored
            ? {
                ...style,
                transform: [style?.transform, "scaleX(-1)"]
                  .filter(Boolean)
                  .join(" "),
                transformOrigin: style?.transformOrigin ?? "center",
              }
            : style
        }
      />
    ),
  );

  Component.displayName = displayName;
  return Component;
}

function createBrandIcon(
  path: string,
  displayName: string,
  viewBox = "0 0 24 24",
): Icon {
  const Component = forwardRef<SVGSVGElement, IconProps>(
    (
      {
        mirrored: _mirrored,
        strokeWidth: _strokeWidth,
        weight: _weight,
        size = 24,
        className,
        style,
        color = "currentColor",
        ...props
      },
      ref,
    ) => (
      <svg
        ref={ref}
        width={size}
        height={size}
        viewBox={viewBox}
        fill={color}
        className={className}
        style={style}
        {...props}
      >
        <path d={path} />
      </svg>
    ),
  );

  Component.displayName = displayName;
  return Component;
}

export const ArrowCounterClockwise = /* @__PURE__ */ createIcon(
  RotateCcwIcon,
  "ArrowCounterClockwise",
);
export const ArrowLeft = /* @__PURE__ */ createIcon(
  ArrowLeft02Icon,
  "ArrowLeft",
);
export const ArrowRight = /* @__PURE__ */ createIcon(
  ArrowRight02Icon,
  "ArrowRight",
);
export const ArrowsClockwise = /* @__PURE__ */ createIcon(
  RefreshIcon,
  "ArrowsClockwise",
);
export const ArrowsOutSimple = /* @__PURE__ */ createIcon(
  ArrowExpandIcon,
  "ArrowsOutSimple",
);
export const ArrowSquareOut = /* @__PURE__ */ createIcon(
  ExternalLinkIcon,
  "ArrowSquareOut",
);
export const ArrowUp = /* @__PURE__ */ createIcon(ArrowUp02Icon, "ArrowUp");
export const ArrowUpRight = /* @__PURE__ */ createIcon(
  ArrowUpRight02Icon,
  "ArrowUpRight",
);
export const BookOpen = /* @__PURE__ */ createIcon(BookOpen01Icon, "BookOpen");
export const Buildings = /* @__PURE__ */ createIcon(
  Building03Icon,
  "Buildings",
);
export const CalendarDots = /* @__PURE__ */ createIcon(
  Calendar03Icon,
  "CalendarDots",
);
export const CaretDown = /* @__PURE__ */ createIcon(
  ArrowDown01Icon,
  "CaretDown",
);
export const CaretRight = /* @__PURE__ */ createIcon(
  ArrowRight01Icon,
  "CaretRight",
);
export const Chat = /* @__PURE__ */ createIcon(Message01Icon, "Chat");
export const ChatCenteredDots = /* @__PURE__ */ createIcon(
  MessageSquareMoreIcon,
  "ChatCenteredDots",
);
export const Check = /* @__PURE__ */ createIcon(CheckIcon, "Check");
export const CheckCircle = /* @__PURE__ */ createIcon(
  CheckmarkCircle02Icon,
  "CheckCircle",
);
export const CircleNotch = /* @__PURE__ */ createIcon(
  LoaderCircleIcon,
  "CircleNotch",
);
export const Clock = /* @__PURE__ */ createIcon(Clock01Icon, "Clock");
export const Cloud = /* @__PURE__ */ createIcon(CloudIcon, "Cloud");
export const Code = /* @__PURE__ */ createIcon(CodeIcon, "Code");
export const Columns = /* @__PURE__ */ createIcon(
  LayoutTwoColumnIcon,
  "Columns",
);
export const Copy = /* @__PURE__ */ createIcon(CopyIcon, "Copy");
export const Cpu = /* @__PURE__ */ createIcon(CpuIcon, "Cpu");
export const Devices = /* @__PURE__ */ createIcon(
  LaptopPhoneSyncIcon,
  "Devices",
);
export const DotsThree = /* @__PURE__ */ createIcon(
  MoreHorizontalIcon,
  "DotsThree",
);
export const DownloadSimple = /* @__PURE__ */ createIcon(
  Download01Icon,
  "DownloadSimple",
);
export const Envelope = /* @__PURE__ */ createIcon(Mail01Icon, "Envelope");
export const EnvelopeOpen = /* @__PURE__ */ createIcon(
  MailOpen01Icon,
  "EnvelopeOpen",
);
export const EnvelopeSimple = /* @__PURE__ */ createIcon(
  Mail02Icon,
  "EnvelopeSimple",
);
export const File = /* @__PURE__ */ createIcon(File01Icon, "File");
export const FileText = /* @__PURE__ */ createIcon(FileTextIcon, "FileText");
export const FileXls = /* @__PURE__ */ createIcon(
  FileSpreadsheetIcon,
  "FileXls",
);
export const Folder = /* @__PURE__ */ createIcon(Folder01Icon, "Folder");
export const Globe = /* @__PURE__ */ createIcon(GlobeIcon, "Globe");
export const Highlighter = /* @__PURE__ */ createIcon(
  HighlighterIcon,
  "Highlighter",
);
export const Image = /* @__PURE__ */ createIcon(Image01Icon, "Image");
export const Info = /* @__PURE__ */ createIcon(InfoIcon, "Info");
export const Key = /* @__PURE__ */ createIcon(Key01Icon, "Key");
export const ListBullets = /* @__PURE__ */ createIcon(
  LeftToRightListBulletIcon,
  "ListBullets",
);
export const ListChecks = /* @__PURE__ */ createIcon(
  ListChecksIcon,
  "ListChecks",
);
export const ListNumbers = /* @__PURE__ */ createIcon(
  LeftToRightListNumberIcon,
  "ListNumbers",
);
export const LockSimple = /* @__PURE__ */ createIcon(
  LockPasswordIcon,
  "LockSimple",
);
export const MagnifyingGlass = /* @__PURE__ */ createIcon(
  Search01Icon,
  "MagnifyingGlass",
);
export const MagnifyingGlassPlus = /* @__PURE__ */ createIcon(
  ZoomInIcon,
  "MagnifyingGlassPlus",
);
export const MagnifyingGlassMinus = /* @__PURE__ */ createIcon(
  ZoomOutIcon,
  "MagnifyingGlassMinus",
);
export const Minus = /* @__PURE__ */ createIcon(MinusIcon, "Minus");
export const Note = /* @__PURE__ */ createIcon(NoteIcon, "Note");
export const Package = /* @__PURE__ */ createIcon(PackageIcon, "Package");
export const Pause = /* @__PURE__ */ createIcon(PauseIcon, "Pause");
export const Play = /* @__PURE__ */ createIcon(PlayIcon, "Play");
export const Plugs = /* @__PURE__ */ createIcon(Plug01Icon, "Plugs");
export const PlugsConnected = /* @__PURE__ */ createIcon(
  ElectricPlugsIcon,
  "PlugsConnected",
);
export const Prohibit = /* @__PURE__ */ createIcon(BanIcon, "Prohibit");
export const PuzzlePiece = /* @__PURE__ */ createIcon(
  PuzzleIcon,
  "PuzzlePiece",
);
export const Quotes = /* @__PURE__ */ createIcon(QuotesIcon, "Quotes");
export const Rocket = /* @__PURE__ */ createIcon(RocketIcon, "Rocket");
export const ShareNetwork = /* @__PURE__ */ createIcon(
  Share08Icon,
  "ShareNetwork",
);
export const ShieldCheck = /* @__PURE__ */ createIcon(
  ShieldCheckIcon,
  "ShieldCheck",
);
export const SignIn = /* @__PURE__ */ createIcon(Login03Icon, "SignIn");
export const Sparkle = /* @__PURE__ */ createIcon(SparkleIcon, "Sparkle");
export const SpeakerHigh = /* @__PURE__ */ createIcon(
  VolumeHighIcon,
  "SpeakerHigh",
);
export const SquaresFour = /* @__PURE__ */ createIcon(
  LayoutGridIcon,
  "SquaresFour",
);
export const TextB = /* @__PURE__ */ createIcon(TextBoldIcon, "TextB");
export const TextHOne = /* @__PURE__ */ createIcon(Heading01Icon, "TextHOne");
export const TextHThree = /* @__PURE__ */ createIcon(
  Heading03Icon,
  "TextHThree",
);
export const TextHTwo = /* @__PURE__ */ createIcon(Heading02Icon, "TextHTwo");
export const TextItalic = /* @__PURE__ */ createIcon(
  TextItalicIcon,
  "TextItalic",
);
export const TextStrikethrough = /* @__PURE__ */ createIcon(
  TextStrikethroughIcon,
  "TextStrikethrough",
);
export const TextT = /* @__PURE__ */ createIcon(TextIcon, "TextT");
export const TextUnderline = /* @__PURE__ */ createIcon(
  TextUnderlineIcon,
  "TextUnderline",
);
export const User = /* @__PURE__ */ createIcon(UserIcon, "User");
export const Users = /* @__PURE__ */ createIcon(UsersIcon, "Users");
export const WarningCircle = /* @__PURE__ */ createIcon(
  AlertCircleIcon,
  "WarningCircle",
);
export const X = /* @__PURE__ */ createIcon(XIcon, "X");
export const XCircle = /* @__PURE__ */ createIcon(CancelCircleIcon, "XCircle");
export const XLogo = /* @__PURE__ */ createBrandIcon(
  "M18.244 2.25h3.308l-7.227 8.26 8.502 11.24H16.17l-4.714-6.231-5.401 6.231H2.744l7.727-8.822L1.254 2.25H8.08l4.253 5.622L18.244 2.25zm-1.161 17.52h1.833L7.084 4.126H5.117L17.083 19.77z",
  "XLogo",
);
