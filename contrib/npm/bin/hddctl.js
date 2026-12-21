#!/usr/bin/env node
"use strict";

const crypto = require("crypto");
const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawnSync } = require("child_process");

const { version: packageVersion } = require("../package.json");

const RELEASE_BASE_URL = "https://github.com/Lunoriy/hddctl/releases/download";
const CHECKSUMS_ASSET = "SHA256SUMS";

const targets = {
  linux: {
    x64: "x86_64-unknown-linux-gnu",
    arm64: "aarch64-unknown-linux-gnu",
  },
};

function targetTriple(platform = process.platform, arch = process.arch) {
  const platformTargets = targets[platform];
  const target = platformTargets && platformTargets[arch];
  if (!target) {
    throw new Error(
      `unsupported platform ${platform}/${arch}; prebuilt binaries are available for linux/x64 and linux/arm64`,
    );
  }
  return target;
}

function releaseUrl(version, asset) {
  return `${RELEASE_BASE_URL}/v${version}/${asset}`;
}

function cacheDir(env = process.env) {
  if (env.HDDCTL_CACHE_DIR) {
    return env.HDDCTL_CACHE_DIR;
  }
  const base = env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
  return path.join(base, "hddctl");
}

async function fetchReleaseAsset(version, asset, fetchImpl = globalThis.fetch) {
  const url = releaseUrl(version, asset);
  const parsed = new URL(url);
  if (parsed.protocol !== "https:") {
    throw new Error(`refusing non-HTTPS download URL ${url}`);
  }
  if (typeof fetchImpl !== "function") {
    throw new Error("fetch is not available; use Node 18 or newer");
  }
  let response;
  try {
    response = await fetchImpl(url, { redirect: "follow" });
  } catch (error) {
    throw new Error(
      `could not download ${asset} for v${version} from ${url}: ${error.message}`,
    );
  }
  if (!response.ok) {
    throw new Error(
      `could not download ${asset} for v${version} from ${url}: HTTP ${response.status}`,
    );
  }
  return Buffer.from(await response.arrayBuffer());
}

function parseChecksums(text, version) {
  const checksums = new Map();
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) {
      continue;
    }
    const match = /^([0-9a-fA-F]{64})\s+\*?(.+)$/.exec(line);
    if (!match) {
      throw new Error(
        `invalid SHA256SUMS line for release v${version}: ${rawLine}`,
      );
    }
    checksums.set(match[2].trim(), match[1].toLowerCase());
  }
  return checksums;
}

function checksumFor(checksums, asset, version) {
  const expected = checksums.get(asset);
  if (!expected) {
    throw new Error(
      `SHA256SUMS for release v${version} has no entry for ${asset}`,
    );
  }
  return expected;
}

function sha256(data) {
  return crypto.createHash("sha256").update(data).digest("hex");
}

function verifyChecksum(expected, data, asset, version) {
  const actual = sha256(data);
  const expectedBytes = Buffer.from(expected, "hex");
  const actualBytes = Buffer.from(actual, "hex");
  if (
    expectedBytes.length !== actualBytes.length ||
    !crypto.timingSafeEqual(expectedBytes, actualBytes)
  ) {
    throw new Error(
      `SHA-256 mismatch for ${asset} in release v${version}: expected ${expected}, got ${actual}`,
    );
  }
}

async function ensureBinary({
  version,
  asset,
  cacheRoot,
  fetchImpl = globalThis.fetch,
}) {
  const checksumsText = await fetchReleaseAsset(
    version,
    CHECKSUMS_ASSET,
    fetchImpl,
  );
  const checksums = parseChecksums(checksumsText.toString("utf8"), version);
  const expected = checksumFor(checksums, asset, version);
  const binaryPath = path.join(cacheRoot, `v${version}`, asset);

  if (fs.existsSync(binaryPath)) {
    verifyChecksum(expected, fs.readFileSync(binaryPath), asset, version);
    return binaryPath;
  }

  const data = await fetchReleaseAsset(version, asset, fetchImpl);
  verifyChecksum(expected, data, asset, version);
  fs.mkdirSync(path.dirname(binaryPath), { recursive: true });
  const temporary = `${binaryPath}.${process.pid}.tmp`;
  try {
    fs.writeFileSync(temporary, data, { mode: 0o755 });
    fs.chmodSync(temporary, 0o755);
    fs.renameSync(temporary, binaryPath);
  } catch (error) {
    fs.rmSync(temporary, { force: true });
    throw error;
  }
  return binaryPath;
}

async function run(argv, options = {}) {
  const version = options.version || packageVersion;
  const platform = options.platform || process.platform;
  const arch = options.arch || process.arch;
  const asset = `hddctl-${targetTriple(platform, arch)}`;
  const cacheRoot = options.cacheDir || cacheDir(process.env);
  const fetchImpl = options.fetchImpl || globalThis.fetch;
  const binary = await ensureBinary({
    version,
    asset,
    cacheRoot,
    fetchImpl,
  });
  return spawnSync(binary, argv, {
    stdio: options.stdio || "inherit",
  });
}

if (require.main === module) {
  run(process.argv.slice(2))
    .then((result) => {
      if (result.error) {
        throw result.error;
      }
      if (result.signal) {
        process.kill(process.pid, result.signal);
      }
      process.exit(result.status === null ? 1 : result.status);
    })
    .catch((error) => {
      console.error(`hddctl: ${error.message}`);
      process.exit(1);
    });
}

module.exports = {
  CHECKSUMS_ASSET,
  RELEASE_BASE_URL,
  cacheDir,
  checksumFor,
  ensureBinary,
  fetchReleaseAsset,
  parseChecksums,
  releaseUrl,
  run,
  sha256,
  targetTriple,
  verifyChecksum,
};
