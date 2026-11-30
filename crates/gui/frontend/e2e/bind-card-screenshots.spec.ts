// /bind 卡片二维码与首页斜杠补全的截图（一次性产物，非 CI 门禁）：
//   npx playwright test e2e/bind-card-screenshots.spec.ts
// 输出 /tmp/bind-shots/*.png
//
// 首页与 /bind 流程都靠 IPC 驱动：channel_bind_begin 返回假绑定链接，
// channel_bind_poll 恒 waiting；其余命令返回空数据让首页正常渲染。
import { test } from "@playwright/test";
import { mkdirSync } from "node:fs";

const OUT_DIR = "/tmp/bind-shots";
mkdirSync(OUT_DIR, { recursive: true });

test.use({ deviceScaleFactor: 2, viewport: { width: 1100, height: 780 } });

const BIND_URL =
  "https://accounts.feishu.cn/oauth/v1/device/verify?user_code=ABCD-EFGH";

async function boot(page: import("@playwright/test").Page) {
  await page.addInitScript(
    ({ url }) => {
      const w = window as unknown as { __TAURI_INTERNALS__?: unknown };
      w.__TAURI_INTERNALS__ = {
        invoke: async (cmd: string) => {
          if (cmd === "channel_bind_begin") {
            return {
              bind_id: "bind_demo",
              url,
              expires_in_secs: 300,
              poll_interval_ms: 5000,
            };
          }
          if (cmd === "channel_bind_poll") {
            return { status: "waiting", poll_interval_ms: 5000 };
          }
          if (cmd === "channel_bind_cancel") return null;
          if (cmd === "list_projects") return [];
          if (cmd === "list_sessions") {
            return { sessions: [], has_more: false };
          }
          if (cmd === "get_config") return { auto_approve: "caution" };
          if (cmd === "get_config_toml") return "";
          if (cmd === "list_models") return { models: [] };
          return null;
        },
      };
    },
    { url: BIND_URL },
  );
  await page.goto("/");
  await page.waitForTimeout(800);
}

test("home: typing / opens command completion", async ({ page }) => {
  await boot(page);
  const box = page.locator("textarea").first();
  await box.click();
  await box.type("/");
  await page.waitForTimeout(500);
  await page.screenshot({ path: `${OUT_DIR}/home-slash-menu.png` });
});

test("home: /bind shows QR card", async ({ page }) => {
  await boot(page);
  const box = page.locator("textarea").first();
  await box.click();
  await box.type("/bind");
  await page.keyboard.press("Enter"); // 选中补全命令
  await page.keyboard.press("Enter"); // 提交执行
  await page.waitForTimeout(600);
  await page.screenshot({ path: `${OUT_DIR}/bind-qr-card.png` });
});
