// Tags: names requests carry to count their spend apart.

/** Metadata as typed: a JSON object, or empty for none. */
export function readMetadata(text: string): { value?: Record<string, unknown>; error?: string } {
  if (!text.trim()) return { value: {} };
  try {
    const v = JSON.parse(text);
    if (typeof v !== "object" || v === null || Array.isArray(v)) return { error: "Metadata is a JSON object, such as {\"owner\": \"search team\"}." };
    return { value: v as Record<string, unknown> };
  } catch {
    return { error: "Not JSON. Metadata is a JSON object, such as {\"owner\": \"search team\"}." };
  }
}

/** Stored metadata as it is edited: laid out, or empty when there is none. */
export function metadataText(metadata: unknown): string {
  if (typeof metadata !== "object" || metadata === null || Object.keys(metadata).length === 0) return "";
  return JSON.stringify(metadata, null, 2);
}
