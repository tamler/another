// Unit tests for tester-feedback.mjs. Run with: node --test scripts/tester-feedback.test.mjs

import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync, chmodSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import {
  ISSUE_LINK, UsageError, buildReport, createRedactor, firstErrorLine, parseArguments,
} from './tester-feedback.mjs';

const scriptPath = join(dirname(fileURLToPath(import.meta.url)), 'tester-feedback.mjs');

const posix = { home: '/home/sam.rivera', user: 'sam.rivera', host: 'rivera-laptop.local', tmp: '/tmp' };
const mac = { home: '/Users/Sam', user: 'Sam', host: 'Sams-MacBook-Pro.local', tmp: '/var/folders/7x/k2_qw9yd1x5g0000gn/T' };
const windows = {
  home: 'C:\\Users\\Sam Rivera',
  user: 'Sam Rivera',
  host: 'DESKTOP-4QK2M7P',
  tmp: 'C:\\Users\\Sam Rivera\\AppData\\Local\\Temp',
};

function redacted(context, text) {
  const redactor = createRedactor(context);
  return { text: redactor.redact(text), counts: Object.fromEntries(redactor.counts) };
}

test('Linux error output loses home, user, host and temp paths', () => {
  const sample = 'Error: EACCES: permission denied, open \'/home/sam.rivera/Downloads/another-dev-x86_64-unknown-linux-musl/another\'\n'
    + '    at /tmp/another-try-Xk3Lp9/home/state.db\n'
    + 'sam.rivera@rivera-laptop:~$ ls /home/other/notes';
  const { text, counts } = redacted(posix, sample);
  assert.equal(text,
    'Error: EACCES: permission denied, open \'<home>/Downloads/another-dev-x86_64-unknown-linux-musl/another\'\n'
    + '    at <temp>\n'
    + '<user>@<host>:~$ ls <home>/notes');
  assert.ok(!/sam|rivera/i.test(text));
  assert.equal(counts['home path'], 2);
  assert.equal(counts['temporary path'], 1);
});

test('macOS temp folders and home paths are replaced', () => {
  const sample = 'Could not remove /private/var/folders/7x/k2_qw9yd1x5g0000gn/T/another-try-a1b2c3 '
    + 'or /var/folders/7x/k2_qw9yd1x5g0000gn/T/x; binary at /Users/Sam/Desktop/another. Host Sams-MacBook-Pro said hi.';
  const { text } = redacted(mac, sample);
  assert.equal(text, 'Could not remove <temp> or <temp> binary at <home>/Desktop/another. Host <host> said hi.');
});

test('Windows paths with spaces, forward slashes and JSON escaping are replaced', () => {
  const sample = [
    'Error: spawn C:\\Users\\Sam Rivera\\Downloads\\another-dev-x86_64-pc-windows-msvc\\another.exe ENOENT',
    'temp: C:\\Users\\Sam Rivera\\AppData\\Local\\Temp\\another-try-QW12er\\home',
    'json: {"path":"C:\\\\Users\\\\Sam Rivera\\\\Documents\\\\proj"}',
    'slashes: c:/Users/Sam Rivera/Desktop/another.exe',
    'other account: C:\\Users\\alex\\x and D:\\Users\\Pat Lee\\y',
    'share: \\\\FILESERVER01\\team\\notes.txt',
    'system temp: C:\\Windows\\Temp\\setup.log',
  ].join('\n');
  const { text } = redacted(windows, sample);
  assert.equal(text, [
    'Error: spawn <home>\\Downloads\\another-dev-x86_64-pc-windows-msvc\\another.exe ENOENT',
    'temp: <temp>',
    'json: {"path":"<home>\\\\Documents\\\\proj"}',
    'slashes: <home>/Desktop/another.exe',
    'other account: <home>\\x and <home>\\y',
    'share: \\\\<host>\\team\\notes.txt',
    'system temp: <temp>',
  ].join('\n'));
  assert.ok(!/Sam|Rivera|alex|Pat Lee|FILESERVER/i.test(text));
});

test('CRLF output is normalized and every line is redacted', () => {
  const sample = 'Test interrupted.\r\nat C:\\Users\\Sam Rivera\\AppData\\Local\\Temp\\another-try-1\\home\r\n'
    + 'user DESKTOP-4QK2M7P\\Sam Rivera\r\ncontact sam@example.org\r\n';
  const { text } = redacted(windows, sample);
  assert.ok(!text.includes('\r'));
  assert.equal(text, 'Test interrupted.\nat <temp>\nuser <host>\\<user>\ncontact <email>\n');
  assert.equal(firstErrorLine('\r\n  \r\nAnother did not respond in time.\r\nsecond\r\n'), 'Another did not respond in time.');
});

test('the literal temp folder is replaced even when it contains spaces', () => {
  const context = { ...posix, tmp: '/srv/scratch/temporary tester files' };
  const { text } = redacted(context, 'left /srv/scratch/temporary tester files/another-try-9/home behind');
  assert.equal(text, 'left <temp> behind');
});

test('emails, IP addresses and credentials in links are replaced', () => {
  const sample = 'mail sam.rivera+test@example.co.uk from 192.168.1.24:7341 and [fe80::1c2b:3aff:fe4d:5e6f%en0] '
    + 'or 2001:0db8:85a3:0000:0000:8a2e:0370:7334 via https://sam:hunter2@git.example.com/repo';
  const { text } = redacted(posix, sample);
  assert.equal(text, 'mail <email> from <ip>:7341 and [<ip>] or <ip> via https://<redacted>@git.example.com/repo');
});

// Synthetic credentials, assembled at run time so secret scanners do not flag
// this file. None of them is a real key.
const fake = (...parts) => parts.join('');

test('tokens, keys and secret values are replaced', () => {
  const sample = [
    `GITHUB_TOKEN=${fake('ghp', '_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8')}`,
    `Authorization: Bearer ${fake('eyJ', 'hbGciOiJIUzI1NiJ9.', 'eyJ', 'zdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U')}`,
    'key sk-ant-api03-Xy7Qw2Er5Ty8Ui1Op4As6Df9Gh',
    `aws AKIAIOSFODNN7EXAMPLE and ${fake('AI', 'za', 'SyA1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q')}`,
    'password: "correct horse battery"',
    'random 9fK2xQ7mLpT4vB8nR3sW6yZ1cH5jD0gE',
    'digest 3d95685d91b1ede44fa41e55007d9ba8c42c61c6',
    fake('-----BEGIN OPENSSH ', 'PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQ\n-----END OPENSSH ', 'PRIVATE KEY-----'),
  ].join('\r\n');
  const { text } = redacted(posix, sample);
  assert.equal(text, [
    'GITHUB_TOKEN=<redacted>',
    'Authorization: <redacted> <token>',
    'key <token>',
    'aws <token> and <token>',
    'password: <redacted>',
    'random <key>',
    'digest <key>',
    '<private-key>',
  ].join('\n'));
});

test('ordinary tester text, versions and archive names are kept', () => {
  const sample = 'another 0.1.0 on another-dev-x86_64-unknown-linux-musl.tar.gz, Node v20.11.1, '
    + 'Windows 10.0.22631, at 12:35:00. Claude Code and Codex; hand off PleaseReviewSample42ThenReply. '
    + 'Rust said another::cli failed. MAC 00:1a:2b:3c:4d:5e.';
  const { text, counts } = redacted(posix, sample);
  assert.equal(text, sample);
  assert.deepEqual(counts, {});
});

test('short or missing names do not wipe ordinary words', () => {
  const { text } = redacted({ home: '/', user: 'a', host: '', tmp: undefined }, 'a handoff to another agent');
  assert.equal(text, 'a handoff to another agent');
});

test('argument parsing accepts both forms, repeats lists and rejects mistakes', () => {
  const options = parseArguments([
    '--run', '--exercise=hooks', '--harness', 'Claude Code 2.1', '--harness=Codex 0.9',
    '--trial', '--agent', 'alpha:claude', '--try-exit', '1',
  ]);
  assert.equal(options.run, true);
  assert.equal(options.exercise, 'hooks');
  assert.deepEqual(options.harnessVersions, ['Claude Code 2.1', 'Codex 0.9']);
  assert.deepEqual(options.agents, ['alpha:claude']);
  assert.equal(options.tryExit, 1);
  assert.throws(() => parseArguments(['--upload']), UsageError);
  assert.throws(() => parseArguments(['--out']), UsageError);
  assert.throws(() => parseArguments(['--try-exit', 'one']), UsageError);
  assert.throws(() => parseArguments(['--run=yes']), UsageError);
});

const facts = {
  version: 'another dev',
  folder: 'another-dev-x86_64-pc-windows-msvc',
  archiveDigest: 'a'.repeat(64),
  binaryDigest: 'b'.repeat(64),
  os: 'Windows_NT 10.0.22631',
  arch: 'x64',
  node: 'v22.11.0',
  tryResult: {
    source: 'run',
    exit: 1,
    verified: false,
    firstError: 'Could not start C:\\Users\\Sam Rivera\\Downloads\\x\\another.exe `now`\r\n',
  },
};

test('the report redacts answers, keeps computed digests and lists what it replaced', () => {
  const options = parseArguments([
    '--exercise', 'both', '--archive', 'the Windows zip', '--saw-reply', 'no',
    '--harnesses', 'Claude Code and Codex, ask @octocat', '--handoff', 'reviews of C:\\Users\\Sam Rivera\\work',
    '--harness', 'Codex 0.9 at sam@example.org',
    '--trial', '--day', '2', '--agent', 'alpha:claude', '--agent', 'beta:codex', '--agent', 'gamma',
    '--attempted', '5', '--delivered', '4', '--stuck-points', 'token=abc123secret',
  ]);
  const report = buildReport(facts, options, createRedactor(windows));
  assert.ok(report.includes(`- Archive SHA-256: ${'a'.repeat(64)} (from the .sha256 file beside the folder)`));
  assert.ok(report.includes(`- Executable SHA-256: ${'b'.repeat(64)}`));
  assert.ok(report.includes("- try-another result: verified reply not seen, exit 1, first error: `Could not start <home>\\Downloads\\x\\another.exe 'now'` (run by this report)"));
  assert.ok(report.includes('- Two harnesses to use together: Claude Code and Codex, ask `@octocat`'));
  assert.ok(report.includes('- What I would hand off: reviews of <home>\\work'));
  assert.ok(report.includes('- Codex 0.9 at <email>'));
  assert.ok(report.includes('- Hooks exercise: reply reached the original session: (no answer)'));
  assert.ok(report.includes('- Agents: alpha (claude), beta (codex), gamma'));
  assert.ok(report.includes('- Stuck points: token=<redacted>'));
  assert.ok(report.includes('- Replaced: 2 home paths, 1 email, 1 secret value'));
  assert.ok(!/Sam|Rivera|\r/.test(report));
});

test('the report says plainly when nothing was recorded', () => {
  const options = parseArguments([]);
  const report = buildReport({ ...facts, version: null, folder: null, archiveDigest: null, tryResult: null },
    options, createRedactor(posix));
  assert.ok(report.includes('- Another: executable not found or did not report a version'));
  assert.ok(report.includes('- Archive folder: renamed or not an archive folder (not shown)'));
  assert.ok(report.includes('- try-another result: not recorded'));
  assert.ok(report.includes('- Replaced: nothing needed replacing'));
  assert.ok(!report.includes('Field trial'));
  assert.ok(!report.includes('Harness versions'));
});

test('the command prints a redacted report, saves a copy once and sends nothing', { skip: process.platform === 'win32' }, () => {
  const scratch = mkdtempSync(join(tmpdir(), 'tester-feedback-test-'));
  try {
    const home = join(scratch, 'home', 'casey');
    const folder = join(scratch, 'downloads', 'another-dev-x86_64-unknown-linux-musl');
    mkdirSync(home, { recursive: true });
    mkdirSync(folder, { recursive: true });
    copyFileSync(scriptPath, join(folder, 'tester-feedback.mjs'));
    writeFileSync(join(folder, 'another'), '#!/bin/sh\necho "another dev"\n');
    chmodSync(join(folder, 'another'), 0o755);
    writeFileSync(join(folder, 'try-another.mjs'),
      `process.stderr.write('Could not open ${home}/state.db\\n'); process.exitCode = 1;\n`);
    const digest = 'c'.repeat(64);
    writeFileSync(join(scratch, 'downloads', 'another-dev-x86_64-unknown-linux-musl.tar.gz.sha256'),
      `${digest}  another-dev-x86_64-unknown-linux-musl.tar.gz\n`);
    const out = join(scratch, 'feedback.md');
    const environment = { PATH: process.env.PATH, HOME: home, TMPDIR: join(scratch, 'tmp') };
    const run = () => spawnSync(process.execPath, [
      join(folder, 'tester-feedback.mjs'), '--no-prompt', '--run', '--out', out, '--stuck', `at ${home}/x`,
    ], { env: environment, encoding: 'utf8', timeout: 60_000 });

    const first = run();
    assert.equal(first.status, 0, first.stderr);
    assert.ok(first.stdout.includes('- Another: another dev'));
    assert.ok(first.stdout.includes('- Archive folder: another-dev-x86_64-unknown-linux-musl'));
    assert.ok(first.stdout.includes(`- Archive SHA-256: ${digest}`));
    assert.match(first.stdout, /- Executable SHA-256: [0-9a-f]{64}\n/);
    // The scratch home lives under the system temp folder, so the temp rule wins.
    assert.ok(first.stdout.includes('- try-another result: verified reply not seen, exit 1, first error: `Could not open <temp>` (run by this report)'));
    assert.ok(first.stdout.includes('- Where I got stuck: at <temp>'));
    assert.ok(!first.stdout.includes(scratch));
    assert.ok(first.stderr.includes('Nothing was sent.'));
    assert.ok(first.stderr.includes(ISSUE_LINK));
    assert.equal(readFileSync(out, 'utf8'), first.stdout);

    const second = run();
    assert.equal(second.status, 1);
    assert.equal(second.stdout, '');
    assert.ok(second.stderr.includes('already exists'));
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
});

const hasScript = process.platform === 'linux'
  && spawnSync('script', ['--version'], { encoding: 'utf8' }).status === 0;

test('answers pasted ahead of their questions are kept, and end of input skips the rest',
  { skip: !hasScript && 'needs util-linux script for a pseudo-terminal' }, () => {
    const scratch = mkdtempSync(join(tmpdir(), 'tester-feedback-tty-'));
    try {
      const out = join(scratch, 'report.md');
      const answers = 'both\n\nno\nClaude Code and Grok\nbug triage\nstep 2\nyes\n3\nalpha:claude, beta:codex\n';
      const result = spawnSync('script', ['-qec', `"${process.execPath}" "${scriptPath}" --trial --out "${out}"`, '/dev/null'], {
        input: answers, encoding: 'utf8', timeout: 30_000,
      });
      assert.equal(result.status, 0, result.stdout);
      const report = readFileSync(out, 'utf8');
      assert.ok(report.includes('- Exercise run: both'));
      assert.ok(report.includes('- Archive chosen: (no answer)'));
      assert.ok(report.includes('- Saw the verified reply: no'));
      assert.ok(report.includes('- Two harnesses to use together: Claude Code and Grok'));
      assert.ok(report.includes('- What I would hand off: bug triage'));
      assert.ok(report.includes('- Where I got stuck: step 2'));
      assert.ok(report.includes('- Hooks exercise: reply reached the original session: yes'));
      assert.ok(report.includes('- Day: 3'));
      assert.ok(report.includes('- Agents: alpha (claude), beta (codex)'));
      assert.ok(report.includes('- Handoffs attempted: (no answer)'));
    } finally {
      rmSync(scratch, { recursive: true, force: true });
    }
  });

test('unknown options print usage and exit 2', () => {
  const result = spawnSync(process.execPath, [scriptPath, '--send'], { encoding: 'utf8' });
  assert.equal(result.status, 2);
  assert.ok(result.stderr.includes('Unknown option: --send'));
  assert.equal(result.stdout, '');
});
