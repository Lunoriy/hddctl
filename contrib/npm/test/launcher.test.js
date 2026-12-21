"use strict";

const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const launcher = require("../bin/hddctl.js");

const VERSION = "9.9.9";
const ASSET = "hddctl-x86_64-unknown-linux-gnu";

function fixtureBinary() {
  return [
    "#!/bin/sh",
    'printf "%s\\n" "$@" > "$1"',
    "exit 0",
    "",
  ].join("\n");
}

function sha256(data) {
  return crypto.createHash("sha256").update(data).digest("hex");
}

function responseFor(data, status = 200) {
  const buffer = Buffer.isBuffer(data) ? data : Buffer.from(data);
  return {
    ok: status >= 200 && status < 300,
    status,
    async arrayBuffer() {
      return buffer.buffer.slice(
        buffer.byteOffset,
        buffer.byteOffset + buffer.byteLength,
      );
    },
  };
}

function tempDir(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "hddctl-test-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  return directory;
}

function fixtureFetch({ binary, checksums, urls }) {
  return async (url) => {
    urls.push(url);
    if (url.endsWith("/SHA256SUMS")) {
      return responseFor(checksums);
    }
    if (url.endsWith(`/${ASSET}`)) {
      return responseFor(binary);
    }
    return responseFor("", 404);
  };
}

test("matching checksum downloads and runs the binary", async (t) => {
  const directory = tempDir(t);
  const marker = path.join(directory, "marker.txt");
  const binary = Buffer.from(fixtureBinary());
  const urls = [];
  const checksums = `${sha256(binary)}  ${ASSET}\n`;
  const result = await launcher.run([marker, "hello"], {
    version: VERSION,
    platform: "linux",
    arch: "x64",
    cacheDir: path.join(directory, "cache"),
    fetchImpl: fixtureFetch({ binary, checksums, urls }),
  });
  assert.equal(result.status, 0);
  assert.deepEqual(urls, [
    `https://github.com/Lunoriy/hddctl/releases/download/v${VERSION}/SHA256SUMS`,
    `https://github.com/Lunoriy/hddctl/releases/download/v${VERSION}/${ASSET}`,
  ]);
  assert.match(fs.readFileSync(marker, "utf8"), /hello/);
});

test("checksum mismatch refuses and does not run or cache the binary", async (t) => {
  const directory = tempDir(t);
  const marker = path.join(directory, "marker.txt");
  const binary = Buffer.from(fixtureBinary());
  const urls = [];
  const checksums = `${"0".repeat(64)}  ${ASSET}\n`;
  await assert.rejects(
    launcher.run([marker], {
      version: VERSION,
      platform: "linux",
      arch: "x64",
      cacheDir: path.join(directory, "cache"),
      fetchImpl: fixtureFetch({ binary, checksums, urls }),
    }),
    /SHA-256 mismatch for hddctl-x86_64-unknown-linux-gnu in release v9\.9\.9/,
  );
  assert.equal(fs.existsSync(marker), false);
  assert.equal(
    fs.existsSync(path.join(directory, "cache", `v${VERSION}`, ASSET)),
    false,
  );
});

test("missing SHA256SUMS entry refuses", async (t) => {
  const directory = tempDir(t);
  const marker = path.join(directory, "marker.txt");
  const binary = Buffer.from(fixtureBinary());
  const otherAsset = "hddctl-aarch64-unknown-linux-gnu";
  const checksums = `${sha256(binary)}  ${otherAsset}\n`;
  await assert.rejects(
    launcher.run([marker], {
      version: VERSION,
      platform: "linux",
      arch: "x64",
      cacheDir: path.join(directory, "cache"),
      fetchImpl: fixtureFetch({ binary, checksums, urls: [] }),
    }),
    /SHA256SUMS for release v9\.9\.9 has no entry for hddctl-x86_64-unknown-linux-gnu/,
  );
  assert.equal(fs.existsSync(marker), false);
});

test("wrong platform errors clearly before any fetch", async (t) => {
  const directory = tempDir(t);
  const urls = [];
  await assert.rejects(
    launcher.run([], {
      version: VERSION,
      platform: "darwin",
      arch: "x64",
      cacheDir: path.join(directory, "cache"),
      fetchImpl: async (url) => {
        urls.push(url);
        return responseFor("", 500);
      },
    }),
    /unsupported platform darwin\/x64; prebuilt binaries are available for linux\/x64 and linux\/arm64/,
  );
  assert.deepEqual(urls, []);
});

test("missing release version errors clearly", async (t) => {
  const directory = tempDir(t);
  const urls = [];
  await assert.rejects(
    launcher.run([], {
      version: VERSION,
      platform: "linux",
      arch: "x64",
      cacheDir: path.join(directory, "cache"),
      fetchImpl: async (url) => {
        urls.push(url);
        return responseFor("", 404);
      },
    }),
    /could not download SHA256SUMS for v9\.9\.9 from https:\/\/github\.com\/Lunoriy\/hddctl\/releases\/download\/v9\.9\.9\/SHA256SUMS: HTTP 404/,
  );
  assert.deepEqual(urls, [
    `https://github.com/Lunoriy/hddctl/releases/download/v${VERSION}/SHA256SUMS`,
  ]);
});
