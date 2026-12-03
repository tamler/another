# Tester feedback report

The tester archive includes `tester-feedback.mjs`. It writes a short Markdown report of your trial with personal details removed. You read it, then paste it into a GitHub issue yourself. It never uses the network and never uploads anything.

## Run it

Open a terminal in the extracted folder, the same one where you ran `node try-another.mjs`, and run:

```sh
node tester-feedback.mjs
```

It asks the questions from [START-HERE.md](START-HERE.md): which archive you chose, whether you saw the verified reply, which two harnesses you would use together, what you would hand off, and where you got stuck. Press Enter to skip any question. It then prints the report.

To run the handoff exercise again and record its result in the report, add `--run`:

```sh
node tester-feedback.mjs --run
```

To keep a copy, add `--out feedback.md`. It will not replace an existing file. Run `node tester-feedback.mjs --help` for every option, including flags that answer the questions without prompting.

## What the report includes

- The `another --version` output, the archive folder name, the SHA-256 from the `.sha256` file next to the folder if it is there, and the SHA-256 of the `another` executable. The archive does not record its commit; the digests identify it on the release page.
- Your OS name and release, the processor architecture and the Node.js version.
- Which exercise you ran. With `--run`, whether the verified reply appeared, the exit code and the first error line. Without `--run`, you can give an earlier result with `--try-exit 1 --try-error "first error line"`.
- Your answers to the questions.
- Harness names and versions only when you add them, for example `--harness "Codex 0.9"`. Repeat the flag for each harness. If you tried the optional hooks exercise, the report also asks whether the reply reached the original session.
- With `--trial`, field trial details: the day, each agent as `--agent name:kind`, handoffs attempted and delivered, and where agents got stuck.
- A count of what was replaced.

## What it removes

Before printing, the report replaces:

- your home folder, user name and computer name, with `<home>`, `<user>` and `<host>`
- temporary folder paths, including macOS `/var/folders` and Windows `AppData\Local\Temp`, with `<temp>`
- other `/home`, `/Users` and `C:\Users` paths, and network share names
- IP addresses, email addresses and passwords in links
- tokens and anything that looks like a key, such as `ghp_`, `sk-`, AWS and Google keys, JSON web tokens, private key blocks, `Bearer` and other `Authorization` values, values named token, secret, password or API key (including JSON fields), and long random strings

If your user name or computer name is an ordinary word, that word is replaced everywhere in the report. Edit the report before you paste it if that hides something you meant to say.

## What it never collects

The script does not read your Another home, mailboxes, messages, transcripts, environment variable values or project files. The `--run` option uses the same temporary mailboxes as `try-another.mjs`, which removes them when it finishes.

## Send it

Read the whole report. Change or delete anything you do not want to share. Then [open a tester feedback issue](https://github.com/tamler/another/issues/new?title=Tester%20feedback) and paste it in. The issue is public, so keep credentials, transcripts and private project details out of it.

## For maintainers

The unit tests run with `node --test scripts/tester-feedback.test.mjs` and need no packages. The release archive check in `scripts/e2e-release-archive.py` runs the packaged script with `--run` on each platform and fails if a local path appears in its report.
