import { createHash } from "node:crypto";
import { createWriteStream } from "node:fs";
import { mkdir, rename, rm, stat } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { pipeline } from "node:stream/promises";
import { Readable } from "node:stream";

const MODEL_URL = "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/ggml-base.en.bin";
const MODEL_SHA256 = "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002";
const MODEL_SIZE_BYTES = 147_964_211;
const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const modelPath = resolve(repoRoot, "apps/desktop/src-tauri/resources/models/ggml-base.en.bin");
const partPath = `${modelPath}.part`;

async function isValidModel(path) {
  try {
    const metadata = await stat(path);
    if (metadata.size !== MODEL_SIZE_BYTES) return false;
    const hash = createHash("sha256");
    const { createReadStream } = await import("node:fs");
    for await (const chunk of createReadStream(path)) hash.update(chunk);
    return hash.digest("hex") === MODEL_SHA256;
  } catch {
    return false;
  }
}

async function fileFingerprint(path) {
  const metadata = await stat(path);
  const hash = createHash("sha256");
  const { createReadStream } = await import("node:fs");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return { size: metadata.size, sha256: hash.digest("hex") };
}

await mkdir(dirname(modelPath), { recursive: true });
if (await isValidModel(modelPath)) {
  console.log("Verified bundled Whisper model is already present.");
  process.exit(0);
}

console.log("Downloading the Whisper model for the installer (~148 MB)…");
const response = await fetch(MODEL_URL, { redirect: "follow" });
if (!response.ok || !response.body) {
  throw new Error(`Model download failed: HTTP ${response.status} ${response.statusText}`);
}

try {
  await pipeline(Readable.fromWeb(response.body), createWriteStream(partPath));
  if (!(await isValidModel(partPath))) {
    const actual = await fileFingerprint(partPath);
    throw new Error(`Downloaded Whisper model failed verification (size ${actual.size}; SHA-256 ${actual.sha256}).`);
  }
  await rm(modelPath, { force: true });
  await rename(partPath, modelPath);
  console.log("Whisper model verified and ready to bundle.");
} catch (error) {
  await rm(partPath, { force: true });
  throw error;
}
