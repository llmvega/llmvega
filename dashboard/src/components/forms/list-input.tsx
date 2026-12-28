"use client";

import { XIcon } from "lucide-react";
import { useId, useState, type KeyboardEvent } from "react";
import { Badge } from "@/components/ui/badge";
import { cn } from "@/lib/utils";

/**
 * A list of short strings typed one at a time: Enter or a comma adds one, Backspace on an empty
 * field removes the last. `suggestions` are offered as the person types.
 */
export function ListInput({
  id,
  value,
  onChange,
  placeholder,
  suggestions = [],
  invalid,
  describedBy,
  validate,
}: {
  id: string;
  value: string[];
  onChange: (next: string[]) => void;
  placeholder?: string;
  suggestions?: string[];
  invalid?: boolean;
  describedBy?: string;
  /** Says why an entry cannot be added, or nothing when it can. */
  validate?: (entry: string) => string | undefined;
}) {
  const [draft, setDraft] = useState("");
  const [problem, setProblem] = useState<string>();
  const listId = useId();

  function add(raw: string) {
    const entries = raw
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean);
    let next = value;
    for (const entry of entries) {
      const why = validate?.(entry);
      if (why) {
        setProblem(why);
        return;
      }
      if (!next.includes(entry)) next = [...next, entry];
    }
    setProblem(undefined);
    onChange(next);
    setDraft("");
  }

  function onKeyDown(e: KeyboardEvent<HTMLInputElement>) {
    if (e.key === "Enter" || e.key === ",") {
      e.preventDefault();
      if (draft.trim()) add(draft);
    } else if (e.key === "Backspace" && draft === "" && value.length > 0) {
      onChange(value.slice(0, -1));
    }
  }

  return (
    <div className="grid gap-1">
      <div
        className={cn(
          "flex min-h-9 flex-wrap items-center gap-1 rounded-md border border-input px-2 py-1 shadow-xs focus-within:border-ring focus-within:ring-[3px] focus-within:ring-ring/50",
          (invalid || problem) && "border-destructive",
        )}
      >
        {value.map((v) => (
          <Badge key={v} variant="secondary" className="gap-1 font-mono">
            {v}
            <button type="button" onClick={() => onChange(value.filter((x) => x !== v))} aria-label={`Remove ${v}`} className="rounded-sm hover:text-destructive">
              <XIcon />
            </button>
          </Badge>
        ))}
        <input
          id={id}
          list={suggestions.length ? listId : undefined}
          value={draft}
          onChange={(e) => setDraft(e.target.value)}
          onKeyDown={onKeyDown}
          onBlur={() => draft.trim() && add(draft)}
          placeholder={value.length ? undefined : placeholder}
          aria-invalid={invalid || problem ? true : undefined}
          aria-describedby={describedBy}
          className="min-w-24 flex-1 bg-transparent py-1 text-sm outline-none placeholder:text-muted-foreground"
        />
        {suggestions.length > 0 && (
          <datalist id={listId}>
            {suggestions.filter((s) => !value.includes(s)).map((s) => (
              <option key={s} value={s} />
            ))}
          </datalist>
        )}
      </div>
      {problem && (
        <p role="alert" className="text-xs text-destructive">
          {problem}
        </p>
      )}
    </div>
  );
}
