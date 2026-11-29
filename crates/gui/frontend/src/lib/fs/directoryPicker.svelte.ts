import { open } from "@tauri-apps/plugin-dialog";
import { isRemoteConnection } from "./factory";

/**
 * 统一的「选目录」入口：local 模式走原生对话框（体验最好），remote
 * 模式走应用内的远程目录浏览器（原生对话框看不到 daemon 侧文件系统）。
 * 返回选中目录的绝对路径（daemon 侧），取消返回 null。
 */
export async function pickDirectory(
  title = "选择目录",
): Promise<string | null> {
  if (!isRemoteConnection()) {
    const selected = await open({ directory: true, multiple: false });
    return (selected as string | null) ?? null;
  }
  return new Promise((resolve) => {
    // 重入：已有未决的选择请求时先按「取消」了结它，否则那个 Promise
    // 会永远悬挂（调用方一般会用 await，悬挂即泄漏）。
    if (directoryPickerState.resolve) {
      settleDirectoryPicker(null);
    }
    directoryPickerState.open = true;
    // open 可能保持 true（重入时 $effect 不会因 open 变化重新触发），
    // 位置复位靠 openSeq 驱动。
    directoryPickerState.openSeq += 1;
    directoryPickerState.title = title;
    directoryPickerState.resolve = resolve;
  });
}

interface DirectoryPickerState {
  open: boolean;
  /** 每次 pickDirectory 递增——重入时 open 不变，组件靠它重新从 home 开始。 */
  openSeq: number;
  title: string;
  resolve: ((path: string | null) => void) | null;
}

/** DirectoryPicker.svelte 挂全局（+layout），由这里的模块状态驱动。 */
export const directoryPickerState = $state<DirectoryPickerState>({
  open: false,
  openSeq: 0,
  title: "选择目录",
  resolve: null,
});

export function settleDirectoryPicker(path: string | null): void {
  directoryPickerState.open = false;
  const resolve = directoryPickerState.resolve;
  directoryPickerState.resolve = null;
  resolve?.(path);
}
