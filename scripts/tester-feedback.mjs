#!/usr/bin/env node

// Builds a tester feedback report for Another and prints it as Markdown.
// It reads no mailbox, transcript, project file or environment value, and it
// never uses the network. Personal details are replaced before printing.

import { execFile, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, realpathSync } from 'node:fs';
import { readFile, writeFile } from 'node:fs/promises';
import { arch, homedir, hostname, release, tmpdir, type, userInfo } from 'node:os';
import { basename, dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath, pathToFileURL } from 'node:url';

export const ISSUE_LINK = 'https://github.com/tamler/another/issues/new?title=Tester%20feedback';
const SUCCESS_LINE = 'Handoff verified. Both agents received the expected message.';
const RUN_TIMEOUT_MS = 90_000;
const NO_ANSWER = '(no answer)';

const USAGE = `Usage: node tester-feedback.mjs [options]

Prints a feedback report for Another as Markdown. Nothing is sent anywhere.
Answer the questions, or press Enter to skip one. Review the report, then
paste it into ${ISSUE_LINK}

Options:
  --run                    Run try-another.mjs now and record its result
  --try-exit CODE          Exit code of an earlier try-another run
  --try-error TEXT         First error line of an earlier try-another run
  --exercise TEXT          Exercise you ran: try-another, hooks or both
  --archive TEXT           Archive you chose
  --saw-reply TEXT         Whether you saw the verified reply
  --harnesses TEXT         Two harnesses you would use together
  --handoff TEXT           What you would hand off
  --stuck TEXT             Where you got stuck, and the first error
  --reached-session TEXT   Hooks exercise: did the reply reach the original session
  --harness "NAME VERSION" A harness and version you want to share (repeatable)
  --trial                  Add field trial questions
  --day N                  Field trial day
  --agent NAME:KIND        Field trial agent and its kind (repeatable)
  --attempted N            Field trial handoffs attempted
  --delivered N            Field trial handoffs delivered
  --stuck-points TEXT      Field trial stuck points
  --out FILE               Also save the report to FILE (never overwrites)
  --no-prompt              Do not ask questions
  --help                   Show this help
`;

const TEXT_OPTIONS = new Map([
  ['--try-error', 'tryError'],
  ['--exercise', 'exercise'],
  ['--archive', 'archive'],
  ['--saw-reply', 'sawReply'],
  ['--harnesses', 'harnesses'],
  ['--handoff', 'handoff'],
  ['--stuck', 'stuck'],
  ['--reached-session', 'reachedSession'],
  ['--day', 'day'],
  ['--attempted', 'attempted'],
  ['--delivered', 'delivered'],
  ['--stuck-points', 'stuckPoints'],
  ['--out', 'out'],
  ['--try-exit', 'tryExit'],
]);
const LIST_OPTIONS = new Map([['--harness', 'harnessVersions'], ['--agent', 'agents']]);
const FLAG_OPTIONS = new Map([
  ['--run', 'run'], ['--trial', 'trial'], ['--no-prompt', 'noPrompt'], ['--help', 'help'],
]);

export class UsageError extends Error {}

export function parseArguments(argv) {
  const options = { harnessVersions: [], agents: [] };
  for (let index = 0; index < argv.length; index += 1) {
    const argument = argv[index];
    const equals = argument.indexOf('=');
    const name = argument.startsWith('--') && equals > 0 ? argument.slice(0, equals) : argument;
    const inline = name === argument ? undefined : argument.slice(equals + 1);
    if (FLAG_OPTIONS.has(name)) {
      if (inline !== undefined) throw new UsageError(`${name} does not take a value.`);
      options[FLAG_OPTIONS.get(name)] = true;
      continue;
    }
    const key = TEXT_OPTIONS.get(name) ?? LIST_OPTIONS.get(name);
    if (!key) throw new UsageError(`Unknown option: ${argument}`);
    let value = inline;
    if (value === undefined) {
      index += 1;
      if (index >= argv.length) throw new UsageError(`${name} needs a value.`);
      value = argv[index];
    }
    if (LIST_OPTIONS.has(name)) options[key].push(value);
    else options[key] = value;
  }
  if (options.tryExit !== undefined) {
    // Windows crash codes such as -1073741819 (or 3221225477 unsigned) are valid.
    const code = options.tryExit.trim();
    if (!/^-?\d{1,10}$/.test(code) || Number(code) < -2147483648 || Number(code) > 4294967295) {
      throw new UsageError('--try-exit needs a whole number, such as 0 or 1.');
    }
    options.tryExit = Number(options.tryExit.trim());
  }
  return options;
}

function escapeRegExp(text) {
  return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

// Matches a literal path with either separator, including JSON-escaped
// backslashes, so C:\Users\x, C:/Users/x and C:\\Users\\x all match. A space
// also matches %20, as in file:// links.
function pathPattern(path) {
  const trimmed = path.replace(/[\\/]+$/, '');
  return trimmed.split(/[\\/]+/).map((part) => escapeRegExp(part).replace(/ /g, '(?: |%20)')).join('[\\\\/]+');
}

const MARKERS = new Set(['home', 'user', 'host', 'temp', 'ip', 'email', 'key', 'token', 'redacted', 'private-key']);

// A name that is also a marker word skips <name>, so it cannot break a marker
// that an earlier rule wrote. Other names are replaced inside angle brackets too.
function wordPattern(word) {
  const marker = MARKERS.has(word.toLowerCase());
  const before = marker ? '(?<![<A-Za-z0-9_])' : '(?<![A-Za-z0-9_])';
  const after = marker ? '(?![>A-Za-z0-9_])' : '(?![A-Za-z0-9_])';
  return new RegExp(`${before}${escapeRegExp(word)}${after}`, 'gi');
}

function looksLikeKey(candidate) {
  if (candidate.length >= 32 && /^[0-9a-f]+$/i.test(candidate) && /\d/.test(candidate) && /[a-f]/i.test(candidate)) {
    return true;
  }
  if (candidate.length < 24 || !/[a-z]/.test(candidate) || !/[A-Z]/.test(candidate) || !/\d/.test(candidate)) {
    return false;
  }
  const kind = (character) => (/[a-z]/.test(character) ? 1 : /[A-Z]/.test(character) ? 2 : /\d/.test(character) ? 3 : 4);
  let changes = 0;
  for (let index = 1; index < candidate.length; index += 1) {
    if (kind(candidate[index]) !== kind(candidate[index - 1])) changes += 1;
  }
  return changes / (candidate.length - 1) >= 0.45;
}

function validIpv6(candidate) {
  const address = candidate.split('%')[0];
  const colons = (address.match(/:/g) || []).length;
  return /[0-9a-f]/i.test(address) && (address.includes('::') || colons === 7);
}

// Returns a redactor for one report. The context names this computer's home,
// user, host and temporary folder; tests pass their own.
export function createRedactor(context = systemContext()) {
  const counts = new Map();
  const rules = [];
  const add = (label, pattern, replacement, accept) => rules.push({ label, pattern, replacement, accept });
  const usable = (value) => typeof value === 'string' && value.replace(/[\\/]/g, '').length >= 2;

  add('private key', /-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)/g, '<private-key>');
  add('token', /\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|glpat-[A-Za-z0-9_-]{20,}|sk-[A-Za-z0-9_-]{16,}|xox[abprs]-[A-Za-z0-9-]{10,}|(?:AKIA|ASIA)[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{35}|npm_[A-Za-z0-9]{36})/g, '<token>');
  add('token', /\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}/g, '<token>');
  add('token', /\b(Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}/gi, '$1 <token>');
  // Any scheme (Token, ApiKey, Digest): the rest of the header value goes.
  add('token', /\b(authorization[ \t]*[=:][ \t]*)([A-Za-z][\w-]*)[ \t]+(?:"[^"\r\n]*"|[^\r\n"'])+/gi, '$1$2 <token>');
  // The key may be quoted, as in JSON. A quoted value keeps its quotes.
  add('secret value', /\b([A-Za-z0-9_.-]*(?:token|secret|passw(?:or)?d|api[_-]?key|access[_-]?key|private[_-]?key|credential|authorization)[A-Za-z0-9_.-]*)(["']?\s*[=:]\s*)(?:(["'])(?:\\.|[^\\\r\n])*?\3|[^\s,;&"'{}[\]]+)/gi, '$1$2$3<redacted>$3');
  add('address in a link', /\b([a-z][a-z0-9+.-]*:\/\/)[^\s/@:]+(?::[^\s/@]*)?@/gi, '$1<redacted>@');
  add('email', /[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}/g, '<email>');

  if (usable(context.tmp)) {
    // macOS reports /var/folders/... but error messages often show /private/var/folders/...
    add('temporary path', new RegExp(`(?:/private)?${pathPattern(context.tmp)}(?![\\w-])(?:[\\\\/][^\\s"'<>|]*)?`, 'gi'), '<temp>');
  }
  add('temporary path', /(?<![\w.-])\/(?:private\/)?(?:tmp|var\/tmp|var\/folders)(?=[/\s"'<>|]|$)(?:\/[^\s"'<>|]*)?/g, '<temp>');
  add('temporary path', /\b[A-Za-z]:[\\/]+Users[\\/]+[^\\/\r\n"'<>|:*?]+[\\/]+AppData[\\/]+Local[\\/]+Temp(?:[\\/]+[^\s"'<>|]*)?/gi, '<temp>');
  add('temporary path', /\b[A-Za-z]:[\\/]+Windows[\\/]+Temp(?:[\\/]+[^\s"'<>|]*)?/gi, '<temp>');
  if (usable(context.home)) {
    // A suffix such as .bak or -old belongs to the same folder name; a full
    // stop at the end of a sentence does not.
    add('home path', new RegExp(`${pathPattern(context.home)}(?:[.-][\\w.-]*\\w)?(?!\\w)`, 'gi'), '<home>');
  }
  // Also WSL (/mnt/c/Users/...) and lowercase macOS paths. A name with spaces
  // is taken only when a separator follows it.
  add('home path', /(?<![\w.-])(?:\/mnt\/[a-z])?\/(?:Users|home|var\/home)\/(?:[^/\r\n"'<>|:]*[^/\s"'<>|:](?=\/)|[^/\s"'<>|:]+)/gi, '<home>');
  add('home path', /(?<![\w.-])\/root(?=\/|\s|$)/g, '<home>');
  add('home path', /\b[A-Za-z]:[\\/]+(?:Users|Documents and Settings)[\\/]+(?:[^\\/\r\n"'<>|:*?]+(?=[\\/])|[^\\/\s"'<>|:*?]+)/gi, '<home>');
  // Shares as \\server, JSON-escaped \\\\server, and extended-length \\?\UNC\server.
  add('network path', /(?<![\\\w])(\\\\(?:\\\\)?)\?(\\(?:\\)?)UNC\2[^\\\s"'<>|]+/gi, '$1?$2UNC$2<host>');
  add('network path', /(?<![\\\w:>?])(\\\\(?:\\\\)?)[^\\\s"'<>|?]+/g, '$1<host>');
  add('IP address', /(?<![\w.])(?:(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)\.){3}(?:25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(?![\w]|\.\d)/g, '<ip>');
  // A colon may follow, as in "<address>: refused" or "<address>:8080".
  add('IP address', /(?<![\w:])(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}(?:%[\w.-]+)?(?!\w)/g, '<ip>', validIpv6);
  // Base64-like keys first, then URL-safe ones, so a key after = or / in a
  // link is checked on its own.
  add('key', /(?<![\w+/=-])[A-Za-z0-9_+-][A-Za-z0-9_+/-]{23,}={0,2}(?![\w+/=-])/g, '<key>', looksLikeKey);
  add('key', /(?<![A-Za-z0-9_-])[A-Za-z0-9_-]{24,}(?![A-Za-z0-9_-])/g, '<key>', looksLikeKey);

  const host = typeof context.host === 'string' ? context.host : '';
  for (const name of new Set([host, host.split('.')[0]])) {
    if (name.length >= 2) add('computer name', wordPattern(name), '<host>');
  }
  if (typeof context.user === 'string' && context.user.length >= 2) {
    add('user name', wordPattern(context.user), '<user>');
  }

  function redact(value) {
    if (value === undefined || value === null) return value;
    // Colour codes are dropped first so they cannot hide a path boundary.
    let text = String(value).replace(/\r\n?/g, '\n').replace(/\u001b\[[0-9;?]*[A-Za-z]/g, '');
    for (const rule of rules) {
      text = text.replace(rule.pattern, (match, ...groups) => {
        if (rule.accept && !rule.accept(match)) return match;
        counts.set(rule.label, (counts.get(rule.label) || 0) + 1);
        return rule.replacement.replace(/\$(\d)/g, (_, number) => groups[Number(number) - 1] ?? '');
      });
    }
    return text;
  }

  return { redact, counts };
}

export function systemContext() {
  let user;
  try {
    user = userInfo().username;
  } catch {
    user = undefined;
  }
  return { home: homedir(), user, host: hostname(), tmp: tmpdir() };
}

// The first line of stderr that says something, without terminal color codes.
export function firstErrorLine(stderr) {
  const plain = String(stderr || '').replace(/\u001b\[[0-9;?]*[A-Za-z]/g, '');
  return plain.split(/\r?\n/).map((line) => line.trim()).find((line) => line.length > 0) || null;
}

function oneLine(text) {
  return String(text).replace(/\s+/g, ' ').trim();
}

// Keeps answers from mentioning GitHub users or breaking a code span.
function safeText(text) {
  return oneLine(text).replace(/(^|[^\w`])@([A-Za-z0-9][\w-]*)/g, '$1`@$2`');
}

function answer(redactor, value) {
  if (value === undefined || value === null || oneLine(value) === '') return NO_ANSWER;
  return safeText(redactor.redact(value));
}

function tryResultLine(redactor, result) {
  if (!result) return 'not recorded';
  const parts = [];
  if (result.verified === true) parts.push('verified reply seen');
  else if (result.verified === false) parts.push('verified reply not seen');
  if (Number.isInteger(result.exit)) parts.push(`exit ${result.exit}`);
  if (result.firstError) {
    const line = oneLine(redactor.redact(result.firstError)).replace(/`/g, "'");
    parts.push(`first error: \`${line}\``);
  }
  const source = result.source === 'run' ? 'run by this report' : 'reported by the tester';
  return `${parts.length ? parts.join(', ') : 'no result'} (${source})`;
}

function plural(count, label) {
  if (count === 1) return `1 ${label}`;
  return `${count} ${label.endsWith('s') ? label : `${label}s`}`;
}

// Builds the Markdown report. `facts` come from this computer; `options` hold
// the tester's answers. Free text and anything path-like is redacted.
export function buildReport(facts, options, redactor = createRedactor()) {
  const lines = [];
  const item = (label, value) => lines.push(`- ${label}: ${value}`);
  lines.push('## Another tester feedback', '');
  lines.push('Made by `tester-feedback.mjs` on the tester\'s computer. It sent nothing. Personal paths, names, addresses and keys are replaced with markers such as `<home>`.', '');

  lines.push('### Build');
  item('Another', facts.version ? safeText(redactor.redact(facts.version)) : 'executable not found or did not report a version');
  item('Archive folder', facts.folder || 'renamed or not an archive folder (not shown)');
  item('Archive SHA-256', facts.archiveDigest
    ? `${facts.archiveDigest} (from the .sha256 file beside the folder)`
    : 'no matching .sha256 file beside the folder');
  item('Executable SHA-256', facts.binaryDigest || 'not available');
  lines.push('');

  lines.push('### Computer');
  item('OS', safeText(redactor.redact(facts.os)));
  item('Architecture', facts.arch);
  item('Node.js', facts.node);
  lines.push('');

  lines.push('### Exercise');
  item('Exercise run', answer(redactor, options.exercise));
  item('try-another result', tryResultLine(redactor, facts.tryResult));
  lines.push('');

  lines.push('### Answers');
  item('Archive chosen', answer(redactor, options.archive));
  item('Saw the verified reply', answer(redactor, options.sawReply));
  item('Two harnesses to use together', answer(redactor, options.harnesses));
  item('What I would hand off', answer(redactor, options.handoff));
  item('Where I got stuck', answer(redactor, options.stuck));
  if (options.reachedSession !== undefined || /hook|both/i.test(options.exercise || '')) {
    item('Hooks exercise: reply reached the original session', answer(redactor, options.reachedSession));
  }
  lines.push('');

  if (options.harnessVersions.length) {
    lines.push('### Harness versions');
    for (const harness of options.harnessVersions) lines.push(`- ${answer(redactor, harness)}`);
    lines.push('');
  }

  if (options.trial) {
    lines.push('### Field trial');
    item('Day', answer(redactor, options.day));
    const agents = options.agents.map((entry) => {
      const split = entry.lastIndexOf(':');
      if (split <= 0) return answer(redactor, entry);
      return `${answer(redactor, entry.slice(0, split))} (${answer(redactor, entry.slice(split + 1))})`;
    });
    item('Agents', agents.length ? agents.join(', ') : NO_ANSWER);
    item('Handoffs attempted', answer(redactor, options.attempted));
    item('Handoffs delivered', answer(redactor, options.delivered));
    item('Stuck points', answer(redactor, options.stuckPoints));
    lines.push('');
  }

  lines.push('### Privacy');
  const replaced = [...redactor.counts].map(([label, count]) => plural(count, label));
  item('Replaced', replaced.length ? replaced.join(', ') : 'nothing needed replacing');
  item('Not collected', 'mailbox contents, transcripts, environment variable values and project files');
  return `${lines.join('\n')}\n`;
}

function hashFile(path) {
  return new Promise((resolveHash) => {
    const hash = createHash('sha256');
    const stream = createReadStream(path);
    stream.on('data', (chunk) => hash.update(chunk));
    stream.on('end', () => resolveHash(hash.digest('hex')));
    stream.on('error', () => resolveHash(null));
  });
}

function minimalEnvironment() {
  const environment = { PATH: process.env.PATH || '' };
  for (const name of ['SystemRoot', 'WINDIR', 'ComSpec', 'PATHEXT']) {
    if (process.env[name]) environment[name] = process.env[name];
  }
  return environment;
}

function readVersion(executable) {
  return new Promise((resolveVersion) => {
    execFile(executable, ['--version'], {
      env: minimalEnvironment(), timeout: 10_000, windowsHide: true,
    }, (error, stdout) => {
      resolveVersion(error ? null : oneLine(stdout) || null);
    });
  });
}

async function readSidecarDigest(directory, folder) {
  for (const extension of ['.tar.gz', '.zip']) {
    try {
      const text = await readFile(join(dirname(directory), `${folder}${extension}.sha256`), 'utf8');
      const match = /^([0-9a-fA-F]{64}) [ *]?(\S+)/.exec(text);
      if (match && match[2] === `${folder}${extension}`) return match[1].toLowerCase();
    } catch {
      // The tester may have downloaded or extracted somewhere else.
    }
  }
  return null;
}

function runTryAnother(directory) {
  return new Promise((resolveRun) => {
    const script = join(directory, 'try-another.mjs');
    const child = spawn(process.execPath, [script], {
      cwd: directory, stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
    });
    let stdout = '';
    let stderr = '';
    let timedOut = false;
    child.stdout.on('data', (chunk) => { if (stdout.length < 65_536) stdout += chunk; });
    child.stderr.on('data', (chunk) => { if (stderr.length < 65_536) stderr += chunk; });
    const timer = setTimeout(() => { timedOut = true; child.kill('SIGTERM'); }, RUN_TIMEOUT_MS);
    child.on('error', () => {
      clearTimeout(timer);
      resolveRun({ source: 'run', exit: null, verified: false, firstError: 'Could not start Node.js for try-another.mjs.' });
    });
    child.on('close', (code) => {
      clearTimeout(timer);
      resolveRun({
        source: 'run',
        exit: Number.isInteger(code) ? code : null,
        verified: stdout.split(/\r?\n/).includes(SUCCESS_LINE),
        firstError: timedOut ? 'try-another.mjs did not finish within 90 seconds.' : firstErrorLine(stderr),
      });
    });
  });
}

export async function collectFacts(directory, options) {
  const folderName = basename(directory);
  const folder = /^another-[A-Za-z0-9.+]+-[a-z0-9_]+-[a-z0-9_-]+$/.test(folderName) ? folderName : null;
  const executable = join(directory, process.platform === 'win32' ? 'another.exe' : 'another');
  const [version, binaryDigest, archiveDigest] = await Promise.all([
    readVersion(executable),
    hashFile(executable),
    folder ? readSidecarDigest(directory, folder) : null,
  ]);
  let tryResult = null;
  if (options.run) {
    process.stderr.write('Running try-another.mjs. This takes a few seconds.\n');
    tryResult = await runTryAnother(directory);
  } else if (options.tryExit !== undefined || options.tryError !== undefined) {
    tryResult = {
      source: 'tester',
      exit: options.tryExit,
      verified: options.tryExit === undefined ? null : options.tryExit === 0,
      firstError: options.tryError,
    };
  }
  return {
    version,
    folder,
    archiveDigest,
    binaryDigest,
    os: `${type()} ${release()}`,
    arch: arch(),
    node: process.version,
    tryResult,
  };
}

async function ask(lines, question) {
  // The line iterator keeps pasted lines that arrive before their question.
  // At the end of input every remaining question is skipped.
  if (lines.ended) return '';
  lines.interface.setPrompt(question);
  lines.interface.prompt();
  const { value, done } = await lines.iterator.next();
  if (done) {
    lines.ended = true;
    process.stderr.write('\n');
    return '';
  }
  return value.trim();
}

async function askQuestions(options, facts) {
  const readline = createInterface({ input: process.stdin, output: process.stderr });
  const lines = { interface: readline, iterator: readline[Symbol.asyncIterator](), ended: false };
  readline.on('SIGINT', () => {
    process.stderr.write('\nStopped. Nothing was written or sent.\n');
    process.exit(130);
  });
  process.stderr.write('Answer each question, or press Enter to skip it.\n');
  const archiveGuess = facts.folder ? `${facts.folder}${process.platform === 'win32' ? '.zip' : '.tar.gz'}` : '';
  const sawGuess = facts.tryResult?.verified === true ? 'yes' : facts.tryResult?.verified === false ? 'no' : '';
  const questions = [
    ['exercise', 'Which exercise did you run (try-another, hooks or both)?', facts.tryResult ? 'try-another' : ''],
    ['archive', 'Which archive did you choose?', archiveGuess],
    ['sawReply', 'Did you see the verified reply?', sawGuess],
    ['harnesses', 'Which two harnesses would you want to use together?', ''],
    ['handoff', 'What would you hand off?', ''],
    ['stuck', 'If you got stuck, which step, and what was the first error?', ''],
  ];
  for (const [key, question, guess] of questions) {
    if (options[key] !== undefined) continue;
    const reply = await ask(lines, guess ? `${question} [${guess}] ` : `${question} `);
    options[key] = reply || guess || undefined;
  }
  if (options.reachedSession === undefined && /hook|both/i.test(options.exercise || '')) {
    options.reachedSession = (await ask(lines, 'Hooks exercise: did the reply reach the original session? ')) || undefined;
  }
  if (options.trial) {
    if (options.day === undefined) options.day = (await ask(lines, 'Field trial day? ')) || undefined;
    if (!options.agents.length) {
      const reply = await ask(lines, 'Agents as name:kind, separated by commas? ');
      options.agents = reply.split(',').map((entry) => entry.trim()).filter(Boolean);
    }
    const trialQuestions = [
      ['attempted', 'Handoffs attempted? '],
      ['delivered', 'Handoffs delivered? '],
      ['stuckPoints', 'Where did the agents get stuck? '],
    ];
    for (const [key, question] of trialQuestions) {
      if (options[key] === undefined) options[key] = (await ask(lines, question)) || undefined;
    }
  }
  readline.close();
}

async function main() {
  let options;
  try {
    options = parseArguments(process.argv.slice(2));
  } catch (error) {
    process.stderr.write(`${error.message}\n\n${USAGE}`);
    process.exitCode = 2;
    return;
  }
  if (options.help) {
    process.stdout.write(USAGE);
    return;
  }
  if (Number(process.versions.node.split('.')[0]) < 18) {
    process.stderr.write('Node.js 18 or newer is required.\n');
    process.exitCode = 1;
    return;
  }
  const directory = dirname(fileURLToPath(import.meta.url));
  const facts = await collectFacts(directory, options);
  if (process.stdin.isTTY && !options.noPrompt) await askQuestions(options, facts);
  const report = buildReport(facts, options);
  if (options.out) {
    try {
      await writeFile(options.out, report, { flag: 'wx' });
    } catch (error) {
      const reason = error && error.code === 'EEXIST' ? 'it already exists' : 'it could not be written';
      process.stderr.write(`The report was not saved to ${options.out} because ${reason}. Choose another file name.\n`);
      process.exitCode = 1;
      return;
    }
  }
  process.stdout.write(report);
  process.stderr.write(`\nNothing was sent. Read the report above before you share it and edit anything you want to keep private.${
    options.out ? ` A copy is saved in ${options.out}.` : ''
  }\nTo share it, paste it into a new issue: ${ISSUE_LINK}\n`);
}

function invokedDirectly() {
  if (!process.argv[1]) return false;
  try {
    return pathToFileURL(realpathSync(process.argv[1])).href === pathToFileURL(realpathSync(fileURLToPath(import.meta.url))).href;
  } catch {
    return false;
  }
}

if (invokedDirectly()) await main();
