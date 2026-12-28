import { newPasswordFor, passwordRules } from "./passwords";

const met = (password: string, email?: string) => Object.fromEntries(passwordRules(password, email).map((r) => [r.id, r.met]));

describe("the password rules shown before one is chosen", () => {
  it("tick off what the dashboard can check, as the gateway checks it", () => {
    expect(met("")).toEqual({ length: false, variety: false, email: null, common: null });
    expect(met("correct horse battery", "ada@example.test")).toEqual({ length: true, variety: true, email: true, common: null });
    expect(met("aaaaaaaaaaaaaaaa")).toMatchObject({ length: true, variety: false });
    expect(met("x".repeat(257))).toMatchObject({ length: false });
    // Characters, not UTF-16 units: twelve emoji are twelve characters.
    expect(met("🙂😀😃😄😁😆🙂😀😃😄😁😆")).toMatchObject({ length: true });
  });

  it("look for the email's name only when it is long enough, in any case", () => {
    expect(met("my-ALICE-password-9", "alice@example.test")).toMatchObject({ email: false });
    expect(met("bob-is-my-password", "bob@example.test")).toMatchObject({ email: true });
  });

  it("leave the common-password check to the gateway, and say so", () => {
    const common = passwordRules("password1234").find((r) => r.id === "common");
    expect(common?.met).toBeNull();
    expect(common?.text).toMatch(/checked when you save/);
  });

  it("are what the form refuses", () => {
    const schema = newPasswordFor("alice@example.test");
    expect(schema.safeParse("correct horse battery").success).toBe(true);
    expect(schema.safeParse("short").error?.issues[0]?.message).toBe("At least 12 characters.");
    expect(schema.safeParse("aaaaaaaaaaaaaaaa").error?.issues[0]?.message).toBe("Use at least 5 different characters.");
    expect(schema.safeParse("my-Alice-password-9").error?.issues[0]?.message).toBe("Do not use your email address in it.");
  });
});
