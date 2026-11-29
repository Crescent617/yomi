export interface FileEntry {
  name: string;
  path: string;
  isDirectory: boolean;
  isFile: boolean;
  size?: number;
  modifiedAt?: Date;
}

export interface FileStat {
  isFile: boolean;
  isDirectory: boolean;
  size: number;
  modifiedAt: Date;
}

/**
 * 拼 daemon 侧路径。分隔符以 daemon 报告的 `sep` 为准（GUI 与 daemon
 * 可能不同 OS），目录已以分隔符结尾时不重复添加。
 */
export function joinPath(dir: string, name: string, sep: string): string {
  return dir.endsWith(sep) ? `${dir}${name}` : `${dir}${sep}${name}`;
}

export interface FileSystemProvider {
  listDir(path: string): Promise<FileEntry[]>;
  readFile(path: string): Promise<string>;
  readFileBytes(path: string): Promise<Uint8Array>;
  writeFile(path: string, content: string): Promise<void>;
  stat(path: string): Promise<FileStat>;
  exists(path: string): Promise<boolean>;
  /** 建目录（recursive 同 mkdir -p），返回规范化后的路径。 */
  createDir(path: string, recursive?: boolean): Promise<string>;
}
