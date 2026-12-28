import { CheckIcon, CircleIcon, CircleDashedIcon } from "lucide-react";
import { passwordRules } from "@/lib/passwords";
import { cn } from "@/lib/utils";

/** The rules a new password must meet, ticked off as `password` meets them. */
export function PasswordRules({ id, password, email }: { id: string; password: string; email?: string }) {
  return (
    <ul id={id} aria-label="Password rules" className="grid gap-1 text-xs">
      {passwordRules(password, email).map((rule) => (
        <li
          key={rule.id}
          data-rule={rule.id}
          data-met={rule.met === null ? "unknown" : String(rule.met)}
          className={cn("flex items-center gap-1.5", rule.met ? "text-foreground" : "text-muted-foreground")}
        >
          {rule.met === null ? (
            <CircleDashedIcon className="size-3.5 shrink-0" aria-hidden />
          ) : rule.met ? (
            <CheckIcon className="size-3.5 shrink-0 text-primary" aria-hidden />
          ) : (
            <CircleIcon className="size-3.5 shrink-0" aria-hidden />
          )}
          <span>
            {rule.text}
            {rule.met !== null && <span className="sr-only">{rule.met ? " (met)" : " (not met yet)"}</span>}
          </span>
        </li>
      ))}
    </ul>
  );
}
