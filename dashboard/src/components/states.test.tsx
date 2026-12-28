import { render, screen } from "@testing-library/react";
import { ApiError } from "@/lib/api/client";
import { ErrorState } from "./states";

describe("an error shown on a screen", () => {
  it("offers to try again only when that can help", () => {
    const retry = vi.fn();
    const { rerender } = render(<ErrorState error={new ApiError(503, "unavailable", "The database is down")} retry={retry} />);
    expect(screen.getByText("The database is down")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /try again/i })).toBeInTheDocument();
    rerender(<ErrorState error={new ApiError(403, "forbidden", "no")} retry={retry} />);
    expect(screen.getByText("You do not have permission to see this.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /try again/i })).toBeNull();
  });
});
