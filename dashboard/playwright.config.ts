import { defineConfig, devices } from "@playwright/test";

// Run through scripts/dashboard-e2e.sh, which starts the mock provider, the gateway with a fresh
// database and the dashboard's production build, and sets E2E_BASE_URL and friends.
export default defineConfig({
  testDir: "./e2e",
  // One gateway and one database: tests run one at a time.
  workers: 1,
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  retries: 0,
  timeout: 60_000,
  expect: { timeout: 10_000 },
  reporter: [["list"], ["html", { open: "never" }]],
  use: {
    baseURL: process.env.E2E_BASE_URL ?? "http://127.0.0.1:13001",
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
});
