// Remote directory picker UI screenshots (one-off artifact, not a CI gate):
//   npx playwright test e2e/directory-picker-screenshots.spec.ts
// Outputs /tmp/dir-picker-shots/*.png (2x).
//
// The picker is driven by module state (directoryPickerState) and talks to
// fs_list_dir / fs_create_dir; both are mocked below so the shots don't
// need a daemon.
import { test } from "@playwright/test";
import { mkdirSync } from "node:fs";

const OUT_DIR = "/tmp/dir-picker-shots";
mkdirSync(OUT_DIR, { recursive: true });

test.use({ deviceScaleFactor: 2, viewport: { width: 720, height: 640 } });

const HOME = "/Users/demo";

function entry(name: string, kind: "dir" | "file", size = 0) {
  return { name, kind, size, mtime_ms: 1764000000000 };
}

// 14 个可见目录（够在 640px 视口内滚出滚动条）+ 2 个隐藏目录
// （picker 会过滤它们，留着验证过滤行为）+ 1 个文件。
const homeDirs = [
  ".ssh",
  ".yomi",
  "Applications",
  "Desktop",
  "Documents",
  "Downloads",
  "Library",
  "Movies",
  "Music",
  "Pictures",
  "Projects",
  "Public",
  "repos",
  "tmp",
];

async function boot(page: import("@playwright/test").Page) {
  await page.addInitScript(
    ({ home, dirs }) => {
      const w = window as unknown as { __TAURI_INTERNALS__?: unknown };
      const port = "/Volumes/Data";
      w.__TAURI_INTERNALS__ = {
        invoke: async (cmd: string, args?: { path?: string | null }) => {
          if (cmd === "fs_list_dir") {
            const path = args?.path ?? null;
            if (path === null || path === "" || path === "~" || path === home) {
              return {
                path: home,
                parent: "/Users",
                sep: "/",
                truncated: false,
                entries: [
                  ...dirs.map((n) => ({
                    name: n,
                    kind: "dir",
                    size: 96,
                    mtime_ms: 1764000000000,
                  })),
                  {
                    name: ".zshrc",
                    kind: "file",
                    size: 4412,
                    mtime_ms: 1764000000000,
                  },
                ],
              };
            }
            if (path === `${home}/Projects`) {
              return {
                path: `${home}/Projects`,
                parent: home,
                sep: "/",
                truncated: false,
                entries: [
                  {
                    name: "yomi",
                    kind: "dir",
                    size: 96,
                    mtime_ms: 1764000000000,
                  },
                  {
                    name: "yomi-web",
                    kind: "dir",
                    size: 96,
                    mtime_ms: 1764000000000,
                  },
                ],
              };
            }
            if (path === port) {
              return {
                path: port,
                parent: "/Volumes",
                sep: "/",
                truncated: true,
                entries: [
                  {
                    name: "repos",
                    kind: "dir",
                    size: 96,
                    mtime_ms: 1764000000000,
                  },
                ],
              };
            }
            throw new Error(
              `list ${path}: No such file or directory (fs_not_found)`,
            );
          }
          if (cmd === "fs_create_dir") {
            return `${args?.path}`;
          }
          throw new Error(`unmocked invoke: ${cmd}`);
        },
      };
    },
    { home: HOME, dirs: homeDirs },
  );
  await page.goto("/e2e");
  await page.waitForFunction(
    () => (window as unknown as { __e2e?: unknown }).__e2e,
  );
}

async function openPicker(
  page: import("@playwright/test").Page,
  title = "选择项目目录",
) {
  // 不自己 mount：根 +layout 已全局挂了一份 DirectoryPicker（/e2e 路由
  // 同样继承），翻转模块状态走的就是应用内真实实例与真实接线。
  await page.evaluate(
    ({ title }) => {
      const w = window as unknown as {
        __e2e: {
          directoryPicker: {
            directoryPickerState: { open: boolean; title: string };
          };
        };
      };
      w.__e2e.directoryPicker.directoryPickerState.title = title;
      w.__e2e.directoryPicker.directoryPickerState.open = true;
    },
    { title },
  );
  // 等 $effect 触发的首次列举落地。
  await page.waitForSelector("text=Projects");
}

test("home listing", async ({ page }) => {
  await boot(page);
  await openPicker(page);
  await page.screenshot({ path: `${OUT_DIR}/1-home.png` });
});

test("subdirectory", async ({ page }) => {
  await boot(page);
  await openPicker(page);
  await page.getByRole("button", { name: "Projects" }).click();
  await page.waitForSelector("text=yomi-web");
  await page.screenshot({ path: `${OUT_DIR}/2-subdir.png` });
});

test("error state", async ({ page }) => {
  await boot(page);
  await openPicker(page);
  await page.getByPlaceholder("输入路径后回车").fill("/nope");
  await page.getByPlaceholder("输入路径后回车").press("Enter");
  await page.waitForSelector("text=fs_not_found");
  await page.screenshot({ path: `${OUT_DIR}/3-error.png` });
});

test("creating folder", async ({ page }) => {
  await boot(page);
  await openPicker(page);
  await page.getByRole("button", { name: "新建文件夹" }).click();
  await page.getByPlaceholder("新目录名").fill("new-project");
  await page.screenshot({ path: `${OUT_DIR}/4-creating.png` });
});

test("truncated listing", async ({ page }) => {
  await boot(page);
  await openPicker(page);
  await page.getByPlaceholder("输入路径后回车").fill("/Volumes/Data");
  await page.getByPlaceholder("输入路径后回车").press("Enter");
  await page.waitForSelector("text=已截断");
  await page.screenshot({ path: `${OUT_DIR}/5-truncated.png` });
});

// 回归：Modal 的全局 Enter 曾拦截聚焦按钮的按键（preventDefault 后走
// onSubmit），Tab 到目录按钮按 Enter 会以当前目录直接了结选择器。
test("Enter on focused dir button navigates instead of submitting", async ({
  page,
}) => {
  await boot(page);
  await openPicker(page);
  await page.getByRole("button", { name: "Projects" }).focus();
  await page.keyboard.press("Enter");
  // 进入子目录（路径栏更新），选择器仍然开着。
  await page.waitForSelector("text=yomi-web");
  await page
    .getByPlaceholder("输入路径后回车")
    .evaluate((el) =>
      (el as HTMLInputElement).value === "/Users/demo/Projects"
        ? null
        : Promise.reject(new Error("path input not updated")),
    );
  await page.waitForSelector("text=选择此目录");
});
