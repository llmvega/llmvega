/**
 * Percentages as people type them, and the fractions the gateway keeps: moved two places by
 * text, so `7.5` is `0.075` exactly rather than whatever floating point makes of it.
 */
export function percentToFraction(text: string): string | null {
  const m = /^(\d+)(?:\.(\d+))?$/.exec(text.trim());
  if (!m) return null;
  const digits = (m[1]! + (m[2] ?? "")).replace(/^0+(?=\d)/, "");
  const scale = (m[2]?.length ?? 0) + 2;
  const padded = digits.padStart(scale + 1, "0");
  const whole = padded.slice(0, padded.length - scale).replace(/^0+(?=\d)/, "");
  const frac = padded.slice(padded.length - scale).replace(/0+$/, "");
  return frac ? `${whole}.${frac}` : whole;
}

/** A fraction from the gateway (`0.0750000000`) as a percentage: `7.5%`. */
export function fractionToPercent(fraction: string | null | undefined): string {
  if (fraction == null || fraction === "") return "—";
  const m = /^(\d+)(?:\.(\d+))?$/.exec(fraction.trim());
  if (!m) return fraction;
  const frac = (m[2] ?? "").padEnd(2, "0");
  const whole = (m[1]! + frac.slice(0, 2)).replace(/^0+(?=\d)/, "");
  const rest = frac.slice(2).replace(/0+$/, "");
  return `${whole}${rest ? `.${rest}` : ""}%`;
}

/** How a provider key reads: `*` is every provider without one of its own. */
export function providerLabel(provider: string): string {
  return provider === "*" ? "Every other provider" : provider;
}
