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
const feedbackPointer = 'To report what happened, see docs/FEEDBACK.md and run node tester-feedback.mjs --run';

// Every run ends with the feedback pointer on stdout, after anything else the script printed.
function assertEndsWithPointer(result) {
  const lines = result.stdout.split('\n').filter((line) => line !== '');
  assert.equal(lines.at(-1), feedbackPointer, result.stdout);
  assert.equal(lines.filter((line) => line === feedbackPointer).length, 1, result.stdout);
  assert.ok(!result.stderr.includes(feedbackPointer), 'the first stderr line stays the failure');
}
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

const refusingAnother = fakeAnother(`
  const label = process.argv[process.argv.indexOf('--label') + 1];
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
const silentAnother = fakeAnother('process.stdin.resume(); setInterval(() => {}, 1000);');

async function withFolder(binary, body) {
  const root = await mkdtemp(join(tmpdir(), 'try-another-test-'));
  try {
    const folder = join(root, 'extracted');
    const temp = join(root, 'tmp');
    await mkdir(folder);
    await mkdir(temp);
    await copyFile(script, join(folder, 'try-another.mjs'));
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
