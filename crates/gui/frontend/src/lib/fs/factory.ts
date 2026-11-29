import { connectionState } from "../connection.svelte";
import { KernelFSProvider } from "./kernelProvider";
import { LocalFSProvider } from "./localProvider";
import type { FileSystemProvider } from "./provider";

const local = new LocalFSProvider();
const kernel = new KernelFSProvider();

function impl(): FileSystemProvider {
  // remote 模式必须走 daemon（本机路径在远端无意义）；local 模式保持
  // Tauri fs 插件（少一跳 RPC）。连接切换会刷新页面，但按调用时判定
  // 可以避免启动时序问题。
  return connectionState.info?.conn === "remote" ? kernel : local;
}

/**
 * 按当前连接模式分派的文件系统入口。方法在调用时解析实现，
 * 不是启动时快照。
 */
export const fsProvider: FileSystemProvider = {
  listDir: (path) => impl().listDir(path),
  readFile: (path) => impl().readFile(path),
  readFileBytes: (path) => impl().readFileBytes(path),
  writeFile: (path, content) => impl().writeFile(path, content),
  stat: (path) => impl().stat(path),
  exists: (path) => impl().exists(path),
  createDir: (path, recursive) => impl().createDir(path, recursive),
};

/** 当前是否连接远程 daemon（决定目录选择器用原生对话框还是远程浏览器）。 */
export function isRemoteConnection(): boolean {
  return connectionState.info?.conn === "remote";
}
