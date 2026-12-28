/** Only a path on this site, so a sign-in link cannot send someone elsewhere afterwards. */
export function safeReturnTo(value: string | null | undefined): string {
  if (!value || !value.startsWith("/") || value.startsWith("//") || value.includes("\\") || /[\r\n]/.test(value)) {
    return "/";
  }
  // Never back to a sign-in page, which would loop.
  return /^\/(login|forgot-password|reset-password|accept-invitation)(\/|\?|$)/.test(value) ? "/" : value;
}
