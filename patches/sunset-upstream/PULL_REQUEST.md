# Pull request for mkj/sunset

Sent: https://github.com/mkj/sunset/pull/77 (from the `eof-exit-window` branch of a fork). Closed without being merged; `0001` and `0003` are not upstream.

The exit status patch (`0002`) is taken out of the pull request; upstream has it in its own pull request #75 (korbin's comment on #77), merged and not yet in a release. The pull request now carries `0001` and `0003`. seOS keeps all three in `vendor/sunset`.

Three patches on upstream `main` at `f117190` ("bump rsa to 0.10.0"). seOS runs `sunset` 0.6.0 with the same three changes from `vendor/sunset` (`docs/deps.md`). Once upstream releases them, the vendored copy goes.

## To send it (needs a GitHub account)

```sh
# 1. Fork https://github.com/mkj/sunset on github.com, then:
git clone https://github.com/<you>/sunset && cd sunset
git checkout -b eof-exit-window origin/main
git am /path/to/os/patches/sunset-upstream/000*.patch
git rebase --exec 'git commit --amend --no-edit --reset-author' origin/main   # author = you
cargo test --lib && (cd async && cargo test --features std,tokio)
git push -u origin eof-exit-window
# 2. Open the pull request on github.com with the title and text below.
```

The patches are authored "seOS <seos@users.noreply.github.com>" so that no personal address is in them; the `--reset-author` step puts your own GitHub identity on them.

---

**Title:** Server sessions: keep our side open after the peer's EOF, send exit status, larger windows with alloc

**Text:**

Three small changes found while running a sunset server (seOS, an OS on seL4) against OpenSSH 9.9. Each is its own commit.

1. **Don't answer a channel EOF with our own EOF.** RFC 4254 5.3: EOF ends only the sender's direction. `handle_eof()` replied with an EOF straight away, ending our direction too. With `ssh host cmd < /dev/null`, OpenSSH sends EOF right after the exec request. sunset replied with EOF, and OpenSSH dropped the command's output that followed: in `ssh -vvv`, "rcvd eof" comes right after "exec request accepted". Our side now stays open until the application closes the channel; `close_channel()` already sends EOF then.

2. **Let a server send a session's exit status.** This adds `Runner::exit_status()` (server only) and `exit_status()` on the async channel handles, filling in the `ExitStatus` placeholder in `Req`. A server calls it before `close_channel()`, so `ssh host cmd` gets the command's exit code instead of -1. New test: `exit_status_then_close`.

3. **Larger channel window and packets with `alloc`.** The 1000-byte window made the client wait for a window adjustment after every packet. With `alloc`, packet buffers hold `SSH_MAX_PACKET`, so this uses 32 KiB packets and a 256 KiB window. `scp` to the server went from 15 MB/s to 24 MB/s. Without `alloc` the sizes are unchanged. If you would rather make these configurable, I can rework it.

Tests: `cargo test --lib`, `cargo test --lib --all-features`, `cargo test --features std,tokio` in `async/` (3 passed, the new one included), `cargo clippy --all-targets` clean, `cargo fmt` applied.
