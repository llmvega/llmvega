// The dashboard's name, logo and colour for this instance, set by its administrators.

export interface Branding {
  name?: string;
  /** A PNG, JPEG or WebP image as a `data:` URL. */
  logo?: string;
  /** `#rrggbb`. */
  primary_color?: string;
}

export const DEFAULT_NAME = "LLMVega";
/** The largest logo, as the gateway allows. */
export const LOGO_BYTES = 256 * 1024;
export const LOGO_TYPES = ["image/png", "image/jpeg", "image/webp"];

const HEX = /^#[0-9a-f]{6}$/i;

export function brandName(b: Branding | undefined): string {
  return b?.name?.trim() || DEFAULT_NAME;
}

/** What is wrong with branding as typed, by field. */
export function brandingProblems(b: Branding): Partial<Record<keyof Branding, string>> {
  const out: Partial<Record<keyof Branding, string>> = {};
  if (b.name !== undefined) {
    const name = b.name.trim();
    if ([...name].length > 60) out.name = "At most 60 characters.";
  }
  if (b.primary_color && !HEX.test(b.primary_color)) out.primary_color = "A colour as #rrggbb.";
  if (b.logo && !LOGO_TYPES.some((t) => b.logo!.startsWith(`data:${t};base64,`))) out.logo = "A PNG, JPEG or WebP image.";
  return out;
}

/** Why a chosen file cannot be the logo, or nothing. */
export function logoFileProblem(file: { type: string; size: number }): string | undefined {
  if (!LOGO_TYPES.includes(file.type)) return "Choose a PNG, JPEG or WebP image.";
  if (file.size > LOGO_BYTES) return "At most 256 KB.";
  return undefined;
}

/** What is sent: empty fields are left out, so they keep the default. */
export function brandingBody(b: Branding): Branding {
  const out: Branding = {};
  if (b.name?.trim()) out.name = b.name.trim();
  if (b.logo) out.logo = b.logo;
  if (b.primary_color) out.primary_color = b.primary_color.toLowerCase();
  return out;
}

function channel(c: number): number {
  const s = c / 255;
  return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
}

/** Relative luminance (WCAG 2), 0 for black to 1 for white. */
export function luminance(hex: string): number {
  const n = parseInt(hex.slice(1), 16);
  return 0.2126 * channel((n >> 16) & 255) + 0.7152 * channel((n >> 8) & 255) + 0.0722 * channel(n & 255);
}

/** The contrast ratio between two colours, 1 to 21. */
export function contrast(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x) as [number, number];
  return (hi + 0.05) / (lo + 0.05);
}

/** White or black, whichever reads better on the colour. */
export function readableOn(hex: string): "#ffffff" | "#000000" {
  return contrast(hex, "#ffffff") >= contrast(hex, "#000000") ? "#ffffff" : "#000000";
}

/**
 * The CSS variables the colour sets, or nothing for the default look. Buttons take the colour and
 * text on them white or black; the focus ring takes it too.
 */
export function brandingVariables(b: Branding | undefined): Record<string, string> {
  const c = b?.primary_color;
  if (!c || !HEX.test(c)) return {};
  return { "--primary": c, "--primary-foreground": readableOn(c), "--ring": c, "--sidebar-primary": c, "--sidebar-primary-foreground": readableOn(c) };
}

/** A warning when the colour is hard to read against the page, in light or dark. */
export function colourWarning(hex: string | undefined): string | undefined {
  if (!hex || !HEX.test(hex)) return undefined;
  const light = contrast(hex, "#ffffff");
  const dark = contrast(hex, "#0a0a0a");
  if (light < 3) return "Hard to see on the light theme: links and outlines in it may be missed.";
  if (dark < 3) return "Hard to see on the dark theme: links and outlines in it may be missed.";
  return undefined;
}
