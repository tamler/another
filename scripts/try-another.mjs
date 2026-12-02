#!/usr/bin/env node

import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { delimiter, join } from 'node:path';
import { tmpdir } from 'node:os';
import { mkdtemp, mkdir, rm } from 'node:fs/promises';

const timeoutMs = 12_000;
const closeTimeoutMs = 5_000;
const workRoot = await mkdtemp(join(tmpdir(), 'another-try-'));
const anotherHome = join(workRoot, 'home');
const projectDirectory = join(workRoot, 'project');
const actorProcesses = [];
let interrupted = false;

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

function createActor(label) {
  const executable = join(
    fileURLToPath(new URL('.', import.meta.url)),
    process.platform === 'win32' ? 'another.exe' : 'another',
  );
  const child = spawn(executable, [
    '--home', anotherHome,
    'adapter', 'stdio', '--label', label,
  ], {
    cwd: projectDirectory,
    env: isolatedEnvironment(),
    stdio: ['pipe', 'pipe', 'ignore'],
    windowsHide: true,
  });
  const lines = createInterface({ input: child.stdout });
  const lineIterator = lines[Symbol.asyncIterator]();
  let childError = false;
  let childClosed = false;
  const closePromise = new Promise((resolveClose) => {
    child.once('close', (code, signal) => {
      childClosed = true;
      resolveClose({ code, signal });
    });
  });
  child.stdin.on('error', () => {});
  child.on('error', () => { childError = true; });

  const actor = {
    name: label,
    async readLine() {
      const { value, done } = await withTimeout(
        lineIterator.next(), timeoutMs, 'Another did not respond in time.',
      );
      if (done) {
        throw new Error(childError
          ? 'Could not start the adjacent Another executable.'
          : 'Another closed before returning a response.');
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
      if (response.request_id !== requestId || response.ok !== true) {
        throw new Error('Another refused a test operation.');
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
      if (!exit) throw new Error('Another is still running. Its temporary files were kept.');
      if (exit.code !== 0) throw new Error('Another exited before completing its test.');
    },
    stop() {
      child.stdin.end();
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
  if (Number(process.versions.node.split('.')[0]) < 18) {
    throw new Error('Node.js 18 or newer is required for this test.');
  }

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

for (const signal of ['SIGINT', 'SIGTERM']) {
  process.once(signal, () => {
    interrupted = true;
    for (const actor of actorProcesses) actor.stop();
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
if (interrupted) failure ??= 'Test interrupted.';

if (processesClosed) {
  try {
    await rm(workRoot, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
  } catch {
    failure ??= 'Test could not remove its temporary files.';
  }
}

if (failure) {
  process.stderr.write(`${failure}\n`);
  process.exitCode = 1;
} else {
  process.stdout.write('Handoff verified. Both agents received the expected message.\n');
}
