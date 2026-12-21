#!/usr/bin/env node
"use strict";

const fs = require("fs");
const os = require("os");
const path = require("path");
const { spawnSync } = require("child_process");

const { version } = require("../package.json");

const targets = {
  linux: {
    x64: "x86_64-unknown-linux-gnu",
    arm64: "aarch64-unknown-linux-gnu",
  },
};

function targetTriple() {
  const platform = targets[process.platform];
  const target = platform && platform[process.arch];
  if (!target) {
    console.error(
      `hddctl: no prebuilt binary for ${process.platform}/${process.arch}`,
    );
    process.exit(1);
  }
  return target;
}

function cacheDir() {
  if (process.env.HDDCTL_CACHE_DIR) {
    return process.env.HDDCTL_CACHE_DIR;
  }
  const base = process.env.XDG_CACHE_HOME || path.join(os.homedir(), ".cache");
  return path.join(base, "hddctl");
}

async function download(asset, destination) {
  const url = `https://github.com/Lunoriy/hddctl/releases/download/v${version}/${asset}`;
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`download ${url} failed with HTTP ${response.status}`);
  }
  const data = Buffer.from(await response.arrayBuffer());
  fs.mkdirSync(path.dirname(destination), { recursive: true });
  const temporary = `${destination}.${process.pid}.tmp`;
  try {
    fs.writeFileSync(temporary, data);
    fs.chmodSync(temporary, 0o755);
    fs.renameSync(temporary, destination);
  } catch (error) {
    fs.rmSync(temporary, { force: true });
    throw error;
  }
}

async function main() {
  const asset = `hddctl-${targetTriple()}`;
  const binary = path.join(cacheDir(), `v${version}`, asset);
  if (!fs.existsSync(binary)) {
    await download(asset, binary);
  }
  const result = spawnSync(binary, process.argv.slice(2), {
    stdio: "inherit",
  });
  if (result.error) {
    throw result.error;
  }
  if (result.signal) {
    process.kill(process.pid, result.signal);
  }
  process.exit(result.status === null ? 1 : result.status);
}

main().catch((error) => {
  console.error(`hddctl: ${error.message}`);
  process.exit(1);
});
