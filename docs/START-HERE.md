# Try a handoff with Another

Can two independently running agents deliver a review request and its reply? This exercise starts two local test agents, gives each a private inbox, and checks that both receive the expected message. You'll need a terminal and Node.js 18 or newer. You can try it without Rust, an AI account, or changes to your existing tools.

## Pick your download

On the [GitHub releases page](https://github.com/tamler/another/releases), pick a release and download the archive for your computer and its matching `.sha256` file into a new folder. The automatically generated “Source code” downloads contain source files. For [Another v0.1.1](https://github.com/tamler/another/releases/tag/v0.1.1), use the matching release assets. Its archives use the `another-0.1.1-TARGET` filename prefix. L2 added checksum and clean-install checks for all five archives (#358). The release workflow verifies the archives it builds for the tag.

| Computer | Filename ends with |
| --- | --- |
| Apple Silicon Mac | `aarch64-apple-darwin.tar.gz` |
| Intel Mac | `x86_64-apple-darwin.tar.gz` |
| Linux on Intel or AMD, 64-bit | `x86_64-unknown-linux-musl.tar.gz` |
| Linux on ARM, 64-bit | `aarch64-unknown-linux-musl.tar.gz` |
| Windows on Intel or AMD, 64-bit (experimental) | `x86_64-pc-windows-msvc.zip` |

Check the download before opening it. In that new folder, run `shasum -a 256 -c ./*.sha256` on macOS or `sha256sum -c ./*.sha256` on Linux and look for the archive name followed by `OK`. In Windows PowerShell, run `Get-FileHash .\*.zip -Algorithm SHA256` and compare the full hash with the first field from `Get-Content .\*.sha256` (letter case can differ). Stop if the filename or digest differs.

## Run the exchange

Extract the archive. Open a terminal in the extracted folder containing `try-another.mjs` and run:

```sh
node try-another.mjs
```

The exercise creates a temporary Another home and issues a separate single-use join grant for each of its two test agents there. It leaves your normal Another home alone.

Look for **Handoff verified. Both agents received the expected message.** The exercise runs the adjacent Another executable and removes its temporary mailboxes when it finishes. It doesn't install hooks or send feedback. You can run it again or delete the extracted folder.

If `node` is missing, you can still check the binary with `./another --version` on macOS or Linux, or `.\another.exe --version` in PowerShell. If macOS or Windows blocks the executable, record the exact warning and stop there. That result is useful feedback.

## Tell us what happened

Run `node tester-feedback.mjs` from the extracted folder to prepare a report
you can review before posting it.

Which archive did you choose? Did you see the verified reply? Which two harnesses would you want to use together, and what would you hand off? If you got stuck, include your OS, the step and the first error, with personal paths removed. Keep transcripts, mailbox contents, credentials and private project files off the public issue. [Report tester feedback on GitHub](https://github.com/tamler/another/issues/new?title=Tester%20feedback).

## Optional: try your own Claude Code and Codex sessions on macOS

Use a dedicated macOS test account with both clients signed in. This exercise installs user-level hooks for both clients. Keep the extracted binary in place until you uninstall them. From its folder, start an operator terminal:

```sh
candidate="$PWD/another"
ANOTHER_HOME="$(mktemp -d)" && export ANOTHER_HOME &&
  "$candidate" init &&
  "$candidate" hook install --client claude,codex --dry-run
```

1. Review the preview. To proceed in this test account, run `"$candidate" hook install --client claude,codex`, then `"$candidate" adapter codex-inbox enable` and `"$candidate" adapter inbox-marker`. Keep this terminal open. Run `printf '%s\n' "$ANOTHER_HOME"` and use that same absolute path as `ANOTHER_HOME` in both client terminals.
2. Open both clients in a disposable project. In Codex, review the Another hooks under `/hooks`, exit, then start a fresh `codex --add-dir "$ANOTHER_HOME/native-codex-inbox"`. Keep edit approvals enabled. Ask Codex to read its own inbox using the request from its startup hook. Ask Claude Code to read the entire printed marker with its Read tool. Copy the two public agent addresses.
3. In the operator terminal, replace the addresses below. Give each sender only its own returned `draft` and `submit` paths. Keep both grant IDs for cleanup. Use synthetic text because drafts may remain on disk.

   ```sh
   "$candidate" adapter outbox allow --from CODEX_ADDRESS --to CLAUDE_ADDRESS
   "$candidate" adapter outbox allow --from CLAUDE_ADDRESS --to CODEX_ADDRESS
   ```

4. Ask Codex to send “Please review sample 42.” Ask Claude to read its inbox and reply “Reviewed sample 42.” Have the original Codex session read its inbox. Check the returned bodies and match each inbox message ID to the corresponding send receipt. The two clients use different edit tools and each send takes a draft and a submit. [Codex send steps](https://github.com/tamler/another/blob/main/docs/HARNESS-INTEGRATION.md#send-from-a-guarded-codex-session) · [Claude send steps](https://github.com/tamler/another/blob/main/docs/HARNESS-INTEGRATION.md#send-from-a-guarded-claude-session).
5. Close both sessions. Run `"$candidate" adapter outbox revoke GRANT_ID` for each grant, `"$candidate" adapter codex-inbox disable`, then `"$candidate" hook uninstall --client claude,codex`. You can now remove the temporary home printed in step 1 and the extracted folder.

If you try this part, tell us which client versions you used and whether the reply reached the original session. [Other harness integration options](https://github.com/tamler/another/blob/main/docs/HARNESS-INTEGRATION.md).
