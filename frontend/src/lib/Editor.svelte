<script lang="ts">
  // Live preview editor: the recording plays in a <video> while a
  // transparent <canvas> overlays the sheet band (or falling notes) in
  // real time. Theme, band, opacity and export window edits repaint
  // immediately and feed the same RenderInput the server export takes.

  import { onDestroy, tick, untrack, type Snippet } from "svelte";
  import {
    assetFileUrl,
    createFeedback,
    createRender,
    getGhlSocialAccounts,
    ghlLoginUrl,
    isTransientPreviewError,
    pollPreviewBundle,
    previewVersion,
    startPreviewBundle,
    type Asset,
    type CropKeyframe,
    type FeedbackActiveNote,
    type FeedbackReport,
    type FeedbackScreenshot,
    type GhlAccountsResponse,
    type GhlDeliveryInput,
    type GhlSocialAccount,
    type PreviewBundle,
    type PreviewHighlight,
    type PreviewProgress,
    type Render,
    type RenderInput,
  } from "./api";
  import { decodeHighlightMaskRgba } from "./highlightMask";
  import { mipLevelFor } from "./sheetMipmap";
  import { clipStorageKey as clipKeyFor } from "./clipStorage";
  import {
    playbackStorageKey,
    readPlaybackPosition,
    writePlaybackPosition,
  } from "./playbackStorage";
  import { isPlayInterruption } from "./playbackErrors";
  import {
    readEditorSettings,
    writeEditorSettings,
  } from "./editorStorage";

  interface Props {
    projectId: string;
    backgrounds: Asset[];
    scoreAssetId: string;
    recordingAssetId: string;
    onRenderCreated: (render: Render) => void;
    assetsPanel?: Snippet;
  }

  let {
    projectId,
    backgrounds,
    scoreAssetId,
    recordingAssetId,
    onRenderCreated,
    assetsPanel,
  }: Props = $props();

  type Style = "sheet" | "falling";
  type FallingStyle = "classic" | "neon" | "minimal" | "rousseau";
  type HighlightEffect = "glow" | "fire" | "sparkle" | "rainbow";
  type TimeoutTextStyle = "bold" | "regular" | "italic" | "bold-italic";
  type BandHandle = "nw" | "ne" | "sw" | "se" | "n" | "e" | "s" | "w";
  type CropHandle = "nw" | "ne" | "sw" | "se";
  type OutputPreset = "original" | "16:9" | "9:16" | "1:1" | "4:5" | "custom";
  type PlatformPreview = "none" | "reel" | "feed";
  interface PlatformTarget {
    kind: "reel" | "feed";
    label: string;
    short: string;
    preset: OutputPreset;
    aspect: number;
  }
  interface Band {
    x: number;
    y: number;
    width: number;
    height: number;
  }
  interface ViewRect {
    x: number;
    y: number;
    width: number;
    height: number;
  }
  interface ThemeState {
    background: string;
    note_colors: string[];
    falling_hand_colors: boolean;
    right_hand_color: string;
    left_hand_color: string;
    active_color: string;
    highlight_effect: HighlightEffect;
    grid_color: string;
    show_line: boolean;
    paper_color: string;
    paper_opacity: number;
    ink_color: string;
    edge_fade: number;
    smoke: number;
  }
  interface Rgba {
    r: number;
    g: number;
    b: number;
    a: number;
  }
  interface HighlightBounds {
    minX: number;
    minY: number;
    width: number;
    height: number;
  }
  interface MaskTileSet {
    images: (HTMLImageElement | null)[];
    pending: Map<number, Promise<HTMLImageElement>>;
    touches: Map<number, number>;
  }
  interface TimeoutOverlayBox {
    x: number;
    y: number;
    width: number;
    height: number;
    fontPx: number;
  }
  interface TimeoutLayout {
    fontSize: number;
    lineHeight: number;
    padX: number;
    padY: number;
    lines: { text: string; width: number }[];
    cardX: number;
    cardY: number;
    cardW: number;
    cardH: number;
    radius: number;
  }

  const MIN_PITCH = 21;
  const MAX_PITCH = 108;
  const PITCH_COUNT = MAX_PITCH - MIN_PITCH + 1;
  const WHITE_KEY_COUNT = 52;
  const STRIKE_LINE_FRACTION = 0.85;
  const LOOKAHEAD_SECONDS = 3.4;
  const SKIP_SECONDS = 5;
  const ACTIVE_GLOW = 0.35;
  const BLACK_KEY_WIDTH_FRACTION = 0.6;
  const BLACK_KEY_HEIGHT_FRACTION = 0.62;
  // Teaser timeout constants mirror `crates/compositing/src/timeout.rs`.
  const TIMEOUT_FADE_SECONDS = 1.5;
  const TIMEOUT_TEXT_START_FRACTION = 0.35;
  const TIMEOUT_FONT_HEIGHT_FRACTION = 0.058;
  const TIMEOUT_FONT_MAX = 88;
  const TIMEOUT_FONT_MIN_INITIAL = 16;
  const TIMEOUT_FONT_MIN_SHRUNK = 10;
  const TIMEOUT_LINE_HEIGHT_MULT = 1.25;
  const TIMEOUT_PAD_X_MULT = 0.7;
  const TIMEOUT_PAD_Y_MULT = 0.55;
  const TIMEOUT_MAX_TEXT_WIDTH_FRACTION = 0.8;
  const TIMEOUT_MAX_CARD_WIDTH_FRACTION = 0.94;
  const TIMEOUT_MAX_CARD_HEIGHT_FRACTION = 0.86;
  const TIMEOUT_SHRINK_STEP = 0.86;
  const TIMEOUT_CARD_RADIUS_MULT = 0.35;
  const TIMEOUT_CARD_ALPHA = 0.62;
  const TIMEOUT_TEXT_SCALE_MIN = 0.25;
  const TIMEOUT_TEXT_SCALE_MAX = 4;
  const TIMEOUT_ITALIC_SLANT = 0.2;
  const TIMEOUT_FONT_FAMILY =
    '"Scoreline DejaVu Sans", "DejaVu Sans", "Segoe UI", Arial, sans-serif';
  const TIMEOUT_TEXT_STYLES: { value: TimeoutTextStyle; label: string }[] = [
    { value: "bold", label: "Bold" },
    { value: "regular", label: "Regular" },
    { value: "italic", label: "Italic" },
    { value: "bold-italic", label: "Bold italic" },
  ];
  const FALLING_STYLES: { value: FallingStyle; label: string; title: string }[] = [
    { value: "classic", label: "Classic", title: "Ivory white keys, dark sharps, solid note bars" },
    { value: "neon", label: "Neon", title: "Dark glowing keybed, haloed notes and lane guides" },
    { value: "minimal", label: "Minimal", title: "Flat keys with slimmer, quieter note bars" },
    {
      value: "rousseau",
      label: "Rousseau",
      title:
        "Concert look over your video: transparent stage, tall glossy keybed, rounded bars, colored bloom and sparks",
    },
  ];
  type Tool = "assets" | "style" | "frame" | "colors" | "background" | "teaser" | "export";
  const TOOLS: { value: Tool; label: string; title: string }[] = [
    { value: "assets", label: "Assets", title: "Assets & uploads" },
    { value: "style", label: "Style", title: "Style" },
    { value: "frame", label: "Frame", title: "Output frame & band" },
    { value: "colors", label: "Colors", title: "Colors & light-up" },
    { value: "background", label: "Background", title: "Background" },
    { value: "teaser", label: "Teaser", title: "Teaser timeout" },
    { value: "export", label: "Export", title: "Export" },
  ];
  const BAND_HANDLES: BandHandle[] = ["nw", "n", "ne", "e", "se", "s", "sw", "w"];
  const CROP_HANDLES: CropHandle[] = ["nw", "ne", "sw", "se"];
  const KEYFRAME_MATCH_SECONDS = 0.02;
  const MAX_CROP_KEYFRAMES = 500;
  // Default look: the notes/score band sits in the lower third of the
  // frame, slightly translucent, with faded edges so the artist's video
  // stays the star. These are the values new projects start with.
  const DEFAULT_BAND: Band = { x: 0, y: 2 / 3, width: 1, height: 1 / 3 };
  const DEFAULT_BAND_OPACITY = 0.7;
  const DEFAULT_EDGE_FADE = 0.3;
  // Version marker for the browser-local migration that moves Rousseau
  // projects off the old rainbow key effect onto the selectable track/hand
  // colors. Bump only when another one-time Rousseau color migration is due.
  const ROUSSEAU_COLOR_VERSION = 2;
  const OUTPUT_PRESETS: { value: OutputPreset; label: string }[] = [
    { value: "original", label: "Original (source size)" },
    { value: "16:9", label: "16:9 — 1920×1080 (landscape)" },
    { value: "9:16", label: "9:16 — 1080×1920 (Shorts / vertical)" },
    { value: "1:1", label: "1:1 — 1080×1080 (square)" },
    { value: "4:5", label: "4:5 — 1080×1350 (portrait post)" },
    { value: "custom", label: "Custom size…" },
  ];

  function defaultTheme(): ThemeState {
    return {
      background: "#0E0E13",
      note_colors: ["#41D1A7"],
      falling_hand_colors: false,
      right_hand_color: "#41D1A7",
      left_hand_color: "#6EC1E4",
      active_color: "#FFFFFF",
      highlight_effect: "glow",
      grid_color: "#26262F",
      show_line: true,
      paper_color: "#FFFFFF",
      paper_opacity: 1,
      ink_color: "#000000",
      edge_fade: DEFAULT_EDGE_FADE,
      smoke: 0,
    };
  }

  function defaultBand(): Band {
    return { ...DEFAULT_BAND };
  }

  function finiteNumber(value: unknown, fallback: number): number {
    return typeof value === "number" && Number.isFinite(value) ? value : fallback;
  }

  function isHexColor(value: unknown): value is string {
    return typeof value === "string" && /^#[0-9a-fA-F]{6}$/.test(value);
  }

  function sanitizeStoredRect(value: unknown, fallback: Band): Band {
    if (!value || typeof value !== "object" || Array.isArray(value)) return fallback;
    const raw = value as Record<string, unknown>;
    return sanitizeCropRect({
      x: finiteNumber(raw.x, fallback.x),
      y: finiteNumber(raw.y, fallback.y),
      width: finiteNumber(raw.width, fallback.width),
      height: finiteNumber(raw.height, fallback.height),
    });
  }

  function applyDefaultEditorSettings() {
    style = "sheet";
    fallingStyle = "classic";
    backgroundAssetId = "";
    timeoutEnabled = false;
    timeoutSec = "30";
    timeoutText = "";
    timeoutTextScale = 1;
    timeoutTextStyle = "bold";
    timeoutTextColor = "#FFFFFF";
    timeoutTextX = 0.5;
    timeoutTextY = 0.5;
    timeoutSelected = false;
    timeoutEditing = false;
    theme = defaultTheme();
    lineOverride = false;
    lineColor = "#55555F";
    band = defaultBand();
    opacity = DEFAULT_BAND_OPACITY;
    outputPreset = "original";
    platformPreview = "none";
    customWidth = 1920;
    customHeight = 1080;
    crop = { x: 0, y: 0, width: 1, height: 1 };
    cropKeyframes = [];
    allowUnreliableAlignment = false;
  }

  function applyStoredEditorSettings(project: string) {
    applyDefaultEditorSettings();
    const saved = readEditorSettings(project);
    if (!saved) return;
    if (saved.style === "sheet" || saved.style === "falling") style = saved.style;
    if (
      typeof saved.fallingStyle === "string" &&
      FALLING_STYLES.some((item) => item.value === saved.fallingStyle)
    ) {
      fallingStyle = saved.fallingStyle as FallingStyle;
    }
    if (typeof saved.backgroundAssetId === "string") {
      backgroundAssetId = saved.backgroundAssetId;
    }
    if (typeof saved.timeoutEnabled === "boolean") timeoutEnabled = saved.timeoutEnabled;
    if (typeof saved.timeoutSec === "string") {
      timeoutSec = saved.timeoutSec;
    } else if (typeof saved.timeoutSec === "number" && Number.isFinite(saved.timeoutSec)) {
      timeoutSec = String(saved.timeoutSec);
    }
    if (typeof saved.timeoutText === "string") timeoutText = saved.timeoutText;
    if (typeof saved.timeoutTextScale === "number" && Number.isFinite(saved.timeoutTextScale)) {
      timeoutTextScale = clamp(saved.timeoutTextScale, TIMEOUT_TEXT_SCALE_MIN, TIMEOUT_TEXT_SCALE_MAX);
    }
    if (
      typeof saved.timeoutTextStyle === "string" &&
      TIMEOUT_TEXT_STYLES.some((item) => item.value === saved.timeoutTextStyle)
    ) {
      timeoutTextStyle = saved.timeoutTextStyle as TimeoutTextStyle;
    }
    if (isHexColor(saved.timeoutTextColor)) timeoutTextColor = saved.timeoutTextColor.toUpperCase();
    if (typeof saved.timeoutTextX === "number" && Number.isFinite(saved.timeoutTextX)) {
      timeoutTextX = clamp(saved.timeoutTextX, 0, 1);
    }
    if (typeof saved.timeoutTextY === "number" && Number.isFinite(saved.timeoutTextY)) {
      timeoutTextY = clamp(saved.timeoutTextY, 0, 1);
    }
    const savedTheme = saved.theme;
    if (savedTheme && typeof savedTheme === "object" && !Array.isArray(savedTheme)) {
      const raw = savedTheme as Record<string, unknown>;
      const next = defaultTheme();
      if (isHexColor(raw.background)) next.background = raw.background;
      if (Array.isArray(raw.note_colors)) {
        const colors = raw.note_colors.filter(isHexColor);
        if (colors.length > 0) next.note_colors = colors;
      }
      if (typeof raw.falling_hand_colors === "boolean") {
        next.falling_hand_colors = raw.falling_hand_colors;
      }
      if (isHexColor(raw.right_hand_color)) next.right_hand_color = raw.right_hand_color;
      if (isHexColor(raw.left_hand_color)) next.left_hand_color = raw.left_hand_color;
      if (isHexColor(raw.active_color)) next.active_color = raw.active_color;
      if (
        typeof raw.highlight_effect === "string" &&
        ["glow", "fire", "sparkle", "rainbow"].includes(raw.highlight_effect)
      ) {
        next.highlight_effect = raw.highlight_effect as HighlightEffect;
      }
      if (isHexColor(raw.grid_color)) next.grid_color = raw.grid_color;
      if (typeof raw.show_line === "boolean") next.show_line = raw.show_line;
      if (isHexColor(raw.paper_color)) next.paper_color = raw.paper_color;
      if (typeof raw.paper_opacity === "number" && Number.isFinite(raw.paper_opacity)) {
        next.paper_opacity = clamp(raw.paper_opacity, 0, 1);
      }
      if (isHexColor(raw.ink_color)) next.ink_color = raw.ink_color;
      if (typeof raw.edge_fade === "number" && Number.isFinite(raw.edge_fade)) {
        next.edge_fade = clamp(raw.edge_fade, 0, 0.45);
      }
      if (typeof raw.smoke === "number" && Number.isFinite(raw.smoke)) {
        next.smoke = clamp(raw.smoke, 0, 1);
      }
      // Before this version Rousseau ignored track/hand colors, so a saved
      // rainbow effect was the only way to get color at the keys. Move that
      // old state onto Glow (selected colors) once; an explicit later
      // choice of Rainbow is kept because the version marker is saved.
      const rousseauColorVersion =
        typeof saved.rousseauColorVersion === "number" ? saved.rousseauColorVersion : 0;
      if (
        fallingStyle === "rousseau" &&
        next.highlight_effect === "rainbow" &&
        rousseauColorVersion < ROUSSEAU_COLOR_VERSION
      ) {
        next.highlight_effect = "glow";
      }
      theme = next;
    }
    if (typeof saved.lineOverride === "boolean") lineOverride = saved.lineOverride;
    if (isHexColor(saved.lineColor)) lineColor = saved.lineColor;
    if (saved.band) band = sanitizeStoredRect(saved.band, defaultBand());
    if (typeof saved.opacity === "number" && Number.isFinite(saved.opacity)) {
      opacity = clamp(saved.opacity, 0, 1);
    }
    if (
      typeof saved.outputPreset === "string" &&
      OUTPUT_PRESETS.some((item) => item.value === saved.outputPreset)
    ) {
      outputPreset = saved.outputPreset as OutputPreset;
    }
    if (
      saved.platformPreview === "none" ||
      saved.platformPreview === "reel" ||
      saved.platformPreview === "feed"
    ) {
      platformPreview = saved.platformPreview;
    }
    if (typeof saved.customWidth === "number" && Number.isFinite(saved.customWidth)) {
      customWidth = evenDim(saved.customWidth);
    }
    if (typeof saved.customHeight === "number" && Number.isFinite(saved.customHeight)) {
      customHeight = evenDim(saved.customHeight);
    }
    if (saved.crop) {
      crop = sanitizeStoredRect(saved.crop, { x: 0, y: 0, width: 1, height: 1 });
    }
    if (Array.isArray(saved.cropKeyframes)) {
      const frames: CropKeyframe[] = [];
      for (const item of saved.cropKeyframes) {
        if (!item || typeof item !== "object" || Array.isArray(item)) continue;
        const raw = item as Record<string, unknown>;
        if (
          typeof raw.time !== "number" ||
          typeof raw.x !== "number" ||
          typeof raw.y !== "number" ||
          typeof raw.width !== "number" ||
          typeof raw.height !== "number" ||
          !Number.isFinite(raw.time)
        ) {
          continue;
        }
        const rect = sanitizeCropRect({
          x: raw.x,
          y: raw.y,
          width: raw.width,
          height: raw.height,
        });
        frames.push({ time: Math.max(0, raw.time), ...rect });
        if (frames.length >= MAX_CROP_KEYFRAMES) break;
      }
      frames.sort((a, b) => a.time - b.time);
      cropKeyframes = frames;
    }
    if (typeof saved.allowUnreliableAlignment === "boolean") {
      allowUnreliableAlignment = saved.allowUnreliableAlignment;
    }
  }

  let bundle = $state<PreviewBundle | null>(null);
  let bundleLoading = $state(false);
  let bundleError = $state("");
  let bundleErrorCopyNote = $state("");
  let bundleRetryNote = $state("");
  let bundleForced = $state(false);
  let allowUnreliableAlignment = $state(false);
  /** Live server-side progress while the bundle builds; null between
   * builds and before the first OMR page reports in. */
  let bundleProgress = $state<PreviewProgress | null>(null);
  let bundlePollTimer: number | null = null;
  let bundlePollResolve: (() => void) | null = null;

  // Issue reporting from the live preview itself: paused frame, clock
  // and sounding notes ride along with the report, so triage starts
  // from what the user saw instead of a description from memory.
  let activeTool = $state<Tool | null>("assets");
  let toolInitialized = false;
  let feedbackOpen = $state(false);
  let feedbackBusy = $state(false);
  let feedbackNote = $state("");
  let feedbackDescription = $state("");
  let feedbackContact = $state("");
  let feedbackWasPlaying = $state(false);
  let style = $state<Style>("sheet");
  let fallingStyle = $state<FallingStyle>("classic");
  let backgroundAssetId = $state("");
  let backgroundImgEl = $state<HTMLImageElement | null>(null);
  let backgroundVideoEl = $state<HTMLVideoElement | null>(null);
  let timeoutEnabled = $state(false);
  let timeoutSec = $state("30");
  let timeoutText = $state("");
  let timeoutTextScale = $state(1);
  let timeoutTextStyle = $state<TimeoutTextStyle>("bold");
  let timeoutTextColor = $state("#FFFFFF");
  let timeoutTextX = $state(0.5);
  let timeoutTextY = $state(0.5);
  let timeoutSelected = $state(false);
  let timeoutEditing = $state(false);
  let timeoutEditEl = $state<HTMLTextAreaElement | null>(null);
  let timeoutOverlayBox = $state<TimeoutOverlayBox | null>(null);
  let theme = $state<ThemeState>(defaultTheme());
  let lineOverride = $state(false);
  let lineColor = $state("#55555F");
  let band = $state<Band>(defaultBand());
  let opacity = $state(DEFAULT_BAND_OPACITY);
  let outputPreset = $state<OutputPreset>("original");
  let platformPreview = $state<PlatformPreview>("none");
  let customWidth = $state(1920);
  let customHeight = $state(1080);
  let crop = $state<Band>({ x: 0, y: 0, width: 1, height: 1 });
  let cropKeyframes = $state<CropKeyframe[]>([]);
  let startSec = $state("");
  let endSec = $state("");
  let clipTrackEl = $state<HTMLDivElement | null>(null);
  let exporting = $state<"full" | "preview" | null>(null);
  let editorError = $state("");
  let exportNote = $state("");
  // GoHighLevel delivery options (Export panel). The directory lists the
  // tenant's connected Social Planner accounts and whether GHL delivery
  // is available for this session.
  let ghlDirectory = $state<GhlAccountsResponse | null>(null);
  let ghlDirectoryLoading = $state(false);
  let ghlDirectoryError = $state("");
  let ghlDirectorySeq = 0;
  let ghlUploadMedia = $state(false);
  let ghlSchedulePost = $state(false);
  let ghlSelectedAccounts = $state<string[]>([]);
  let ghlCaption = $state("");
  let ghlPostType = $state<"post" | "reel">("post");
  let ghlScheduleAt = $state("");
  let ghlReconnectBusy = $state(false);

  let videoEl = $state<HTMLVideoElement | null>(null);
  let canvasEl = $state<HTMLCanvasElement | null>(null);
  let frameEl = $state<HTMLDivElement | null>(null);
  let playing = $state(false);
  let currentTime = $state(0);
  // Playhead persistence: restore the last position per score/recording
  // pair once the bundle and video metadata are ready.
  let pendingPlaybackRestore: { key: string; time: number } | null = null;
  let lastPlaybackSaveAt = 0;
  let lastSavedPlaybackTime = -1;
  let mediaDuration = $state(0);
  let videoAspect = $state(16 / 9);

  const canPreview = $derived(Boolean(scoreAssetId && recordingAssetId));
  const activeToolMeta = $derived(TOOLS.find((tool) => tool.value === activeTool) ?? null);
  const backgroundAsset = $derived(
    backgrounds.find((asset) => asset.id === backgroundAssetId) ?? null,
  );
  const backgroundIsImage = $derived(
    Boolean(backgroundAsset && isBackgroundImage(backgroundAsset)),
  );

  function isBackgroundImage(asset: Asset): boolean {
    return /\.(png|jpe?g|webp|gif|bmp)$/i.test(asset.original_name);
  }

  function selectTool(tool: Tool) {
    toolInitialized = true;
    activeTool = activeTool === tool ? null : tool;
  }

  // Open the Style panel automatically the first time a score+recording
  // pair is ready; before that keep Assets open so uploads are in reach.
  $effect(() => {
    if (toolInitialized) return;
    if (canPreview) {
      activeTool = "style";
      toolInitialized = true;
    }
  });

  // Saved visual/export settings belong to the open project; switching
  // projects restores that project's last edits (or the defaults).
  let lastProjectId = "";
  let loadedEditorProjectId = "";
  $effect(() => {
    if (projectId === lastProjectId) return;
    lastProjectId = projectId;
    applyStoredEditorSettings(projectId);
    loadedEditorProjectId = projectId;
    ghlUploadMedia = false;
    ghlSchedulePost = false;
    ghlSelectedAccounts = [];
    ghlCaption = "";
    ghlPostType = "post";
    ghlScheduleAt = "";
  });

  // Persist every visual/export edit as it changes so a refresh restores
  // the same look. Clip selection keeps its own per-pair key.
  $effect(() => {
    if (!projectId || projectId !== loadedEditorProjectId) return;
    writeEditorSettings(projectId, {
      style,
      fallingStyle,
      rousseauColorVersion: ROUSSEAU_COLOR_VERSION,
      backgroundAssetId,
      timeoutEnabled,
      timeoutSec,
      timeoutText,
      timeoutTextScale,
      timeoutTextStyle,
      timeoutTextColor,
      timeoutTextX,
      timeoutTextY,
      theme: {
        background: theme.background,
        note_colors: [...theme.note_colors],
        falling_hand_colors: theme.falling_hand_colors,
        right_hand_color: theme.right_hand_color,
        left_hand_color: theme.left_hand_color,
        active_color: theme.active_color,
        highlight_effect: theme.highlight_effect,
        grid_color: theme.grid_color,
        show_line: theme.show_line,
        paper_color: theme.paper_color,
        paper_opacity: theme.paper_opacity,
        ink_color: theme.ink_color,
        edge_fade: theme.edge_fade,
        smoke: theme.smoke,
      },
      lineOverride,
      lineColor,
      band: { x: band.x, y: band.y, width: band.width, height: band.height },
      opacity,
      outputPreset,
      platformPreview,
      customWidth,
      customHeight,
      crop: { x: crop.x, y: crop.y, width: crop.width, height: crop.height },
      cropKeyframes: cropKeyframes.map((frame) => ({ ...frame })),
      allowUnreliableAlignment,
    });
  });

  // Load the GoHighLevel export directory the first time the Export
  // panel opens.
  $effect(() => {
    if (activeTool !== "export") return;
    if (ghlDirectory === null && !ghlDirectoryLoading) {
      void loadGhlDirectory();
    }
  });
  const duration = $derived.by(() => {
    if (Number.isFinite(mediaDuration) && mediaDuration > 0) return mediaDuration;
    return bundle?.audio_duration ?? 0;
  });
  const bandView = $derived(effectiveBand());
  const outputSize = $derived.by((): [number, number] | null => {
    switch (outputPreset) {
      case "original":
        return null;
      case "16:9":
        return [1920, 1080];
      case "9:16":
        return [1080, 1920];
      case "1:1":
        return [1080, 1080];
      case "4:5":
        return [1080, 1350];
      case "custom":
        return [evenDim(customWidth), evenDim(customHeight)];
    }
  });
  const outputAspect = $derived.by(() => {
    const size = outputSize;
    return size ? size[0] / size[1] : videoAspect;
  });
  const cropActive = $derived(outputSize !== null);
  const cropView = $derived(effectiveCropAt(currentTime));
  const currentCropKeyframeIndex = $derived(findCropKeyframeIndex(currentTime));
  const cropOverlayView = $derived(
    cropActive ? cropView : { x: 0, y: 0, width: 1, height: 1 },
  );
  const platformTarget = $derived.by((): PlatformTarget | null => {
    if (platformPreview === "reel") {
      return {
        kind: "reel",
        label: "Reels / Shorts",
        short: "9:16",
        preset: "9:16",
        aspect: 9 / 16,
      };
    }
    if (platformPreview === "feed") {
      return {
        kind: "feed",
        label: "Facebook / Instagram feed ads",
        short: "4:5",
        preset: "4:5",
        aspect: 4 / 5,
      };
    }
    return null;
  });
  function aspectCloseTo(a: number, b: number): boolean {
    return Math.abs(a - b) <= Math.max(0.015, b * 0.02);
  }
  const platformAspectCompatible = $derived.by(() => {
    const target = platformTarget;
    if (!target) return true;
    if (target.kind === "reel") return aspectCloseTo(outputAspect, target.aspect);
    return aspectCloseTo(outputAspect, 4 / 5) || aspectCloseTo(outputAspect, 1);
  });
  const platformOverlayStyle = $derived.by(() => {
    const view = cropOverlayView;
    return `left:${view.x * 100}%; top:${view.y * 100}%; width:${view.width * 100}%; height:${view.height * 100}%;`;
  });
  const bandOverlayStyle = $derived.by(() => {
    const view = cropOverlayView;
    const b = bandView;
    return `left:${(view.x + b.x * view.width) * 100}%; top:${(view.y + b.y * view.height) * 100}%; width:${b.width * view.width * 100}%; height:${b.height * view.height * 100}%;`;
  });
  const parsedStart = $derived(parseOptionalSeconds(startSec));
  const parsedEnd = $derived(parseOptionalSeconds(endSec));
  const previewTimeoutSec = $derived.by(() => {
    if (!timeoutEnabled) return null;
    const value = parseOptionalSeconds(timeoutSec);
    return typeof value === "number" && value >= 0 && value <= 86400 ? value : null;
  });
  const clipRange = $derived.by(() => {
    const d = duration;
    if (!(d > 0)) return { start: 0, end: 0, duration: 0, active: false };
    const hasStart = typeof parsedStart === "number";
    const hasEnd = typeof parsedEnd === "number";
    if (!hasStart && !hasEnd) {
      return { start: 0, end: d, duration: d, active: false };
    }
    const s = hasStart ? clamp(parsedStart as number, 0, d) : 0;
    const e = hasEnd ? clamp(parsedEnd as number, 0, d) : d;
    if (!(e > s)) return { start: 0, end: d, duration: d, active: false };
    return { start: s, end: e, duration: d, active: true };
  });
  const trackIds = $derived.by(() => {
    if (!bundle) return [0];
    const tracks = new Set<number>();
    for (const note of bundle.notes) tracks.add(note.track);
    for (const highlight of bundle.sheet.highlights) tracks.add(highlight.track);
    if (tracks.size === 0) tracks.add(0);
    return [...tracks].sort((a, b) => a - b);
  });

  // Non-reactive render caches.
  let loadSeq = 0;
  let destroyed = false;
  // The sheet masks arrive as horizontal tiles (~4096 px wide). Only the
  // tiles around the playhead are fetched, so a full-book strip hundreds
  // of thousands of pixels wide never loads or decodes as one giant image.
  let maskTileEpoch = 0;
  let tileTouchSeq = 0;
  // Bounded cache: a full-book scrub crosses dozens of tiles, and each
  // decoded tile (plus its mip levels) is ~12 MB. Keep only recent tiles.
  const MAX_CACHED_MASK_TILES = 12;
  const emptyMaskTiles = (): MaskTileSet => ({
    images: [],
    pending: new Map(),
    touches: new Map(),
  });
  let inkTiles: MaskTileSet = emptyMaskTiles();
  let lineTiles: MaskTileSet = emptyMaskTiles();
  // Exact head-membership masks (opaque pixels) erase normal ink under
  // active heads; coverage sprites carry the printed alpha so highlights
  // keep antialiased edges. Built lazily for sounding heads only.
  let highlightMasks: (HTMLCanvasElement | null | undefined)[] = [];
  let highlightSprites: (HTMLCanvasElement | null | undefined)[] = [];
  let highlightBounds: (HighlightBounds | null)[] = [];
  const spriteCache = new Map<string, HTMLCanvasElement>();
  // Power-of-two mip pyramid per mask tile image. Populated lazily down to
  // the level the current band height needs; WeakMap lets old bundles GC.
  const stripMips = new WeakMap<
    HTMLImageElement,
    (HTMLImageElement | HTMLCanvasElement)[]
  >();
  let bandCanvas: HTMLCanvasElement | null = null;
  let bandCtx: CanvasRenderingContext2D | null = null;
  let tintCanvas: HTMLCanvasElement | null = null;
  let tintCtx: CanvasRenderingContext2D | null = null;
  let stripCanvas: HTMLCanvasElement | null = null;
  let stripCtx: CanvasRenderingContext2D | null = null;
  let weightMaskCanvas: HTMLCanvasElement | null = null;
  let weightMaskCtx: CanvasRenderingContext2D | null = null;
  let weightMaskKey = "";
  let noiseField: Float32Array | null = null;
  let noiseFieldW = 0;
  let noiseFieldH = 0;
  let noiseAlphaCanvas: HTMLCanvasElement | null = null;
  let canvasDpr = 1;
  let drawRaf: number | null = null;
  let playRaf: number | null = null;

  function clamp(value: number, lo: number, hi: number): number {
    return Math.min(hi, Math.max(lo, value));
  }

  function round4(value: number): number {
    return Math.round(value * 10000) / 10000;
  }

  function roundClip(value: number): number {
    return Math.round(value * 100) / 100;
  }

  function evenDim(value: number): number {
    const base = Number.isFinite(value) ? value : 1920;
    return clamp(Math.round(base / 2) * 2, 2, 8192);
  }

  function formatClipTime(seconds: number): string {
    if (!Number.isFinite(seconds) || seconds < 0) return "0:00.0";
    const tenths = Math.round(seconds * 10);
    const total = Math.floor(tenths / 10);
    const minutes = Math.floor(total / 60);
    const sec = total % 60;
    return `${minutes}:${sec.toString().padStart(2, "0")}.${tenths % 10}`;
  }

  function formatKeyframeTime(seconds: number): string {
    if (!Number.isFinite(seconds) || seconds < 0) return "0:00.00";
    const hundredths = Math.round(seconds * 100);
    const total = Math.floor(hundredths / 100);
    const minutes = Math.floor(total / 60);
    const sec = total % 60;
    return `${minutes}:${sec.toString().padStart(2, "0")}.${(hundredths % 100)
      .toString()
      .padStart(2, "0")}`;
  }

  function smoothstep(t: number): number {
    const x = clamp(t, 0, 1);
    return x * x * (3 - 2 * x);
  }

  function parseHexColor(value: string): Rgba {
    const hex = value.trim().replace(/^#/, "");
    if (hex.length === 3) {
      const r = parseInt(hex[0] + hex[0], 16);
      const g = parseInt(hex[1] + hex[1], 16);
      const b = parseInt(hex[2] + hex[2], 16);
      if ([r, g, b].every(Number.isFinite)) return { r: r / 255, g: g / 255, b: b / 255, a: 1 };
    } else if (hex.length === 6 || hex.length === 8) {
      const r = parseInt(hex.slice(0, 2), 16);
      const g = parseInt(hex.slice(2, 4), 16);
      const b = parseInt(hex.slice(4, 6), 16);
      const a = hex.length === 8 ? parseInt(hex.slice(6, 8), 16) / 255 : 1;
      if ([r, g, b, a].every(Number.isFinite)) return { r: r / 255, g: g / 255, b: b / 255, a };
    }
    return { r: 1, g: 1, b: 1, a: 1 };
  }

  function cssRgba(color: Rgba, alpha: number = color.a): string {
    const r = Math.round(color.r * 255);
    const g = Math.round(color.g * 255);
    const b = Math.round(color.b * 255);
    return `rgba(${r}, ${g}, ${b}, ${clamp(alpha, 0, 1)})`;
  }

  function lerpRgba(from: Rgba, to: Rgba, t: number): Rgba {
    const amount = clamp(t, 0, 1);
    return {
      r: from.r + (to.r - from.r) * amount,
      g: from.g + (to.g - from.g) * amount,
      b: from.b + (to.b - from.b) * amount,
      a: from.a + (to.a - from.a) * amount,
    };
  }

  // Light-up effect helpers mirror `crates/core/src/effect.rs`. Pure
  // functions of audio time and a per-note seed so preview matches export.
  const FIRE_EMBER: Rgba = { r: 0.58, g: 0.09, b: 0.02, a: 1 };
  const FIRE_FLAME: Rgba = { r: 1.0, g: 0.32, b: 0.04, a: 1 };
  const FIRE_AMBER: Rgba = { r: 1.0, g: 0.64, b: 0.12, a: 1 };
  const FIRE_GOLD: Rgba = { r: 1.0, g: 0.88, b: 0.50, a: 1 };
  const SPARKLE_WARM: Rgba = { r: 1.0, g: 0.95, b: 0.72, a: 1 };
  const FIRE_PALETTE: Rgba[] = [FIRE_EMBER, FIRE_FLAME, FIRE_AMBER, FIRE_GOLD];
  const SPARKLE_LEVELS = [0.25, 0.45, 0.65, 0.85];

  function effectSeed(a: number, b: number): number {
    const v = a * 2.173 + b * 4.319;
    return ((v % 11) + 11) % 11;
  }

  function flicker(now: number, seed: number): number {
    const v =
      0.5 +
      0.24 * Math.sin(now * 11.3 + seed * 2.17) +
      0.16 * Math.sin(now * 17.7 + seed * 4.31) +
      0.1 * Math.sin(now * 29.1 + seed * 7.73);
    return clamp(v, 0, 1);
  }

  function fireColor(now: number, seed: number): Rgba {
    const f = flicker(now, seed);
    if (f < 0.35) return lerpRgba(FIRE_EMBER, FIRE_FLAME, f / 0.35);
    if (f < 0.7) return lerpRgba(FIRE_FLAME, FIRE_AMBER, (f - 0.35) / 0.35);
    return lerpRgba(FIRE_AMBER, FIRE_GOLD, (f - 0.7) / 0.3);
  }

  function firePalette(now: number, seed: number): Rgba {
    const index = Math.min(3, Math.floor(flicker(now, seed) * 3.999));
    return FIRE_PALETTE[index];
  }

  function sparkleColor(base: Rgba, active: Rgba, now: number, seed: number): Rgba {
    const glow = lerpRgba(base, active, 0.35);
    return lerpRgba(glow, SPARKLE_WARM, 0.25 + 0.65 * flicker(now, seed));
  }

  function sparklePalette(base: Rgba, active: Rgba, now: number, seed: number): Rgba {
    const index = Math.min(3, Math.floor(flicker(now, seed) * 3.999));
    return lerpRgba(lerpRgba(base, active, 0.35), SPARKLE_WARM, SPARKLE_LEVELS[index]);
  }

  function hsvColor(h: number, s: number, v: number): Rgba {
    const hue = (((h % 1) + 1) % 1) * 6;
    const sector = Math.floor(hue);
    const f = hue - sector;
    const p = v * (1 - s);
    const q = v * (1 - s * f);
    const t = v * (1 - s * (1 - f));
    let r = v;
    let g = t;
    let b = p;
    switch (((sector % 6) + 6) % 6) {
      case 0:
        [r, g, b] = [v, t, p];
        break;
      case 1:
        [r, g, b] = [q, v, p];
        break;
      case 2:
        [r, g, b] = [p, v, t];
        break;
      case 3:
        [r, g, b] = [p, q, v];
        break;
      case 4:
        [r, g, b] = [t, p, v];
        break;
      default:
        [r, g, b] = [v, p, q];
    }
    return { r, g, b, a: 1 };
  }

  function rainbowColor(now: number, seed: number): Rgba {
    const raw = now * 0.42 + seed * 0.091;
    return hsvColor(raw - Math.floor(raw), 0.85, 1);
  }

  function rainbowPalette(now: number, seed: number): Rgba {
    const steps = 24;
    const raw = now * 0.42 + seed * 0.091;
    const wrapped = raw - Math.floor(raw);
    return hsvColor(Math.floor(wrapped * steps) / steps, 0.85, 1);
  }

  function highlightTint(
    effect: HighlightEffect,
    base: Rgba,
    active: Rgba,
    now: number,
    seed: number,
    quantized: boolean,
  ): Rgba {
    switch (effect) {
      case "glow":
        return base;
      case "fire":
        return quantized ? firePalette(now, seed) : fireColor(now, seed);
      case "sparkle":
        return quantized
          ? sparklePalette(base, active, now, seed)
          : sparkleColor(base, active, now, seed);
      case "rainbow":
        return quantized ? rainbowPalette(now, seed) : rainbowColor(now, seed);
    }
  }

  function rgbaHex(color: Rgba): string {
    const channel = (value: number) =>
      Math.round(clamp(value, 0, 1) * 255)
        .toString(16)
        .padStart(2, "0");
    return `#${channel(color.r)}${channel(color.g)}${channel(color.b)}`;
  }

  function timeoutPhase(
    now: number,
    timeout: number | null,
  ): { overlayAlpha: number; textAlpha: number } {
    if (
      timeout === null ||
      !Number.isFinite(timeout) ||
      timeout < 0 ||
      !Number.isFinite(now)
    ) {
      return { overlayAlpha: 1, textAlpha: 0 };
    }
    const elapsed = now - timeout;
    if (elapsed <= 0) return { overlayAlpha: 1, textAlpha: 0 };
    const p = clamp(elapsed / TIMEOUT_FADE_SECONDS, 0, 1);
    const overlayAlpha = 1 - smoothstep(p);
    const textP = clamp(
      (p - TIMEOUT_TEXT_START_FRACTION) / (1 - TIMEOUT_TEXT_START_FRACTION),
      0,
      1,
    );
    return { overlayAlpha, textAlpha: smoothstep(textP) };
  }

  function roundedRectPath(
    ctx: CanvasRenderingContext2D,
    x: number,
    y: number,
    w: number,
    h: number,
    r: number,
  ) {
    const radius = Math.max(0, Math.min(r, w * 0.5, h * 0.5));
    ctx.beginPath();
    ctx.moveTo(x + radius, y);
    ctx.lineTo(x + w - radius, y);
    ctx.quadraticCurveTo(x + w, y, x + w, y + radius);
    ctx.lineTo(x + w, y + h - radius);
    ctx.quadraticCurveTo(x + w, y + h, x + w - radius, y + h);
    ctx.lineTo(x + radius, y + h);
    ctx.quadraticCurveTo(x, y + h, x, y + h - radius);
    ctx.lineTo(x, y + radius);
    ctx.quadraticCurveTo(x, y, x + radius, y);
    ctx.closePath();
  }

  function placedTimeoutAxis(canvas: number, card: number, centerNorm: number): number {
    const extent = canvas - card;
    if (extent <= 0) return extent * 0.5;
    const center = Number.isFinite(centerNorm) ? clamp(centerNorm, 0, 1) : 0.5;
    return clamp(center * canvas - card * 0.5, 0, extent);
  }

  /// Lays out the promo card + wrapped text inside `view`, mirroring
  /// `crates/compositing/src/timeout.rs` (including the synthetic
  /// oblique used for italic styles). Returns the computed card box in
  /// canvas pixels so the preview can make it draggable/editable.
  function layoutTimeoutOverlay(
    ctx: CanvasRenderingContext2D,
    view: ViewRect,
    rawText: string,
    rawScale: number,
    style: TimeoutTextStyle,
    rawX: number,
    rawY: number,
  ): TimeoutLayout | null {
    if (view.width <= 0 || view.height <= 0) return null;
    const normalized = rawText.replace(/\r\n/g, "\n").replace(/\r/g, "\n").trim();
    if (!normalized) return null;
    const scale = Number.isFinite(rawScale)
      ? clamp(rawScale, TIMEOUT_TEXT_SCALE_MIN, TIMEOUT_TEXT_SCALE_MAX)
      : 1;
    const bold = style === "bold" || style === "bold-italic";
    const font = (size: number) => `${bold ? 700 : 400} ${size}px ${TIMEOUT_FONT_FAMILY}`;
    const paragraphs = normalized
      .split("\n")
      .map((line) => line.split(/\s+/).filter(Boolean).join(" "));
    const maxTextWidth = view.width * TIMEOUT_MAX_TEXT_WIDTH_FRACTION;
    const maxCardWidth = view.width * TIMEOUT_MAX_CARD_WIDTH_FRACTION;
    const maxCardHeight = view.height * TIMEOUT_MAX_CARD_HEIGHT_FRACTION;
    const baseSize = clamp(
      view.height * TIMEOUT_FONT_HEIGHT_FRACTION,
      TIMEOUT_FONT_MIN_INITIAL,
      TIMEOUT_FONT_MAX,
    );
    let fontSize = Math.max(1, baseSize * scale);
    let lines: { text: string; width: number }[] = [];
    let lineHeight = 0;
    let padX = 0;
    let padY = 0;
    let cardW = 0;
    let cardH = 0;

    ctx.save();
    for (let iteration = 0; iteration < 48; iteration++) {
      ctx.font = font(fontSize);
      lines = [];
      for (const paragraph of paragraphs) {
        if (!paragraph) {
          lines.push({ text: "", width: 0 });
          continue;
        }
        let current = "";
        for (const word of paragraph.split(" ")) {
          if (!current) {
            current = word;
            continue;
          }
          const candidate = `${current} ${word}`;
          if (ctx.measureText(candidate).width > maxTextWidth) {
            lines.push({ text: current, width: ctx.measureText(current).width });
            current = word;
          } else {
            current = candidate;
          }
        }
        if (current) {
          lines.push({ text: current, width: ctx.measureText(current).width });
        }
      }
      lineHeight = fontSize * TIMEOUT_LINE_HEIGHT_MULT;
      padX = fontSize * TIMEOUT_PAD_X_MULT;
      padY = fontSize * TIMEOUT_PAD_Y_MULT;
      const widest = lines.reduce((widestLine, line) => Math.max(widestLine, line.width), 0);
      cardW = widest + padX * 2;
      cardH = lines.length * lineHeight + padY * 2;
      if (
        (cardW <= maxCardWidth && cardH <= maxCardHeight) ||
        fontSize <= TIMEOUT_FONT_MIN_SHRUNK
      ) {
        break;
      }
      fontSize = Math.max(TIMEOUT_FONT_MIN_SHRUNK, fontSize * TIMEOUT_SHRINK_STEP);
    }
    ctx.restore();

    const cardX = view.x + placedTimeoutAxis(view.width, cardW, rawX);
    const cardY = view.y + placedTimeoutAxis(view.height, cardH, rawY);
    const radius = Math.min(fontSize * TIMEOUT_CARD_RADIUS_MULT, cardW * 0.5, cardH * 0.5);
    return {
      fontSize,
      lineHeight,
      padX,
      padY,
      lines,
      cardX,
      cardY,
      cardW,
      cardH,
      radius,
    };
  }

  function drawTimeoutOverlay(
    ctx: CanvasRenderingContext2D,
    view: ViewRect,
    rawText: string,
    alpha: number,
    rawScale: number,
    style: TimeoutTextStyle,
    rawColor: string,
    rawX: number,
    rawY: number,
  ): TimeoutLayout | null {
    if (!(alpha > 0)) return null;
    const layout = layoutTimeoutOverlay(ctx, view, rawText, rawScale, style, rawX, rawY);
    if (!layout) return null;
    const { fontSize, lineHeight, padY, lines, cardX, cardY, cardW, cardH, radius } = layout;
    const bold = style === "bold" || style === "bold-italic";
    const italic = style === "italic" || style === "bold-italic";
    const font = `${bold ? 700 : 400} ${fontSize}px ${TIMEOUT_FONT_FAMILY}`;
    ctx.save();
    roundedRectPath(ctx, cardX, cardY, cardW, cardH, radius);
    ctx.fillStyle = `rgba(10, 10, 14, ${TIMEOUT_CARD_ALPHA * alpha})`;
    ctx.fill();

    ctx.font = font;
    const metrics = ctx.measureText("Mg");
    const ascent = metrics.fontBoundingBoxAscent ?? fontSize * 0.93;
    const descent = metrics.fontBoundingBoxDescent ?? fontSize * 0.24;
    const centerX = cardX + cardW * 0.5;
    const textColor = parseHexColor(rawColor);
    ctx.textAlign = "center";
    ctx.textBaseline = "alphabetic";
    ctx.fillStyle = cssRgba(textColor, alpha * textColor.a);
    for (let index = 0; index < lines.length; index++) {
      const line = lines[index];
      if (!line.text) continue;
      const lineCenterY = cardY + padY + lineHeight * (index + 0.5);
      const baseline = lineCenterY + (ascent - descent) * 0.5;
      if (italic) {
        ctx.save();
        ctx.translate(centerX, baseline);
        // Synthetic oblique: shear right above the baseline.
        ctx.transform(1, 0, -TIMEOUT_ITALIC_SLANT, 1, 0, 0);
        ctx.fillText(line.text, 0, 0);
        ctx.restore();
      } else {
        ctx.fillText(line.text, centerX, baseline);
      }
    }
    ctx.restore();
    return layout;
  }

  function sameTimeoutBox(a: TimeoutOverlayBox, b: TimeoutOverlayBox): boolean {
    return (
      Math.abs(a.x - b.x) < 0.0005 &&
      Math.abs(a.y - b.y) < 0.0005 &&
      Math.abs(a.width - b.width) < 0.0005 &&
      Math.abs(a.height - b.height) < 0.0005 &&
      Math.abs(a.fontPx - b.fontPx) < 0.05
    );
  }

  function publishTimeoutBox(box: TimeoutOverlayBox | null) {
    if (!box) {
      // While inline editing is active, an emptied message still keeps
      // the editor on screen at its last box instead of vanishing.
      if (!timeoutEditing && timeoutOverlayBox !== null) timeoutOverlayBox = null;
      return;
    }
    if (timeoutOverlayBox && sameTimeoutBox(timeoutOverlayBox, box)) return;
    timeoutOverlayBox = box;
  }

  function trackColorHex(track: number): string {
    const colors = theme.note_colors;
    if (colors.length === 0) return theme.active_color;
    const index = ((track % colors.length) + colors.length) % colors.length;
    return colors[index] || theme.active_color;
  }

  // Falling notes can color by hand instead of by source track: staff 1
  // (track % 16 === 0, the upper staff) is the right hand; lower staves
  // are the left hand. Sheet-scroll highlighting keeps trackColorHex.
  function fallingColorHex(track: number): string {
    if (!theme.falling_hand_colors) return trackColorHex(track);
    return track % 16 === 0 ? theme.right_hand_color : theme.left_hand_color;
  }

  function setTrackColor(track: number, value: string) {
    const colors = [...theme.note_colors];
    while (colors.length <= track) {
      colors.push(colors[colors.length - 1] ?? "#41D1A7");
    }
    colors[track] = value;
    theme.note_colors = colors;
  }

  function effectiveBand(): Band {
    const rawWidth = Number.isFinite(band.width) ? band.width : DEFAULT_BAND.width;
    const rawHeight = Number.isFinite(band.height) ? band.height : DEFAULT_BAND.height;
    const width = clamp(rawWidth, 0.02, 1);
    const height = clamp(rawHeight, 0.02, 1);
    const x = clamp(Number.isFinite(band.x) ? band.x : DEFAULT_BAND.x, 0, 1 - width);
    const y = clamp(Number.isFinite(band.y) ? band.y : DEFAULT_BAND.y, 0, 1 - height);
    return { x, y, width, height };
  }

  function sanitizeCropRect(rect: Band): Band {
    const rawWidth = Number.isFinite(rect.width) ? rect.width : 1;
    const rawHeight = Number.isFinite(rect.height) ? rect.height : 1;
    const width = clamp(rawWidth, 0.02, 1);
    const height = clamp(rawHeight, 0.02, 1);
    const x = clamp(Number.isFinite(rect.x) ? rect.x : 0, 0, 1 - width);
    const y = clamp(Number.isFinite(rect.y) ? rect.y : 0, 0, 1 - height);
    return { x, y, width, height };
  }

  function roundCropRect(rect: Band): Band {
    return {
      x: round4(rect.x),
      y: round4(rect.y),
      width: round4(rect.width),
      height: round4(rect.height),
    };
  }

  function effectiveCrop(): Band {
    return effectiveCropAt(currentTime);
  }

  /** Nearest keyframe within a slider tick of `time`. */
  function findCropKeyframeIndex(time: number): number {
    let bestIndex = -1;
    let bestDiff = KEYFRAME_MATCH_SECONDS + 1e-6;
    for (let index = 0; index < cropKeyframes.length; index++) {
      const diff = Math.abs(cropKeyframes[index].time - time);
      if (diff < bestDiff) {
        bestDiff = diff;
        bestIndex = index;
      }
    }
    return bestIndex;
  }

  /**
   * The output frame at `time` (recording source seconds). Mirrors
   * `scoreline_core::crop_at`: hold the first/last keyframe outside the
   * keyed span, glide linearly between neighbours, or fall back to the
   * static crop when no keyframes exist.
   */
  function effectiveCropAt(time: number): Band {
    const keyframes = cropKeyframes;
    if (keyframes.length === 0) return sanitizeCropRect(crop);
    const t = Number.isFinite(time) ? time : 0;
    const first = keyframes[0];
    if (t <= first.time) return sanitizeCropRect(first);
    const last = keyframes[keyframes.length - 1];
    if (t >= last.time) return sanitizeCropRect(last);
    for (let index = 0; index < keyframes.length - 1; index++) {
      const a = keyframes[index];
      const b = keyframes[index + 1];
      if (t >= a.time && t <= b.time) {
        const span = b.time - a.time;
        const u = span > 0 ? (t - a.time) / span : 1;
        return sanitizeCropRect({
          x: a.x + (b.x - a.x) * u,
          y: a.y + (b.y - a.y) * u,
          width: a.width + (b.width - a.width) * u,
          height: a.height + (b.height - a.height) * u,
        });
      }
    }
    return sanitizeCropRect(last);
  }

  function roundKeyframeTime(value: number): number {
    const seconds = Number.isFinite(value) ? Math.max(0, value) : 0;
    // Four decimals keep the keyframe under the playhead effectively
    // exact in preview while still serializing cleanly for the export.
    return Math.round(seconds * 10000) / 10000;
  }

  /**
   * Applies a manual frame move/resize. Without keyframes this edits the
   * static crop as before; once keyframing is active it updates the
   * keyframe at `atTime` or inserts one there automatically, so scrubbing
   * and dragging the box is all it takes to build a camera move.
   */
  function applyCropEdit(next: Band, atTime = currentTime) {
    const rect = roundCropRect(sanitizeCropRect(next));
    if (cropKeyframes.length === 0) {
      crop = rect;
      return;
    }
    const keyTime = roundKeyframeTime(atTime);
    const index = findCropKeyframeIndex(keyTime);
    const updated = [...cropKeyframes];
    if (index >= 0) {
      updated[index] = { ...rect, time: cropKeyframes[index].time };
    } else {
      if (updated.length >= MAX_CROP_KEYFRAMES) return;
      updated.push({ ...rect, time: keyTime });
      updated.sort((a, b) => a.time - b.time);
    }
    cropKeyframes = updated;
  }

  function cropNormRatio(): number {
    return Math.max(0.01, outputAspect / Math.max(videoAspect, 0.01));
  }

  function defaultCropFor(aspect: number): Band {
    const ratio = Math.max(0.01, aspect / Math.max(videoAspect, 0.01));
    if (ratio >= 1) {
      const height = 1 / ratio;
      return { x: 0, y: round4((1 - height) / 2), width: 1, height: round4(height) };
    }
    return { x: round4((1 - ratio) / 2), y: 0, width: round4(ratio), height: 1 };
  }

  let lastCropAspectKey = "";
  $effect(() => {
    const size = outputSize;
    const key = size ? `${outputAspect.toFixed(6)}:${videoAspect.toFixed(6)}` : "";
    if (key === lastCropAspectKey) return;
    lastCropAspectKey = key;
    crop = size ? defaultCropFor(outputAspect) : { x: 0, y: 0, width: 1, height: 1 };
    // Keyed rectangles are aspect-specific: changing the delivery shape
    // starts from a fresh centered frame instead of skewed old keys.
    cropKeyframes = [];
  });

  function selectOutputPreset(event: Event) {
    outputPreset = (event.currentTarget as HTMLSelectElement).value as OutputPreset;
  }

  function usePlatformFrame() {
    const target = platformTarget;
    if (!target) return;
    outputPreset = target.preset;
  }

  function commitCustomSize(field: "width" | "height", event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const value = Number(input.value);
    if (!Number.isFinite(value)) {
      input.value = String(field === "width" ? customWidth : customHeight);
      return;
    }
    const even = evenDim(value);
    if (field === "width") customWidth = even;
    else customHeight = even;
    input.value = String(even);
  }

  function resetCrop() {
    crop = defaultCropFor(outputAspect);
    cropKeyframes = [];
  }

  function addCropKeyframe() {
    if (!cropActive || !(duration > 0) || cropKeyframes.length >= MAX_CROP_KEYFRAMES) return;
    const time = roundKeyframeTime(clamp(currentTime, 0, duration));
    if (findCropKeyframeIndex(time) >= 0) return;
    const rect = roundCropRect(effectiveCropAt(time));
    cropKeyframes = [...cropKeyframes, { ...rect, time }].sort((a, b) => a.time - b.time);
  }

  function removeCropKeyframe(index: number) {
    if (index < 0 || index >= cropKeyframes.length) return;
    if (cropKeyframes.length === 1) {
      crop = roundCropRect(effectiveCropAt(currentTime));
      cropKeyframes = [];
      return;
    }
    cropKeyframes = cropKeyframes.filter((_, item) => item !== index);
  }

  function clearCropKeyframes() {
    if (cropKeyframes.length === 0) return;
    // Keep the frame where it currently sits so clearing keys doesn't
    // make the picture jump.
    crop = roundCropRect(effectiveCropAt(currentTime));
    cropKeyframes = [];
  }

  function seekToCropKeyframe(keyframe: CropKeyframe) {
    seekTo(keyframe.time);
  }

  function handleCropKeyframeTrackClick(event: PointerEvent) {
    if (event.target !== event.currentTarget) return;
    const track = event.currentTarget as HTMLElement;
    if (!(duration > 0)) return;
    const rect = track.getBoundingClientRect();
    if (rect.width <= 0) return;
    const fraction = clamp((event.clientX - rect.left) / rect.width, 0, 1);
    seekTo(fraction * duration);
  }

  function commitCropField(field: keyof Band, event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const value = Number(input.value);
    let now = currentTime;
    const matched = findCropKeyframeIndex(now);
    if (matched >= 0) now = cropKeyframes[matched].time;
    const current = effectiveCropAt(now);
    if (!Number.isFinite(value)) {
      input.value = String(round4(current[field]));
      return;
    }
    const ratio = cropNormRatio();
    const next = { ...current };
    if (field === "x") {
      next.x = clamp(value, 0, 1 - next.width);
    } else if (field === "y") {
      next.y = clamp(value, 0, 1 - next.height);
    } else if (field === "width") {
      const minH = 0.05;
      const minW = Math.min(1, Math.max(0.05, minH * ratio));
      let width = clamp(value, Math.min(minW, next.width), 1);
      let height = width / ratio;
      if (height > 1) {
        height = 1;
        width = ratio;
      }
      next.width = width;
      next.height = height;
    } else {
      const minH = 0.05;
      let height = clamp(value, Math.min(minH, next.height), 1);
      let width = height * ratio;
      if (width > 1) {
        width = 1;
        height = 1 / ratio;
      }
      next.width = width;
      next.height = height;
    }
    next.x = clamp(next.x, 0, Math.max(0, 1 - next.width));
    next.y = clamp(next.y, 0, Math.max(0, 1 - next.height));
    applyCropEdit(next, now);
    input.value = String(round4(effectiveCropAt(now)[field]));
  }

  function commitBandField(field: keyof Band, event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const value = Number(input.value);
    if (!Number.isFinite(value)) {
      input.value = String(round4(bandView[field]));
      return;
    }
    const next = { ...effectiveBand() };
    if (field === "x") {
      next.x = clamp(value, 0, 1 - 0.02);
      // Moving right on a full-width band trims the width to stay inside
      // the frame, so typing X/Y/W/H in any order does what it says.
      if (next.x + next.width > 1) next.width = 1 - next.x;
    } else if (field === "y") {
      next.y = clamp(value, 0, 1 - 0.02);
      if (next.y + next.height > 1) next.height = 1 - next.y;
    } else if (field === "width") {
      next.width = clamp(value, 0.02, 1 - next.x);
    } else {
      next.height = clamp(value, 0.02, 1 - next.y);
    }
    band = {
      x: round4(next.x),
      y: round4(next.y),
      width: round4(next.width),
      height: round4(next.height),
    };
    const fixed = effectiveBand();
    input.value = String(round4(fixed[field]));
  }

  function resetBand() {
    band = defaultBand();
  }

  function loadImage(url: string): Promise<HTMLImageElement> {
    return new Promise((resolve, reject) => {
      const image = new Image();
      image.decoding = "async";
      image.onload = () => resolve(image);
      image.onerror = () => reject(new Error("Could not load the preview sheet image."));
      image.src = url;
    });
  }

  function sourceWidth(source: HTMLImageElement | HTMLCanvasElement): number {
    return source instanceof HTMLImageElement
      ? source.naturalWidth || source.width
      : source.width;
  }

  function sourceHeight(source: HTMLImageElement | HTMLCanvasElement): number {
    return source instanceof HTMLImageElement
      ? source.naturalHeight || source.height
      : source.height;
  }

  function stripMipLevel(
    image: HTMLImageElement,
    level: number,
  ): HTMLImageElement | HTMLCanvasElement {
    let levels = stripMips.get(image);
    if (!levels) {
      levels = [image];
      stripMips.set(image, levels);
    }
    while (levels.length <= level) {
      const prev = levels[levels.length - 1];
      const prevW = sourceWidth(prev);
      const prevH = sourceHeight(prev);
      const nextW = Math.max(1, Math.floor(prevW / 2));
      const nextH = Math.max(1, Math.floor(prevH / 2));
      if (nextW === prevW && nextH === prevH) break;
      const canvas = document.createElement("canvas");
      canvas.width = nextW;
      canvas.height = nextH;
      const ctx = canvas.getContext("2d");
      if (!ctx) return prev;
      // Each step is a <=2x reduction, so bilinear smoothing averages the
      // source footprint instead of dropping thin lines between samples.
      ctx.imageSmoothingEnabled = true;
      ctx.imageSmoothingQuality = "high";
      ctx.drawImage(prev, 0, 0, prevW, prevH, 0, 0, nextW, nextH);
      levels.push(canvas);
    }
    return levels[Math.min(level, levels.length - 1)];
  }

  function resetSheetMaskCaches() {
    maskTileEpoch++;
    inkTiles = emptyMaskTiles();
    lineTiles = emptyMaskTiles();
    highlightMasks = [];
    highlightSprites = [];
    highlightBounds = [];
    spriteCache.clear();
  }

  function sheetTileWidth(sheet: PreviewBundle["sheet"]): number {
    const width = Math.floor(sheet.mask_tile_width || 0);
    return width > 0 ? width : 4096;
  }

  function trimMaskTiles(set: MaskTileSet) {
    if (set.touches.size <= MAX_CACHED_MASK_TILES) return;
    const oldest = [...set.touches.entries()].sort((a, b) => a[1] - b[1]);
    const drop = oldest.length - MAX_CACHED_MASK_TILES;
    for (let at = 0; at < drop; at++) {
      const tile = oldest[at][0];
      if (set.pending.has(tile)) continue;
      set.images[tile] = null;
      set.touches.delete(tile);
    }
  }

  function maskTileUrl(baseUrl: string, tile: number, revision: string): string {
    const sep = baseUrl.includes("?") ? "&" : "?";
    return withCacheBust(`${baseUrl}${sep}tile=${tile}`, revision);
  }

  function loadMaskTile(
    kind: "ink" | "line",
    tile: number,
    sheet: PreviewBundle["sheet"],
    revision: string,
  ): Promise<HTMLImageElement> {
    const set = kind === "ink" ? inkTiles : lineTiles;
    const loaded = set.images[tile];
    if (loaded) return Promise.resolve(loaded);
    const pending = set.pending.get(tile);
    if (pending) return pending;
    const baseUrl = kind === "ink" ? sheet.ink_mask_url : sheet.line_mask_url;
    const epoch = maskTileEpoch;
    const promise = loadImage(maskTileUrl(baseUrl, tile, revision))
      .then((image) => {
        if (epoch === maskTileEpoch) {
          set.images[tile] = image;
          set.touches.set(tile, ++tileTouchSeq);
          trimMaskTiles(set);
        }
        return image;
      })
      .finally(() => {
        if (set.pending.get(tile) === promise) set.pending.delete(tile);
      });
    set.pending.set(tile, promise);
    return promise;
  }

  function ensureMaskTile(
    kind: "ink" | "line",
    tile: number,
    sheet: PreviewBundle["sheet"],
  ): HTMLImageElement | null {
    const tileW = sheetTileWidth(sheet);
    const tileCount = Math.max(1, Math.ceil(sheet.strip_width / tileW));
    if (tile < 0 || tile >= tileCount) return null;
    const set = kind === "ink" ? inkTiles : lineTiles;
    const loaded = set.images[tile];
    if (loaded) {
      set.touches.set(tile, ++tileTouchSeq);
      return loaded;
    }
    if (set.pending.has(tile)) return null;
    const epoch = maskTileEpoch;
    void loadMaskTile(kind, tile, sheet, bundleRevision).then(
      () => {
        if (epoch === maskTileEpoch) scheduleDraw();
      },
      () => {
        // A transient network failure should not leave a permanent hole:
        // retry on a later paint instead of hammering in a tight loop.
        if (epoch === maskTileEpoch && !destroyed) {
          window.setTimeout(() => {
            if (epoch === maskTileEpoch) scheduleDraw();
          }, 2000);
        }
      },
    );
    return null;
  }

  async function preloadInitialMaskTiles(
    sheet: PreviewBundle["sheet"],
    time: number,
  ): Promise<void> {
    if (sheet.strip_width <= 0 || sheet.strip_height <= 0) return;
    const tileW = sheetTileWidth(sheet);
    const tileCount = Math.max(1, Math.ceil(sheet.strip_width / tileW));
    const x = scrollXAt(time, sheet.scroll_knots);
    const centre = clamp(Math.floor(x / tileW), 0, tileCount - 1);
    const indices = new Set<number>([centre]);
    if (centre > 0) indices.add(centre - 1);
    if (centre + 1 < tileCount) indices.add(centre + 1);
    await Promise.all(
      [...indices].flatMap((tile) => [
        loadMaskTile("ink", tile, sheet, bundleRevision),
        loadMaskTile("line", tile, sheet, bundleRevision),
      ]),
    );
  }

  function prepareHighlights(highlights: PreviewHighlight[]) {
    highlightMasks = new Array(highlights.length);
    highlightSprites = new Array(highlights.length);
    highlightBounds = new Array(highlights.length);
    spriteCache.clear();
    for (let index = 0; index < highlights.length; index++) {
      const highlight = highlights[index];
      const bbox = highlight.bbox;
      if (
        bbox &&
        bbox[2] > 0 &&
        bbox[3] > 0 &&
        (highlight.mask || (highlight.pixels && highlight.pixels.length > 0))
      ) {
        highlightBounds[index] = { minX: bbox[0], minY: bbox[1], width: bbox[2], height: bbox[3] };
        continue;
      }
      const pixels = highlight.pixels;
      if (!pixels || pixels.length === 0) {
        highlightBounds[index] = null;
        highlightMasks[index] = null;
        highlightSprites[index] = null;
        continue;
      }
      let minX = Infinity;
      let minY = Infinity;
      let maxX = -Infinity;
      let maxY = -Infinity;
      for (let at = 0; at < pixels.length; at++) {
        const x = pixels[at][0];
        const y = pixels[at][1];
        if (x < minX) minX = x;
        if (x > maxX) maxX = x;
        if (y < minY) minY = y;
        if (y > maxY) maxY = y;
      }
      highlightBounds[index] = {
        minX,
        minY,
        width: maxX - minX + 1,
        height: maxY - minY + 1,
      };
    }
  }

  function ensureHighlightMask(index: number): HTMLCanvasElement | null {
    const existing = highlightMasks[index];
    if (existing !== undefined) return existing;
    const bounds = highlightBounds[index];
    const highlight = bundle?.sheet.highlights[index];
    const pixels = highlight?.pixels;
    if (!bounds || !highlight || (!highlight.mask && (!pixels || pixels.length === 0))) {
      highlightMasks[index] = null;
      return null;
    }
    const membership = document.createElement("canvas");
    membership.width = bounds.width;
    membership.height = bounds.height;
    const mctx = membership.getContext("2d");
    if (!mctx) {
      highlightMasks[index] = null;
      return null;
    }
    const maskImage = mctx.createImageData(bounds.width, bounds.height);
    if (highlight.mask) {
      maskImage.data.set(decodeHighlightMaskRgba(highlight.mask, bounds.width, bounds.height));
    } else if (pixels) {
      for (let at = 0; at < pixels.length; at++) {
        const [x, y] = pixels[at];
        const offset = ((y - bounds.minY) * bounds.width + (x - bounds.minX)) * 4;
        maskImage.data[offset] = 255;
        maskImage.data[offset + 1] = 255;
        maskImage.data[offset + 2] = 255;
        maskImage.data[offset + 3] = 255;
      }
    }
    mctx.putImageData(maskImage, 0, 0);
    highlightMasks[index] = membership;
    return membership;
  }

  function ensureHighlightSprite(index: number): HTMLCanvasElement | null {
    const existing = highlightSprites[index];
    if (existing !== undefined) return existing;
    const bounds = highlightBounds[index];
    const current = bundle;
    if (!bounds || !current) return null;
    const highlight = current.sheet.highlights[index];
    if (!highlight) {
      highlightSprites[index] = null;
      return null;
    }
    const sheet = current.sheet;
    const tileW = sheetTileWidth(sheet);
    const firstTile = Math.floor(bounds.minX / tileW);
    const lastTile = Math.floor((bounds.minX + bounds.width - 1) / tileW);
    // Wait for the tile(s) under this head; ensureMaskTile requests them so
    // the sheet repaints as soon as they arrive.
    for (let tile = firstTile; tile <= lastTile; tile++) {
      if (!ensureMaskTile("ink", tile, sheet) || !ensureMaskTile("line", tile, sheet)) {
        return null;
      }
    }
    const membership = ensureHighlightMask(index);
    if (!membership) {
      highlightSprites[index] = null;
      return null;
    }
    // The two masks are row-disjoint, so drawing both crops and clipping
    // to exact membership gives the head's printed ink coverage.
    const sprite = document.createElement("canvas");
    sprite.width = bounds.width;
    sprite.height = bounds.height;
    const sctx = sprite.getContext("2d");
    if (!sctx) {
      highlightSprites[index] = null;
      return null;
    }
    sctx.imageSmoothingEnabled = false;
    for (let tile = firstTile; tile <= lastTile; tile++) {
      const ink = inkTiles.images[tile];
      const line = lineTiles.images[tile];
      if (!ink || !line) return null;
      const tileStart = tile * tileW;
      const tileEnd = Math.min(sheet.strip_width, tileStart + tileW);
      const gx0 = Math.max(bounds.minX, tileStart);
      const gx1 = Math.min(bounds.minX + bounds.width, tileEnd);
      if (gx1 <= gx0) continue;
      const dx = gx0 - bounds.minX;
      const w = gx1 - gx0;
      sctx.drawImage(ink, gx0 - tileStart, bounds.minY, w, bounds.height, dx, 0, w, bounds.height);
      sctx.drawImage(line, gx0 - tileStart, bounds.minY, w, bounds.height, dx, 0, w, bounds.height);
    }
    sctx.globalCompositeOperation = "destination-in";
    sctx.drawImage(membership, 0, 0);
    sctx.globalCompositeOperation = "source-over";
    highlightSprites[index] = sprite;
    return sprite;
  }

  function coloredHighlightSprite(index: number, color: string): HTMLCanvasElement | null {
    const key = `${index}|${color}`;
    const cached = spriteCache.get(key);
    if (cached) return cached;
    const raw = ensureHighlightSprite(index);
    if (!raw) return null;
    const canvas = document.createElement("canvas");
    canvas.width = raw.width;
    canvas.height = raw.height;
    const ctx = canvas.getContext("2d");
    if (!ctx) return null;
    ctx.drawImage(raw, 0, 0);
    ctx.globalCompositeOperation = "source-in";
    ctx.fillStyle = color;
    ctx.fillRect(0, 0, canvas.width, canvas.height);
    if (spriteCache.size > 4000) spriteCache.clear();
    spriteCache.set(key, canvas);
    return canvas;
  }

  function stopProgressPoll() {
    if (bundlePollTimer !== null) {
      window.clearTimeout(bundlePollTimer);
      bundlePollTimer = null;
    }
    bundlePollResolve?.();
    bundlePollResolve = null;
    bundleProgress = null;
  }

  async function loadBundle(
    project: string,
    scoreId: string,
    recordingId: string,
    force = false,
    resumeAt: number | null = null,
  ) {
    const seq = ++loadSeq;
    const playbackKey = playbackStorageKey(project, scoreId, recordingId);
    const savedPlayhead = resumeAt ?? readPlaybackPosition(project, scoreId, recordingId);
    pendingPlaybackRestore =
      playbackKey &&
      savedPlayhead !== null &&
      Number.isFinite(savedPlayhead) &&
      savedPlayhead > 0.05
        ? { key: playbackKey, time: savedPlayhead }
        : null;
    lastPlaybackSaveAt = 0;
    lastSavedPlaybackTime = -1;
    bundle = null;
    bundleError = "";
    bundleErrorCopyNote = "";
    bundleRetryNote = "";
    bundleForced = force;
    bundleLoading = false;
    editorError = "";
    exportNote = "";
    resetSheetMaskCaches();
    pauseVideo();
    resetTime();
    mediaDuration = 0;
    stopProgressPoll();
    if (!project || !scoreId || !recordingId) return;
    bundleLoading = true;
    let transientPollFailures = 0;
    try {
      // The POST kicks off a background build on a cold cache and
      // returns 202 immediately (long-held requests time out behind
      // proxies); a warm cache returns the bundle straight away. Poll
      // GET on the same path for progress and completion.
      // A warm cache returns the whole bundle body from this POST, so a
      // tunnel/network drop surfaces here as "Failed to fetch". Starting
      // or joining a build is idempotent, so retry a few times with
      // backoff before showing the error.
      let outcome: Awaited<ReturnType<typeof startPreviewBundle>> | null = null;
      let startFailures = 0;
      while (outcome === null) {
        try {
          outcome = await startPreviewBundle(project, scoreId, recordingId, force);
          bundleRetryNote = "";
        } catch (error) {
          if (seq !== loadSeq) return;
          if (!isTransientPreviewError(error) || startFailures >= 4) throw error;
          startFailures += 1;
          bundleRetryNote = `Connection interrupted — retrying (attempt ${startFailures + 1} of 5)…`;
          await new Promise<void>((resolve) => {
            window.setTimeout(resolve, 1000 * 2 ** (startFailures - 1));
          });
          if (seq !== loadSeq) return;
        }
      }
      if (seq !== loadSeq) return;
      while (outcome.state === "building") {
        bundleProgress = outcome.progress;
        await new Promise<void>((resolve) => {
          bundlePollResolve = resolve;
          bundlePollTimer = window.setTimeout(() => {
            bundlePollTimer = null;
            bundlePollResolve = null;
            resolve();
          }, 1000);
        });
        if (seq !== loadSeq) return;
        try {
          outcome = await pollPreviewBundle(project, scoreId, recordingId, force);
          transientPollFailures = 0;
          bundleRetryNote = "";
        } catch (error) {
          if (seq !== loadSeq) return;
          // Tolerate a brief transport hiccup (or an API restart, which
          // makes the next poll resume the build) before giving up. A
          // real API/build error is surfaced immediately.
          if (!isTransientPreviewError(error) || ++transientPollFailures >= 8) throw error;
          bundleRetryNote = `Connection interrupted — retrying (attempt ${transientPollFailures + 1} of 8)…`;
          const delay = Math.min(8000, 1000 * 2 ** Math.min(transientPollFailures - 1, 3));
          await new Promise<void>((resolve) => window.setTimeout(resolve, delay));
          if (seq !== loadSeq) return;
          continue;
        }
        if (seq !== loadSeq) return;
      }
      const result = outcome.bundle;
      // The build identity now exists: mask URLs get it appended, so
      // each rebuild's PNGs form their own cache entry instead of
      // colliding with a year-long immutable one.
      bundleRevision = (await previewVersion(project, scoreId, recordingId, force)) ?? "";
      if (seq !== loadSeq) return;
      prepareHighlights(result.sheet.highlights);
      const initialTime =
        pendingPlaybackRestore && pendingPlaybackRestore.time > 0.05
          ? pendingPlaybackRestore.time
          : Math.max(0, result.music_start || 0);
      await preloadInitialMaskTiles(result.sheet, initialTime);
      if (seq !== loadSeq) return;
      bundle = result;
      bundleLoading = false;
      maybeRestorePlayback();
      scheduleDraw();
    } catch (error) {
      if (seq !== loadSeq) return;
      bundleLoading = false;
      bundle = null;
      bundleRetryNote = "";
      bundleError = error instanceof Error ? error.message : String(error);
    } finally {
      if (seq === loadSeq) stopProgressPoll();
    }
  }

  function retryBundle() {
    void loadBundle(projectId, scoreAssetId, recordingAssetId);
  }

  function alignAnyway() {
    allowUnreliableAlignment = true;
    void loadBundle(projectId, scoreAssetId, recordingAssetId, true);
  }

  async function copyBundleError() {
    if (!bundleError) return;
    try {
      await navigator.clipboard.writeText(bundleError);
      bundleErrorCopyNote = "Copied";
      window.setTimeout(() => {
        if (bundleErrorCopyNote === "Copied") bundleErrorCopyNote = "";
      }, 2500);
    } catch {
      bundleErrorCopyNote = "Could not copy automatically — select the text and copy it.";
    }
  }

  // The bundle the tab holds vs the bundle the server holds. When they
  // drift — a rebuild landed while this page stayed open — reload, so
  // the user never reports defects that were already fixed.
  let bundleRevision = $state("");

  function withCacheBust(url: string, revision: string): string {
    if (!revision) return url;
    return `${url}&v=${encodeURIComponent(revision)}`;
  }

  async function checkBundleStale() {
    if (document.visibilityState !== "visible") return;
    if (!bundle || bundleLoading || !projectId) return;
    const current = bundleRevision;
    if (!current) return;
    const fresh = await previewVersion(projectId, scoreAssetId, recordingAssetId, bundleForced);
    if (!fresh || fresh === current) return;
    if (!bundle || bundleLoading || bundleRevision !== current) return;
    const resumeAt = currentTime;
    void loadBundle(projectId, scoreAssetId, recordingAssetId, false, resumeAt);
  }

  // OMR pages own the first 90% of the bar (one page ≈ minutes); the
  // in-flight page's halfway credit keeps the bar moving within a
  // page; alignment gets the last 10%.
  const bundleBarFraction = $derived.by(() => {
    const progress = bundleProgress;
    if (!progress || progress.pages === 0) return null;
    if (progress.stage === "aligning") return 0.95;
    const pageFraction = (progress.page - 0.5) / progress.pages;
    return Math.min(0.9, Math.max(0.02, 0.9 * pageFraction));
  });

  const bundleStageText = $derived.by(() => {
    const progress = bundleProgress;
    if (!progress) return "Building live preview…";
    if (progress.stage === "aligning") return "Aligning score to recording…";
    return progress.pages > 1
      ? `Transcribing page ${progress.page} of ${progress.pages}…`
      : "Transcribing the score…";
  });

  const bundleEtaText = $derived.by(() => {
    const progress = bundleProgress;
    if (!progress) return null;
    if (progress.stage === "aligning") {
      return "Almost there — building the sheet strip.";
    }
    if (progress.eta_seconds === null) {
      return "Timing the first page — a few minutes per page is normal.";
    }
    return `~${formatTime(Math.round(progress.eta_seconds))} remaining`;
  });

  const NOTE_NAMES = ["C", "C♯", "D", "D♯", "E", "F", "F♯", "G", "G♯", "A", "A♯", "B"];
  function pitchName(pitch: number): string {
    return NOTE_NAMES[((pitch % 12) + 12) % 12];
  }

  function captureFrame(video: HTMLVideoElement | null): FeedbackScreenshot | undefined {
    // The user flags what the composite shows — recording under the
    // sheet overlay — so capture both layers onto one canvas. The
    // stage canvas already matches the frame at device-pixel size;
    // the video stretches across the same box.
    const stage = canvasEl;
    if (!stage || !stage.width || !stage.height) return undefined;
    const out = document.createElement("canvas");
    out.width = stage.width;
    out.height = stage.height;
    const ctx = out.getContext("2d");
    if (!ctx) return undefined;
    try {
      const bgImage = backgroundIsImage ? backgroundImgEl : null;
      const bgVideo = !backgroundIsImage ? backgroundVideoEl : null;
      const bgSource = backgroundAssetId ? (bgImage ?? bgVideo) : null;
      const bgW = bgImage
        ? bgImage.naturalWidth
        : bgVideo
          ? bgVideo.videoWidth
          : 0;
      const bgH = bgImage
        ? bgImage.naturalHeight
        : bgVideo
          ? bgVideo.videoHeight
          : 0;
      if (bgSource && bgW > 0 && bgH > 0) {
        // Background layers are cover-fitted into the stage, matching
        // the export compositor's object-fit: cover.
        const scale = Math.max(stage.width / bgW, stage.height / bgH);
        const dw = bgW * scale;
        const dh = bgH * scale;
        ctx.drawImage(bgSource, (stage.width - dw) / 2, (stage.height - dh) / 2, dw, dh);
      } else if (video && video.videoWidth && video.videoHeight) {
        ctx.drawImage(video, 0, 0, stage.width, stage.height);
      } else {
        ctx.fillStyle = "#000";
        ctx.fillRect(0, 0, stage.width, stage.height);
      }
      ctx.drawImage(stage, 0, 0);
      const data = out.toDataURL("image/png").split(",", 2)[1];
      return { mime: "image/png", width: stage.width, height: stage.height, data_base64: data };
    } catch {
      // Tainted canvas or no decoded frame yet; the report files
      // without a screenshot.
      return undefined;
    }
  }

  function activeNotesAt(now: number): FeedbackActiveNote[] {
    if (!bundle) return [];
    return bundle.notes
      .filter((note) => note.audio_start <= now && now < note.audio_end)
      .slice(0, 12)
      .map((note) => ({
        pitch: note.pitch,
        pitch_name: pitchName(note.pitch),
        audio_start: note.audio_start,
        audio_end: note.audio_end,
        score_start: note.score_start,
        score_end: note.score_end,
        confidence: bundle!.confidence,
        velocity: 0,
        track: note.track,
      }));
  }

  function openIssueReport() {
    // Pause before reading the clock so the captured frame and the
    // timestamp are the same instant.
    feedbackWasPlaying = videoEl ? !videoEl.paused : false;
    videoEl?.pause();
    feedbackDescription = "";
    feedbackContact = "";
    feedbackNote = "";
    feedbackOpen = true;
  }

  function closeIssueReport() {
    feedbackOpen = false;
    if (feedbackWasPlaying) videoEl?.play().catch(() => {});
  }

  async function submitFeedback() {
    if (!feedbackDescription.trim()) {
      feedbackNote = "Describe what went wrong first.";
      return;
    }
    feedbackBusy = true;
    feedbackNote = "";
    const now = videoEl?.currentTime ?? currentTime;
    const report: FeedbackReport = {
      schema: 1,
      id: crypto.randomUUID(),
      kind: "issue",
      created_at: new Date().toISOString(),
      title: `Issue at ${now.toFixed(2)} s`,
      description: feedbackDescription.trim(),
      ...(feedbackContact.trim() ? { contact: feedbackContact.trim() } : {}),
      app: {
        name: "Scoreline",
        version: "web",
        surface: "live-preview",
        os: navigator.platform || "browser",
        arch: "wasm",
      },
      source: {
        ...(projectId ? { project_id: projectId } : {}),
      },
      playback: {
        time: now,
        ...(mediaDuration > 0 ? { duration: mediaDuration } : {}),
        // Where the playhead sits on the printed strip right now —
        // lets triage jump straight to the flagged pixels.
        ...(bundle
          ? {
              paper_x: scrollXAt(now, bundle.sheet.scroll_knots),
              playhead_fraction: bundle.sheet.playhead_fraction,
            }
          : {}),
        paused: true,
        active_notes: activeNotesAt(now),
        controls: {
          band: { ...band },
          opacity,
        },
      },
      diagnostics: {
        user_agent: navigator.userAgent,
        viewport: `${window.innerWidth}×${window.innerHeight}`,
        device_pixel_ratio: window.devicePixelRatio,
        page: window.location.href,
        score_asset_id: scoreAssetId,
        recording_asset_id: recordingAssetId,
        bundle: bundle
          ? {
              version: bundle.version,
              confidence: bundle.confidence,
              notes: bundle.notes.length,
              strip: `${bundle.sheet.strip_width}×${bundle.sheet.strip_height}`,
              audio_duration: bundle.audio_duration,
            }
          : null,
      },
      ...(captureFrame(videoEl) ? { screenshot: captureFrame(videoEl) } : {}),
    };
    try {
      await createFeedback(report);
      feedbackOpen = false;
      if (feedbackWasPlaying) videoEl?.play().catch(() => {});
    } catch (error) {
      feedbackNote = error instanceof Error ? error.message : String(error);
    } finally {
      feedbackBusy = false;
    }
  }

  $effect(() => {
    const project = projectId;
    const score = scoreAssetId;
    const recording = recordingAssetId;
    untrack(() => {
      void loadBundle(project, score, recording);
    });
  });

  // A rebuild must reach an already-open page: check the bundle's
  // build identity whenever the tab comes back into view or the
  // window regains focus.
  $effect(() => {
    const onVisible = () => void checkBundleStale();
    document.addEventListener("visibilitychange", onVisible);
    window.addEventListener("focus", onVisible);
    return () => {
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", onVisible);
    };
  });

  // Retry restoring the saved playhead whenever the bundle or the
  // recording's metadata becomes ready.
  $effect(() => {
    bundle;
    bundleLoading;
    videoEl;
    mediaDuration;
    maybeRestorePlayback();
  });

  // Save the playhead immediately when the tab is hidden or closed.
  $effect(() => {
    const onVisibility = () => {
      if (document.visibilityState === "hidden") persistPlayback(true);
    };
    const onPageHide = () => persistPlayback(true);
    document.addEventListener("visibilitychange", onVisibility);
    window.addEventListener("pagehide", onPageHide);
    return () => {
      document.removeEventListener("visibilitychange", onVisibility);
      window.removeEventListener("pagehide", onPageHide);
    };
  });

  onDestroy(() => {
    persistPlayback(true);
    destroyed = true;
    loadSeq++;
    resetSheetMaskCaches();
    stopProgressPoll();
    if (drawRaf !== null) cancelAnimationFrame(drawRaf);
    if (playRaf !== null) cancelAnimationFrame(playRaf);
    videoEl?.pause();
  });

  // ---- playback -------------------------------------------------------

  function pauseVideo() {
    if (videoEl) {
      try {
        videoEl.pause();
      } catch {
        /* ignore */
      }
    }
    if (backgroundVideoEl) {
      try {
        backgroundVideoEl.pause();
      } catch {
        /* ignore */
      }
    }
    playing = false;
    if (playRaf !== null) {
      cancelAnimationFrame(playRaf);
      playRaf = null;
    }
  }

  function resetTime() {
    currentTime = 0;
    if (videoEl) {
      try {
        videoEl.currentTime = 0;
      } catch {
        /* metadata may not be ready yet */
      }
    }
    if (backgroundVideoEl) {
      try {
        backgroundVideoEl.currentTime = 0;
      } catch {
        /* metadata may not be ready yet */
      }
    }
  }

  /** Keeps the replacement background video looping in step with the
   * recording's clock and transport state. */
  function syncBackgroundVideo(forceSeek = false) {
    const bg = backgroundVideoEl;
    if (!bg || backgroundIsImage) return;
    const video = videoEl;
    const time = video && Number.isFinite(video.currentTime) ? video.currentTime : currentTime;
    const bgDuration = Number.isFinite(bg.duration) && bg.duration > 0 ? bg.duration : 0;
    const target = bgDuration > 0 ? ((time % bgDuration) + bgDuration) % bgDuration : time;
    const drift = Math.abs(bg.currentTime - target);
    if (forceSeek || drift > 0.25) {
      try {
        bg.currentTime = target;
      } catch {
        /* metadata may not be ready yet */
      }
    }
    const sourcePlaying = Boolean(video && !video.paused && !video.ended);
    if (sourcePlaying) {
      if (bg.paused) bg.play().catch(() => {});
    } else if (!bg.paused) {
      bg.pause();
    }
  }

  function onVideoMeta() {
    const video = videoEl;
    if (!video) return;
    mediaDuration = Number.isFinite(video.duration) ? video.duration : 0;
    if (video.videoWidth > 0 && video.videoHeight > 0) {
      videoAspect = video.videoWidth / video.videoHeight;
    } else {
      videoAspect = 16 / 9;
    }
    maybeRestorePlayback();
    scheduleDraw();
  }

  function handleVideoError() {
    editorError = "The recording could not be loaded for live preview.";
  }

  function handlePlay() {
    playing = true;
    syncBackgroundVideo();
    startPlayLoop();
  }

  function handlePause() {
    playing = false;
    syncTime();
    persistPlayback(true);
    syncBackgroundVideo();
    scheduleDraw();
  }

  function handleEnded() {
    playing = false;
    syncTime();
    persistPlayback(true);
    syncBackgroundVideo(true);
    scheduleDraw();
  }

  function handleSeeked() {
    maybeRestorePlayback();
    syncTime();
    persistPlayback(true);
    syncBackgroundVideo(true);
    scheduleDraw();
  }

  function syncTime() {
    const video = videoEl;
    if (!video) return;
    const time = video.currentTime;
    if (Number.isFinite(time) && Math.abs(currentTime - time) > 0.005) {
      currentTime = time;
    }
    persistPlayback();
  }

  function playbackKey(): string {
    return playbackStorageKey(projectId, scoreAssetId, recordingAssetId);
  }

  function persistPlayback(force = false) {
    if (!bundle || bundleLoading) return;
    const key = playbackKey();
    if (!key) return;
    if (pendingPlaybackRestore && pendingPlaybackRestore.key === key) return;
    const video = videoEl;
    const live =
      video &&
      Number.isFinite(video.currentTime) &&
      Math.abs(video.currentTime - currentTime) > 0.005
        ? video.currentTime
        : currentTime;
    if (!Number.isFinite(live)) return;
    const now = Date.now();
    if (!force) {
      if (now - lastPlaybackSaveAt < 1000) return;
      if (Math.abs(live - lastSavedPlaybackTime) < 0.2) return;
    }
    lastPlaybackSaveAt = now;
    lastSavedPlaybackTime = live;
    writePlaybackPosition(projectId, scoreAssetId, recordingAssetId, live);
  }

  function maybeRestorePlayback() {
    const pending = pendingPlaybackRestore;
    if (!pending) return;
    if (pending.key !== playbackKey()) return;
    if (!bundle || bundleLoading) return;
    const video = videoEl;
    if (!video || video.readyState < 1) return;
    const d = duration;
    if (!(d > 0)) return;
    pendingPlaybackRestore = null;
    const time = clamp(pending.time, 0, Math.max(0, d - 0.05));
    if (time <= 0.05) {
      lastSavedPlaybackTime = 0;
      return;
    }
    try {
      currentTime = time;
      video.currentTime = time;
    } catch {
      // Metadata may still be settling; retry on the next event.
      pendingPlaybackRestore = pending;
      return;
    }
    lastPlaybackSaveAt = Date.now();
    lastSavedPlaybackTime = time;
    syncBackgroundVideo(true);
    scheduleDraw();
  }

  function togglePlay() {
    const video = videoEl;
    if (!video || !bundle) return;
    editorError = "";
    if (video.paused) {
      video.play().catch((error) => {
        if (isPlayInterruption(error)) return;
        editorError = error instanceof Error ? error.message : "Playback could not start.";
      });
    } else {
      video.pause();
    }
  }

  function seekTo(value: number) {
    const time = clamp(Number.isFinite(value) ? value : 0, 0, Math.max(0, duration));
    currentTime = time;
    if (videoEl) {
      try {
        videoEl.currentTime = time;
      } catch {
        /* ignore */
      }
    }
    persistPlayback(true);
    syncBackgroundVideo(true);
    scheduleDraw();
  }

  function handleScrub(event: Event) {
    seekTo(Number((event.currentTarget as HTMLInputElement).value));
  }

  /** YouTube-style transport skip: keeps the play/pause state and moves
   * relative to the live recording clock rather than a stale UI tick. */
  function skipBy(deltaSeconds: number) {
    if (!bundle || !videoEl) return;
    const live =
      Number.isFinite(videoEl.currentTime) && Math.abs(videoEl.currentTime - currentTime) > 0.005
        ? videoEl.currentTime
        : currentTime;
    seekTo(live + deltaSeconds);
  }

  function handlePreviewKeydown(event: KeyboardEvent) {
    if (event.defaultPrevented || event.isComposing) return;
    if (event.ctrlKey || event.metaKey || event.altKey) return;
    const isSkip = event.key === "ArrowLeft" || event.key === "ArrowRight";
    const isSpace = event.key === " " || event.code === "Space";
    if (!isSkip && !isSpace) return;
    if (!bundle || !videoEl || feedbackOpen) return;
    if (isSpace && event.repeat) return;
    const target = event.target;
    if (target instanceof HTMLElement) {
      if (
        target.isContentEditable ||
        target.tagName === "INPUT" ||
        target.tagName === "TEXTAREA" ||
        target.tagName === "SELECT" ||
        target.tagName === "BUTTON" ||
        target.tagName === "A" ||
        target.tagName === "SUMMARY" ||
        target.closest('[role="dialog"], .modal-backdrop')
      ) {
        return;
      }
    }
    event.preventDefault();
    if (isSpace) {
      togglePlay();
    } else {
      skipBy(event.key === "ArrowLeft" ? -SKIP_SECONDS : SKIP_SECONDS);
    }
  }

  // Space toggles play/pause and the arrow keys scrub the live preview
  // like a video player. Bound to the window only while a bundle and
  // recording video are actually loaded, and skipped when the user is
  // typing, focused on a control, or a modal is open.
  $effect(() => {
    const active = Boolean(bundle) && Boolean(videoEl);
    if (!active) return;
    window.addEventListener("keydown", handlePreviewKeydown);
    return () => window.removeEventListener("keydown", handlePreviewKeydown);
  });

  function startPlayLoop() {
    if (playRaf !== null) return;
    const tick = () => {
      const video = videoEl;
      if (!video || video.paused || video.ended) {
        playRaf = null;
        syncTime();
        scheduleDraw();
        return;
      }
      syncTime();
      syncBackgroundVideo();
      drawFrame();
      playRaf = requestAnimationFrame(tick);
    };
    playRaf = requestAnimationFrame(tick);
  }

  function formatTime(seconds: number): string {
    if (!Number.isFinite(seconds) || seconds < 0) return "0:00";
    const total = Math.floor(seconds);
    const minutes = Math.floor(total / 60);
    const rest = total % 60;
    return `${minutes}:${rest.toString().padStart(2, "0")}`;
  }

  // ---- canvas drawing -------------------------------------------------

  function scheduleDraw() {
    if (typeof requestAnimationFrame === "undefined" || drawRaf !== null) return;
    drawRaf = requestAnimationFrame(() => {
      drawRaf = null;
      drawFrame();
    });
  }

  $effect(() => {
    // Canvas previews use the same bundled DejaVu faces as the exporter;
    // repaint once the webfonts finish loading.
    if (typeof document === "undefined" || !document.fonts) return;
    void Promise.all([
      document.fonts.load('400 32px "Scoreline DejaVu Sans"'),
      document.fonts.load('700 32px "Scoreline DejaVu Sans"'),
    ]).then(
      () => scheduleDraw(),
      () => {},
    );
  });

  $effect(() => {
    const container = frameEl;
    const canvas = canvasEl;
    if (!container || !canvas) return;
    const resize = () => {
      const rect = container.getBoundingClientRect();
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      canvasDpr = dpr;
      const width = Math.max(1, Math.round(rect.width * dpr));
      const height = Math.max(1, Math.round(rect.height * dpr));
      if (canvas.width !== width || canvas.height !== height) {
        canvas.width = width;
        canvas.height = height;
      }
      scheduleDraw();
    };
    const observer = new ResizeObserver(resize);
    observer.observe(container);
    resize();
    return () => observer.disconnect();
  });

  $effect(() => {
    // Touch every visual input so any edit repaints immediately while paused.
    const watched = [
      style,
      bundle,
      opacity,
      band.x,
      band.y,
      band.width,
      band.height,
      crop.x,
      crop.y,
      crop.width,
      crop.height,
      ...cropKeyframes.flatMap((keyframe) => [
        keyframe.time,
        keyframe.x,
        keyframe.y,
        keyframe.width,
        keyframe.height,
      ]),
      outputPreset,
      customWidth,
      customHeight,
      theme.active_color,
      theme.falling_hand_colors,
      theme.right_hand_color,
      theme.left_hand_color,
      theme.highlight_effect,
      theme.grid_color,
      theme.show_line,
      fallingStyle,
      theme.paper_color,
      theme.paper_opacity,
      theme.ink_color,
      theme.edge_fade,
      theme.smoke,
      lineOverride,
      lineColor,
      timeoutEnabled,
      timeoutSec,
      timeoutText,
      timeoutTextScale,
      timeoutTextStyle,
      timeoutTextColor,
      timeoutTextX,
      timeoutTextY,
      timeoutEditing,
      startSec,
      endSec,
      videoAspect,
      theme.note_colors.length,
      ...theme.note_colors,
    ];
    void watched;
    scheduleDraw();
  });

  function ensureBandCanvases(width: number, height: number) {
    if (!bandCanvas) {
      bandCanvas = document.createElement("canvas");
      bandCtx = bandCanvas.getContext("2d");
    }
    if (bandCanvas.width !== width || bandCanvas.height !== height) {
      bandCanvas.width = width;
      bandCanvas.height = height;
    }
    if (!tintCanvas) {
      tintCanvas = document.createElement("canvas");
      tintCtx = tintCanvas.getContext("2d");
    }
    if (tintCanvas.width !== width || tintCanvas.height !== height) {
      tintCanvas.width = width;
      tintCanvas.height = height;
    }
    if (!stripCanvas) {
      stripCanvas = document.createElement("canvas");
      stripCtx = stripCanvas.getContext("2d");
    }
    if (stripCanvas.width !== width || stripCanvas.height !== height) {
      stripCanvas.width = width;
      stripCanvas.height = height;
    }
  }

  function scrollXAt(t: number, knots: [number, number][]): number {
    if (knots.length === 0) return 0;
    if (t <= knots[0][0]) return knots[0][1];
    const last = knots[knots.length - 1];
    if (t >= last[0]) return last[1];
    let lo = 0;
    let hi = knots.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (knots[mid][0] < t) lo = mid + 1;
      else hi = mid;
    }
    const upper = Math.max(1, lo);
    const left = knots[upper - 1];
    const right = knots[upper];
    const span = right[0] - left[0];
    if (span <= 0) return right[1];
    const frac = clamp((t - left[0]) / span, 0, 1);
    return left[1] + (right[1] - left[1]) * frac;
  }

  function noiseLattice(ix: number, iy: number): number {
    let n = (Math.imul(ix, 374761393) + Math.imul(iy, 668265263)) | 0;
    n = Math.imul(n ^ (n >> 13), 1274126177);
    n ^= n >> 16;
    return (n & 0xffff) / 65535;
  }

  function noise2(x: number, y: number): number {
    const xi = Math.floor(x);
    const yi = Math.floor(y);
    const xf = x - xi;
    const yf = y - yi;
    const u = xf * xf * (3 - 2 * xf);
    const v = yf * yf * (3 - 2 * yf);
    const a = noiseLattice(xi, yi);
    const b = noiseLattice(xi + 1, yi);
    const c = noiseLattice(xi, yi + 1);
    const d = noiseLattice(xi + 1, yi + 1);
    return a + (b - a) * u + (c - a) * v + (a - b - c + d) * u * v;
  }

  /// Precomputes the renderer's value-noise field over the whole stage
  /// canvas, anchored to absolute canvas pixels like `SheetLayer::draw`.
  function ensureNoiseField(width: number, height: number): boolean {
    if (
      noiseField &&
      noiseFieldW === width &&
      noiseFieldH === height &&
      noiseAlphaCanvas
    ) {
      return true;
    }
    const canvas = document.createElement("canvas");
    canvas.width = width;
    canvas.height = height;
    const ctx = canvas.getContext("2d");
    if (!ctx) return false;
    const field = new Float32Array(width * height);
    const image = ctx.createImageData(width, height);
    const data = image.data;
    for (let y = 0; y < height; y++) {
      for (let x = 0; x < width; x++) {
        const n = noise2(x / 24, y / 24);
        const pixel = y * width + x;
        field[pixel] = n;
        const index = pixel * 4;
        data[index] = 255;
        data[index + 1] = 255;
        data[index + 2] = 255;
        data[index + 3] = Math.round(n * 255);
      }
    }
    ctx.putImageData(image, 0, 0);
    noiseField = field;
    noiseFieldW = width;
    noiseFieldH = height;
    noiseAlphaCanvas = canvas;
    return true;
  }

  /// Applies the renderer's per-row weight in the band: edge fade
  /// (smoothstep from the band's top/bottom edges) plus smoke thinning,
  /// which grows in the fade zone exactly like `SheetLayer::draw`.
  function applyWeightMask(
    ctx: CanvasRenderingContext2D,
    width: number,
    height: number,
    offsetX: number,
    offsetY: number,
    stageWidth: number,
    stageHeight: number,
    smoke: number,
    fade: number,
  ) {
    const geometry =
      smoke > 0
        ? `${width}x${height}@${offsetX},${offsetY}/${stageWidth}x${stageHeight}`
        : `${width}x${height}`;
    const key = `${geometry}|${smoke.toFixed(4)}|${fade.toFixed(4)}`;
    if (!weightMaskCanvas) {
      weightMaskCanvas = document.createElement("canvas");
      weightMaskCtx = weightMaskCanvas.getContext("2d");
    }
    if (!weightMaskCanvas || !weightMaskCtx) return;
    if (weightMaskCanvas.width !== width || weightMaskCanvas.height !== height) {
      weightMaskCanvas.width = width;
      weightMaskCanvas.height = height;
      weightMaskKey = "";
    }
    if (
      smoke > 0 &&
      (!noiseField || noiseFieldW !== stageWidth || noiseFieldH !== stageHeight)
    ) {
      if (!ensureNoiseField(stageWidth, stageHeight)) return;
    }
    if (weightMaskKey !== key) {
      const image = weightMaskCtx.createImageData(width, height);
      const data = image.data;
      const field = smoke > 0 ? noiseField : null;
      const fadePx = Math.max(1, fade * height);
      for (let y = 0; y < height; y++) {
        let fadeFrac = 1;
        if (fade > 0) {
          const fromTop = (y + 1) / fadePx;
          const fromBottom = (height - y) / fadePx;
          const raw = clamp(Math.min(fromTop, fromBottom), 0, 1);
          fadeFrac = smoothstep(raw);
        }
        for (let x = 0; x < width; x++) {
          let alpha = fadeFrac;
          if (smoke > 0) {
            const n = field
              ? field[(offsetY + y) * stageWidth + (offsetX + x)] ?? 0
              : 0;
            alpha *= 1 - smoke * 0.5 * n * (1 - fadeFrac);
          }
          const index = (y * width + x) * 4;
          data[index] = 255;
          data[index + 1] = 255;
          data[index + 2] = 255;
          data[index + 3] = Math.round(clamp(alpha, 0, 1) * 255);
        }
      }
      weightMaskCtx.putImageData(image, 0, 0);
      weightMaskKey = key;
    }
    ctx.save();
    ctx.globalCompositeOperation = "destination-in";
    ctx.drawImage(weightMaskCanvas, 0, 0);
    ctx.restore();
  }

  function outputView(width: number, height: number, cropRect: Band): ViewRect {
    if (!cropActive) return { x: 0, y: 0, width, height };
    const x = Math.max(0, Math.min(width - 1, Math.round(cropRect.x * width)));
    const y = Math.max(0, Math.min(height - 1, Math.round(cropRect.y * height)));
    const w = Math.max(1, Math.min(width - x, Math.round(cropRect.width * width)));
    const h = Math.max(1, Math.min(height - y, Math.round(cropRect.height * height)));
    return { x, y, width: w, height: h };
  }

  function drawFrame() {
    const canvas = canvasEl;
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;
    const width = canvas.width;
    const height = canvas.height;
    if (width <= 0 || height <= 0) return;
    ctx.setTransform(1, 0, 0, 1, 0, 0);
    ctx.globalAlpha = 1;
    ctx.globalCompositeOperation = "source-over";
    ctx.clearRect(0, 0, width, height);
    const current = bundle;
    if (!current) {
      publishTimeoutBox(null);
      return;
    }
    const video = videoEl;
    const now =
      video && Number.isFinite(video.currentTime) ? video.currentTime : currentTime;
    // Evaluate the moving output frame on the same recording clock the
    // export compositor uses, so preview and export follow identical keys.
    const view = outputView(width, height, effectiveCropAt(now));
    // The export rebases a clip window so its start is output time 0.
    // The teaser timeout counts from when the music actually starts
    // (rebased into the clip), not from the start of the video; a spoken
    // intro must not consume preview time or show the sheet early.
    const clipStart = clipRange.active ? clipRange.start : 0;
    const outputNow = Math.max(0, now - clipStart);
    const musicStart = Number.isFinite(current.music_start) ? current.music_start : 0;
    const musicEnd = Number.isFinite(current.music_end) ? current.music_end : current.audio_duration;
    const timeoutAnchor = Math.max(0, musicStart - clipStart);
    const phase = timeoutPhase(outputNow - timeoutAnchor, previewTimeoutSec);
    const inMusic = now + 1e-6 >= musicStart && now <= musicEnd + 1e-6;
    ctx.save();
    ctx.beginPath();
    ctx.rect(view.x, view.y, view.width, view.height);
    ctx.clip();
    if (inMusic && phase.overlayAlpha > 0) {
      if (style === "sheet") {
        drawSheet(ctx, width, height, now, current.sheet, view);
      } else {
        ctx.translate(view.x, view.y);
        drawFalling(ctx, view.width, view.height, now, current);
      }
      if (phase.overlayAlpha < 1) {
        // Fade the whole visualization layer (sheet band or falling
        // notes/keyboard), leaving the recording/background beneath.
        ctx.save();
        ctx.setTransform(1, 0, 0, 1, 0, 0);
        ctx.globalAlpha = 1;
        ctx.globalCompositeOperation = "destination-in";
        ctx.fillStyle = `rgba(0, 0, 0, ${phase.overlayAlpha})`;
        ctx.fillRect(view.x, view.y, view.width, view.height);
        ctx.restore();
      }
    }
    ctx.restore();
    let timeoutBox: TimeoutOverlayBox | null = null;
    // The promo message lives on the music's clock like the sheet
    // itself: once the music ends (or before it starts), neither is
    // drawn — the recording's outro keeps playing clean.
    if (inMusic && phase.textAlpha > 0) {
      const layout = drawTimeoutOverlay(
        ctx,
        view,
        timeoutText,
        phase.textAlpha,
        timeoutTextScale,
        timeoutTextStyle,
        timeoutTextColor,
        timeoutTextX,
        timeoutTextY,
      );
      if (layout) {
        timeoutBox = {
          x: layout.cardX / width,
          y: layout.cardY / height,
          width: layout.cardW / width,
          height: layout.cardH / height,
          fontPx: layout.fontSize / canvasDpr,
        };
      }
    }
    publishTimeoutBox(timeoutBox);
  }

  function drawSheet(
    ctx: CanvasRenderingContext2D,
    width: number,
    height: number,
    now: number,
    sheet: PreviewBundle["sheet"],
    view: ViewRect = { x: 0, y: 0, width, height },
  ) {
    const region = effectiveBand();
    const bx = Math.max(
      view.x,
      Math.min(view.x + view.width - 1, Math.round(view.x + region.x * view.width)),
    );
    const by = Math.max(
      view.y,
      Math.min(view.y + view.height - 1, Math.round(view.y + region.y * view.height)),
    );
    const bw = Math.max(
      1,
      Math.min(view.x + view.width - bx, Math.round(region.width * view.width)),
    );
    const bh = Math.max(
      1,
      Math.min(view.y + view.height - by, Math.round(region.height * view.height)),
    );
    const stripW = sheet.strip_width;
    const stripH = sheet.strip_height;
    if (stripW <= 0 || stripH <= 0) return;
    ensureBandCanvases(bw, bh);
    if (!bandCanvas || !bandCtx || !tintCanvas || !tintCtx || !stripCanvas || !stripCtx) return;
    const bctx = bandCtx;
    const tctx = tintCtx;
    const sctx = stripCtx;
    bctx.setTransform(1, 0, 0, 1, 0, 0);
    bctx.globalAlpha = 1;
    bctx.globalCompositeOperation = "source-over";
    bctx.clearRect(0, 0, bw, bh);

    const paper = parseHexColor(theme.paper_color);
    const paperOpacity = clamp(theme.paper_opacity, 0, 1);
    if (paperOpacity > 0) {
      bctx.fillStyle = cssRgba(paper, paper.a * paperOpacity);
      bctx.fillRect(0, 0, bw, bh);
    }
    const smoke = clamp(theme.smoke, 0, 1);
    const noiseReady = smoke > 0 ? ensureNoiseField(view.width, view.height) : true;
    const smokeAmount = noiseReady ? smoke : 0;
    if (
      smokeAmount > 0 &&
      paperOpacity > 0 &&
      noiseAlphaCanvas
    ) {
      // Paper thins with the noise field everywhere; ink stays crisp.
      bctx.save();
      bctx.globalCompositeOperation = "destination-out";
      bctx.globalAlpha = smokeAmount * 0.3;
      bctx.drawImage(noiseAlphaCanvas, bx, by, bw, bh, 0, 0, bw, bh);
      bctx.restore();
    }

    const scale = bh / stripH;
    const invScale = 1 / Math.max(scale, 1e-6);
    const maskLevel = mipLevelFor(stripH, bh);
    const playheadX = bx + bw * sheet.playhead_fraction;
    const scrollX = scrollXAt(now, sheet.scroll_knots);
    const scrollLeft = scrollX - (playheadX - bx) * invScale;
    const srcX0 = Math.max(0, Math.floor(scrollLeft));
    const srcX1 = Math.min(stripW, Math.ceil(scrollLeft + bw * invScale));

    const active: {
      index: number;
      dx: number;
      dy: number;
      dw: number;
      dh: number;
      tint: string;
      glow: Rgba | null;
      glowStrength: number;
      glowPad: number;
    }[] = [];
    const highlights = sheet.highlights;
    const effect = theme.highlight_effect;
    const activeRgba = parseHexColor(theme.active_color);
    for (let index = 0; index < highlights.length; index++) {
      const highlight = highlights[index];
      if (highlight.audio_start <= now && now < highlight.audio_end) {
        const bounds = highlightBounds[index];
        if (!bounds) continue;
        if (!ensureHighlightMask(index)) continue;
        const dx = (bounds.minX - scrollLeft) * scale;
        const dy = bounds.minY * scale;
        const dw = bounds.width * scale;
        const dh = bounds.height * scale;
        if (dx + dw < 0 || dx > bw || dy + dh < 0 || dy > bh) continue;
        const base = parseHexColor(trackColorHex(highlight.track));
        const seed = effectSeed(
          highlight.x * 0.5,
          highlight.y * 0.5 + highlight.track * 13.0,
        );
        const tint = highlightTint(effect, base, activeRgba, now, seed, true);
        let glow: Rgba | null = null;
        let glowStrength = 0;
        if (effect === "fire") {
          glow = highlightTint("fire", base, activeRgba, now, seed + 1.7, false);
          glowStrength = 0.55;
        } else if (effect === "sparkle") {
          glow = SPARKLE_WARM;
          glowStrength = 0.38;
        } else if (effect === "rainbow") {
          glow = tint;
          glowStrength = 0.32;
        }
        const glowPad = clamp(highlight.half_h * scale * 1.6, 4, 18);
        active.push({
          index,
          dx,
          dy,
          dw,
          dh,
          tint: rgbaHex(tint),
          glow,
          glowStrength,
          glowPad,
        });
      }
    }

    const tileW = sheetTileWidth(sheet);
    const tileCount = Math.max(1, Math.ceil(stripW / tileW));
    const drawMask = (kind: "ink" | "line", color: string) => {
      if (srcX1 <= srcX0) return;
      // Stitch only the tiles intersecting the visible strip window into
      // the scaled mask canvas; missing tiles load asynchronously and
      // repaint when ready.
      sctx.setTransform(1, 0, 0, 1, 0, 0);
      sctx.globalAlpha = 1;
      sctx.globalCompositeOperation = "source-over";
      sctx.clearRect(0, 0, bw, bh);
      sctx.imageSmoothingEnabled = true;
      sctx.imageSmoothingQuality = "high";
      const firstTile = Math.max(0, Math.floor(srcX0 / tileW));
      const lastTile = Math.min(tileCount - 1, Math.floor((srcX1 - 1) / tileW));
      let painted = false;
      for (let tile = firstTile; tile <= lastTile; tile++) {
        const tileStart = tile * tileW;
        const tileEnd = Math.min(stripW, tileStart + tileW);
        const gx0 = Math.max(srcX0, tileStart);
        const gx1 = Math.min(srcX1, tileEnd);
        if (gx1 <= gx0) continue;
        const image = ensureMaskTile(kind, tile, sheet);
        if (!image) continue;
        const source = stripMipLevel(image, maskLevel);
        const sourceW = sourceWidth(source);
        const sourceH = sourceHeight(source);
        const fullW = Math.max(1, tileEnd - tileStart);
        const sx = ((gx0 - tileStart) * sourceW) / fullW;
        const sw = ((gx1 - gx0) * sourceW) / fullW;
        const dx = (gx0 - scrollLeft) * scale;
        const dw = (gx1 - gx0) * scale;
        sctx.drawImage(source, sx, 0, sw, sourceH, dx, 0, dw, bh);
        painted = true;
      }
      if (!painted) return;
      tctx.setTransform(1, 0, 0, 1, 0, 0);
      tctx.globalAlpha = 1;
      tctx.globalCompositeOperation = "source-over";
      tctx.clearRect(0, 0, bw, bh);
      tctx.fillStyle = color;
      tctx.fillRect(0, 0, bw, bh);
      tctx.globalCompositeOperation = "destination-in";
      tctx.imageSmoothingEnabled = true;
      tctx.imageSmoothingQuality = "high";
      tctx.drawImage(stripCanvas as HTMLCanvasElement, 0, 0);
      if (active.length > 0) {
        // Sounding heads take their track color outright: clear the
        // ordinary ink underneath before painting the tinted coverage.
        tctx.globalCompositeOperation = "destination-out";
        for (const item of active) {
          const membership = highlightMasks[item.index];
          if (membership) {
            tctx.drawImage(membership, item.dx, item.dy, item.dw, item.dh);
          }
        }
      }
      tctx.globalCompositeOperation = "source-over";
      bctx.drawImage(tintCanvas as HTMLCanvasElement, 0, 0);
    };
    drawMask("ink", theme.ink_color);
    drawMask("line", lineOverride ? lineColor : theme.ink_color);

    // Sounding heads: earliest highlight wins when two claim one pixel.
    bctx.imageSmoothingEnabled = true;
    for (let at = active.length - 1; at >= 0; at--) {
      const item = active[at];
      const sprite = coloredHighlightSprite(item.index, item.tint);
      if (sprite) bctx.drawImage(sprite, item.dx, item.dy, item.dw, item.dh);
    }

    // Effect halos: soft elliptical glow around each lit head, painted
    // over paper and ink (mirrors the Rust sheet highlighter).
    if (active.some((item) => item.glow)) {
      bctx.save();
      for (const item of active) {
        if (!item.glow) continue;
        const cx = item.dx + item.dw * 0.5;
        const cy = item.dy + item.dh * 0.5;
        const rx = item.dw * 0.5 + item.glowPad;
        const ry = item.dh * 0.5 + item.glowPad;
        bctx.save();
        bctx.translate(cx, cy);
        bctx.scale(rx, ry);
        const gradient = bctx.createRadialGradient(0, 0, 0, 0, 0, 1);
        const strength = item.glowStrength;
        gradient.addColorStop(0, cssRgba(item.glow, strength));
        gradient.addColorStop(0.5, cssRgba(item.glow, strength * 0.5625));
        gradient.addColorStop(0.8, cssRgba(item.glow, strength * 0.1296));
        gradient.addColorStop(1, cssRgba(item.glow, 0));
        bctx.fillStyle = gradient;
        bctx.fillRect(-1, -1, 2, 2);
        bctx.restore();
      }
      bctx.restore();
    }

    const fade = clamp(theme.edge_fade, 0, 0.45);
    if (fade > 0 || smokeAmount > 0) {
      applyWeightMask(
        bctx,
        bw,
        bh,
        bx - view.x,
        by - view.y,
        view.width,
        view.height,
        smokeAmount,
        fade,
      );
    }

    const bandOpacity = clamp(opacity, 0, 1);
    ctx.save();
    ctx.globalAlpha = bandOpacity;
    ctx.drawImage(bandCanvas as HTMLCanvasElement, bx, by);
    ctx.restore();

    // The 2 px playhead is blended at 0.35 toward grid_color over the
    // whole band, unaffected by band opacity or edge fade — unless the
    // user turned the line off.
    if (theme.show_line) {
      ctx.save();
      ctx.globalAlpha = 0.35;
      ctx.fillStyle = theme.grid_color;
      ctx.fillRect(Math.ceil(playheadX), by, Math.max(1, 2 * canvasDpr), bh);
      ctx.restore();
    }
  }

  function isWhiteKey(pitch: number): boolean {
    return [0, 2, 4, 5, 7, 9, 11].includes(((pitch % 12) + 12) % 12);
  }

  function whiteKeysBelow(pitch: number): number {
    let count = 0;
    const limit = Math.min(pitch, MAX_PITCH + 1);
    for (let p = MIN_PITCH; p < limit; p++) {
      if (isWhiteKey(p)) count++;
    }
    return count;
  }

  function keyBox(
    pitch: number,
    whiteW: number,
    kbHeight: number,
  ): { x: number; width: number; height: number } {
    if (isWhiteKey(pitch)) {
      return {
        x: whiteKeysBelow(pitch) * whiteW,
        width: whiteW,
        height: kbHeight,
      };
    }
    const boundary = whiteKeysBelow(pitch);
    const width = whiteW * BLACK_KEY_WIDTH_FRACTION;
    return {
      x: boundary * whiteW - width * 0.5,
      width,
      height: kbHeight * BLACK_KEY_HEIGHT_FRACTION,
    };
  }

  function rgb(r: number, g: number, b: number, a = 1): Rgba {
    return { r: r / 255, g: g / 255, b: b / 255, a };
  }

  // Fire/sparkle overdressing on sounding note bars; mirrors
  // `fire_dressing` / `sparkle_dressing` in crates/render/src/layout.rs.
  function drawFireDressing(
    ctx: CanvasRenderingContext2D,
    x: number,
    noteW: number,
    top: number,
    bottom: number,
    alpha: number,
    now: number,
    seed: number,
  ) {
    const h = bottom - top;
    if (!(h > 0)) return;
    const f = flicker(now, seed + 0.7);
    const coreW = noteW * (0.52 + 0.14 * f);
    const coreX = x + (noteW - coreW) * 0.5 + Math.sin(now * 13 + seed) * noteW * 0.05;
    ctx.fillStyle = cssRgba(FIRE_FLAME, alpha * 0.6);
    ctx.fillRect(coreX, top + h * 0.06, coreW, h * 0.82);
    const hotW = noteW * (0.28 + 0.1 * flicker(now, seed + 2.3));
    const hotH = h * (0.42 + 0.16 * flicker(now, seed + 4.1));
    ctx.fillStyle = cssRgba(FIRE_GOLD, alpha * 0.85);
    ctx.fillRect(x + (noteW - hotW) * 0.5, bottom - hotH, hotW, hotH);
    for (let i = 0; i < 4; i++) {
      const n = flicker(now + i * 0.13, seed + i * 1.37 + 2.0);
      const tongueH = Math.max(h * (0.16 + 0.26 * n), 3);
      const tongueW = noteW * (0.2 + 0.12 * n);
      const left = i % 2 === 0;
      const jitter = Math.sin(now * 6.3 + i * 2.1 + seed) * noteW * 0.18;
      const tx = left ? x - tongueW * 0.55 + jitter * 0.4 : x + noteW - tongueW * 0.45 - jitter * 0.4;
      const ty = bottom - tongueH - h * 0.06 * i;
      ctx.fillStyle = cssRgba(left ? FIRE_FLAME : FIRE_AMBER, alpha * (0.5 + 0.3 * n));
      ctx.fillRect(tx, ty, tongueW, tongueH);
    }
    const ember = clamp(noteW * 0.14, 1.5, 4.0);
    for (let i = 0; i < 5; i++) {
      const raw = now * (0.75 + 0.11 * i) + seed * 0.37 + i * 0.23;
      const rise = ((raw % 1) + 1) % 1;
      const ex =
        x + noteW * (0.1 + 0.8 * Math.abs(Math.sin(seed * 0.61 + i * 1.91 + rise * 4)));
      const ey = bottom - rise * (h + 26);
      const size = ember * (1 - 0.55 * rise);
      ctx.fillStyle = cssRgba(i % 3 === 0 ? FIRE_GOLD : FIRE_AMBER, alpha * (1 - rise) * 0.9);
      ctx.fillRect(ex - size * 0.5, ey - size * 0.5, size, size);
    }
  }

  function drawSparkleDressing(
    ctx: CanvasRenderingContext2D,
    x: number,
    noteW: number,
    top: number,
    bottom: number,
    alpha: number,
    now: number,
    seed: number,
  ) {
    const h = bottom - top;
    if (!(h > 0)) return;
    const size = clamp(noteW * 0.16, 1.5, 4.5);
    for (let i = 0; i < 5; i++) {
      const tw = flicker(now + i * 0.27, seed + i * 2.17 + 1.0);
      if (tw < 0.3) continue;
      const raw = now * (0.35 + 0.07 * i) + seed * 0.41 + i * 0.19;
      const drift = ((raw % 1) + 1) % 1;
      const sx =
        x + noteW * (0.05 + 0.9 * Math.abs(Math.sin(seed * 0.53 + i * 1.73 + drift * 3.1)));
      const sy = bottom - drift * h;
      const s = size * (0.55 + 0.55 * tw);
      ctx.fillStyle = cssRgba(SPARKLE_WARM, alpha * tw);
      ctx.fillRect(sx - s, sy - s * 0.2, s * 2, s * 0.4);
      ctx.fillRect(sx - s * 0.2, sy - s, s * 0.4, s * 2);
    }
  }

  // ---- Rousseau-style falling notes (mirrors rousseau_quads in Rust) ----
  // Fixed unlit keybed; note bars, lit keys and glow follow the selected
  // track or right/left hand colors.
  const ROUSSEAU_KEY_BASE: Rgba = { r: 0.455, g: 0.445, b: 0.505, a: 1 };
  const ROUSSEAU_WHITE: Rgba = { r: 1, g: 1, b: 1, a: 1 };
  const rousseauSprites = new Map<string, HTMLCanvasElement>();

  function rousseauRand(seed: number, i: number, salt: number): number {
    const x = Math.sin((seed + 1) * 12.9898 + (i + 1) * 78.233 + salt * 37.719) * 43758.5453;
    return x - Math.floor(x);
  }

  function rousseauScale(color: Rgba, scale: number): Rgba {
    return {
      r: clamp(color.r * scale, 0, 1),
      g: clamp(color.g * scale, 0, 1),
      b: clamp(color.b * scale, 0, 1),
      a: color.a,
    };
  }

  function rousseauSprite(color: Rgba): HTMLCanvasElement {
    const qr = Math.round(clamp(color.r, 0, 1) * 15);
    const qg = Math.round(clamp(color.g, 0, 1) * 15);
    const qb = Math.round(clamp(color.b, 0, 1) * 15);
    const key = `${qr}:${qg}:${qb}`;
    const cached = rousseauSprites.get(key);
    if (cached) return cached;
    if (rousseauSprites.size > 300) rousseauSprites.clear();
    const canvas = document.createElement("canvas");
    canvas.width = 64;
    canvas.height = 64;
    const c = canvas.getContext("2d");
    if (c) {
      const r = Math.round((qr / 15) * 255);
      const g = Math.round((qg / 15) * 255);
      const b = Math.round((qb / 15) * 255);
      const gradient = c.createRadialGradient(32, 32, 0, 32, 32, 32);
      for (const t of [0, 0.15, 0.3, 0.45, 0.6, 0.75, 0.88, 1]) {
        const f = (1 - t) * (1 - t);
        gradient.addColorStop(t, `rgba(${r}, ${g}, ${b}, ${f})`);
      }
      c.fillStyle = gradient;
      c.fillRect(0, 0, 64, 64);
    }
    rousseauSprites.set(key, canvas);
    return canvas;
  }

  function rousseauGlow(
    ctx: CanvasRenderingContext2D,
    cx: number,
    cy: number,
    w: number,
    h: number,
    color: Rgba,
    alpha: number,
  ) {
    const a = clamp(alpha, 0, 1);
    if (a <= 0.002 || w <= 0 || h <= 0) return;
    ctx.save();
    ctx.globalAlpha = a;
    ctx.drawImage(rousseauSprite(color), cx - w * 0.5, cy - h * 0.5, w, h);
    ctx.restore();
  }

  function rousseauRoundPath(
    ctx: CanvasRenderingContext2D,
    x: number,
    y: number,
    w: number,
    h: number,
    radius: number,
  ) {
    const r = Math.max(0, Math.min(radius, w * 0.5, h * 0.5));
    ctx.beginPath();
    ctx.moveTo(x + r, y);
    ctx.lineTo(x + w - r, y);
    ctx.arcTo(x + w, y, x + w, y + r, r);
    ctx.lineTo(x + w, y + h - r);
    ctx.arcTo(x + w, y + h, x + w - r, y + h, r);
    ctx.lineTo(x + r, y + h);
    ctx.arcTo(x, y + h, x, y + h - r, r);
    ctx.lineTo(x, y + r);
    ctx.arcTo(x, y, x + r, y, r);
    ctx.closePath();
  }

  function rousseauGradientRect(
    ctx: CanvasRenderingContext2D,
    x: number,
    y: number,
    w: number,
    h: number,
    cornerFrac: number,
    top: Rgba,
    bottom: Rgba,
    alpha: number,
  ) {
    const a = clamp(alpha, 0, 1);
    if (a <= 0.002 || w <= 0 || h <= 0) return;
    const radius = clamp(cornerFrac, 0, 0.5) * Math.min(w, h);
    ctx.save();
    ctx.globalAlpha = a;
    const gradient = ctx.createLinearGradient(x, y, x, y + h);
    gradient.addColorStop(0, cssRgba(top, 1));
    gradient.addColorStop(1, cssRgba(bottom, 1));
    rousseauRoundPath(ctx, x, y, w, h, radius);
    ctx.fillStyle = gradient;
    ctx.fill();
    ctx.restore();
  }

  function rousseauGlowColor(
    effect: HighlightEffect,
    base: Rgba,
    seed: number,
    nowSec: number,
    active: Rgba,
  ): Rgba {
    switch (effect) {
      case "fire":
        return lerpRgba(FIRE_FLAME, FIRE_GOLD, 0.35 * flicker(nowSec, seed + 1.3));
      case "sparkle":
        return lerpRgba(lerpRgba(base, active, 0.35), SPARKLE_WARM, 0.5);
      case "rainbow":
        return rainbowColor(nowSec + 0.12, seed);
      default:
        return base;
    }
  }

  function drawRousseau(
    ctx: CanvasRenderingContext2D,
    width: number,
    height: number,
    now: number,
    current: PreviewBundle,
  ) {
    const overlayOpacity = clamp(opacity, 0, 1);
    const barAlpha = clamp(overlayOpacity * 1.22, 0, 1);
    const effect = theme.highlight_effect;
    const activeRgba = parseHexColor(theme.active_color);
    const nowSec = now;
    const whiteW = width / WHITE_KEY_COUNT;
    const footerH = height * 0.14;
    const kbH = Math.min(
      Math.max(Math.min(whiteW * 7.0, height * 0.26), height * 0.12),
      Math.max(height - footerH - 1, height * 0.1),
    );
    const keyboardBottom = height - footerH;
    const keyTop = Math.max(keyboardBottom - kbH, 0);
    const lineY = keyTop;
    const pxPerSecond = Math.max(lineY, 0) / LOOKAHEAD_SECONDS;
    const railH = clamp(whiteW * 0.12, 1.5, 3.5);
    const frameH = railH * 1.25;
    const noteGap = whiteW * 0.3;
    const noteFloor = Math.max(keyTop - frameH - noteGap, 1);
    const noteW = whiteW * 0.64;
    const frameTop = keyTop - frameH;

    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, width, height);
    ctx.clip();

    // The stage stays transparent so the recording or chosen background
    // layer shows through behind the notes and in the footer below the keys.

    // Faint octave lanes.
    const laneW = clamp(whiteW * 0.045, 1, 2.5);
    if (frameTop > 0) {
      ctx.fillStyle = "rgba(140, 148, 189, 0.12)";
      for (const pitch of [24, 36, 48, 60, 72, 84, 96]) {
        const x = whiteKeysBelow(pitch) * whiteW - laneW * 0.5;
        if (x > 1 && x + laneW < width - 1) {
          ctx.fillRect(x, 0, laneW, frameTop);
        }
      }
    }

    // Sounding notes; the last note per pitch owns the lit key.
    const lit = new Array<{ track: number } | null>(PITCH_COUNT).fill(null);
    for (const note of current.notes) {
      if (note.audio_start <= now && now < note.audio_end) {
        const pitch = clamp(Math.round(note.pitch), MIN_PITCH, MAX_PITCH);
        lit[pitch - MIN_PITCH] = note;
      }
    }

    // Keyboard.
    if (kbH > 0) {
      rousseauGradientRect(
        ctx,
        0,
        frameTop,
        width,
        frameH,
        0,
        rousseauScale({ r: 0.012, g: 0.012, b: 0.017, a: 1 }, 0.8),
        { r: 0.012, g: 0.012, b: 0.017, a: 1 },
        0.985,
      );
      if (theme.show_line) {
        ctx.fillStyle = `rgba(204, 209, 242, 0.82)`;
        ctx.fillRect(0, keyTop - railH * 0.95, width, Math.max(railH * 0.62, 1));
      }
      ctx.fillStyle = "rgba(5, 5, 6, 1)";
      ctx.fillRect(0, keyTop, width, kbH);

      const gap = clamp(whiteW * 0.055, 0.7, 2.0);
      for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
        if (!isWhiteKey(pitch)) continue;
        const x = whiteKeysBelow(pitch) * whiteW + gap * 0.5;
        rousseauGradientRect(
          ctx,
          x,
          keyTop,
          Math.max(0, whiteW - gap),
          kbH,
          0.04,
          rousseauScale(ROUSSEAU_KEY_BASE, 1 - 0.13),
          ROUSSEAU_KEY_BASE,
          1,
        );
      }
      for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
        if (isWhiteKey(pitch)) continue;
        const key = keyBox(pitch, whiteW, kbH);
        const base = { r: 0.075, g: 0.075, b: 0.1, a: 1 };
        rousseauGradientRect(
          ctx,
          key.x,
          keyTop,
          key.width,
          key.height,
          0.12,
          base,
          rousseauScale(base, 1 - 0.48),
          1,
        );
      }

      // Colored halos under the pressed keys, in the selected track or
      // right/left hand color.
      const litKeys: { pitch: number; key: { x: number; width: number; height: number }; color: Rgba }[] = [];
      for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
        const note = lit[pitch - MIN_PITCH];
        if (!note) continue;
        const key = keyBox(pitch, whiteW, kbH);
        const seed = effectSeed(pitch, note.track * 13.0 + 5.0);
        const base = parseHexColor(fallingColorHex(note.track));
        const color =
          effect === "glow"
            ? base
            : highlightTint(effect, base, activeRgba, nowSec, seed, false);
        const haloColor = color;
        const pad = whiteW * 0.2;
        ctx.save();
        ctx.shadowColor = cssRgba(haloColor, 0.55);
        ctx.shadowBlur = whiteW * 0.9;
        ctx.fillStyle = cssRgba(haloColor, 0.22);
        rousseauRoundPath(
          ctx,
          key.x - pad * 0.5,
          keyTop - pad * 0.35,
          key.width + pad,
          key.height + pad * 0.35,
          Math.min(key.width, whiteW) * 0.3,
        );
        ctx.fill();
        ctx.restore();
        litKeys.push({ pitch, key, color });
      }

      // Lit key caps, then a bright crown at the top.
      for (const { pitch, key, color } of litKeys) {
        const white = isWhiteKey(pitch);
        const x = white ? whiteKeysBelow(pitch) * whiteW + gap * 0.5 : key.x;
        const w = white ? Math.max(0, whiteW - gap) : key.width;
        const grad = white ? 0.32 : 0.3;
        rousseauGradientRect(
          ctx,
          x,
          keyTop + 0.3,
          w,
          Math.max(0, key.height - 0.6),
          white ? 0.05 : 0.12,
          color,
          rousseauScale(color, 1 - grad),
          0.97,
        );
        const cx = key.x + key.width * 0.5;
        const crown = lerpRgba(color, ROUSSEAU_WHITE, 0.45);
        rousseauGlow(ctx, cx, keyTop + kbH * 0.05, Math.max(key.width, whiteW) * 1.9, kbH * 0.4, crown, 0.95);
      }
    }

    // Falling notes.
    const active: {
      cx: number;
      keyW: number;
      noteW: number;
      seed: number;
      release: number;
      ageSecs: number;
      glowColor: Rgba;
    }[] = [];

    for (const note of current.notes) {
      const pitch = clamp(Math.round(note.pitch), MIN_PITCH, MAX_PITCH);
      const key = keyBox(pitch, whiteW, kbH);
      const x = key.x + (key.width - noteW) * 0.5;
      const yBottom = lineY + (now - note.audio_start) * pxPerSecond;
      const yTop = lineY + (now - note.audio_end) * pxPerSecond;
      if (yTop >= noteFloor || yBottom <= 0) continue;
      const top = Math.max(yTop, 0);
      const bottom = Math.min(yBottom, noteFloor);
      if (!(bottom > top)) continue;
      const barH = bottom - top;
      const cx = x + noteW * 0.5;
      const seed = effectSeed(note.audio_start, note.pitch + note.track * 13.0 + 1.0);
      const base = parseHexColor(fallingColorHex(note.track));
      const sounding = note.audio_start <= now && now < note.audio_end;

      if (!sounding) {
        rousseauGlow(
          ctx,
          cx,
          top + barH * 0.5,
          noteW * 2.1,
          barH + noteW * 1.4,
          base,
          overlayOpacity * 0.07,
        );
        rousseauGradientRect(
          ctx,
          x,
          top,
          noteW,
          barH,
          0.3,
          rousseauScale(base, 1 - 0.36),
          base,
          barAlpha,
        );
        continue;
      }

      const bodyBase =
        effect === "glow"
          ? lerpRgba(base, activeRgba, ACTIVE_GLOW)
          : highlightTint(effect, base, activeRgba, now, seed, false);
      const glowColor = rousseauGlowColor(effect, base, seed, nowSec, activeRgba);
      rousseauGradientRect(
        ctx,
        x,
        top,
        noteW,
        barH,
        0.3,
        rousseauScale(bodyBase, 1 - 0.34),
        bodyBase,
        barAlpha,
      );
      const remaining = Math.max(0, note.audio_end - now);
      active.push({
        cx,
        keyW: key.width,
        noteW,
        seed,
        release: clamp(remaining / 0.09, 0, 1),
        ageSecs: Math.max(0, now - note.audio_start),
        glowColor,
      });
    }

    // Bloom, wisps, onset burst and drifting sparks.
    for (const item of active) {
      const { cx, noteW: nw, seed, release, glowColor } = item;
      const glowAlpha = overlayOpacity * release;
      if (glowAlpha <= 0.002) continue;
      const bloomColor = lerpRgba(glowColor, ROUSSEAU_WHITE, 0.28);
      const sparkColor = lerpRgba(glowColor, ROUSSEAU_WHITE, 0.6);
      const wispColor = lerpRgba(glowColor, ROUSSEAU_WHITE, 0.2);
      const hot = ROUSSEAU_WHITE;

      rousseauGlow(
        ctx,
        cx,
        noteFloor - nw * 0.9,
        nw * 11.5,
        nw * 8.6,
        glowColor,
        glowAlpha * 0.32,
      );
      rousseauGlow(ctx, cx, noteFloor - nw * 0.35, nw * 7.6, nw * 7.2, bloomColor, glowAlpha * 0.72);
      rousseauGlow(
        ctx,
        cx,
        keyTop - railH * 0.35,
        Math.max(item.keyW, whiteW) * 4.6,
        kbH * 1.25,
        bloomColor,
        glowAlpha * 0.82,
      );
      rousseauGlow(ctx, cx, keyTop - railH * 0.55, whiteW * 5.2, Math.max(railH * 8.0, 7.0), hot, Math.min(glowAlpha, 1));
      rousseauGlow(ctx, cx, noteFloor + nw * 0.1, nw * 3.4, nw * 5.6, hot, glowAlpha * 0.95);
      rousseauGlow(ctx, cx, noteFloor - nw * 0.25, nw * 2.0, nw * 3.6, hot, glowAlpha * 0.95);
      rousseauGlow(ctx, cx, noteFloor + nw * 0.05, nw * 4.2, nw * 3.2, hot, glowAlpha * 0.85);

      const age = item.ageSecs;
      if (age < 0.16) {
        const burst = 1 - age / 0.16;
        rousseauGlow(
          ctx,
          cx,
          noteFloor - nw * 0.2,
          nw * 9.0,
          nw * 6.4,
          lerpRgba(glowColor, ROUSSEAU_WHITE, 0.35),
          glowAlpha * burst * 0.5,
        );
      }

      for (let i = 0; i < 4; i++) {
        const life = 2.3 + rousseauRand(seed, i, 11.0) * 1.8;
        const phase = rousseauRand(seed, i, 12.0);
        const raw = nowSec / life + phase;
        const u = raw - Math.floor(raw);
        const env = Math.max(0, Math.sin(Math.PI * u));
        const sway =
          Math.sin(u * 6.0 + phase * 6.2832) * nw * (0.5 + 1.5 * u) +
          (rousseauRand(seed, i, 13.0) - 0.5) * nw * 1.4;
        const rise = u * nw * (2.5 + rousseauRand(seed, i, 14.0) * 4.5);
        const w = nw * (1.4 + rousseauRand(seed, i, 15.0) * 1.4) * (0.8 + 0.5 * u);
        const h = nw * (2.4 + rousseauRand(seed, i, 16.0) * 3.0);
        rousseauGlow(ctx, cx + sway, noteFloor - nw * 0.5 - rise, w, h, wispColor, glowAlpha * 0.13 * env);
      }

      for (let i = 0; i < 80; i++) {
        const life = 0.4 + rousseauRand(seed, i, 21.0) * 0.95;
        const phase = rousseauRand(seed, i, 22.0);
        const raw = item.ageSecs / life + phase;
        const u = raw - Math.floor(raw);
        const spread = rousseauRand(seed, i, 23.0);
        const amp = rousseauRand(seed, i, 24.0);
        const freq = 0.7 + rousseauRand(seed, i, 25.0) * 1.6;
        const swirl = Math.sin(u * freq * 6.2832 + phase * 6.2832) * nw * (0.5 + 2.3 * u) * (0.35 + amp * 0.65);
        const lateral = (rousseauRand(seed, i, 26.0) - 0.5) * nw * 2.4 * (1 - 0.45 * u);
        const rise = Math.pow(u, 1.05) * nw * (1.1 + spread * 4.0);
        const size = nw * (0.075 + spread * 0.15) * (0.8 + 0.45 * (1 - u));
        const env = Math.pow(Math.max(0, Math.sin(Math.PI * u)), 0.35);
        const twinkle =
          0.72 + 0.28 * Math.sin(nowSec * (15.0 + spread * 9.0) + phase * 6.2832);
        const alpha = clamp(glowAlpha * 1.35 * env * clamp(twinkle, 0, 1), 0, 1);
        const sx = cx + swirl + lateral;
        const sy = noteFloor - nw * 0.15 - rise;
        if (i % 5 === 0) {
          rousseauGlow(ctx, sx, sy, size * 4.6, size * 4.6, sparkColor, alpha * 0.26);
        }
        ctx.save();
        ctx.globalAlpha = alpha;
        ctx.fillStyle = cssRgba(sparkColor, 1);
        ctx.beginPath();
        ctx.arc(sx, sy, Math.max(size * 0.5, 0.35), 0, Math.PI * 2);
        ctx.fill();
        ctx.restore();
      }
    }

    ctx.restore();
  }

  function drawFalling(
    ctx: CanvasRenderingContext2D,
    width: number,
    height: number,
    now: number,
    current: PreviewBundle,
  ) {
    if (fallingStyle === "rousseau") {
      drawRousseau(ctx, width, height, now, current);
      return;
    }
    const overlayOpacity = clamp(opacity, 0, 1);
    const active = parseHexColor(theme.active_color);
    const grid = parseHexColor(theme.grid_color);
    const effect = theme.highlight_effect;
    const s = canvasDpr;
    const pxPerSecond = (height * STRIKE_LINE_FRACTION) / LOOKAHEAD_SECONDS;
    const lineY = height * STRIKE_LINE_FRACTION;
    const keyTop = lineY;
    const kbHeight = Math.max(0, height - keyTop);
    const whiteW = width / WHITE_KEY_COUNT;
    const style = fallingStyle;
    ctx.save();
    ctx.beginPath();
    ctx.rect(0, 0, width, height);
    ctx.clip();

    // Palettes mirroring `crates/render/src/layout.rs`.
    let keyboardBack: Rgba;
    let keyGap: Rgba;
    let whiteKey: Rgba;
    let blackKey: Rgba;
    let insetWhite: number;
    let insetBlack: number;
    if (style === "neon") {
      keyboardBack = rgb(4, 4, 8);
      keyGap = rgb(48, 48, 71);
      whiteKey = rgb(14, 14, 24);
      blackKey = rgb(3, 3, 5);
      insetWhite = 0.86;
      insetBlack = 0.9;
    } else if (style === "minimal") {
      keyboardBack = rgb(20, 20, 26);
      keyGap = rgb(33, 33, 41);
      whiteKey = rgb(244, 244, 241);
      blackKey = rgb(33, 33, 41);
      insetWhite = 0.62;
      insetBlack = 0.68;
    } else {
      keyboardBack = rgb(14, 14, 19);
      keyGap = rgb(19, 19, 26);
      whiteKey = rgb(242, 242, 235);
      blackKey = rgb(17, 17, 23);
      insetWhite = 0.9;
      insetBlack = 0.9;
    }
    const white: Rgba = { r: 1, g: 1, b: 1, a: 1 };

    // Which keys are sounding right now; later notes overwrite.
    const lit: (number | null)[] = new Array(PITCH_COUNT).fill(null);
    for (const note of current.notes) {
      if (note.audio_start <= now && now < note.audio_end) {
        const pitch = clamp(Math.round(note.pitch), MIN_PITCH, MAX_PITCH);
        lit[pitch - MIN_PITCH] = note.track;
      }
    }
    const trackRgba = (track: number) => parseHexColor(fallingColorHex(track));
    const keyTint = (track: number, pitch: number): Rgba =>
      effect === "glow"
        ? trackRgba(track)
        : highlightTint(
            effect,
            trackRgba(track),
            active,
            now,
            effectSeed(pitch, track * 13.0 + 5.0),
            false,
          );
    const noteGlow = (base: Rgba, seed: number): Rgba => {
      switch (effect) {
        case "fire":
          return lerpRgba(FIRE_FLAME, FIRE_GOLD, 0.35 * flicker(now, seed + 1.3));
        case "sparkle":
          return lerpRgba(lerpRgba(base, active, 0.35), SPARKLE_WARM, 0.5);
        case "rainbow":
          return rainbowColor(now + 0.12, seed);
        default:
          return base;
      }
    };

    if (kbHeight > 0) {
      ctx.fillStyle = cssRgba(style === "neon" ? keyGap : keyboardBack);
      ctx.fillRect(0, keyTop, width, kbHeight);

      const gap =
        style === "classic"
          ? clamp(whiteW * 0.045, 0, 1.5 * s)
          : style === "neon"
            ? clamp(whiteW * 0.06, 0.6 * s, 1.8 * s)
            : clamp(whiteW * 0.03, 0, 1.0 * s);

      for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
        if (!isWhiteKey(pitch)) continue;
        const index = whiteKeysBelow(pitch);
        const x = index * whiteW;
        const track = lit[pitch - MIN_PITCH];
        const litClassic = style === "classic" && track !== null;
        ctx.fillStyle = cssRgba(litClassic ? keyTint(track as number, pitch) : whiteKey);
        if (style === "neon") {
          ctx.fillRect(
            x + gap,
            keyTop + s,
            Math.max(0, whiteW - gap * 2),
            Math.max(0, kbHeight - s),
          );
        } else if (style === "minimal") {
          ctx.fillRect(
            x + gap * 0.5,
            keyTop,
            Math.max(0, whiteW - gap),
            Math.max(0, kbHeight - s),
          );
        } else {
          ctx.fillRect(x + gap * 0.5, keyTop, Math.max(0, whiteW - gap), kbHeight);
        }
      }
      for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
        if (isWhiteKey(pitch)) continue;
        const key = keyBox(pitch, whiteW, kbHeight);
        const track = lit[pitch - MIN_PITCH];
        let fill = blackKey;
        if (track !== null) {
          const base = keyTint(track, pitch);
          fill = style === "minimal" ? base : lerpRgba(base, white, 0.08);
        }
        ctx.fillStyle = cssRgba(fill);
        ctx.fillRect(key.x, keyTop, key.width, key.height);
      }
      if (style !== "classic") {
        for (let pitch = MIN_PITCH; pitch <= MAX_PITCH; pitch++) {
          const track = lit[pitch - MIN_PITCH];
          if (track === null) continue;
          const key = keyBox(pitch, whiteW, kbHeight);
          const color = keyTint(track, pitch);
          if (style === "neon") {
            const pad = Math.max(whiteW * 0.2, s);
            ctx.fillStyle = cssRgba(color, 0.3);
            ctx.fillRect(
              key.x - pad,
              keyTop - pad * 0.4,
              key.width + pad * 2,
              key.height + pad * 0.4,
            );
            ctx.fillStyle = isWhiteKey(pitch)
              ? cssRgba(color, 0.82)
              : cssRgba(lerpRgba(color, white, 0.18), color.a);
            ctx.fillRect(key.x, keyTop, key.width, key.height);
          } else {
            ctx.fillStyle = cssRgba(color, color.a);
            ctx.fillRect(key.x, keyTop, key.width, key.height * 0.82);
          }
        }
      }
    }

    // Neon octave lanes from the top of the region down to the keybed.
    if (style === "neon" && keyTop > 0) {
      const laneW = clamp(whiteW * 0.045, s, 2.5 * s);
      for (const pitch of [24, 36, 48, 60, 72, 84, 96]) {
        const x = whiteKeysBelow(pitch) * whiteW - laneW * 0.5;
        if (x > 0 && x + laneW < width) {
          ctx.fillStyle = cssRgba(grid, 0.16);
          ctx.fillRect(x, 0, laneW, keyTop);
        }
      }
    }

    if (theme.show_line) {
      if (style === "neon") {
        ctx.fillStyle = cssRgba(grid, 0.3);
        ctx.fillRect(0, keyTop - 4.5 * s, width, 9 * s);
        ctx.fillStyle = cssRgba(grid, grid.a);
        ctx.fillRect(0, keyTop - 1.5 * s, width, 3 * s);
      } else if (style === "minimal") {
        ctx.fillStyle = cssRgba(grid, grid.a);
        ctx.fillRect(0, keyTop - s, width, 2 * s);
      } else {
        ctx.fillStyle = cssRgba(grid, grid.a);
        ctx.fillRect(0, keyTop - 1.5 * s, width, 3 * s);
      }
    }

    for (const note of current.notes) {
      const pitch = clamp(Math.round(note.pitch), MIN_PITCH, MAX_PITCH);
      const key = keyBox(pitch, whiteW, kbHeight);
      const noteW = key.width * (isWhiteKey(pitch) ? insetWhite : insetBlack);
      const x = key.x + (key.width - noteW) * 0.5;
      const yBottom = lineY + (now - note.audio_start) * pxPerSecond;
      const yTop = lineY + (now - note.audio_end) * pxPerSecond;
      if (yTop >= keyTop || yBottom <= 0) continue;
      const top = Math.max(yTop, 0);
      const bottom = Math.min(yBottom, keyTop);
      if (!(bottom > top)) continue;
      const base = parseHexColor(fallingColorHex(note.track));
      const alpha = base.a * overlayOpacity;
      const sounding = note.audio_start <= now;
      const seed = effectSeed(note.audio_start, note.pitch + note.track * 13.0 + 1.0);
      const painted = sounding
        ? effect === "glow"
          ? lerpRgba(base, active, ACTIVE_GLOW)
          : highlightTint(effect, base, active, now, seed, false)
        : base;
      const effectGlow = sounding && effect !== "glow" ? noteGlow(base, seed) : null;
      if (style === "neon") {
        const pad = Math.max(whiteW * 0.2, s);
        ctx.fillStyle = cssRgba(effectGlow ?? base, alpha * (sounding ? 0.42 : 0.26));
        ctx.fillRect(
          x - pad,
          top - pad * 0.5,
          noteW + pad * 2,
          bottom - top + pad * 0.5,
        );
      } else if (effectGlow) {
        const pad = Math.max(whiteW * 0.18, s);
        ctx.fillStyle = cssRgba(effectGlow, alpha * 0.34);
        ctx.fillRect(
          x - pad,
          top - pad * 0.5,
          noteW + pad * 2,
          bottom - top + pad * 0.5,
        );
      }
      ctx.fillStyle = cssRgba(painted, alpha);
      ctx.fillRect(x, top, noteW, bottom - top);
      if (sounding) {
        if (effect === "fire") {
          drawFireDressing(ctx, x, noteW, top, bottom, alpha, now, seed);
        } else if (effect === "sparkle") {
          drawSparkleDressing(ctx, x, noteW, top, bottom, alpha, now, seed);
        } else if (effect === "rainbow") {
          const coreW = Math.max(noteW * 0.3, 1);
          ctx.fillStyle = cssRgba(white, alpha * 0.35);
          ctx.fillRect(x + (noteW - coreW) * 0.5, top, coreW, bottom - top);
        }
      }
    }
    ctx.restore();
  }

  // ---- band dragging --------------------------------------------------

  function startBandDrag(event: PointerEvent, mode: "move" | BandHandle) {
    event.preventDefault();
    event.stopPropagation();
    const frame = frameEl;
    if (!frame) return;
    const rect = frame.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const target = event.currentTarget as HTMLElement;
    const pointerId = event.pointerId;
    const startX = event.clientX;
    const startY = event.clientY;
    const startBand = { ...effectiveBand() };
    const view = cropActive
      ? effectiveCrop()
      : { x: 0, y: 0, width: 1, height: 1 };
    try {
      target.setPointerCapture(pointerId);
    } catch {
      /* ignore */
    }
    const onMove = (moveEvent: PointerEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      const dx =
        (moveEvent.clientX - startX) / rect.width / Math.max(view.width, 0.01);
      const dy =
        (moveEvent.clientY - startY) / rect.height / Math.max(view.height, 0.01);
      const min = 0.02;
      let { x, y, width, height } = startBand;
      if (mode === "move") {
        x = clamp(startBand.x + dx, 0, 1 - width);
        y = clamp(startBand.y + dy, 0, 1 - height);
      } else {
        if (mode.includes("w")) {
          const right = startBand.x + startBand.width;
          x = clamp(startBand.x + dx, 0, right - min);
          width = right - x;
        }
        if (mode.includes("e")) {
          width = clamp(startBand.width + dx, min, 1 - startBand.x);
        }
        if (mode.includes("n")) {
          const bottom = startBand.y + startBand.height;
          y = clamp(startBand.y + dy, 0, bottom - min);
          height = bottom - y;
        }
        if (mode.includes("s")) {
          height = clamp(startBand.height + dy, min, 1 - startBand.y);
        }
      }
      band = { x: round4(x), y: round4(y), width: round4(width), height: round4(height) };
    };
    const onUp = (upEvent: PointerEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      target.removeEventListener("pointermove", onMove);
      target.removeEventListener("pointerup", onUp);
      target.removeEventListener("pointercancel", onUp);
      try {
        target.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    };
    target.addEventListener("pointermove", onMove);
    target.addEventListener("pointerup", onUp);
    target.addEventListener("pointercancel", onUp);
  }

  // ---- teaser message box dragging / inline editing ------------------

  function setTimeoutEnabled(enabled: boolean) {
    timeoutEnabled = enabled;
    if (!enabled) {
      timeoutSelected = false;
      timeoutEditing = false;
    }
  }

  function centerTimeoutMessage() {
    timeoutTextX = 0.5;
    timeoutTextY = 0.5;
  }

  function deselectTimeoutMessage() {
    if (!timeoutEditing) timeoutSelected = false;
  }

  function clampTimeoutCenter(value: number, half: number): number {
    if (half >= 0.5) return 0.5;
    return clamp(value, half, 1 - half);
  }

  let timeoutPointerDownAt = 0;
  let timeoutPointerDownX = 0;
  let timeoutPointerDownY = 0;

  function startTimeoutDrag(event: PointerEvent) {
    if (timeoutEditing) return;
    const box = timeoutOverlayBox;
    const frame = frameEl;
    if (!box || !frame) return;
    const at = event.timeStamp || Date.now();
    const isDoubleClick =
      at - timeoutPointerDownAt >= 0 &&
      at - timeoutPointerDownAt <= 350 &&
      Math.hypot(event.clientX - timeoutPointerDownX, event.clientY - timeoutPointerDownY) <= 8;
    timeoutPointerDownAt = at;
    timeoutPointerDownX = event.clientX;
    timeoutPointerDownY = event.clientY;
    if (isDoubleClick) {
      timeoutPointerDownAt = 0;
      void startTimeoutEdit(event);
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    timeoutSelected = true;
    const rect = frame.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const target = event.currentTarget as HTMLElement;
    const pointerId = event.pointerId;
    const startX = event.clientX;
    const startY = event.clientY;
    const view = cropActive ? effectiveCrop() : { x: 0, y: 0, width: 1, height: 1 };
    const viewW = Math.max(view.width, 0.01);
    const viewH = Math.max(view.height, 0.01);
    // The overlay box is in stage-frame fractions; convert its actual
    // centre (which may be clamped at a frame edge) into output-view
    // fractions so the first drag movement starts where the card sits.
    const startCenterX = (box.x + box.width * 0.5 - view.x) / viewW;
    const startCenterY = (box.y + box.height * 0.5 - view.y) / viewH;
    const halfW = box.width * 0.5 / viewW;
    const halfH = box.height * 0.5 / viewH;
    try {
      target.setPointerCapture(pointerId);
    } catch {
      /* ignore */
    }
    const onMove = (moveEvent: PointerEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      if (
        Math.hypot(moveEvent.clientX - startX, moveEvent.clientY - startY) > 4
      ) {
        timeoutPointerDownAt = 0;
      }
      const dx = (moveEvent.clientX - startX) / rect.width / viewW;
      const dy = (moveEvent.clientY - startY) / rect.height / viewH;
      timeoutTextX = round4(clampTimeoutCenter(startCenterX + dx, halfW));
      timeoutTextY = round4(clampTimeoutCenter(startCenterY + dy, halfH));
    };
    const onUp = (upEvent: PointerEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      target.removeEventListener("pointermove", onMove);
      target.removeEventListener("pointerup", onUp);
      target.removeEventListener("pointercancel", onUp);
      try {
        target.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    };
    target.addEventListener("pointermove", onMove);
    target.addEventListener("pointerup", onUp);
    target.addEventListener("pointercancel", onUp);
  }

  async function startTimeoutEdit(event: MouseEvent) {
    if (!timeoutEnabled || timeoutEditing) return;
    event.preventDefault();
    event.stopPropagation();
    timeoutSelected = true;
    timeoutEditing = true;
    await tick();
    const input = timeoutEditEl;
    if (input) {
      input.focus();
      input.select();
    }
  }

  function finishTimeoutEdit() {
    if (!timeoutEditing) return;
    timeoutEditing = false;
    scheduleDraw();
  }

  function handleTimeoutEditKey(event: KeyboardEvent) {
    if (event.key === "Escape" || (event.key === "Enter" && (event.ctrlKey || event.metaKey))) {
      event.preventDefault();
      event.stopPropagation();
      finishTimeoutEdit();
    }
  }

  function resetLook() {
    theme = defaultTheme();
    fallingStyle = "classic";
    lineOverride = false;
    lineColor = "#55555F";
    opacity = DEFAULT_BAND_OPACITY;
    resetBand();
  }

  // ---- crop frame dragging --------------------------------------------

  /**
   * Frame edits happen on a still playhead: pausing here also freezes the
   * keyframe time so a drag can't smear keyframes across moving seconds.
   */
  function pauseForCropEdit(): number {
    pauseVideo();
    const live =
      videoEl && Number.isFinite(videoEl.currentTime) ? videoEl.currentTime : currentTime;
    let time = duration > 0 ? clamp(live, 0, duration) : live;
    // If the playhead landed within a tick of an existing key, edit that
    // key at its exact timestamp (and snap the picture there too) rather
    // than leaving the box a sliver ahead on the interpolation segment.
    const matched = findCropKeyframeIndex(time);
    if (matched >= 0) {
      const keyTime = cropKeyframes[matched].time;
      if (Math.abs(keyTime - time) > 1e-6) {
        time = keyTime;
        if (videoEl) {
          try {
            videoEl.currentTime = keyTime;
          } catch {
            /* ignore */
          }
        }
      }
    }
    currentTime = time;
    syncBackgroundVideo(true);
    return time;
  }

  function startCropMove(event: PointerEvent) {
    event.preventDefault();
    event.stopPropagation();
    const frame = frameEl;
    if (!frame) return;
    const rect = frame.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const target = event.currentTarget as HTMLElement;
    const pointerId = event.pointerId;
    const startX = event.clientX;
    const startY = event.clientY;
    const editTime = pauseForCropEdit();
    const startCrop = { ...effectiveCropAt(editTime) };
    try {
      target.setPointerCapture(pointerId);
    } catch {
      /* ignore */
    }
    const onMove = (moveEvent: PointerEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      const dx = (moveEvent.clientX - startX) / rect.width;
      const dy = (moveEvent.clientY - startY) / rect.height;
      applyCropEdit(
        {
          x: clamp(startCrop.x + dx, 0, 1 - startCrop.width),
          y: clamp(startCrop.y + dy, 0, 1 - startCrop.height),
          width: startCrop.width,
          height: startCrop.height,
        },
        editTime,
      );
    };
    const onUp = (upEvent: PointerEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      target.removeEventListener("pointermove", onMove);
      target.removeEventListener("pointerup", onUp);
      target.removeEventListener("pointercancel", onUp);
      try {
        target.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    };
    target.addEventListener("pointermove", onMove);
    target.addEventListener("pointerup", onUp);
    target.addEventListener("pointercancel", onUp);
  }

  function startCropResize(event: PointerEvent, handle: CropHandle) {
    event.preventDefault();
    event.stopPropagation();
    const frame = frameEl;
    if (!frame) return;
    const rect = frame.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return;
    const ratio = cropNormRatio();
    const target = event.currentTarget as HTMLElement;
    const pointerId = event.pointerId;
    const startX = event.clientX;
    const startY = event.clientY;
    const editTime = pauseForCropEdit();
    const startCrop = { ...effectiveCropAt(editTime) };
    try {
      target.setPointerCapture(pointerId);
    } catch {
      /* ignore */
    }
    const onMove = (moveEvent: PointerEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      const dx = (moveEvent.clientX - startX) / rect.width;
      const dy = (moveEvent.clientY - startY) / rect.height;
      const w0 = startCrop.width;
      const h0 = startCrop.height;
      const sx = handle.includes("e") ? 1 : -1;
      const sy = handle.includes("s") ? 1 : -1;
      const denom = w0 * w0 + h0 * h0;
      const ds = denom > 0 ? (sx * dx * w0 + sy * dy * h0) / denom : 0;
      let width = w0 * (1 + ds);
      const right = startCrop.x + startCrop.width;
      const bottom = startCrop.y + startCrop.height;
      const availW = handle.includes("w") ? right : 1 - startCrop.x;
      const availH = handle.includes("n") ? bottom : 1 - startCrop.y;
      const maxW = Math.max(0.02, Math.min(availW, availH * ratio));
      const minW = Math.min(
        Math.max(0.05, 0.05 * ratio),
        Math.min(startCrop.width, maxW),
      );
      width = clamp(width, minW, maxW);
      const height = width / ratio;
      let x = handle.includes("w") ? right - width : startCrop.x;
      let y = handle.includes("n") ? bottom - height : startCrop.y;
      x = clamp(x, 0, Math.max(0, 1 - width));
      y = clamp(y, 0, Math.max(0, 1 - height));
      applyCropEdit({ x, y, width, height }, editTime);
    };
    const onUp = (upEvent: PointerEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      target.removeEventListener("pointermove", onMove);
      target.removeEventListener("pointerup", onUp);
      target.removeEventListener("pointercancel", onUp);
      try {
        target.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    };
    target.addEventListener("pointermove", onMove);
    target.addEventListener("pointerup", onUp);
    target.addEventListener("pointercancel", onUp);
  }

  // ---- clip selection persistence ------------------------------------

  function clipStorageKey(): string {
    return clipKeyFor(projectId, scoreAssetId, recordingAssetId);
  }

  function loadClipSelection(key: string) {
    if (!key) {
      startSec = "";
      endSec = "";
      return;
    }
    try {
      const raw = window.localStorage.getItem(key);
      if (!raw) {
        startSec = "";
        endSec = "";
        return;
      }
      const saved = JSON.parse(raw) as { start?: unknown; end?: unknown };
      startSec = typeof saved.start === "string" ? saved.start : "";
      endSec = typeof saved.end === "string" ? saved.end : "";
    } catch {
      // Private browsing or corrupt storage: start from the full clip.
      startSec = "";
      endSec = "";
    }
  }

  function saveClipSelection() {
    const key = clipStorageKey();
    if (!key) return;
    try {
      if (!startSec.trim() && !endSec.trim()) {
        window.localStorage.removeItem(key);
      } else {
        window.localStorage.setItem(key, JSON.stringify({ start: startSec, end: endSec }));
      }
    } catch {
      // Storage may be unavailable (private mode, quota); trimming still works.
    }
  }

  function setClipSelection(start: string, end: string) {
    startSec = start;
    endSec = end;
    saveClipSelection();
  }

  let loadedClipKey = "";
  $effect(() => {
    const key = clipStorageKey();
    if (key === loadedClipKey) return;
    loadedClipKey = key;
    loadClipSelection(key);
  });

  // ---- clip selection dragging ---------------------------------------

  function setClipRange(start: number, end: number) {
    const d = duration;
    if (!(d > 0)) return;
    const minLen = Math.min(0.05, d);
    let s = clamp(start, 0, d);
    let e = clamp(end, 0, d);
    if (e < s + minLen) {
      if (s + minLen <= d) e = s + minLen;
      else s = Math.max(0, e - minLen);
    }
    setClipSelection(String(roundClip(s)), String(roundClip(e)));
  }

  function clearClipSelection() {
    setClipSelection("", "");
  }

  function setStartAtPlayhead() {
    if (!(duration > 0)) return;
    const now = clamp(currentTime, 0, duration);
    let end = typeof parsedEnd === "number" ? parsedEnd : duration;
    if (!(end > now + 0.03)) end = Math.min(duration, now + 0.03);
    if (end <= now) {
      setClipSelection(String(roundClip(Math.max(0, end - 0.03))), String(roundClip(end)));
      return;
    }
    setClipSelection(String(roundClip(now)), String(roundClip(end)));
  }

  function setEndAtPlayhead() {
    if (!(duration > 0)) return;
    const now = clamp(currentTime, 0, duration);
    let start = typeof parsedStart === "number" ? parsedStart : 0;
    if (!(now > start + 0.03)) start = Math.max(0, now - 0.03);
    if (now <= start) {
      setClipSelection(String(roundClip(start)), String(roundClip(Math.min(duration, start + 0.03))));
      return;
    }
    setClipSelection(String(roundClip(start)), String(roundClip(now)));
  }

  function startClipDrag(event: PointerEvent, mode: "move" | "start" | "end") {
    event.preventDefault();
    event.stopPropagation();
    const track = clipTrackEl;
    if (!track) return;
    const rect = track.getBoundingClientRect();
    if (rect.width <= 0) return;
    const d = duration;
    if (!(d > 0)) return;
    const range = clipRange;
    const start0 = range.start;
    const end0 = range.end;
    const minLen = Math.min(0.05, d);
    const target = event.currentTarget as HTMLElement;
    const pointerId = event.pointerId;
    const startX = event.clientX;
    try {
      target.setPointerCapture(pointerId);
    } catch {
      /* ignore */
    }
    const onMove = (moveEvent: PointerEvent) => {
      if (moveEvent.pointerId !== pointerId) return;
      const dxSeconds = ((moveEvent.clientX - startX) / rect.width) * d;
      if (mode === "move") {
        const length = end0 - start0;
        const newStart = clamp(start0 + dxSeconds, 0, Math.max(0, d - length));
        setClipRange(newStart, newStart + length);
      } else if (mode === "start") {
        const newStart = clamp(start0 + dxSeconds, 0, Math.max(0, end0 - minLen));
        setClipRange(newStart, end0);
      } else {
        const newEnd = clamp(end0 + dxSeconds, start0 + minLen, d);
        setClipRange(start0, newEnd);
      }
    };
    const onUp = (upEvent: PointerEvent) => {
      if (upEvent.pointerId !== pointerId) return;
      target.removeEventListener("pointermove", onMove);
      target.removeEventListener("pointerup", onUp);
      target.removeEventListener("pointercancel", onUp);
      try {
        target.releasePointerCapture(pointerId);
      } catch {
        /* ignore */
      }
    };
    target.addEventListener("pointermove", onMove);
    target.addEventListener("pointerup", onUp);
    target.addEventListener("pointercancel", onUp);
  }

  function handleClipTrackClick(event: PointerEvent) {
    if (event.target !== event.currentTarget) return;
    const track = clipTrackEl;
    if (!track || !(duration > 0)) return;
    const rect = track.getBoundingClientRect();
    if (rect.width <= 0) return;
    const fraction = clamp((event.clientX - rect.left) / rect.width, 0, 1);
    seekTo(fraction * duration);
  }

  // ---- GoHighLevel delivery options -----------------------------------

  async function loadGhlDirectory(force = false) {
    if (!force && (ghlDirectoryLoading || ghlDirectory !== null)) return;
    const seq = ++ghlDirectorySeq;
    ghlDirectoryLoading = true;
    ghlDirectoryError = "";
    try {
      const result = await getGhlSocialAccounts();
      if (seq !== ghlDirectorySeq) return;
      ghlDirectory = result;
      const known = new Set(result.accounts.map((account) => account.id));
      ghlSelectedAccounts = ghlSelectedAccounts.filter((id) => known.has(id));
    } catch (error) {
      if (seq !== ghlDirectorySeq) return;
      ghlDirectoryError = error instanceof Error ? error.message : String(error);
    } finally {
      if (seq === ghlDirectorySeq) ghlDirectoryLoading = false;
    }
  }

  function pad2(value: number): string {
    return String(value).padStart(2, "0");
  }

  function toLocalDateTimeInput(date: Date): string {
    return `${date.getFullYear()}-${pad2(date.getMonth() + 1)}-${pad2(date.getDate())}T${pad2(
      date.getHours(),
    )}:${pad2(date.getMinutes())}`;
  }

  function defaultGhlScheduleInput(): string {
    const date = new Date(Date.now() + 60 * 60 * 1000);
    date.setMinutes(Math.ceil(date.getMinutes() / 5) * 5, 0, 0);
    return toLocalDateTimeInput(date);
  }

  function minGhlScheduleInput(): string {
    return toLocalDateTimeInput(new Date(Date.now() + 2 * 60 * 1000));
  }

  function toggleGhlUpload(enabled: boolean) {
    if (ghlSchedulePost) return;
    ghlUploadMedia = enabled;
  }

  function toggleGhlSchedule(enabled: boolean) {
    ghlSchedulePost = enabled;
    if (enabled) {
      ghlUploadMedia = true;
      if (!ghlScheduleAt.trim()) ghlScheduleAt = defaultGhlScheduleInput();
      if (ghlDirectory === null && !ghlDirectoryLoading) void loadGhlDirectory();
    }
  }

  function toggleGhlAccount(id: string, checked: boolean) {
    if (checked) {
      if (!ghlSelectedAccounts.includes(id)) {
        ghlSelectedAccounts = [...ghlSelectedAccounts, id];
      }
    } else {
      ghlSelectedAccounts = ghlSelectedAccounts.filter((item) => item !== id);
    }
  }

  function selectAllGhlAccounts() {
    ghlSelectedAccounts = (ghlDirectory?.accounts ?? [])
      .filter((account) => !account.is_expired)
      .map((account) => account.id);
  }

  function formatGhlPlatform(platform: string): string {
    switch (platform.toLowerCase()) {
      case "facebook":
        return "Facebook";
      case "instagram":
        return "Instagram";
      case "linkedin":
        return "LinkedIn";
      case "twitter":
        return "X / Twitter";
      case "tiktok":
        return "TikTok";
      case "google":
        return "Google Business";
      case "youtube":
        return "YouTube";
      case "pinterest":
        return "Pinterest";
      case "bluesky":
        return "Bluesky";
      case "threads":
        return "Threads";
      default:
        return platform ? platform[0].toUpperCase() + platform.slice(1) : "Social";
    }
  }

  function ghlAccountMeta(account: GhlSocialAccount): string {
    const parts = [formatGhlPlatform(account.platform)];
    if (account.kind) parts.push(account.kind);
    if (account.is_expired) parts.push("expired");
    return parts.join(" · ");
  }

  async function reconnectGhl() {
    ghlReconnectBusy = true;
    ghlDirectoryError = "";
    try {
      const url = await ghlLoginUrl("export");
      window.location.assign(url);
    } catch (error) {
      ghlDirectoryError = error instanceof Error ? error.message : String(error);
      ghlReconnectBusy = false;
    }
  }

  // ---- export ---------------------------------------------------------

  function parseOptionalSeconds(text: string): number | undefined | null {
    const trimmed = text.trim();
    if (!trimmed) return undefined;
    const value = Number(trimmed);
    return Number.isFinite(value) ? value : null;
  }

  function buildThemePayload() {
    return {
      background: theme.background,
      note_colors: [...theme.note_colors],
      falling_hand_colors: theme.falling_hand_colors,
      right_hand_color: theme.right_hand_color,
      left_hand_color: theme.left_hand_color,
      active_color: theme.active_color,
      highlight_effect: theme.highlight_effect,
      grid_color: theme.grid_color,
      show_line: theme.show_line,
      paper_color: theme.paper_color,
      paper_opacity: clamp(theme.paper_opacity, 0, 1),
      ink_color: theme.ink_color,
      line_color: lineOverride ? lineColor : null,
      edge_fade: clamp(theme.edge_fade, 0, 0.45),
      smoke: clamp(theme.smoke, 0, 1),
    };
  }

  async function exportRender(mode: "full" | "preview") {
    if (!bundle || !scoreAssetId || !recordingAssetId) return;
    editorError = "";
    exportNote = "";
    const start = parseOptionalSeconds(startSec);
    const end = parseOptionalSeconds(endSec);
    if (start === null || end === null) {
      editorError = "Start and end must be numbers.";
      return;
    }
    if ((start === undefined) !== (end === undefined)) {
      editorError = "Set both start and end seconds, or leave both empty.";
      return;
    }
    if (start !== undefined && end !== undefined) {
      if (start < 0) {
        editorError = "Start must be 0 or greater.";
        return;
      }
      if (end <= start) {
        editorError = "End must be after start.";
        return;
      }
    }
    let timeoutValue: number | undefined;
    if (timeoutEnabled) {
      const parsedTimeout = parseOptionalSeconds(timeoutSec);
      if (typeof parsedTimeout !== "number") {
        editorError = "Timeout must be a number of seconds (0 or more).";
        return;
      }
      if (parsedTimeout < 0 || parsedTimeout > 86400) {
        editorError = "Timeout must be between 0 and 86400 seconds.";
        return;
      }
      if (
        !Number.isFinite(timeoutTextScale) ||
        timeoutTextScale < TIMEOUT_TEXT_SCALE_MIN ||
        timeoutTextScale > TIMEOUT_TEXT_SCALE_MAX
      ) {
        editorError = "Message size must be between 25% and 400%.";
        return;
      }
      if (!TIMEOUT_TEXT_STYLES.some((item) => item.value === timeoutTextStyle)) {
        editorError = "Message style must be bold, regular, italic, or bold italic.";
        return;
      }
      if (!/^#[0-9a-fA-F]{6}$/.test(timeoutTextColor.trim())) {
        editorError = "Message color must be a hex color like #FFFFFF.";
        return;
      }
      timeoutValue = parsedTimeout;
    }
    const wantsGhl = mode === "full" && (ghlUploadMedia || ghlSchedulePost);
    let ghlInput: GhlDeliveryInput | undefined;
    if (wantsGhl) {
      if (ghlDirectory && !ghlDirectory.connected) {
        editorError =
          "Connect GoHighLevel in the Export panel before using GHL delivery.";
        return;
      }
      if (ghlSchedulePost) {
        const activeAccounts = (ghlDirectory?.accounts ?? []).filter(
          (account) => !account.is_expired && ghlSelectedAccounts.includes(account.id),
        );
        if (activeAccounts.length === 0) {
          editorError = "Pick at least one connected GoHighLevel social account.";
          return;
        }
        if (!ghlScheduleAt.trim()) {
          editorError = "Choose when the GoHighLevel social post should publish.";
          return;
        }
        const when = new Date(ghlScheduleAt);
        if (!Number.isFinite(when.getTime())) {
          editorError = "The GoHighLevel schedule date/time is not valid.";
          return;
        }
        if (when.getTime() < Date.now() + 60_000) {
          editorError = "Choose a schedule time at least 1 minute in the future.";
          return;
        }
        if (ghlCaption.trim().length > 63206) {
          editorError = "The GoHighLevel caption is too long (max 63,206 characters).";
          return;
        }
        ghlInput = {
          upload_media: true,
          social_post: {
            account_ids: activeAccounts.map((account) => account.id),
            caption: ghlCaption.trim(),
            schedule_at: when.toISOString(),
            post_type: ghlPostType,
          },
        };
      } else {
        ghlInput = { upload_media: true };
      }
    }
    const input: RenderInput = {
      score_asset_id: scoreAssetId,
      recording_asset_id: recordingAssetId,
      style,
      falling_style: fallingStyle,
      theme: buildThemePayload(),
      opacity: clamp(opacity, 0, 1),
      ...(backgroundAssetId ? { background_asset_id: backgroundAssetId } : {}),
      ...(ghlInput ? { ghl: ghlInput } : {}),
      ...(timeoutValue !== undefined
        ? {
            timeout_sec: timeoutValue,
            timeout_text: timeoutText,
            timeout_text_scale: timeoutTextScale,
            timeout_text_style: timeoutTextStyle,
            timeout_text_color: timeoutTextColor.trim().toUpperCase(),
            timeout_text_x: round4(clamp(timeoutTextX, 0, 1)),
            timeout_text_y: round4(clamp(timeoutTextY, 0, 1)),
          }
        : {}),
      ...(start !== undefined && end !== undefined ? { start_sec: start, end_sec: end } : {}),
      ...(style === "sheet" ? { band: effectiveBand() } : {}),
      ...(outputSize
        ? {
            output_width: outputSize[0],
            output_height: outputSize[1],
            crop: roundCropRect(effectiveCropAt(currentTime)),
            ...(cropKeyframes.length > 0
              ? {
                  crop_keyframes: cropKeyframes.map((keyframe) => ({
                    time: roundKeyframeTime(keyframe.time),
                    x: round4(keyframe.x),
                    y: round4(keyframe.y),
                    width: round4(keyframe.width),
                    height: round4(keyframe.height),
                  })),
                }
              : {}),
          }
        : {}),
      ...(mode === "preview" ? { preview: true } : {}),
      ...(allowUnreliableAlignment ? { allow_unreliable_alignment: true } : {}),
    };
    exporting = mode;
    try {
      const render = await createRender(projectId, input);
      if (destroyed) return;
      onRenderCreated(render);
      exportNote =
        mode === "preview"
          ? "Quick draft queued — open Renders in the top right for progress."
          : ghlInput
            ? "Export queued — open Renders in the top right for progress. GoHighLevel delivery runs when the video finishes."
            : "Export queued — open Renders in the top right for progress.";
    } catch (error) {
      editorError = error instanceof Error ? error.message : String(error);
    } finally {
      exporting = null;
    }
  }

</script>

<div class="workspace-body">
  <nav class="tool-rail" aria-label="Editor sections">
    {#each TOOLS as tool (tool.value)}
      <button
        type="button"
        class="rail-item"
        class:active={activeTool === tool.value}
        aria-pressed={activeTool === tool.value}
        title={tool.title}
        onclick={() => selectTool(tool.value)}
      >
        <span class="rail-icon" aria-hidden="true">
          {#if tool.value === "assets"}
            <svg viewBox="0 0 24 24"><path d="M12 16V4" /><path d="m8 8 4-4 4 4" /><path d="M4 16v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2" /></svg>
          {:else if tool.value === "style"}
            <svg viewBox="0 0 24 24"><path d="M9 18V5l11-2v13" /><circle cx="6" cy="18" r="3" /><circle cx="17" cy="16" r="3" /></svg>
          {:else if tool.value === "frame"}
            <svg viewBox="0 0 24 24"><path d="M6 2v16a2 2 0 0 0 2 2h14" /><path d="M2 6h16a2 2 0 0 1 2 2v14" /></svg>
          {:else if tool.value === "colors"}
            <svg viewBox="0 0 24 24"><path d="M12 3s6 6.2 6 10.5A6 6 0 0 1 6 13.5C6 9.2 12 3 12 3Z" /><path d="M9.5 14a2.5 2.5 0 0 0 2.5 2.5" /></svg>
          {:else if tool.value === "background"}
            <svg viewBox="0 0 24 24"><rect x="3" y="4" width="18" height="16" rx="2" /><circle cx="8.5" cy="9.5" r="1.5" /><path d="m21 15-5-5L5 20" /></svg>
          {:else if tool.value === "teaser"}
            <svg viewBox="0 0 24 24"><circle cx="12" cy="13" r="8" /><path d="M12 9v4l2.5 2" /><path d="M9 2h6" /></svg>
          {:else if tool.value === "export"}
            <svg viewBox="0 0 24 24"><path d="M12 4v12" /><path d="m7 11 5 5 5-5" /><path d="M4 20h16" /></svg>
          {/if}
        </span>
        <span class="rail-label">{tool.label}</span>
      </button>
    {/each}
  </nav>

  {#if activeTool}
    <aside class="tool-panel" aria-label={activeToolMeta?.title ?? "Editor panel"}>
      <header class="tool-panel-head">
        <h2>{activeToolMeta?.title ?? "Editor"}</h2>
        <button
          type="button"
          class="tool-panel-close"
          onclick={() => (activeTool = null)}
          title="Collapse panel"
          aria-label="Collapse panel"
        >
          ×
        </button>
      </header>
      <div class="tool-panel-scroll">
        {#if activeTool === "assets"}
          {@render assetsPanel?.()}
        {:else if !canPreview}
          <div class="panel-section">
            <p class="hint">
              Upload a score PDF and a recording in Assets, then pick them to open the live
              preview.
            </p>
            <button
              type="button"
              class="ghost small"
              onclick={() => {
                toolInitialized = true;
                activeTool = "assets";
              }}
            >
              Open Assets
            </button>
          </div>
        {:else if activeTool === "style"}
              <div class="panel-section">
                <div class="field-label">
                  <span>Style</span>
                  <button class="ghost tiny" onclick={resetLook}>Reset look</button>
                </div>
                <div class="segmented" role="group" aria-label="Visualization style">
                  <button
                    class:active={style === "sheet"}
                    aria-pressed={style === "sheet"}
                    onclick={() => (style = "sheet")}
                  >
                    Sheet scroll
                  </button>
                  <button
                    class:active={style === "falling"}
                    aria-pressed={style === "falling"}
                    onclick={() => (style = "falling")}
                  >
                    Falling notes
                  </button>
                </div>
                {#if style === "falling"}
                  <div class="field-label sub-label"><span>Keyboard &amp; note look</span></div>
                  <div class="segmented four" role="group" aria-label="Falling notes visual style">
                    {#each FALLING_STYLES as variant (variant.value)}
                      <button
                        class:active={fallingStyle === variant.value}
                        aria-pressed={fallingStyle === variant.value}
                        title={variant.title}
                        onclick={() => (fallingStyle = variant.value)}
                      >
                        {variant.label}
                      </button>
                    {/each}
                  </div>
                  <div class="panel-section hand-color-section">
                    <label class="check-field">
                      <input
                        type="checkbox"
                        checked={theme.falling_hand_colors}
                        onchange={(event: Event) =>
                          (theme.falling_hand_colors = (
                            event.currentTarget as HTMLInputElement
                          ).checked)}
                      />
                      <span>Different colors for right and left hands</span>
                    </label>
                    {#if theme.falling_hand_colors}
                      <div class="hand-colors">
                        <label class="color-field">
                          <input
                            type="color"
                            value={theme.right_hand_color}
                            oninput={(event: Event) =>
                              (theme.right_hand_color = (
                                event.currentTarget as HTMLInputElement
                              ).value)}
                          />
                          <span>Right hand</span>
                          <code class="color-code">{theme.right_hand_color}</code>
                        </label>
                        <label class="color-field">
                          <input
                            type="color"
                            value={theme.left_hand_color}
                            oninput={(event: Event) =>
                              (theme.left_hand_color = (
                                event.currentTarget as HTMLInputElement
                              ).value)}
                          />
                          <span>Left hand</span>
                          <code class="color-code">{theme.left_hand_color}</code>
                        </label>
                      </div>
                      <p class="hint">
                        Upper staff (track 1) is treated as the right hand; lower staff (track 2)
                        as the left hand. Sheet scroll keeps its track colors.
                      </p>
                    {/if}
                  </div>
                {/if}
              </div>
        {:else if activeTool === "frame"}
              <div class="panel-section">
                <div class="field-label">
                  <span>Output frame</span>
                  <span>
                    {outputSize
                      ? `${outputSize[0]}×${outputSize[1]}`
                      : `Original (${Math.round(videoAspect * 1080)}×1080)`}
                  </span>
                </div>
                <label class="inline-field compact">
                  <span>Export size</span>
                  <select value={outputPreset} onchange={selectOutputPreset}>
                    {#each OUTPUT_PRESETS as preset (preset.value)}
                      <option value={preset.value}>{preset.label}</option>
                    {/each}
                  </select>
                </label>
                {#if outputPreset === "custom"}
                  <div class="band-inputs">
                    <label>
                      Width (px)
                      <input
                        type="number"
                        min="2"
                        max="8192"
                        step="2"
                        value={customWidth}
                        onchange={(event: Event) => commitCustomSize("width", event)}
                      />
                    </label>
                    <label>
                      Height (px)
                      <input
                        type="number"
                        min="2"
                        max="8192"
                        step="2"
                        value={customHeight}
                        onchange={(event: Event) => commitCustomSize("height", event)}
                      />
                    </label>
                  </div>
                {/if}
                {#if outputSize}
                  <div class="field-label">
                    <span>Crop frame</span>
                    <button
                      class="ghost tiny"
                      onclick={resetCrop}
                      title="Reset the frame and remove all keyframes"
                    >
                      Reset frame
                    </button>
                  </div>
                  <div class="band-inputs">
                    <label>
                      X
                      <input
                        type="number"
                        min="0"
                        max="1"
                        step="0.01"
                        value={round4(cropView.x)}
                        onchange={(event: Event) => commitCropField("x", event)}
                      />
                    </label>
                    <label>
                      Y
                      <input
                        type="number"
                        min="0"
                        max="1"
                        step="0.01"
                        value={round4(cropView.y)}
                        onchange={(event: Event) => commitCropField("y", event)}
                      />
                    </label>
                    <label>
                      W
                      <input
                        type="number"
                        min="0.02"
                        max="1"
                        step="0.01"
                        value={round4(cropView.width)}
                        onchange={(event: Event) => commitCropField("width", event)}
                      />
                    </label>
                    <label>
                      H
                      <input
                        type="number"
                        min="0.02"
                        max="1"
                        step="0.01"
                        value={round4(cropView.height)}
                        onchange={(event: Event) => commitCropField("height", event)}
                      />
                    </label>
                  </div>
                  <p class="hint">
                    Drag the {outputSize[0]}×{outputSize[1]} frame (or its corners) over the
                    recording to choose what fills the export. The sheet band and notes sit
                    inside this frame.
                  </p>
                  <div class="crop-keyframes">
                    <div class="field-label">
                      <span>Frame keyframes</span>
                      <span class="muted">
                        {cropKeyframes.length === 0
                          ? "Static frame"
                          : `${cropKeyframes.length} keyframe${cropKeyframes.length === 1 ? "" : "s"}`}
                      </span>
                    </div>
                    <div
                      class="crop-keyframe-track"
                      onpointerdown={handleCropKeyframeTrackClick}
                      role="group"
                      aria-label="Frame keyframes timeline"
                    >
                      <div
                        class="crop-keyframe-playhead"
                        style={`left:${duration > 0 ? (clamp(currentTime, 0, duration) / duration) * 100 : 0}%;`}
                      ></div>
                      {#each cropKeyframes as keyframe, index (keyframe.time)}
                        <button
                          type="button"
                          class="crop-keyframe-marker"
                          class:active={index === currentCropKeyframeIndex}
                          style={`left:${duration > 0 ? (clamp(keyframe.time, 0, duration) / duration) * 100 : 0}%;`}
                          onpointerdown={(event: PointerEvent) => event.stopPropagation()}
                          onclick={() => seekToCropKeyframe(keyframe)}
                          title={`Jump to keyframe at ${formatKeyframeTime(keyframe.time)}`}
                          aria-label={`Jump to keyframe at ${formatKeyframeTime(keyframe.time)}`}
                        ></button>
                      {/each}
                    </div>
                    <div class="crop-keyframe-actions">
                      <button
                        type="button"
                        class="ghost tiny"
                        onclick={addCropKeyframe}
                        disabled={duration <= 0 ||
                          cropKeyframes.length >= MAX_CROP_KEYFRAMES ||
                          currentCropKeyframeIndex >= 0}
                      >
                        {currentCropKeyframeIndex >= 0
                          ? `Keyframe at ${formatKeyframeTime(currentTime)}`
                          : `Add keyframe at ${formatKeyframeTime(currentTime)}`}
                      </button>
                      <button
                        type="button"
                        class="ghost tiny"
                        onclick={clearCropKeyframes}
                        disabled={cropKeyframes.length === 0}
                      >
                        Clear keyframes
                      </button>
                    </div>
                    {#if cropKeyframes.length > 0}
                      <div class="crop-keyframe-list" role="list">
                        {#each cropKeyframes as keyframe, index (keyframe.time)}
                          <div
                            class="crop-keyframe-row"
                            class:active={index === currentCropKeyframeIndex}
                            role="listitem"
                          >
                            <button
                              type="button"
                              class="crop-keyframe-jump"
                              onclick={() => seekToCropKeyframe(keyframe)}
                              title="Jump to this keyframe"
                            >
                              <span class="crop-keyframe-diamond" aria-hidden="true">◆</span>
                              <span>{formatKeyframeTime(keyframe.time)}</span>
                              {#if index === currentCropKeyframeIndex}
                                <span class="crop-keyframe-tag">here</span>
                              {/if}
                            </button>
                            <button
                              type="button"
                              class="crop-keyframe-remove"
                              onclick={() => removeCropKeyframe(index)}
                              title="Remove this keyframe"
                              aria-label={`Remove keyframe at ${formatKeyframeTime(keyframe.time)}`}
                            >
                              ×
                            </button>
                          </div>
                        {/each}
                      </div>
                    {/if}
                    <p class="hint">
                      {#if cropKeyframes.length === 0}
                        Add a keyframe where the action starts, then scrub and drag or resize the
                        frame to add more. Between keyframes the frame glides smoothly to follow
                        the action.
                      {:else}
                        Moving or resizing the frame creates or updates a keyframe at the playhead.
                        Click a keyframe to jump to it.
                      {/if}
                    </p>
                  </div>
                {/if}
              </div>
              <div class="panel-section">
                <label class="slider-field">
                  <span class="field-label">
                    <span>{style === "sheet" ? "Band opacity" : "Overlay opacity"}</span>
                    <span>{opacity.toFixed(2)}</span>
                  </span>
                  <input
                    type="range"
                    min="0"
                    max="1"
                    step="0.01"
                    value={opacity}
                    oninput={(event: Event) =>
                      (opacity = Number((event.currentTarget as HTMLInputElement).value))}
                  />
                </label>
              </div>
              {#if style === "sheet"}
                <div class="panel-section">
                  <div class="field-label">
                    <span>Band region</span>
                    <button class="ghost tiny" onclick={resetBand}>Reset</button>
                  </div>
                  <div class="band-inputs">
                    <label>
                      X
                      <input
                        type="number"
                        min="0"
                        max="1"
                        step="0.01"
                        value={round4(bandView.x)}
                        onchange={(event: Event) => commitBandField("x", event)}
                      />
                    </label>
                    <label>
                      Y
                      <input
                        type="number"
                        min="0"
                        max="1"
                        step="0.01"
                        value={round4(bandView.y)}
                        onchange={(event: Event) => commitBandField("y", event)}
                      />
                    </label>
                    <label>
                      W
                      <input
                        type="number"
                        min="0.02"
                        max="1"
                        step="0.01"
                        value={round4(bandView.width)}
                        onchange={(event: Event) => commitBandField("width", event)}
                      />
                    </label>
                    <label>
                      H
                      <input
                        type="number"
                        min="0.02"
                        max="1"
                        step="0.01"
                        value={round4(bandView.height)}
                        onchange={(event: Event) => commitBandField("height", event)}
                      />
                    </label>
                  </div>
                  <p class="hint">Drag the box or its handles on the preview to reposition the sheet.</p>
                </div>
              {/if}
        {:else if activeTool === "colors"}
              <div class="panel-section">
                <span class="field-label"><span>Track colors & light-up</span></span>
                <label class="inline-field compact">
                  <span>Light-up effect</span>
                  <select
                    value={theme.highlight_effect}
                    onchange={(event: Event) =>
                      (theme.highlight_effect = (event.currentTarget as HTMLSelectElement)
                        .value as HighlightEffect)}
                  >
                    <option value="glow">Glow (selected colors)</option>
                    <option value="fire">Fire</option>
                    <option value="sparkle">Sparkle</option>
                    <option value="rainbow">Rainbow</option>
                  </select>
                </label>
                {#if style === "falling" && fallingStyle === "rousseau"}
                  <p class="hint">
                    Glow uses your track colors for bars, pressed keys, bloom, smoke and
                    sparks — or the right/left hand colors when “Different colors for right
                    and left hands” is on in Style → Falling notes. Fire, Sparkle and Rainbow
                    still recolor that glow.
                  </p>
                {:else}
                  <p class="hint">
                    Fire, Sparkle and Rainbow animate sounding notes, pressed keys, and sheet
                    highlights; Glow uses the selected colors.
                  </p>
                {/if}
                {#each trackIds as track (track)}
                  <label class="color-field">
                    <input
                      type="color"
                      value={trackColorHex(track)}
                      oninput={(event: Event) =>
                        setTrackColor(track, (event.currentTarget as HTMLInputElement).value)}
                    />
                    <span>Track {track + 1}</span>
                    <code class="color-code">{trackColorHex(track)}</code>
                  </label>
                {/each}
                {#if style === "falling" && theme.falling_hand_colors}
                  <p class="hint">
                    Right/left hand colors are on in Style → Falling notes. These track colors
                    still apply to Sheet scroll.
                  </p>
                {/if}
                <label class="color-field">
                  <input
                    type="color"
                    value={theme.active_color}
                    oninput={(event: Event) =>
                      (theme.active_color = (event.currentTarget as HTMLInputElement).value)}
                  />
                  <span>{style === "falling" ? "Active note" : "Fallback active"}</span>
                  <code class="color-code">{theme.active_color}</code>
                </label>
                <div class="line-setting">
                  <label class="color-field">
                    <input
                      type="color"
                      value={theme.grid_color}
                      oninput={(event: Event) =>
                        (theme.grid_color = (event.currentTarget as HTMLInputElement).value)}
                    />
                    <span>{style === "falling" ? "Strike line" : "Playhead"}</span>
                    <code class="color-code">{theme.grid_color}</code>
                  </label>
                  <label class="check-field line-toggle">
                    <input
                      type="checkbox"
                      checked={theme.show_line}
                      onchange={(event: Event) =>
                        (theme.show_line = (event.currentTarget as HTMLInputElement).checked)}
                    />
                    <span>Show {style === "falling" ? "strike line" : "playhead"}</span>
                  </label>
                </div>
              </div>
              {#if style === "sheet"}
                <div class="panel-section">
                  <span class="field-label"><span>Sheet theme</span></span>
                  <label class="color-field">
                    <input
                      type="color"
                      value={theme.paper_color}
                      oninput={(event: Event) =>
                        (theme.paper_color = (event.currentTarget as HTMLInputElement).value)}
                    />
                    <span>Paper</span>
                    <code class="color-code">{theme.paper_color}</code>
                  </label>
                  <label class="color-field">
                    <input
                      type="color"
                      value={theme.ink_color}
                      oninput={(event: Event) =>
                        (theme.ink_color = (event.currentTarget as HTMLInputElement).value)}
                    />
                    <span>Ink</span>
                    <code class="color-code">{theme.ink_color}</code>
                  </label>
                  <label class="check-field">
                    <input
                      type="checkbox"
                      checked={lineOverride}
                      onchange={(event: Event) =>
                        (lineOverride = (event.currentTarget as HTMLInputElement).checked)}
                    />
                    <span>Override staff-line color</span>
                  </label>
                  {#if lineOverride}
                    <label class="color-field">
                      <input
                        type="color"
                        value={lineColor}
                        oninput={(event: Event) =>
                          (lineColor = (event.currentTarget as HTMLInputElement).value)}
                      />
                      <span>Staff lines</span>
                      <code class="color-code">{lineColor}</code>
                    </label>
                  {/if}
                  <label class="slider-field">
                    <span class="field-label">
                      <span>Paper opacity</span><span>{theme.paper_opacity.toFixed(2)}</span>
                    </span>
                    <input
                      type="range"
                      min="0"
                      max="1"
                      step="0.01"
                      value={theme.paper_opacity}
                      oninput={(event: Event) =>
                        (theme.paper_opacity = Number((event.currentTarget as HTMLInputElement).value))}
                    />
                  </label>
                  <label class="slider-field">
                    <span class="field-label">
                      <span>Edge fade</span><span>{theme.edge_fade.toFixed(2)}</span>
                    </span>
                    <input
                      type="range"
                      min="0"
                      max="0.45"
                      step="0.01"
                      value={theme.edge_fade}
                      oninput={(event: Event) =>
                        (theme.edge_fade = Number((event.currentTarget as HTMLInputElement).value))}
                    />
                  </label>
                  <label class="slider-field">
                    <span class="field-label">
                      <span>Smoke</span><span>{theme.smoke.toFixed(2)}</span>
                    </span>
                    <input
                      type="range"
                      min="0"
                      max="1"
                      step="0.01"
                      value={theme.smoke}
                      oninput={(event: Event) =>
                        (theme.smoke = Number((event.currentTarget as HTMLInputElement).value))}
                    />
                  </label>
                </div>
              {/if}
        {:else if activeTool === "background"}
              <div class="panel-section">
                <div class="field-label">
                  <span>Background layer</span>
                  {#if backgroundAsset}<span>replaces recording picture</span>{/if}
                </div>
                <label class="inline-field compact">
                  <span>Background</span>
                  <select
                    value={backgroundAssetId}
                    onchange={(event: Event) =>
                      (backgroundAssetId = (event.currentTarget as HTMLSelectElement).value)}
                  >
                    <option value="">Recording video (default)</option>
                    {#each backgrounds as bg (bg.id)}
                      <option value={bg.id}>{bg.original_name}</option>
                    {/each}
                  </select>
                </label>
                <p class="hint">
                  Optional image or video shown instead of the recording's picture. Your recording
                  still supplies timing and audio. Upload one in the Assets panel.
                </p>
              </div>
        {:else if activeTool === "teaser"}
              <div class="panel-section">
                <div class="field-label">
                  <span>Teaser timeout</span>
                  {#if timeoutEnabled && previewTimeoutSec !== null}
                    <span>fades after {previewTimeoutSec}s</span>
                  {/if}
                </div>
                <label class="check-field">
                  <input
                    type="checkbox"
                    checked={timeoutEnabled}
                    onchange={(event: Event) =>
                      setTimeoutEnabled((event.currentTarget as HTMLInputElement).checked)}
                  />
                  <span>Fade out the notes after a set time and show a message</span>
                </label>
                {#if timeoutEnabled}
                  <label class="export-field timeout-seconds">
                    <span>Fade after (seconds)</span>
                    <input
                      type="number"
                      min="0"
                      max="86400"
                      step="1"
                      value={timeoutSec}
                      oninput={(event: Event) =>
                        (timeoutSec = (event.currentTarget as HTMLInputElement).value)}
                    />
                  </label>
                  <label class="timeout-text-field">
                    <span>Message shown after the fade</span>
                    <textarea
                      rows="2"
                      bind:value={timeoutText}
                      placeholder="The rest of the sheet music is available at tonioli.com"
                    ></textarea>
                  </label>
                  <div class="timeout-style-row">
                    <label class="export-field timeout-style-field">
                      <span>Text style</span>
                      <select
                        value={timeoutTextStyle}
                        onchange={(event: Event) =>
                          (timeoutTextStyle = (event.currentTarget as HTMLSelectElement)
                            .value as TimeoutTextStyle)}
                      >
                        {#each TIMEOUT_TEXT_STYLES as item (item.value)}
                          <option value={item.value}>{item.label}</option>
                        {/each}
                      </select>
                    </label>
                    <label class="color-field timeout-color-field">
                      <input
                        type="color"
                        value={timeoutTextColor}
                        oninput={(event: Event) =>
                          (timeoutTextColor = (event.currentTarget as HTMLInputElement).value)}
                      />
                      <span>Text color</span>
                      <code class="color-code">{timeoutTextColor}</code>
                    </label>
                  </div>
                  <label class="timeout-scale-field">
                    <span>Text size</span>
                    <input
                      type="range"
                      min="0.5"
                      max="2.5"
                      step="0.05"
                      value={timeoutTextScale}
                      oninput={(event: Event) =>
                        (timeoutTextScale = Number((event.currentTarget as HTMLInputElement).value))}
                    />
                    <output>{Math.round(timeoutTextScale * 100)}%</output>
                  </label>
                  <div class="timeout-position-row">
                    <button
                      type="button"
                      class="ghost tiny"
                      onclick={centerTimeoutMessage}
                      disabled={timeoutTextX === 0.5 && timeoutTextY === 0.5}
                    >
                      Center message
                    </button>
                    <span class="hint">
                      Scrub to when the message is showing: drag the box on the preview to move it,
                      or double-click it to edit the text right there.
                    </span>
                  </div>
                  <p class="hint">
                    The recording keeps playing while the visualization fades over
                    {TIMEOUT_FADE_SECONDS.toFixed(1)}s and the message appears. The message disappears
                    when the music ends, just like the visualization. New lines start new paragraphs;
                    leave the message empty to just fade the notes.
                  </p>
                {/if}
              </div>
        {:else if activeTool === "export"}
          <div class="panel-section export-clip-section">
            {#if duration > 0}
                    <div class="clip-bar">
                      <div class="field-label">
                        <span>Clip selection</span>
                        <span>
                          {clipRange.active
                            ? `${formatClipTime(clipRange.start)} – ${formatClipTime(clipRange.end)} (${formatClipTime(Math.max(0, clipRange.end - clipRange.start))})`
                            : `Full clip (${formatClipTime(duration)})`}
                        </span>
                      </div>
                      <div
                        class="clip-track"
                        bind:this={clipTrackEl}
                        onpointerdown={handleClipTrackClick}
                        role="group"
                        aria-label="Clip range selection"
                      >
                        <!-- svelte-ignore a11y_no_static_element_interactions -->
                        <div
                          class="clip-selected"
                          class:full={!clipRange.active}
                          style={`left:${clipRange.duration > 0 ? (clipRange.start / clipRange.duration) * 100 : 0}%; width:${clipRange.duration > 0 ? ((clipRange.end - clipRange.start) / clipRange.duration) * 100 : 100}%;`}
                          onpointerdown={(event: PointerEvent) => startClipDrag(event, "move")}
                        >
                          <!-- svelte-ignore a11y_no_static_element_interactions -->
                          <span
                            class="clip-handle start"
                            onpointerdown={(event: PointerEvent) => startClipDrag(event, "start")}
                          ></span>
                          <!-- svelte-ignore a11y_no_static_element_interactions -->
                          <span
                            class="clip-handle end"
                            onpointerdown={(event: PointerEvent) => startClipDrag(event, "end")}
                          ></span>
                        </div>
                        <div
                          class="clip-playhead"
                          style={`left:${clipRange.duration > 0 ? (clamp(currentTime, 0, clipRange.duration) / clipRange.duration) * 100 : 0}%;`}
                        ></div>
                      </div>
                      <div class="clip-actions">
                        <button class="ghost tiny" onclick={setStartAtPlayhead}>Start at playhead</button>
                        <button class="ghost tiny" onclick={setEndAtPlayhead}>End at playhead</button>
                        <button
                          class="ghost tiny"
                          onclick={clearClipSelection}
                          disabled={!startSec.trim() && !endSec.trim()}
                        >
                          Full clip
                        </button>
                        <span class="muted clip-hint">Drag the shaded range or its handles; click the track to seek.</span>
                      </div>
                    </div>
            {:else}
              <p class="hint">Load the preview to trim the clip window.</p>
            {/if}
          </div>
          <div class="panel-section export-panel-controls">
            <div class="field-label">
              <span>Export window</span>
              <span>
                {clipRange.active
                  ? `${formatClipTime(clipRange.start)} – ${formatClipTime(clipRange.end)}`
                  : `Full clip (${formatClipTime(duration)})`}
              </span>
            </div>
            <div class="export-fields">
                    <label class="export-field">
                      <span>Start (s)</span>
                      <input
                        type="number"
                        min="0"
                        step="0.1"
                        placeholder="0"
                        value={startSec}
                        oninput={(event: Event) =>
                          setClipSelection(
                            (event.currentTarget as HTMLInputElement).value,
                            endSec,
                          )}
                      />
                    </label>

                    <label class="export-field">
                      <span>End (s)</span>
                      <input
                        type="number"
                        min="0"
                        step="0.1"
                        placeholder={duration > 0 ? duration.toFixed(1) : "full"}
                        value={endSec}
                        oninput={(event: Event) =>
                          setClipSelection(
                            startSec,
                            (event.currentTarget as HTMLInputElement).value,
                          )}
                      />
                    </label>

            </div>
            <div class="ghl-delivery-box">
              <div class="ghl-delivery-head">
                <span class="field-label">
                  <span>GoHighLevel delivery</span>
                  {#if ghlDirectory?.connected}<span>optional</span>{/if}
                </span>
                <button
                  type="button"
                  class="ghl-refresh"
                  title="Refresh GoHighLevel connection and social accounts"
                  aria-label="Refresh GoHighLevel connection"
                  onclick={() => void loadGhlDirectory(true)}
                  disabled={ghlDirectoryLoading}
                >
                  ↻
                </button>
              </div>
              {#if ghlDirectoryLoading && !ghlDirectory}
                <p class="hint">Checking GoHighLevel connection…</p>
              {:else if ghlDirectoryError}
                <p class="error ghl-error-line">{ghlDirectoryError}</p>
                <button
                  type="button"
                  class="ghost tiny"
                  onclick={() => void loadGhlDirectory(true)}
                >
                  Try again
                </button>
              {:else if ghlDirectory && !ghlDirectory.connected}
                <p class="hint">
                  Sign in with GoHighLevel to upload exports to the GHL Media Library or
                  schedule a social post.
                </p>
                {#if ghlDirectory.login_available}
                  <button
                    type="button"
                    class="ghost small"
                    onclick={() => void reconnectGhl()}
                    disabled={ghlReconnectBusy}
                  >
                    {ghlReconnectBusy ? "Opening GoHighLevel…" : "Connect GoHighLevel"}
                  </button>
                {/if}
              {:else if ghlDirectory}
                {#if ghlDirectory.error}
                  <p class="error ghl-error-line">{ghlDirectory.error}</p>
                  {#if ghlDirectory.reconnect_required && ghlDirectory.login_available}
                    <button
                      type="button"
                      class="ghost small"
                      onclick={() => void reconnectGhl()}
                      disabled={ghlReconnectBusy}
                    >
                      {ghlReconnectBusy ? "Opening GoHighLevel…" : "Reconnect GoHighLevel"}
                    </button>
                  {/if}
                {/if}
                <label class="check-field">
                  <input
                    type="checkbox"
                    checked={ghlUploadMedia}
                    disabled={ghlSchedulePost}
                    onchange={(event: Event) =>
                      toggleGhlUpload((event.currentTarget as HTMLInputElement).checked)}
                  />
                  <span>Upload to GHL Media Library</span>
                </label>
                <label class="check-field">
                  <input
                    type="checkbox"
                    checked={ghlSchedulePost}
                    onchange={(event: Event) =>
                      toggleGhlSchedule((event.currentTarget as HTMLInputElement).checked)}
                  />
                  <span>Schedule a social post in GHL</span>
                </label>
                {#if ghlSchedulePost}
                  <div class="ghl-post-fields">
                    {#if ghlDirectory.accounts.length === 0}
                      {#if !ghlDirectory.error}
                        <p class="hint">
                          No social accounts are connected in GoHighLevel Social Planner.
                          Connect an account in GHL first.
                        </p>
                      {/if}
                    {:else}
                      {#if ghlDirectory.accounts.every((account) => account.is_expired)}
                        <p class="hint ghl-expired-hint">
                          Every connected GoHighLevel social account is marked expired.
                          Reconnect them in GHL Social Planner before scheduling a post.
                        </p>
                      {/if}
                      <div class="field-label">
                        <span>Social accounts</span>
                        <button
                          type="button"
                          class="ghl-link"
                          onclick={selectAllGhlAccounts}
                          disabled={!ghlDirectory.accounts.some((account) => !account.is_expired)}
                        >
                          Select active
                        </button>
                      </div>
                      <div class="ghl-account-list">
                        {#each ghlDirectory.accounts as account (account.id)}
                          <label class="ghl-account" class:disabled={account.is_expired}>
                            <input
                              type="checkbox"
                              checked={ghlSelectedAccounts.includes(account.id)}
                              disabled={account.is_expired}
                              onchange={(event: Event) =>
                                toggleGhlAccount(
                                  account.id,
                                  (event.currentTarget as HTMLInputElement).checked,
                                )}
                            />
                            <span class="ghl-account-copy">
                              <strong>{account.name}</strong>
                              <span>{ghlAccountMeta(account)}</span>
                            </span>
                          </label>
                        {/each}
                      </div>
                    {/if}
                    <label class="export-field ghl-field-full">
                      <span>Post type</span>
                      <select
                        value={ghlPostType}
                        onchange={(event: Event) =>
                          (ghlPostType = (event.currentTarget as HTMLSelectElement).value as
                            | "post"
                            | "reel")}
                      >
                        <option value="post">Standard post</option>
                        <option value="reel">Reel (IG / FB / TikTok / YouTube)</option>
                      </select>
                    </label>
                    <label class="ghl-caption-field">
                      <span>Caption</span>
                      <textarea
                        rows="3"
                        placeholder="New video — …"
                        bind:value={ghlCaption}
                      ></textarea>
                    </label>
                    <label class="export-field ghl-field-full">
                      <span>Schedule at (local time)</span>
                      <input
                        type="datetime-local"
                        value={ghlScheduleAt}
                        min={minGhlScheduleInput()}
                        step="60"
                        oninput={(event: Event) =>
                          (ghlScheduleAt = (event.currentTarget as HTMLInputElement).value)}
                      />
                    </label>
                    <span class="hint">
                      GoHighLevel requires a schedule time at least 1 minute ahead. Leave time
                      for the export to finish — if the time passes while rendering, retry from
                      Renders with a new time.
                    </span>
                  </div>
                {/if}
                <p class="hint">
                  Delivery runs automatically when the full export finishes. Quick drafts are
                  never uploaded or posted.
                </p>
              {/if}
            </div>
                  <label class="check-field export-override-field">
                    <input type="checkbox" bind:checked={allowUnreliableAlignment} />
                    <span>Export even if alignment confidence is low (override reliability check)</span>
                  </label>
                  <div class="export-actions">
                    <button
                      class="ghost"
                      onclick={() => void exportRender("preview")}
                      disabled={!bundle || bundleLoading || exporting !== null}
                      title="A fast 480p draft of this window (first 15 s when no window is set)"
                    >
                      {exporting === "preview" ? "Starting draft…" : "Quick draft"}
                    </button>
                    <button
                      class="primary"
                      onclick={() => void exportRender("full")}
                      disabled={!bundle || bundleLoading || exporting !== null}
                    >
                      {exporting === "full" ? "Starting export…" : "Export video"}
                    </button>
                  </div>
            {#if exportNote}<p class="hint export-note">{exportNote}</p>{/if}
            <p class="hint">
              The preview and the export use these same settings — style, theme, band,
              opacity, clip selection and output frame. Leave the clip range empty for the
              whole recording.
            </p>
          </div>
        {/if}
      </div>
    </aside>
  {/if}

  <main class="workspace-stage">
    {#if !canPreview}
      <div class="editor-placeholder stage-placeholder">
        <h2>Start with a score and a recording</h2>
        <p class="hint">
          Upload a score PDF and a recording, then pick them in the Assets panel to open
          the live preview.
        </p>
        <button
          type="button"
          class="primary small"
          onclick={() => {
            toolInitialized = true;
            activeTool = "assets";
          }}
        >
          Open Assets
        </button>
      </div>
    {:else}
      <div class="platform-preview-bar" aria-label="Preview display mode">
        <span class="platform-preview-label">Preview as</span>
        <div class="platform-preview-modes" role="group" aria-label="Platform preview">
          <button
            type="button"
            class:active={platformPreview === "none"}
            aria-pressed={platformPreview === "none"}
            onclick={() => (platformPreview = "none")}
            title="Normal editing view with the export crop frame"
          >
            Edit view
          </button>
          <button
            type="button"
            class:active={platformPreview === "reel"}
            aria-pressed={platformPreview === "reel"}
            onclick={() => (platformPreview = "reel")}
            title="Preview as a vertical Reel / Short / TikTok with platform UI and safe zones"
          >
            Reels / Shorts
          </button>
          <button
            type="button"
            class:active={platformPreview === "feed"}
            aria-pressed={platformPreview === "feed"}
            onclick={() => (platformPreview = "feed")}
            title="Preview as a Facebook / Instagram feed ad with platform UI and safe zones"
          >
            FB / IG ad
          </button>
        </div>
        {#if platformPreview !== "none"}
          <span class="platform-preview-note">
            Approximate platform UI · shaded = covered by platform UI · dark outside crop = cut off
          </span>
          {#if !platformAspectCompatible && platformTarget}
            <span class="platform-mismatch" role="status">
              {platformTarget.label} use {platformTarget.short}.
              <button type="button" class="ghost tiny" onclick={usePlatformFrame}>
                Use {platformTarget.short} frame
              </button>
            </span>
          {/if}
        {/if}
      </div>
      <div class="stage-viewport">
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="stage-frame"
        class:background-active={Boolean(backgroundAsset)}
        class:platform-preview-active={platformPreview !== "none"}
        bind:this={frameEl}
        style={`--aspect: ${videoAspect}; aspect-ratio: ${videoAspect};`}
        onpointerdown={deselectTimeoutMessage}
      >
        {#if recordingAssetId}
          <!-- svelte-ignore a11y_media_has_caption -->
          <video
            bind:this={videoEl}
            class="stage-source"
            src={assetFileUrl(recordingAssetId)}
            playsinline
            preload="metadata"
            onloadedmetadata={onVideoMeta}
            onloadeddata={handleSeeked}
            onseeked={handleSeeked}
            onplay={handlePlay}
            onpause={handlePause}
            onended={handleEnded}
            onerror={handleVideoError}
          ></video>
        {/if}
        {#if backgroundAsset}
          {#key backgroundAsset.id}
            {#if backgroundIsImage}
              <img
                bind:this={backgroundImgEl}
                class="stage-bg"
                src={assetFileUrl(backgroundAsset.id)}
                alt="Background layer replacing the recording video"
              />
            {:else}
              <!-- svelte-ignore a11y_media_has_caption -->
              <video
                bind:this={backgroundVideoEl}
                class="stage-bg"
                src={assetFileUrl(backgroundAsset.id)}
                muted
                loop
                playsinline
                preload="auto"
                onloadedmetadata={() => syncBackgroundVideo(true)}
                onloadeddata={() => syncBackgroundVideo(true)}
              ></video>
            {/if}
          {/key}
        {/if}
        <canvas bind:this={canvasEl} class="stage-canvas"></canvas>
        {#if bundle && platformPreview !== "none"}
          <div
            class={`platform-overlay ${platformPreview}`}
            style={platformOverlayStyle}
            aria-hidden="true"
          >
            {#if platformPreview === "reel"}
              <div class="platform-safe-zone reel">
                <span class="platform-safe-label">Safe area</span>
              </div>
              <div class="platform-chrome platform-top">
                <span class="platform-title">Reels · Shorts</span>
                <span class="platform-spacer"></span>
                <span class="platform-top-note">TikTok</span>
              </div>
              <div class="platform-rail">
                <span class="platform-action">
                  <svg viewBox="0 0 24 24"><path d="M12 21s-7.5-4.7-9.7-9.1C.7 8.5 2.6 5 6.2 5c2 0 3.4 1.1 4.3 2.3C11.4 6.1 12.8 5 14.8 5c3.6 0 5.5 3.5 3.9 6.9C19.5 16.3 12 21 12 21Z" /></svg>
                  <span>1.2k</span>
                </span>
                <span class="platform-action">
                  <svg viewBox="0 0 24 24"><path d="M4 5h16v11H9l-5 4V5Z" /></svg>
                  <span>84</span>
                </span>
                <span class="platform-action">
                  <svg viewBox="0 0 24 24"><path d="M4 12 20 4l-6 16-2.6-6.4L4 12Z" /></svg>
                  <span>Share</span>
                </span>
                <span class="platform-action">
                  <svg viewBox="0 0 24 24"><circle cx="5" cy="12" r="1.4" /><circle cx="12" cy="12" r="1.4" /><circle cx="19" cy="12" r="1.4" /></svg>
                </span>
              </div>
              <div class="platform-bottom">
                <div class="platform-user">
                  <span class="platform-avatar small"></span>
                  <span>@yourstudio</span>
                </div>
                <div class="platform-caption">Your caption &amp; hashtags</div>
                <div class="platform-audio">♫ Original audio</div>
              </div>
            {:else}
              <div class="platform-safe-zone feed">
                <span class="platform-safe-label">Safe area</span>
              </div>
              <div class="platform-chrome platform-top">
                <span class="platform-avatar small"></span>
                <span class="platform-page">
                  <strong>Your page</strong>
                  <span>Sponsored · Ad</span>
                </span>
                <span class="platform-spacer"></span>
                <span class="platform-more">···</span>
              </div>
              <div class="platform-bottom platform-feed-bottom">
                <div class="platform-feed-actions">
                  <svg viewBox="0 0 24 24"><path d="M12 21s-7.5-4.7-9.7-9.1C.7 8.5 2.6 5 6.2 5c2 0 3.4 1.1 4.3 2.3C11.4 6.1 12.8 5 14.8 5c3.6 0 5.5 3.5 3.9 6.9C19.5 16.3 12 21 12 21Z" /></svg>
                  <svg viewBox="0 0 24 24"><path d="M4 5h16v11H9l-5 4V5Z" /></svg>
                  <svg viewBox="0 0 24 24"><path d="M4 12 20 4l-6 16-2.6-6.4L4 12Z" /></svg>
                </div>
                <div class="platform-caption">Your ad caption and link preview</div>
                <div class="platform-cta-row">
                  <span class="platform-cta">Learn more</span>
                </div>
              </div>
            {/if}
          </div>
        {/if}
        {#if style === "sheet" && bundle}
          <div class="band-overlay">
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <div
              class="band-box"
              style={bandOverlayStyle}
              onpointerdown={(event: PointerEvent) => startBandDrag(event, "move")}
            >
              {#each BAND_HANDLES as handle (handle)}
                <!-- svelte-ignore a11y_no_static_element_interactions -->
                <span
                  class={`band-handle ${handle}`}
                  onpointerdown={(event: PointerEvent) => startBandDrag(event, handle)}
                ></span>
              {/each}
            </div>
          </div>
        {/if}
        {#if cropActive}
          <div class="crop-overlay">
            <div
              class="crop-box"
              style={`left:${cropView.x * 100}%; top:${cropView.y * 100}%; width:${cropView.width * 100}%; height:${cropView.height * 100}%;`}
            >
              <button
                type="button"
                class="crop-move"
                onpointerdown={(event: PointerEvent) => startCropMove(event)}
                title="Drag to move the export frame"
              >
                {outputSize ? `${outputSize[0]}×${outputSize[1]}` : "frame"}
              </button>
              {#each CROP_HANDLES as handle (handle)}
                <!-- svelte-ignore a11y_no_static_element_interactions -->
                <span
                  class={`crop-handle ${handle}`}
                  onpointerdown={(event: PointerEvent) => startCropResize(event, handle)}
                ></span>
              {/each}
            </div>
          </div>
        {/if}
        {#if timeoutOverlayBox && !timeoutEditing}
          {@const box = timeoutOverlayBox}
          <div class="timeout-overlay">
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <div
              class="timeout-box"
              class:selected={timeoutSelected}
              style={`left:${box.x * 100}%; top:${box.y * 100}%; width:${box.width * 100}%; height:${box.height * 100}%;`}
              onpointerdown={(event: PointerEvent) => startTimeoutDrag(event)}
              ondblclick={(event: MouseEvent) => {
                void startTimeoutEdit(event);
              }}
              title="Drag to move · Double-click to edit the message"
            >
              {#if timeoutSelected}
                <span class="timeout-badge">Drag to move · double-click to edit</span>
              {/if}
            </div>
          </div>
        {/if}
        {#if timeoutEditing && timeoutOverlayBox}
          {@const editBox = timeoutOverlayBox}
          <div class="timeout-edit-layer">
            <div
              class="timeout-editor"
              style={`left:${editBox.x * 100}%; top:${editBox.y * 100}%; width:${editBox.width * 100}%; height:${editBox.height * 100}%; padding:${editBox.fontPx * TIMEOUT_PAD_Y_MULT}px ${editBox.fontPx * TIMEOUT_PAD_X_MULT}px; border-radius:${editBox.fontPx * TIMEOUT_CARD_RADIUS_MULT}px;`}
            >
              <textarea
                bind:this={timeoutEditEl}
                bind:value={timeoutText}
                class:bold={timeoutTextStyle === "bold" || timeoutTextStyle === "bold-italic"}
                class:italic={timeoutTextStyle === "italic" || timeoutTextStyle === "bold-italic"}
                style={`font-size:${editBox.fontPx}px; line-height:${TIMEOUT_LINE_HEIGHT_MULT}; color:${timeoutTextColor};`}
                onblur={finishTimeoutEdit}
                onkeydown={handleTimeoutEditKey}
                spellcheck="true"
                aria-label="Edit teaser message"
              ></textarea>
            </div>
          </div>
        {/if}
        {#if bundleLoading}
          <div class="stage-loading">
            <div class="spinner"></div>
            <p>{bundleStageText}</p>
            {#if bundleBarFraction !== null}
              <div class="bundle-progress">
                <div
                  class="bundle-progress-fill"
                  style={`width: ${Math.round(bundleBarFraction * 100)}%`}
                ></div>
              </div>
            {/if}
            <p class="hint">
              {#if bundleEtaText}
                {bundleEtaText}
              {:else}
                The first run transcribes the score and aligns the recording. Later loads are instant.
              {/if}
            </p>
            {#if bundleRetryNote}
              <p class="hint" role="status">{bundleRetryNote}</p>
            {/if}
          </div>
        {:else if bundleError}
          <div class="stage-loading stage-error">
            <p class="error">{bundleError}</p>
            <div class="stage-error-actions">
              <button class="ghost small" onclick={copyBundleError}>
                {bundleErrorCopyNote === "Copied" ? "Copied" : "Copy error text"}
              </button>
              {#if bundleError.includes("could not reliably align")}
                <button
                  class="ghost small"
                  onclick={alignAnyway}
                  title="Preview the best-effort alignment even though its confidence is low"
                >
                  Align anyway
                </button>
              {/if}
              <button class="ghost small" onclick={retryBundle}>Try again</button>
            </div>
            {#if bundleErrorCopyNote && bundleErrorCopyNote !== "Copied"}
              <p class="hint" role="status">{bundleErrorCopyNote}</p>
            {/if}
          </div>
        {/if}
      </div>
      </div>

      {#if bundle}
        <div class="stage-meta-row">
          <span class="editor-meta">
            {bundle.excerpt ? "score excerpt · " : ""}{bundle.notes.length} notes · {bundle.sheet.highlights.length} noteheads · confidence {bundle.confidence.toFixed(2)}{bundleForced ? " · low-confidence alignment (override)" : ""}
          </span>
        </div>
              <div class="transport">
                <button
                  class="primary small play-button"
                  onclick={togglePlay}
                  aria-label={playing ? "Pause" : "Play"}
                >
                  {playing ? "Pause" : "Play"}
                </button>
                <button
                  class="ghost small skip-button"
                  onclick={(event: MouseEvent) => {
                    skipBy(-SKIP_SECONDS);
                    (event.currentTarget as HTMLButtonElement).blur();
                  }}
                  title={`Rewind ${SKIP_SECONDS} seconds (←)`}
                  aria-label={`Rewind ${SKIP_SECONDS} seconds`}
                >
                  −{SKIP_SECONDS} s
                </button>
                <button
                  class="ghost small skip-button"
                  onclick={(event: MouseEvent) => {
                    skipBy(SKIP_SECONDS);
                    (event.currentTarget as HTMLButtonElement).blur();
                  }}
                  title={`Fast-forward ${SKIP_SECONDS} seconds (→)`}
                  aria-label={`Fast-forward ${SKIP_SECONDS} seconds`}
                >
                  +{SKIP_SECONDS} s
                </button>
                <button
                  class="ghost small"
                  onclick={openIssueReport}
                  title="Report a problem with the preview — pauses and captures the current frame"
                >
                  ⚑ Flag issue
                </button>
                <span class="time-readout">{formatTime(currentTime)} / {formatTime(duration)}</span>
                <input
                  class="scrub"
                  type="range"
                  min="0"
                  max={Math.max(0.01, duration)}
                  step="0.01"
                  value={currentTime}
                  oninput={handleScrub}
                  aria-label="Playback position"
                />
                <span class="muted skip-hint">Space play/pause · ← / → skip {SKIP_SECONDS} s</span>
              </div>
      {/if}
    {/if}
    {#if editorError}<p class="error stage-error-line">{editorError}</p>{/if}
  </main>
</div>

{#if feedbackOpen}
  <div class="modal-backdrop">
    <div class="modal">
      <h2>Flag an issue</h2>
      <p class="hint">
        The paused frame (sheet + video), the playback position, the strip
        location and the notes sounding there are captured automatically.
      </p>
      <label>
        <span>What went wrong?</span>
        <textarea
          rows="4"
          bind:value={feedbackDescription}
          placeholder="e.g. the sheet stops lining up with the recording here"
        ></textarea>
      </label>
      <label>
        <span>Contact (optional)</span>
        <input bind:value={feedbackContact} placeholder="email, if you want a reply" />
      </label>
      {#if feedbackNote}<p class="hint">{feedbackNote}</p>{/if}
      <div class="modal-actions">
        <button class="ghost small" onclick={closeIssueReport} disabled={feedbackBusy}>
          Cancel
        </button>
        <button class="primary small" onclick={() => void submitFeedback()} disabled={feedbackBusy}>
          {feedbackBusy ? "Filing…" : "Send report"}
        </button>
      </div>
    </div>
  </div>
{/if}
