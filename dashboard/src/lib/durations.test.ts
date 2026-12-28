import { durationProblem, secondsToDuration } from "./durations";

describe("durations", () => {
  it("are a number and a unit, as the gateway parses them", () => {
    for (const ok of ["", "90m", "12h", "30d", "2w", "45s"]) expect(durationProblem(ok)).toBeUndefined();
    for (const bad of ["30", "d", "0d", "1.5h", "30 d", "1y", "-1d"]) expect(durationProblem(bad)).toBeDefined();
  });

  it("are shown in the largest whole unit", () => {
    expect(secondsToDuration(2_592_000)).toBe("30d");
    expect(secondsToDuration(1_209_600)).toBe("2w");
    expect(secondsToDuration(5400)).toBe("90m");
    expect(secondsToDuration(61)).toBe("61s");
    expect(secondsToDuration(null)).toBe("");
  });
});
