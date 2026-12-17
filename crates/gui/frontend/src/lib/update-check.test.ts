import { describe, expect, test } from "vitest";
import {
  assetForMethod,
  checkForUpdates,
  compareVersions,
  parseVersion,
  releaseFromApi,
  updateCheckState,
  updateInstallState,
} from "./update-check.svelte";

describe("parseVersion", () => {
  test("parses plain semver", () => {
    expect(parseVersion("0.7.23")).toEqual({
      major: 0,
      minor: 7,
      patch: 23,
      prerelease: null,
    });
  });

  test("accepts a leading v", () => {
    expect(parseVersion("v1.2.3")).toEqual({
      major: 1,
      minor: 2,
      patch: 3,
      prerelease: null,
    });
  });

  test("parses prerelease and ignores build metadata", () => {
    expect(parseVersion("1.0.0-rc.1+build.5")).toEqual({
      major: 1,
      minor: 0,
      patch: 0,
      prerelease: ["rc", "1"],
    });
  });

  test("rejects malformed versions", () => {
    expect(parseVersion("1.2")).toBeNull();
    expect(parseVersion("")).toBeNull();
    expect(parseVersion("latest")).toBeNull();
    expect(parseVersion("1.2.3.4")).toBeNull();
  });
});

describe("compareVersions", () => {
  test("orders by major, minor, patch", () => {
    expect(compareVersions("1.0.0", "0.9.9")).toBe(1);
    expect(compareVersions("0.8.0", "0.7.23")).toBe(1);
    expect(compareVersions("0.7.24", "0.7.23")).toBe(1);
    expect(compareVersions("0.7.23", "0.7.23")).toBe(0);
    expect(compareVersions("0.7.22", "0.7.23")).toBe(-1);
  });

  test("ignores the v prefix", () => {
    expect(compareVersions("v0.7.24", "0.7.23")).toBe(1);
    expect(compareVersions("v0.7.23", "v0.7.23")).toBe(0);
  });

  test("release ranks above prerelease of the same version", () => {
    expect(compareVersions("1.0.0", "1.0.0-rc.1")).toBe(1);
    expect(compareVersions("1.0.0-rc.1", "1.0.0")).toBe(-1);
    expect(compareVersions("1.0.0-rc.2", "1.0.0-rc.1")).toBe(1);
    expect(compareVersions("1.0.0-alpha", "1.0.0-alpha.1")).toBe(-1);
    expect(compareVersions("1.0.0-alpha.1", "1.0.0-alpha.beta")).toBe(-1);
  });

  test("returns null for unparseable input", () => {
    expect(compareVersions("nope", "0.7.23")).toBeNull();
    expect(compareVersions("0.7.23", "")).toBeNull();
  });
});

describe("releaseFromApi", () => {
  test("extracts and normalizes a release", () => {
    expect(
      releaseFromApi({
        tag_name: "v0.7.24",
        html_url: "https://github.com/Crescent617/yomi/releases/tag/v0.7.24",
        published_at: "2026-07-29T09:22:18Z",
      }),
    ).toEqual({
      version: "0.7.24",
      url: "https://github.com/Crescent617/yomi/releases/tag/v0.7.24",
      published_at: "2026-07-29T09:22:18Z",
      assets: [],
    });
  });

  test("tolerates a missing publish timestamp", () => {
    const release = releaseFromApi({
      tag_name: "v0.7.24",
      html_url: "https://example.com",
    });
    expect(release?.version).toBe("0.7.24");
    expect(release?.published_at).toBeNull();
    expect(release?.assets).toEqual([]);
  });

  test("rejects malformed payloads", () => {
    expect(releaseFromApi(null)).toBeNull();
    expect(releaseFromApi({})).toBeNull();
    expect(releaseFromApi({ tag_name: 42, html_url: "x" })).toBeNull();
    expect(
      releaseFromApi({ tag_name: "not-a-version", html_url: "x" }),
    ).toBeNull();
  });
});

describe("assetForMethod", () => {
  const sha = "A".repeat(64);
  const assets = [
    {
      name: "Yomi_0.7.24_aarch64.dmg",
      browser_download_url:
        "https://github.com/Crescent617/yomi/releases/download/v0.7.24/Yomi_0.7.24_aarch64.dmg",
      digest: `sha256:${sha}`,
      size: 47_000_000,
    },
    {
      name: "Yomi_0.7.24_x64_en-US.msi",
      browser_download_url:
        "https://github.com/Crescent617/yomi/releases/download/v0.7.24/Yomi_0.7.24_x64_en-US.msi",
      digest: `sha256:${"b".repeat(64)}`,
      size: 46_000_000,
    },
  ];

  test("selects the signed DMG for brew and dmg installs", () => {
    for (const method of ["brew", "dmg"] as const) {
      expect(assetForMethod(assets, "0.7.24", method)).toEqual({
        name: "Yomi_0.7.24_aarch64.dmg",
        url: assets[0].browser_download_url,
        sha256: sha.toLowerCase(),
        size: 47_000_000,
      });
    }
  });

  test("selects the MSI for msi installs", () => {
    expect(assetForMethod(assets, "0.7.24", "msi")?.name).toBe(
      "Yomi_0.7.24_x64_en-US.msi",
    );
  });

  test("returns null when unsupported or digest is missing/untrusted", () => {
    expect(assetForMethod(assets, "0.7.24", null)).toBeNull();
    expect(assetForMethod(assets, "0.7.24", undefined)).toBeNull();
    expect(
      assetForMethod([{ ...assets[0], digest: undefined }], "0.7.24", "dmg"),
    ).toBeNull();
    expect(
      assetForMethod(
        [{ ...assets[0], browser_download_url: "https://evil.example/x.dmg" }],
        "0.7.24",
        "dmg",
      ),
    ).toBeNull();
    expect(assetForMethod([], "0.7.24", "dmg")).toBeNull();
  });
});

describe("checkForUpdates while installing", () => {
  test("does not re-check or clobber status during an active install stage", async () => {
    updateInstallState.stage = "installing";
    updateCheckState.status = "available";
    updateCheckState.latest_version = "9.9.9";
    try {
      await checkForUpdates();
      expect(updateCheckState.status).toBe("available");
      expect(updateInstallState.stage).toBe("installing");
    } finally {
      updateInstallState.stage = null;
      updateCheckState.status = "idle";
      updateCheckState.latest_version = null;
    }
  });
});
