import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { SecretReveal } from "./secret-reveal";

describe("a secret shown once", () => {
  it("cannot be dismissed until the person says they stored it", async () => {
    const done = vi.fn();
    render(<SecretReveal secret="sk-lv-secret-value" title="Your new key" onDone={done} />);
    expect(screen.getByTestId("secret")).toHaveTextContent("sk-lv-secret-value");
    const button = screen.getByRole("button", { name: "Done" });
    expect(button).toBeDisabled();
    await userEvent.keyboard("{Escape}");
    expect(done).not.toHaveBeenCalled();
    await userEvent.click(screen.getByRole("checkbox", { name: "I have stored the secret" }));
    await userEvent.click(button);
    expect(done).toHaveBeenCalledOnce();
  });

  it("shows nothing without a secret", () => {
    render(<SecretReveal secret={null} title="Your new key" onDone={() => {}} />);
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
