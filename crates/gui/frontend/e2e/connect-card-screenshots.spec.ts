// /channel connect 卡片与首页斜杠补全的截图（一次性产物，非 CI 门禁）：
//   npx playwright test e2e/connect-card-screenshots.spec.ts
// 输出 /tmp/connect-shots/*.png
//
// 首页与连接流程都靠 IPC 驱动：channel_connect_begin 返回假绑定链接，
// channel_connect_poll 按场景返回 waiting / need_verify_code；
// 其余命令返回空数据让首页正常渲染。
import { test } from "@playwright/test";
import { mkdirSync } from "node:fs";

const OUT_DIR = "/tmp/connect-shots";
mkdirSync(OUT_DIR, { recursive: true });

test.use({ deviceScaleFactor: 2, viewport: { width: 1100, height: 780 } });

const BIND_URL =
  "https://accounts.feishu.cn/oauth/v1/device/verify?user_code=ABCD-EFGH";

async function boot(
  page: import("@playwright/test").Page,
  scenario: { platform?: string; poll?: unknown } = {},
) {
  await page.addInitScript(
    ({ url, platform, poll }) => {
      const w = window as unknown as { __TAURI_INTERNALS__?: unknown };
      w.__TAURI_INTERNALS__ = {
        invoke: async (cmd: string) => {
          if (cmd === "channel_connect_begin") {
            return {
              connect_id: "bind_demo",
              platform,
              url,
              expires_in_secs: 300,
              poll_interval_ms: 5000,
            };
          }
          if (cmd === "channel_connect_poll") {
            return poll;
          }
          if (cmd === "channel_connect_cancel") return null;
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
    {
      url: BIND_URL,
      platform: scenario.platform ?? "feishu",
      poll: scenario.poll ?? { status: "waiting", poll_interval_ms: 5000 },
    },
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

async function runConnect(
  page: import("@playwright/test").Page,
  command: string,
): Promise<void> {
  const box = page.locator("textarea").first();
  await box.click();
  await box.type(command);
  // 斜杠补全菜单会吃掉第一次 Enter（选中命令），之后才是提交；最多补三次。
  for (let i = 0; i < 3 && (await box.inputValue()).trim() !== ""; i++) {
    await page.keyboard.press("Enter");
    await page.waitForTimeout(400);
  }
  await page.waitForTimeout(600);
}

test("home: /channel connect feishu shows QR card", async ({ page }) => {
  await boot(page);
  await runConnect(page, "/channel connect feishu");
  await page.screenshot({ path: `${OUT_DIR}/connect-feishu.png` });
});

test("home: /channel connect weixin asks for the verification code", async ({
  page,
}) => {
  await boot(page, {
    platform: "weixin",
    poll: {
      status: "need_verify_code",
      error: "手机端要求输入四位验证码",
      poll_interval_ms: 2000,
    },
  });
  await runConnect(page, "/channel connect weixin");
  // 第一次轮询要等 poll_interval（2s）才回来，之后才亮出验证码输入框。
  await page.waitForSelector("input[aria-label='手机上显示的四位验证码']", {
    timeout: 5000,
  });
  await page.screenshot({ path: `${OUT_DIR}/connect-weixin-code.png` });
});
