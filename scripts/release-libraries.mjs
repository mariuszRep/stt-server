/**
 * The DLLs that must sit beside stt-server.exe on Windows (llama.cpp, plus the Visual C++
 * runtime it uses), and the `libraries.sha256` file that lists them. Every candidate and
 * release carries each DLL as its own asset plus that file, one `<sha256> *<name>` line per
 * DLL in this order. Shared by create-local-candidate.mjs and promote-local-candidate.mjs;
 * the cloud workflows follow the same contract.
 */
import { createHash } from 'node:crypto';
import { copyFileSync, existsSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

export const LIBRARIES = [
  'ggml.dll', 'ggml-base.dll', 'ggml-cpu.dll', 'ggml-vulkan.dll',
  'llama.dll', 'llama-common.dll', 'mtmd.dll',
  'MSVCP140.dll', 'VCRUNTIME140.dll', 'VCRUNTIME140_1.dll',
];
export const LIBRARIES_FILE = 'libraries.sha256';

export function sha256File(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex');
}

/** Copies the DLLs from `fromDir` into `toDir` and writes libraries.sha256 there. Returns the paths to upload. */
export function stageLibraries(fromDir, toDir) {
  const missing = LIBRARIES.filter((name) => !existsSync(join(fromDir, name)));
  if (missing.length) {
    throw new Error(`Not beside stt-server.exe in ${fromDir}: ${missing.join(', ')}`);
  }
  for (const name of LIBRARIES) copyFileSync(join(fromDir, name), join(toDir, name));
  writeFileSync(
    join(toDir, LIBRARIES_FILE),
    LIBRARIES.map((name) => `${sha256File(join(toDir, name))} *${name}\n`).join(''),
  );
  return [...LIBRARIES, LIBRARIES_FILE].map((name) => join(toDir, name));
}

/** Checks `dir` holds libraries.sha256 listing exactly LIBRARIES, with matching files. Returns the paths to upload. */
export function verifyLibraries(dir) {
  const listPath = join(dir, LIBRARIES_FILE);
  if (!existsSync(listPath)) throw new Error(`The candidate has no ${LIBRARIES_FILE}`);
  const lines = readFileSync(listPath, 'utf8').split(/\r?\n/).filter(Boolean);
  const entries = lines.map((line) => /^([0-9a-f]{64}) \*(.+)$/.exec(line)?.slice(1));
  if (entries.some((entry) => !entry) || entries.map(([, name]) => name).join('|') !== LIBRARIES.join('|')) {
    throw new Error(`${LIBRARIES_FILE} does not list exactly: ${LIBRARIES.join(', ')}`);
  }
  for (const [expected, name] of entries) {
    if (!existsSync(join(dir, name))) throw new Error(`The candidate lacks ${name}`);
    const actual = sha256File(join(dir, name));
    if (actual !== expected) throw new Error(`Checksum mismatch for ${name}: ${LIBRARIES_FILE} says ${expected}, file is ${actual}.`);
  }
  return [...LIBRARIES, LIBRARIES_FILE].map((name) => join(dir, name));
}
