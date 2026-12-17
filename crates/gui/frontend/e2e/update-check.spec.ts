import { expect, test, type Page } from "@playwright/test";

/**
 * E2E for the StatusBar update prompt. Tauri IPC is stubbed through
 * `window.__TAURI_INTERNALS__` (getVersion -> 0.7.0, in-memory settings
 * store, recorded open_default calls) and the GitHub Releases API is
 * intercepted, so the real update-check module drives the real StatusBar UI.
 */

const RELEASE_API =
  "https://api.github.com/repos/Crescent617/yomi/releases/latest";

const releasePayload = (version: string) => ({
  tag_name: `v${version}`,
  html_url: `https://github.com/Crescent617/yomi/releases/tag/v${version}`,
  published_at: "2026-07-29T09:22:18Z",
});

async function stubTauri(
  page: Page,
  options: {
    capability?: {
      supported: boolean;
      method: "brew" | "dmg" | "msi" | null;
      reason: string | null;
    };
  } = {},
) {
  await page.addInitScript((opts) => {
    const w = window as unknown as {
      __invokeLog: { cmd: string; args?: unknown }[];
      __finishInstall: (err?: string) => void;
      __TAURI_INTERNALS__: Record<string, unknown>;
      __TAURI_EVENT_PLUGIN_INTERNALS__: Record<string, unknown>;
    };
    w.__invokeLog = [];
    w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener: () => {},
    };
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args?: Record<string, unknown>) => {
        w.__invokeLog.push({ cmd, args });
        if (cmd === "plugin:app|version") return "0.7.0";
        if (cmd === "plugin:event|listen") return 1;
        if (cmd === "plugin:event|unlisten") return null;
        if (cmd === "take_update_outcome") return null;
        if (cmd === "get_update_capability") {
          return (
            opts.capability ?? {
              supported: false,
              method: null,
              reason: null,
            }
          );
        }
        if (cmd === "install_gui_update") {
          return await new Promise<void>((resolve, reject) => {
            w.__finishInstall = (err?: string) => {
              if (err) reject(new Error(err));
              else resolve();
            };
          });
        }
        if (cmd === "plugin:store|load") return 1;
        if (cmd === "plugin:store|get") return [null, false];
        if (cmd === "plugin:store|set" || cmd === "plugin:store|save") {
          return null;
        }
        if (cmd === "open_default") return null;
        throw new Error(`unmocked invoke: ${cmd}`);
      },
      transformCallback: () => 0,
      unregisterCallback: () => {},
      plugins: {},
      convertFileSrc: (p: string) => p,
    };
  }, options);
}

async function mountStatusBar(page: Page) {
  await page.evaluate(async () => {
    const { mount, tick } = window.__e2e.svelte;
    const { default: StatusBar } = window.__e2e.StatusBar;
    document.body.innerHTML =
      '<div id="statusbar-host" style="position:fixed;left:0;right:0;bottom:0"></div>';
    const target = document.querySelector<HTMLDivElement>("#statusbar-host");
    if (!target) throw new Error("Missing statusbar host");
    mount(StatusBar, { target });
    await tick();
    // Disable the 5s startup timer so tests drive checks explicitly.
    window.__e2e.updateCheck.stopUpdateChecker();
  });
}

async function runUpdateCheck(page: Page) {
  await page.evaluate(async () => {
    const mod = window.__e2e.updateCheck;
    await mod.checkForUpdates();
  });
}

test("prompts for a newer release, opens it, and snoozes until a newer one", async ({
  page,
}) => {
  await stubTauri(page);
  await page.route(RELEASE_API, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(releasePayload("9.9.9")),
    }),
  );
  await page.goto("/e2e");
  // ssr=false route: the harness module runs after the shell load event.
  await page.waitForFunction(() => window.__e2e);
  await mountStatusBar(page);

  // Up to date before any check: no prompt.
  await expect(page.getByText("v9.9.9", { exact: true })).toHaveCount(0);

  await runUpdateCheck(page);

  // Update chip appears in the status bar.
  const chip = page.getByTitle("Update available: v9.9.9 — click for details");
  await expect(chip).toBeVisible();
  await expect(page.getByText("v9.9.9", { exact: true })).toHaveCount(1);

  // Popover shows current -> latest and the publish date.
  await chip.click();
  await expect(
    page.getByText("Update available", { exact: true }),
  ).toBeVisible();
  await expect(page.getByText("Current", { exact: true })).toBeVisible();
  await expect(page.getByText("Latest", { exact: true })).toBeVisible();
  await expect(page.getByText("v9.9.9", { exact: true })).toHaveCount(2);
  await expect(page.getByText(/^Published /)).toBeVisible();

  // "View release" forwards the release URL to the OS opener.
  await page.getByRole("button", { name: "View release" }).click();
  await expect
    .poll(async () =>
      page.evaluate(() =>
        (
          window as unknown as {
            __invokeLog: { cmd: string; args?: { target?: string } }[];
          }
        ).__invokeLog.filter((entry) => entry.cmd === "open_default"),
      ),
    )
    .toEqual([
      {
        cmd: "open_default",
        args: {
          target: "https://github.com/Crescent617/yomi/releases/tag/v9.9.9",
        },
      },
    ]);

  // Dismiss hides the chip and persists the snoozed version.
  await page.getByRole("button", { name: "Dismiss" }).click();
  await expect(chip).toHaveCount(0);
  await expect(page.getByText("Update available", { exact: true })).toHaveCount(
    0,
  );
  await expect
    .poll(async () =>
      page.evaluate(
        async () =>
          window.__e2e.settings.guiPreferences.updates.dismissed_version,
      ),
    )
    .toBe("9.9.9");

  // Re-checking the same release stays snoozed...
  await runUpdateCheck(page);
  await expect(page.getByText("v9.9.9", { exact: true })).toHaveCount(0);

  // ...but a newer release re-prompts.
  await page.unroute(RELEASE_API);
  await page.route(RELEASE_API, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(releasePayload("10.0.0")),
    }),
  );
  await runUpdateCheck(page);
  await expect(
    page.getByTitle("Update available: v10.0.0 — click for details"),
  ).toBeVisible();
});

test("stays silent when the release check fails", async ({ page }) => {
  await stubTauri(page);
  await page.route(RELEASE_API, (route) => route.abort());
  await page.goto("/e2e");
  // ssr=false route: the harness module runs after the shell load event.
  await page.waitForFunction(() => window.__e2e);
  await mountStatusBar(page);

  await runUpdateCheck(page);

  await expect
    .poll(async () =>
      page.evaluate(
        async () => window.__e2e.updateCheck.updateCheckState.status,
      ),
    )
    .toBe("error");
  // No prompt, no error surface — the bar just shows the current version.
  await expect(page.getByTitle(/^Update available:/)).toHaveCount(0);
  await expect(page.getByText("v0.7.0", { exact: true })).toBeVisible();
});

test("checks manually from the version chip and still opens a dismissed update", async ({
  page,
}) => {
  await stubTauri(page);
  await page.route(RELEASE_API, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(releasePayload("0.7.0")),
    }),
  );
  await page.goto("/e2e");
  await page.waitForFunction(() => window.__e2e);
  await mountStatusBar(page);

  const versionChip = page.getByTitle("Check for updates (current v0.7.0)");
  await expect(versionChip).toBeVisible();

  // Before any check: popover opens with the current version and idle text.
  await versionChip.click();
  await expect(
    page.getByText("Software updates", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByText("Updates have not been checked yet.", { exact: true }),
  ).toBeVisible();

  // Manual check reports up to date.
  await page.getByRole("button", { name: "Check now" }).click();
  await expect(
    page.getByText("Yomi is up to date.", { exact: true }),
  ).toBeVisible();

  // A newer release appears on the next manual check.
  await page.unroute(RELEASE_API);
  await page.route(RELEASE_API, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(releasePayload("9.9.9")),
    }),
  );
  await page.getByRole("button", { name: "Check now" }).click();
  await expect(
    page.getByTitle("Update available: v9.9.9 — click for details"),
  ).toBeVisible();
  await expect(page.getByText("Software updates", { exact: true })).toHaveCount(
    0,
  );

  // Dismiss hides the prompt and closes the popover, but the version chip
  // still reaches the release without waiting for another version.
  await page.getByRole("button", { name: "Dismiss" }).click();
  await expect(
    page.getByTitle("Update available: v9.9.9 — click for details"),
  ).toHaveCount(0);
  await versionChip.click();
  await expect(
    page.getByText("Update available", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "View release" }),
  ).toBeVisible();
  await expect(page.getByRole("button", { name: "Dismiss" })).toHaveCount(0);
});

const brewReleasePayload = (version: string) => ({
  ...releasePayload(version),
  assets: [
    {
      name: `Yomi_${version}_aarch64.dmg`,
      browser_download_url: `https://github.com/Crescent617/yomi/releases/download/v${version}/Yomi_${version}_aarch64.dmg`,
      digest: `sha256:${"a".repeat(64)}`,
      size: 50_000_000,
    },
  ],
});

async function openHomebrewUpdatePopover(page: Page) {
  await stubTauri(page, {
    capability: { supported: true, method: "brew", reason: null },
  });
  await page.route(RELEASE_API, (route) =>
    route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(brewReleasePayload("9.9.9")),
    }),
  );
  await page.goto("/e2e");
  await page.waitForFunction(() => window.__e2e);
  await mountStatusBar(page);
  await runUpdateCheck(page);

  await page.getByTitle("Update available: v9.9.9 — click for details").click();
  await expect(
    page.getByText("Install via Homebrew", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Update & restart", exact: true }),
  ).toBeVisible();
}

test("keeps Homebrew install progress in an open popover until restart", async ({
  page,
}) => {
  await openHomebrewUpdatePopover(page);

  await page
    .getByRole("button", { name: "Update & restart", exact: true })
    .click();

  // The button is swapped for progress in place: click bubbling must not
  // be mistaken for an outside click that closes the popover.
  await expect(
    page.getByText("Installing via Homebrew…", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByText("Update available", { exact: true }),
  ).toBeVisible();

  // Closing manually and reopening the popover still shows live progress.
  await page.mouse.click(4, 4);
  await expect(
    page.getByText("Installing via Homebrew…", { exact: true }),
  ).toHaveCount(0);
  await page.getByTitle("Check for updates (current v0.7.0)").click();
  await expect(
    page.getByText("Installing via Homebrew…", { exact: true }),
  ).toBeVisible();

  await page.evaluate(() => {
    (
      window as unknown as { __finishInstall: (err?: string) => void }
    ).__finishInstall();
  });
  await expect(
    page.getByText("Restarting Yomi…", { exact: true }),
  ).toBeVisible();
});

test("shows a Homebrew install error inside the popover with retry", async ({
  page,
}) => {
  await openHomebrewUpdatePopover(page);

  await page
    .getByRole("button", { name: "Update & restart", exact: true })
    .click();
  await expect(
    page.getByText("Installing via Homebrew…", { exact: true }),
  ).toBeVisible();

  await page.evaluate(() => {
    (
      window as unknown as { __finishInstall: (err?: string) => void }
    ).__finishInstall("Homebrew download failed (HTTP 502)");
  });
  await expect(
    page.getByText("Homebrew download failed (HTTP 502)", { exact: true }),
  ).toBeVisible();
  await expect(
    page.getByText("Update available", { exact: true }),
  ).toBeVisible();

  await page.getByRole("button", { name: "Retry update", exact: true }).click();
  await expect(
    page.getByText("Installing via Homebrew…", { exact: true }),
  ).toBeVisible();
});
