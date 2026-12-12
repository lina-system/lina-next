import { defineConfig } from "@playwright/test";

// Another checkout may hold the default port; LINA_PREVIEW_PORT moves this run elsewhere.
const port = Number(process.env.LINA_PREVIEW_PORT ?? 4173);

export default defineConfig({
  testDir: "tests",
  fullyParallel: false,
  forbidOnly: !!process.env.CI,
  retries: 0,
  reporter: "line",
  use: {
    baseURL: `http://127.0.0.1:${port}`,
    trace: "off",
    // A failed test keeps the page as it was drawn, in test-results/, which CI uploads (lina#79).
    screenshot: "only-on-failure",
    locale: "ko-KR",
    // The captures open the mocked core as a device that already keeps a token (lina-app#298).
    storageState: "tests/kept-token.json",
  },
  webServer: {
    command: process.env.LINA_WORK_ONLY === "1" ? `npx vite preview --outDir dist-work --host 127.0.0.1 --port ${port} --strictPort` : `npm run preview -- --host 127.0.0.1 --port ${port} --strictPort`,
    url: `http://127.0.0.1:${port}/app/`,
    reuseExistingServer: false,
    timeout: 60_000,
  },
  projects: [
    // The chat layout checks run in both engines the owner's devices use (docs/design/chat.md); they set their own sizes.
    { name: "layout-chromium", testMatch: /chat-layout\.spec\.ts/, use: { browserName: "chromium", deviceScaleFactor: 1 } },
    { name: "layout-webkit", testMatch: /chat-layout\.spec\.ts/, use: { browserName: "webkit", deviceScaleFactor: 1 } },
    {
      name: "wide",
      testIgnore: /chat-layout\.spec\.ts/,
      use: { viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, colorScheme: "light" },
    },
    {
      name: "wide-dark",
      testIgnore: /chat-layout\.spec\.ts/,
      use: { viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, colorScheme: "dark" },
    },
    {
      name: "phone",
      testIgnore: /chat-layout\.spec\.ts/,
      use: { viewport: { width: 390, height: 844 }, deviceScaleFactor: 1, colorScheme: "light", hasTouch: true, isMobile: true },
    },
    // The chat itself, sending and switching agents included, also runs in WebKit, the engine of the owner's phone (lina#753).
    {
      name: "wide-webkit",
      testMatch: /(talk-chat|views)\.spec\.ts/,
      use: { browserName: "webkit", viewport: { width: 1280, height: 800 }, deviceScaleFactor: 1, colorScheme: "light" },
    },
    {
      name: "phone-webkit",
      testMatch: /(talk-chat|views)\.spec\.ts/,
      use: { browserName: "webkit", viewport: { width: 390, height: 844 }, deviceScaleFactor: 1, colorScheme: "light", hasTouch: true, isMobile: true },
    },
  ],
});
