#!/usr/bin/env node

import { spawn } from 'node:child_process';
import { createHash, randomBytes, randomUUID } from 'node:crypto';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { delimiter, join } from 'node:path';
import { tmpdir } from 'node:os';
import { constants, existsSync } from 'node:fs';
import { access, chmod, mkdtemp, mkdir, open, rm } from 'node:fs/promises';

const timeoutMs = 12_000;
const closeTimeoutMs = 5_000;
const forceExitMs = 2_000;
const stderrLimit = 4_096;
// A real Another executable is several megabytes; a smaller one is a partial download.
const minimumExecutableSize = 1024 * 1024;
const folder = fileURLToPath(new URL('.', import.meta.url));
const executable = join(folder, process.platform === 'win32' ? 'another.exe' : 'another');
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
// The release archive is one flat folder; point only at what is in it, or at the web.
const feedbackPointer = existsSync(join(folder, 'tester-feedback.mjs'))
  ? 'To report what happened, run node tester-feedback.mjs --run'
  : 'To report what happened, open https://github.com/tamler/another/issues/new?title=Tester%20feedback';
const actorProcesses = [];
let interrupted = false;
let interruptCount = 0;
let rejectInterruption;
const interruption = new Promise((_, reject) => { rejectInterruption = reject; });
interruption.catch(() => {});
let executableIsScript = false;
let scriptInterpreter;
let finishing = false;

// Prints the outcome and the pointer, then exits: open adapter pipes would otherwise keep
// Node running. Waits for each write, because a pipe can be asynchronous.
async function finish(failure) {
  if (finishing) return;
  finishing = true;
  if (failure) await new Promise((resolve) => process.stderr.write(`${failure}\n`, resolve));
  else await new Promise((resolve) => process.stdout.write('Handoff verified. Both agents received the expected message.\n', resolve));
  await new Promise((resolve) => process.stdout.write(`${feedbackPointer}\n`, resolve));
  process.exit(failure ? 1 : 0);
}

function printable(text) {
  return text.replace(/[^\n\t\x20-\x7e -￿]/g, ' ').trim();
}

function damagedExecutable() {
  return `${executable} is incomplete or damaged, so it could not run.\n` +
    'Download the archive again, check it against its .sha256 file, and extract it again.';
}

// Where the header says the program and section tables end. A file shorter than that
// was cut off.
function headerTablesEnd(header, elf, machO) {
  if (elf && header[4] === 2 && header[5] === 1) {
    const programs = header.readBigUInt64LE(0x20) + BigInt(header.readUInt16LE(0x36) * header.readUInt16LE(0x38));
    const sections = header.readBigUInt64LE(0x28) + BigInt(header.readUInt16LE(0x3a) * header.readUInt16LE(0x3c));
    return programs > sections ? programs : sections;
  }
  if (machO) return 32n + BigInt(header.readUInt32LE(20));
  return 0n;
}

// Reads the executable's header before it runs. A file the system cannot run would
// otherwise be handed to /bin/sh, which reports a confusing syntax error.
async function inspectExecutable() {
  if (process.platform === 'win32') return undefined;
  const header = Buffer.alloc(256);
  let bytesRead;
  let size;
  let file;
  try {
    file = await open(executable, 'r');
    size = (await file.stat()).size;
    ({ bytesRead } = await file.read(header, 0, header.length, 0));
  } catch {
    return undefined;
  } finally {
    await file?.close();
  }
  if (header.toString('latin1', 0, 2) === '#!') {
    executableIsScript = true;
    scriptInterpreter = printable(header.toString('latin1', 2, bytesRead).split('\n')[0]).split(/\s+/)[0];
    return undefined;
  }
  if (bytesRead < 64) return damagedExecutable();
  const elf = header.readUInt32BE(0) === 0x7f454c46;
  const machO = header.readUInt32LE(0) === 0xfeedfacf;
  const universal = header.readUInt32BE(0) === 0xcafebabe;
  const windows = header.readUInt16BE(0) === 0x4d5a;
  if (!elf && !machO && !universal && !windows) return damagedExecutable();
  if (builtForAnotherComputer(header, elf, machO, universal)) {
    return `${executable} is built for a different computer, so it could not run on this computer.\n${archiveAdvice}`;
  }
  if (size < minimumExecutableSize || BigInt(size) < headerTablesEnd(header, elf, machO)) {
    return damagedExecutable();
  }
  return undefined;
}

// The header names the operating system and processor the executable was built for.
function builtForAnotherComputer(header, elf, machO, universal) {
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
  return inspectExecutable();
}

if (Number(process.versions.node.split('.')[0]) < 18) {
  await finish('Node.js 18 or newer is required for this test.');
}
const executableProblem = await checkExecutable();
if (executableProblem) await finish(executableProblem);

let workRoot;
try {
  workRoot = await mkdtemp(join(tmpdir(), 'another-try-'));
} catch (error) {
  const advice = process.platform === 'win32'
    ? 'Set TEMP to a folder you can write to, for example $env:TEMP = "$PWD" in PowerShell, and run node try-another.mjs again.'
    : 'Set TMPDIR to a folder you can write to and run it again, for example: TMPDIR="$PWD" node try-another.mjs';
  await finish(`Could not create a temporary folder in ${tmpdir()} (${error?.code ?? 'unknown error'}).\n${advice}`);
}
const anotherHome = join(workRoot, 'home');
const projectDirectory = join(workRoot, 'project');

function isolatedEnvironment(joinGrant) {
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
    ANOTHER_HOME: anotherHome,
  };
  if (joinGrant) environment.ANOTHER_JOIN_GRANT_FILE = joinGrant;

  for (const name of ['SystemRoot', 'WINDIR', 'ComSpec', 'PATHEXT']) {
    if (process.env[name]) environment[name] = process.env[name];
  }

  return environment;
}

async function issueScratchJoinGrant(label) {
  const directory = join(anotherHome, 'join-grants');
  await mkdir(directory, { recursive: true, mode: 0o700 });
  if (process.platform !== 'win32') await chmod(directory, 0o700);
  const id = randomBytes(16).toString('hex');
  const secret = randomBytes(32).toString('hex');
  const ticketPath = join(directory, `${id}.ticket`);
  const recordPath = join(directory, id);
  const digest = createHash('sha256').update(secret).digest('hex');
  const writePrivate = async (path, value) => {
    const file = await open(path, 'wx', 0o600);
    try {
      await file.writeFile(JSON.stringify(value));
      await file.sync();
    } finally {
      await file.close();
    }
  };
  await writePrivate(ticketPath, { id, secret });
  try {
    await writePrivate(recordPath, { name: label, expires_at: Date.now() + 600_000, digest });
  } catch (error) {
    await rm(ticketPath, { force: true });
    throw error;
  }
  return ticketPath;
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
  if (error?.code === 'ENOENT') {
    if (!existsSync(executable)) return missingExecutable();
    // The file is there; the program the system needs to start it is not.
    if (scriptInterpreter) {
      return `${executable} could not start because ${scriptInterpreter}, named on its first line, is missing.\n` +
        'The archive contains the Another program itself. Extract the whole archive again and run try-another.mjs from the extracted folder.';
    }
    return `${executable} could not start because a system file it needs is missing.\n${archiveAdvice}`;
  }
  if (error?.code === 'EACCES') return notExecutable();
  return `Could not start ${executable} (${error?.code ?? 'unknown error'}).\n${archiveAdvice}`;
}

function createActor(label, joinGrant) {
  const child = spawn(executable, [
    '--home', anotherHome,
    'adapter', 'stdio', '--label', label,
  ], {
    cwd: projectDirectory,
    env: isolatedEnvironment(joinGrant),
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
      // The system could not run the file and /bin/sh tried it as a script instead.
      if (!executableIsScript && stderrText.startsWith(`${executable}:`) &&
        /syntax error|exec format error|cannot execute/i.test(stderrText)) {
        return damagedExecutable();
      }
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
    pid: child.pid,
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
  if (process.platform !== 'win32') await chmod(anotherHome, 0o700);
  const leftGrant = await issueScratchJoinGrant('tester-left');
  const left = createActor('tester-left', leftGrant);
  const leftHelloLine = await left.readLine();
  const leftHello = parseProtocolLine(leftHelloLine);
  requireCondition(
    leftHello.protocol === 'another.adapter-stdio/1' &&
    typeof leftHello.actor?.id === 'string' &&
    typeof leftHello.actor?.name === 'string',
    'The first Another adapter did not identify its actor.',
  );
  const rightGrant = await issueScratchJoinGrant('tester-right');
  const right = createActor('tester-right', rightGrant);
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

// Leaves without waiting further for adapters that ignored the stop, naming them.
async function forceExit() {
  const running = actorProcesses.filter((actor) => !actor.hasClosed()).map((actor) => actor.pid);
  if (running.length === 0) {
    await rm(workRoot, { recursive: true, force: true }).catch(() => {});
    await finish('Test interrupted.');
  }
  await finish(`Test interrupted.\nAnother is still running as process ${running.join(', ')}. ` +
    `Its temporary files were kept in ${workRoot}.`);
}

// The first interrupt asks each adapter to finish; a second one stops them and exits
// within a few seconds even if they ignore it; a third exits at once. The temporary
// files are removed once the adapters have exited.
for (const signal of ['SIGINT', 'SIGTERM']) {
  process.on(signal, () => {
    interrupted = true;
    interruptCount += 1;
    rejectInterruption(new Error('Test interrupted.'));
    for (const actor of actorProcesses) {
      if (interruptCount > 1) actor.terminate();
      else actor.stop();
    }
    if (interruptCount === 2) setTimeout(forceExit, forceExitMs);
    if (interruptCount > 2) forceExit();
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

await finish(failure);
