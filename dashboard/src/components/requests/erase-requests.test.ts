import { describe, expect, it } from "vitest";
import { erasedText } from "./erase-requests";

describe("erasedText", () => {
  it("names only what went, in the singular when there is one", () => {
    expect(erasedText({ request_logs: 1, stored_responses: 0, daily_totals: 0 })).toBe("Erased 1 request.");
    expect(erasedText({ request_logs: 1200, stored_responses: 1, daily_totals: 3 })).toBe("Erased 1,200 requests, 1 stored response, 3 daily totals.");
    expect(erasedText({ request_logs: 0, stored_responses: 0, daily_totals: 0 })).toBe("Erased 0 requests.");
  });
});
