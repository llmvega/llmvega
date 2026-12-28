import { z } from "zod";

// The gateway's policy (`check_password_policy`): 12 to 256 characters, at least 5 different
// characters, not containing the email address, and not a common password. All but the last are
// checked here as the person types; only the gateway holds the list of common passwords.

/** The part of an email address before the `@`, when it is long enough for the gateway to look for it. */
function emailName(email: string | undefined): string | null {
  const name = (email ?? "").split("@")[0]?.toLowerCase() ?? "";
  return name.length >= 4 ? name : null;
}

export interface PasswordRule {
  id: "length" | "variety" | "email" | "common";
  text: string;
  /** Whether the password meets it; `null` when only the gateway can tell. */
  met: boolean | null;
}

/** Each rule a new password must meet, and whether `password` meets it so far. */
export function passwordRules(password: string, email?: string): PasswordRule[] {
  const length = [...password].length;
  const name = emailName(email);
  return [
    { id: "length", text: "12 to 256 characters", met: length >= 12 && length <= 256 },
    { id: "variety", text: "At least 5 different characters", met: new Set(password).size >= 5 },
    {
      id: "email",
      text: email ? "Does not contain your email address" : "Does not contain your email address (checked when you save)",
      // A name under 4 characters is not looked for, so the rule is met; no email, and only the gateway knows.
      met: email ? !name || !password.toLowerCase().includes(name) : null,
    },
    { id: "common", text: "Not a commonly used password (checked when you save)", met: null },
  ];
}

/** A new password for the person with `email`, checked against every rule the dashboard can check. */
export function newPasswordFor(email?: string) {
  const name = emailName(email);
  return z
    .string()
    .min(12, "At least 12 characters.")
    .max(256, "At most 256 characters.")
    .refine((p) => new Set(p).size >= 5, "Use at least 5 different characters.")
    .refine((p) => !name || !p.toLowerCase().includes(name), "Do not use your email address in it.");
}

export const newPassword = newPasswordFor();

export const passwordPair = z
  .object({ password: newPassword, confirm: z.string() })
  .refine((v) => v.password === v.confirm, { path: ["confirm"], message: "The passwords do not match." });
