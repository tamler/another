#!/usr/bin/env node

import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { delimiter, join } from 'node:path';
import { tmpdir } from 'node:os';
import { constants } from 'node:fs';
import { access, mkdtemp, mkdir, open, rm } from 'node:fs/promises';

const timeoutMs = 12_000;
const closeTimeoutMs = 5_000;
const stderrLimit = 4_096;
const executable = join(
  fileURLToPath(new URL('.', import.meta.url)),
  process.platform === 'win32' ? 'another.exe' : 'another',
);
const archiveSuffix = {
  'darwin-arm64': 'aarch64-apple-darwin.tar.gz',
  'darwin-x64': 'x86_64-apple-darwin.tar.gz',
  'linux-x64': 'x86_64-unknown-linux-musl.tar.gz',
  'linux-arm64': 'aarch64-unknown-linux-musl.tar.gz',
  'win32-x64': 'x86_64-pc-windows-msvc.zip',
}[`${process.platform}-${process.arch}`];
const archiveAdvice = archiveSuffix
  ? `This computer needs the archive whose name ends with ${archiveSuffix}. Download it with its .sha256 file and try again.`
  : `There is no Another archive for this computer (${process.platform} ${process.arch}).`;
// Printed last on stdout after every run, so the first stderr line stays the failure.
const feedbackPointer = 'To report what happened, see docs/FEEDBACK.md and run node tester-feedback.mjs --run';
const actorProcesses = [];
let interrupted = false;
let interruptCount = 0;
let rejectInterruption;
const interruption = new Promise((_, reject) => { rejectInterruption = reject; });
interruption.catch(() => {});

// Waits for stdout to take the pointer: a pipe can be asynchronous, and exit would drop it.
async function exitBeforeStart(message) {
  process.stderr.write(`${message}\n`);
  await new Promise((resolve) => process.stdout.write(`${feedbackPointer}\n`, resolve));
  process.exit(1);
}

function printable(text) {
  return text.replace(/[^\n\t\x20-\x7e -￿]/g, ' ').trim();
}

// The executable's header names the operating system and processor it was built for.
// Scripts and formats not recognised here are left for the system to judge.
async function builtForAnotherComputer() {
  if (process.platform === 'win32') return false;
  const header = Buffer.alloc(20);
  let file;
  try {
    file = await open(executable, 'r');
    const { bytesRead } = await file.read(header, 0, header.length, 0);
    if (bytesRead < header.length) return false;
  } catch {
    return false;
  } finally {
    await file?.close();
  }
  const elf = header.readUInt32BE(0) === 0x7f454c46;
  const machO = header.readUInt32LE(0) === 0xfeedfacf;
  const universal = header.readUInt32BE(0) === 0xcafebabe;
  const windows = header.readUInt16BE(0) === 0x4d5a;
  if (!elf && !machO && !universal && !windows) return false;
  if (process.platform === 'linux') {
    const machine = { x64: 62, arm64: 183 }[process.arch];
    return !elf || (machine !== undefined && header.readUInt16LE(18) !== machine);
  }
  if (process.platform === 'darwin') {
    if (universal) return false;
    if (!machO) return true;
    const cpu = header.readUInt32LE(4);
    // Apple Silicon runs Intel builds through Rosetta.
    if (process.arch === 'arm64') return cpu !== 0x0100000c && cpu !== 0x01000007;
    return process.arch === 'x64' && cpu !== 0x01000007;
  }
  return false;
}

function missingExecutable() {
  return `No Another executable next to try-another.mjs (looked for ${executable}).\n` +
    'Extract the whole archive and run try-another.mjs from the extracted folder.';
}

function notExecutable() {
  return `${executable} is not executable.\nRun chmod +x "${executable}" and try again.`;
}

async function checkExecutable() {
  try {
    await access(executable, constants.F_OK);
  } catch {
    return missingExecutable();
  }
  if (process.platform !== 'win32') {
    try {
      await access(executable, constants.X_OK);
    } catch {
      return notExecutable();
    }
  }
  if (await builtForAnotherComputer()) {
    return `${executable} is built for a different computer, so it could not run on this computer.\n${archiveAdvice}`;
  }
  return undefined;
}

if (Number(process.versions.node.split('.')[0]) < 18) {
  await exitBeforeStart('Node.js 18 or newer is required for this test.');
}
const executableProblem = await checkExecutable();
if (executableProblem) await exitBeforeStart(executableProblem);

let workRoot;
try {
  workRoot = await mkdtemp(join(tmpdir(), 'another-try-'));
} catch (error) {
  const advice = process.platform === 'win32'
    ? 'Set TEMP to a folder you can write to, for example $env:TEMP = "$PWD" in PowerShell, and run node try-another.mjs again.'
    : 'Set TMPDIR to a folder you can write to and run it again, for example: TMPDIR="$PWD" node try-another.mjs';
  await exitBeforeStart(`Could not create a temporary folder in ${tmpdir()} (${error?.code ?? 'unknown error'}).\n${advice}`);
}
const anotherHome = join(workRoot, 'home');
const projectDirectory = join(workRoot, 'project');

function isolatedEnvironment() {
  const environment = {
    PATH: process.env.PATH || delimiter,
    LANG: 'C',
    LC_ALL: 'C',
    HOME: anotherHome,
    USERPROFILE: anotherHome,
    APPDATA: join(anotherHome, 'AppData', 'Roaming'),
    LOCALAPPDATA: join(anotherHome, 'AppData', 'Local'),
    XDG_CONFIG_HOME: join(anotherHome, '.config'),
    XDG_DATA_HOME: join(anotherHome, '.local', 'share'),
    XDG_CACHE_HOME: join(anotherHome, '.cache'),
    XDG_STATE_HOME: join(anotherHome, '.local', 'state'),
    TMPDIR: workRoot,
    TMP: workRoot,
    TEMP: workRoot,
  };

  for (const name of ['SystemRoot', 'WINDIR', 'ComSpec', 'PATHEXT']) {
    if (process.env[name]) environment[name] = process.env[name];
  }

  return environment;
}

function withTimeout(promise, duration, message) {
  let timer;
  return Promise.race([
    promise,
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(message)), duration);
    }),
  ]).finally(() => clearTimeout(timer));
}

function describeSpawnError(error) {
  if (error?.code === 'ENOENT') return missingExecutable();
  if (error?.code === 'EACCES') return notExecutable();
  return `Could not start ${executable} (${error?.code ?? 'unknown error'}).\n${archiveAdvice}`;
}

function createActor(label) {
  const child = spawn(executable, [
    '--home', anotherHome,
    'adapter', 'stdio', '--label', label,
  ], {
    cwd: projectDirectory,
    env: isolatedEnvironment(),
    stdio: ['pipe', 'pipe', 'pipe'],
    windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout });
  const lineIterator = lines[Symbol.asyncIterator]();
  let spawnError;
  let childClosed = false;
  let stderrText = '';
  const closePromise = new Promise((resolveClose) => {
    child.once('close', (code, signal) => {
      childClosed = true;
      resolveClose({ code, signal });
    });
  });
  child.stdin.on('error', () => {});
  child.stderr.setEncoding('utf8');
  child.stderr.on('data', (chunk) => {
    if (stderrText.length < stderrLimit) stderrText = (stderrText + chunk).slice(0, stderrLimit);
  });
  child.on('error', (error) => { spawnError = error; });

  function anotherSaid() {
    const said = printable(stderrText).split('\n').slice(0, 8).map((line) => `  ${line}`).join('\n');
    return said ? `\nAnother said:\n${said}` : '';
  }

  function describeExit(exit) {
    if (spawnError) return describeSpawnError(spawnError);
    if (exit?.signal) {
      const gatekeeper = process.platform === 'darwin' && exit.signal === 'SIGKILL'
        ? '\nIf macOS showed a warning about this program, record its exact text and stop there.'
        : '';
      return `Another was stopped by ${exit.signal} before it finished.${anotherSaid()}${gatekeeper}`;
    }
    if (exit && exit.code !== 0) {
      return `Another exited with status ${exit.code} before it finished.${anotherSaid()}`;
    }
    return `Another closed before returning a response.${anotherSaid()}`;
  }

  const actor = {
    name: label,
    async readLine() {
      const { value, done } = await withTimeout(
        Promise.race([lineIterator.next(), interruption]),
        timeoutMs,
        'Another did not respond in time.',
      );
      if (done) {
        const exit = await withTimeout(closePromise, closeTimeoutMs, 'closing').catch(() => null);
        throw new Error(describeExit(exit));
      }
      return value;
    },
    async request(requestId, operation) {
      const request = JSON.stringify({
        major: 1,
        minor: 0,
        request_id: requestId,
        operation,
      });
      if (!child.stdin.writable) throw new Error('Another adapter input closed early.');
      child.stdin.write(`${request}\n`);
      const response = parseProtocolLine(await this.readLine());
      if (response.request_id !== requestId) {
        throw new Error('Another answered a different request than the one sent.');
      }
      if (response.ok !== true) {
        const reason = typeof response.error?.message === 'string'
          ? printable(response.error.message)
          : 'no reason given';
        throw new Error(`Another refused the test ${operation.op}: ${reason}`);
      }
      return response;
    },
    async close() {
      if (!child.stdin.destroyed && child.stdin.writable) child.stdin.end();
      let exit = await withTimeout(
        closePromise, closeTimeoutMs, 'Another did not exit after stdin closed.',
      ).catch(() => null);
      if (!exit && !childClosed) {
        child.kill('SIGTERM');
        exit = await withTimeout(
          closePromise, closeTimeoutMs, 'Another is still running after a graceful stop was requested.',
        ).catch(() => null);
      }
      lines.close();
      if (!exit) throw new Error('Another is still running after a stop was requested.');
      if (exit.code !== 0) throw new Error(describeExit(exit));
    },
    stop() {
      child.stdin.end();
    },
    terminate() {
      if (!childClosed) child.kill('SIGTERM');
    },
    hasClosed() {
      return childClosed;
    },
  };

  actorProcesses.push(actor);
  return actor;
}

function requireCondition(condition, reason = 'Message verification failed.') {
  if (!condition) throw new Error(reason);
}

function parseProtocolLine(line) {
  try {
    return JSON.parse(line);
  } catch {
    throw new Error('Another returned invalid protocol data.');
  }
}

async function verifyDelivery(sender, recipient, direction, body) {
  const requestId = `${direction}-${randomUUID()}`;
  const sent = await sender.request(requestId, {
    op: 'send',
    to: recipient.name,
    subject: 'Another tester handoff',
    body,
  });
  const messageId = sent.result?.result?.projection?.message_id;
  requireCondition(typeof messageId === 'string' && messageId.length > 0, 'Another did not return a message ID.');

  const inbox = await recipient.request(`${requestId}-inbox`, { op: 'inbox', limit: 10 });
  const messages = inbox.result?.messages;
  requireCondition(
    inbox.result?.agent === recipient.name && Array.isArray(messages) && messages.length === 1,
    'The recipient inbox did not contain exactly the expected test message.',
  );
  const message = messages[0];
  requireCondition(
    message.message_id === messageId &&
    message.from === sender.name &&
    message.role === 'to' &&
    Array.isArray(message.to) &&
    message.to.includes(recipient.name) &&
    message.subject === 'Another tester handoff' &&
    message.body === body,
    'The delivered message did not match its sender, recipient, ID, and body.',
  );
}

async function closeActors() {
  let failure;
  for (const actor of actorProcesses) {
    try {
      await actor.close();
    } catch (error) {
      failure ??= error instanceof Error ? error.message : 'Could not close an adapter process.';
    }
  }
  return failure;
}

async function main() {
  await mkdir(anotherHome, { recursive: true });
  await mkdir(projectDirectory, { recursive: true });
  const left = createActor('tester-left');
  const leftHelloLine = await left.readLine();
  const leftHello = parseProtocolLine(leftHelloLine);
  requireCondition(
    leftHello.protocol === 'another.adapter-stdio/1' &&
    typeof leftHello.actor?.id === 'string' &&
    typeof leftHello.actor?.name === 'string',
    'The first Another adapter did not identify its actor.',
  );
  const right = createActor('tester-right');
  const rightHelloLine = await right.readLine();
  const rightHello = parseProtocolLine(rightHelloLine);
  requireCondition(
    rightHello.protocol === 'another.adapter-stdio/1' &&
    typeof rightHello.actor?.id === 'string' &&
    typeof rightHello.actor?.name === 'string' &&
    leftHello.actor.name !== rightHello.actor.name &&
    leftHello.actor.id !== rightHello.actor.id,
    'The two Another adapters did not create distinct actors.',
  );
  left.name = leftHello.actor.name;
  right.name = rightHello.actor.name;

  const sample = 'sample 42';
  const writerMessage = `Please check ${sample}.`;
  const reviewerMessage = `Reviewed ${sample}.`;
  await verifyDelivery(left, right, 'left-to-right', writerMessage);
  process.stdout.write(`Writer → reviewer: ${writerMessage}\n`);
  await verifyDelivery(right, left, 'right-to-left', reviewerMessage);
  process.stdout.write(`Reviewer → writer: ${reviewerMessage}\n`);
}

// The first interrupt asks each adapter to finish; another one stops them now.
// Either way the temporary files are removed once the adapters have exited.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    interrupted = true;
    interruptCount += 1;
    rejectInterruption(new Error('Test interrupted.'));
    for (const actor of actorProcesses) {
      if (interruptCount > 1) actor.terminate();
      else actor.stop();
    }
  });
}

let failure;
try {
  await main();
} catch (error) {
  failure = interrupted
    ? 'Test interrupted.'
    : error instanceof Error ? error.message : 'Test could not verify the handoff.';
}

let processesClosed = true;
const cleanupFailure = await closeActors();
failure ??= cleanupFailure;
processesClosed = actorProcesses.every((actor) => actor.hasClosed());
if (interrupted) failure = 'Test interrupted.';

if (processesClosed) {
  try {
    await rm(workRoot, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  } catch {
    failure ??= `Test could not remove its temporary files in ${workRoot}.`;
  }
} else {
  failure = `${failure ?? 'Another is still running.'}\nIts temporary files were kept in ${workRoot}.`;
}

if (failure) {
  process.stderr.write(`${failure}\n`);
  process.exitCode = 1;
} else {
  process.stdout.write('Handoff verified. Both agents received the expected message.\n');
}
process.stdout.write(`${feedbackPointer}\n`);
