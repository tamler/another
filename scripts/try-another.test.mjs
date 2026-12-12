// Tests for try-another.mjs: run with `node --test scripts/try-another.test.mjs`.
// Set ANOTHER_BIN to a built `another` executable to also run the real handoff.

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { chmod, copyFile, mkdir, mkdtemp, readdir, rm, writeFile } from 'node:fs/promises';

const script = fileURLToPath(new URL('./try-another.mjs', import.meta.url));
const posixOnly = { skip: process.platform === 'win32' ? 'POSIX executables only' : false };
const success = 'Handoff verified. Both agents received the expected message.';
const issuePointer = 'To report what happened, open https://github.com/tamler/another/issues/new?title=Tester%20feedback';
const feedbackScriptPointer = 'To report what happened, run node tester-feedback.mjs --run';
const damaged = /is incomplete or damaged[\s\S]*\.sha256/;

// Every run ends with the feedback pointer on stdout, after anything else the script printed.
function assertEndsWithPointer(result, pointer = issuePointer) {
  const lines = result.stdout.split('\n').filter((line) => line !== '');
  assert.equal(lines.at(-1), pointer, result.stdout);
  assert.equal(lines.filter((line) => line.startsWith('To report what happened')).length, 1, result.stdout);
  assert.ok(!result.stderr.includes('To report what happened'), 'the first stderr line stays the failure');
}

// An ELF header for this processor; `size` pads it with zeros.
function elfForThisComputer(size) {
  const machine = { x64: 62, arm64: 183 }[process.arch];
  const file = Buffer.alloc(size);
  file.write('\x7fELF', 0, 'latin1');
  file[4] = 2; // 64-bit
  file[5] = 1; // little-endian
  file[6] = 1;
  file.writeUInt16LE(2, 16); // executable
  file.writeUInt16LE(machine, 18);
  return file;
}
const linuxElf = { skip: process.platform === 'linux' && ['x64', 'arm64'].includes(process.arch) ? false : 'Linux x64 or arm64 only' };
const archiveSuffix = {
  'darwin-arm64': 'aarch64-apple-darwin.tar.gz',
  'darwin-x64': 'x86_64-apple-darwin.tar.gz',
  'linux-x64': 'x86_64-unknown-linux-musl.tar.gz',
  'linux-arm64': 'aarch64-unknown-linux-musl.tar.gz',
}[`${process.platform}-${process.arch}`];

// A stand-in for `another`: a shell wrapper that runs the given JavaScript with this Node.
function fakeAnother(source) {
  return `#!/bin/sh\nexec "${process.execPath}" -e '${source.replaceAll("'", "'\\''")}' -- "$@"\n`;
}

const fakeGrantConsumer = `
  const fs = require('node:fs');
  const path = require('node:path');
  const crypto = require('node:crypto');
  const args = process.argv.slice(1);
  const label = args[args.indexOf('--label') + 1];
  const ticketPath = process.env.ANOTHER_JOIN_GRANT_FILE;
  if (!ticketPath || !label || !fs.existsSync(ticketPath)) process.exit(1);
  const ticket = JSON.parse(fs.readFileSync(ticketPath));
  const recordPath = path.join(process.env.ANOTHER_HOME, 'join-grants', ticket.id);
  if (!/^[a-f0-9]{32}$/.test(ticket.id) || !fs.existsSync(recordPath)) process.exit(1);
  const record = JSON.parse(fs.readFileSync(recordPath));
  const digest = crypto.createHash('sha256').update(ticket.secret).digest('hex');
  if (record.name !== label || record.expires_at <= Date.now() || record.digest !== digest) process.exit(1);
  fs.unlinkSync(recordPath);
  fs.unlinkSync(ticketPath);
`;

const refusingAnother = fakeAnother(`
  ${fakeGrantConsumer}
  console.log(JSON.stringify({ protocol: 'another.adapter-stdio/1', actor: { id: label, name: label + '@x' } }));
  require('readline').createInterface({ input: process.stdin }).on('line', (line) => {
    const request = JSON.parse(line);
    console.log(JSON.stringify({ request_id: request.request_id, ok: false, error: {
      code: 'request_refused',
      message: 'destination actor is closed; start a new adapter process and use its current hello address',
    } }));
  });
`);

// Answers nothing and ignores the end of its input, like a hung process.
const silentAnother = fakeAnother(`${fakeGrantConsumer} process.stdin.resume(); setInterval(() => {}, 1000);`);

// Also ignores SIGTERM; it leaves by itself after 10 seconds so the test cleans up.
const stubbornAnother = fakeAnother(`
  ${fakeGrantConsumer}
  process.on('SIGTERM', () => {});
  process.stdin.resume();
  setTimeout(() => process.exit(0), 10_000);
`);

async function withFolder(binary, body, { feedbackScript = false } = {}) {
  const root = await mkdtemp(join(tmpdir(), 'try-another-test-'));
  try {
    const folder = join(root, 'extracted');
    const temp = join(root, 'tmp');
    await mkdir(folder);
    await mkdir(temp);
    await copyFile(script, join(folder, 'try-another.mjs'));
    if (feedbackScript) await writeFile(join(folder, 'tester-feedback.mjs'), '');
    if (binary) {
      const executable = join(folder, 'another');
      if (binary.copy) await copyFile(binary.copy, executable);
      else await writeFile(executable, binary.content);
      await chmod(executable, binary.mode ?? 0o755);
    }
    return await body({ root, folder, temp });
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

function run(folder, temp, { onStart } = {}) {
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [join(folder, 'try-another.mjs')], {
      cwd: folder,
      env: { ...process.env, TMPDIR: temp, TMP: temp, TEMP: temp },
      stdio: ['ignore', 'pipe', 'pipe'],
    });
    let stdout = '';
    let stderr = '';
    child.stdout.on('data', (chunk) => { stdout += chunk; });
    child.stderr.on('data', (chunk) => { stderr += chunk; });
    child.on('close', (code, signal) => resolve({ code, signal, stdout, stderr }));
    onStart?.(child);
  });
}

async function waitForEntries(directory) {
  for (let attempt = 0; attempt < 100; attempt += 1) {
    if ((await readdir(directory)).length > 0) return;
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
  throw new Error('try-another.mjs did not create its temporary folder');
}

function assertPlainFailure(result) {
  assert.equal(result.code, 1, result.stderr);
  assert.doesNotMatch(result.stdout, /Handoff verified/);
  assert.doesNotMatch(result.stderr, /node:internal|\n\s+at /, 'no Node.js stack trace');
  assertEndsWithPointer(result);
}

test('an unusable temporary folder is named with the way out', async () => {
  await withFolder({ content: silentAnother }, async ({ folder, root }) => {
    const result = await run(folder, join(root, 'missing'));
    assertPlainFailure(result);
    assert.match(result.stderr, /Could not create a temporary folder in .*missing/);
    assert.match(result.stderr, /TMPDIR/);
  });
});

test('a missing executable says to extract the whole archive', async () => {
  await withFolder(null, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /No Another executable next to try-another\.mjs/);
    assert.match(result.stderr, /Extract the whole archive/);
    assert.deepEqual(await readdir(temp), []);
  });
});

test('an executable without permission to run says how to fix it', posixOnly, async () => {
  await withFolder({ content: '#!/bin/sh\nexit 0\n', mode: 0o644 }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /is not executable/);
    assert.match(result.stderr, /chmod \+x/);
  });
});

test('an executable for another computer names the matching archive', { skip: posixOnly.skip || !archiveSuffix }, async () => {
  // An ELF header for no particular processor (e_machine 0) or, on macOS, any ELF file.
  const header = Buffer.alloc(64);
  header.write('\x7fELF', 0, 'latin1');
  await withFolder({ content: header }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /is built for a different computer/);
    assert.ok(result.stderr.includes(archiveSuffix), result.stderr);
  });
});

test('a truncated executable for this computer is named as an incomplete download', linuxElf, async () => {
  const header = elfForThisComputer(64);
  header.writeBigUInt64LE(4_096n, 0x28); // section headers start past the end of the file
  header.writeUInt16LE(64, 0x3a);
  header.writeUInt16LE(30, 0x3c);
  await withFolder({ content: header }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, damaged);
    assert.doesNotMatch(result.stderr, /Syntax error|different computer/);
    assert.deepEqual(await readdir(temp), []);
  });
});

test('a file that is neither a program nor a script is not run through the shell', posixOnly, async () => {
  await withFolder({ content: 'this is not a program (\n' }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, damaged);
    assert.doesNotMatch(result.stderr, /Syntax error/);
  });
});

test('a shell syntax error from a damaged executable names an incomplete download', linuxElf, async () => {
  // Large enough to pass the size check, but the system cannot run it, so the shell tries.
  await withFolder({ content: elfForThisComputer(2 * 1024 * 1024) }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, damaged);
    assert.doesNotMatch(result.stderr, /Syntax error/);
  });
});

test('a missing script interpreter is named instead of a missing executable', posixOnly, async () => {
  await withFolder({ content: '#!/no/such/another-interp\n' }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /\/no\/such\/another-interp/);
    assert.doesNotMatch(result.stderr, /No Another executable/);
  });
});

test('the pointer names tester-feedback.mjs when it is in the same folder', posixOnly, async () => {
  await withFolder({ content: refusingAnother }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assert.equal(result.code, 1, result.stderr);
    assertEndsWithPointer(result, feedbackScriptPointer);
  }, { feedbackScript: true });
});

test('what Another printed before exiting is shown', posixOnly, async () => {
  const content = '#!/bin/sh\necho "another: database error: database is locked" >&2\necho "hint: Another process is writing to the database; run the command again." >&2\nexit 1\n';
  await withFolder({ content }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /database is locked/);
    assert.match(result.stderr, /run the command again/);
    assert.deepEqual(await readdir(temp), []);
  });
});

test('a refused operation shows the reason Another gave', posixOnly, async () => {
  await withFolder({ content: refusingAnother }, async ({ folder, temp }) => {
    const result = await run(folder, temp);
    assertPlainFailure(result);
    assert.match(result.stderr, /Another refused the test send: destination actor is closed/);
  });
});

test('a second interrupt stops Another and still removes temporary files', posixOnly, async () => {
  await withFolder({ content: silentAnother }, async ({ folder, temp }) => {
    const started = Date.now();
    const result = await run(folder, temp, {
      async onStart(child) {
        await waitForEntries(temp);
        await new Promise((resolve) => setTimeout(resolve, 200));
        child.kill('SIGINT');
        await new Promise((resolve) => setTimeout(resolve, 200));
        child.kill('SIGINT');
      },
    });
    assertPlainFailure(result);
    assert.match(result.stderr, /Test interrupted\./);
    assert.ok(Date.now() - started < 4_000, 'stopped promptly after the second interrupt');
    assert.deepEqual(await readdir(temp), []);
  });
});

test('a second interrupt exits even when Another ignores the stop', posixOnly, async () => {
  await withFolder({ content: stubbornAnother }, async ({ folder, temp }) => {
    let interruptedAt;
    const result = await run(folder, temp, {
      async onStart(child) {
        await waitForEntries(temp);
        await new Promise((resolve) => setTimeout(resolve, 200));
        child.kill('SIGINT');
        await new Promise((resolve) => setTimeout(resolve, 200));
        interruptedAt = Date.now();
        child.kill('SIGINT');
      },
    });
    const exitedAfter = Date.now() - interruptedAt;
    assertPlainFailure(result);
    assert.match(result.stderr, /Test interrupted\./);
    assert.ok(exitedAfter < 4_000, `exited ${exitedAfter} ms after the second interrupt`);
    const pid = Number(result.stderr.match(/still running as process (\d+)/)?.[1]);
    assert.ok(pid > 0, result.stderr);
    assert.match(result.stderr, /temporary files were kept in/);
    // The stand-in leaves by itself; wait for it so nothing outlives the test.
    for (let attempt = 0; attempt < 150; attempt += 1) {
      try { process.kill(pid, 0); } catch { break; }
      await new Promise((resolve) => setTimeout(resolve, 100));
    }
  });
});

test('the packaged binary completes the handoff twice in a row', { skip: process.env.ANOTHER_BIN ? false : 'set ANOTHER_BIN to run' }, async () => {
  await withFolder({ copy: process.env.ANOTHER_BIN }, async ({ folder, temp }) => {
    for (const attempt of [1, 2]) {
      const result = await run(folder, temp);
      assert.equal(result.code, 0, `attempt ${attempt}: ${result.stderr}`);
      assert.ok(result.stdout.split('\n').includes(success), result.stdout);
      assertEndsWithPointer(result);
      assert.deepEqual(await readdir(temp), []);
    }
  });
});
