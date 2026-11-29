import * as api from "../api";
import { joinPath } from "./provider";
import type { FileSystemProvider, FileEntry, FileStat } from "./provider";

function base64ToBytes(b64: string): Uint8Array {
  const bin = atob(b64);
  const bytes = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
  return bytes;
}

function bytesToBase64(bytes: Uint8Array): string {
  // 分段 fromCharCode：4MB 上限下逐字节 += 会拼出百万级中间串。
  const CHUNK = 0x8000;
  const parts: string[] = [];
  for (let i = 0; i < bytes.length; i += CHUNK) {
    parts.push(
      String.fromCharCode(
        ...bytes.subarray(i, Math.min(i + CHUNK, bytes.length)),
      ),
    );
  }
  return btoa(parts.join(""));
}

/**
 * FileSystemProvider over the daemon's `fs_*` RPC — identical semantics in
 * local mode (operates on the local machine) and remote mode (operates on
 * the daemon host), which is what makes the file explorer and the
 * directory picker connection-agnostic.
 */
export class KernelFSProvider implements FileSystemProvider {
  async listDir(path: string): Promise<FileEntry[]> {
    const listing = await api.fsListDir(path);
    return listing.entries.map((e) => ({
      name: e.name,
      path: joinPath(listing.path, e.name, listing.sep),
      isDirectory: e.kind === "dir",
      isFile: e.kind === "file",
      size: e.size,
      modifiedAt: new Date(e.mtime_ms),
    }));
  }

  async readFile(path: string): Promise<string> {
    return new TextDecoder().decode(await this.readFileBytes(path));
  }

  async readFileBytes(path: string): Promise<Uint8Array> {
    // 循环拉完整个文件（分块协议与 ReadFile 相同）。
    const chunks: Uint8Array[] = [];
    let offset = 0;
    for (;;) {
      const chunk = await api.fsReadFile(path, offset);
      chunks.push(base64ToBytes(chunk.data_base64));
      offset = chunk.end_offset;
      if (offset >= chunk.file_size) break;
    }
    const total = chunks.reduce((n, c) => n + c.length, 0);
    const out = new Uint8Array(total);
    let pos = 0;
    for (const c of chunks) {
      out.set(c, pos);
      pos += c.length;
    }
    return out;
  }

  async writeFile(path: string, content: string): Promise<void> {
    await api.fsWriteFile(
      path,
      bytesToBase64(new TextEncoder().encode(content)),
    );
  }

  async stat(path: string): Promise<FileStat> {
    const s = await api.fsStat(path);
    return {
      isFile: s.kind === "file",
      isDirectory: s.kind === "dir",
      size: s.size,
      modifiedAt: new Date(s.mtime_ms),
    };
  }

  async exists(path: string): Promise<boolean> {
    return (await api.fsStat(path)).exists;
  }

  async createDir(path: string, recursive = true): Promise<string> {
    return api.fsCreateDir(path, recursive);
  }
}
