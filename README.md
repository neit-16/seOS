# seOS

A small operating system for ARM64 edge devices. It runs on the seL4® microkernel, with four small patches for VirtualBox and Apple silicon ([`kernel/patches`](kernel/patches)). Everything above the kernel is written in Rust. Apps are WebAssembly modules.

seOS is not formally verified: the seL4 proofs do not cover the configuration it runs ([why](docs/security/tcb.md)).

**Built with AI.** seOS was written with Claude Code (Anthropic's coding assistant), under one maintainer's direction. Every change is checked by the test suites on QEMU and VirtualBox before it is merged.

Each app is locked in twice:
- by the WebAssembly sandbox: it sees only the files, network ports, memory and CPU time it was given;
- by its own seL4 process: even if it broke out of the sandbox, it could reach nothing else.

**Status: alpha.** seOS runs in virtual machines only. Do not use it for anything that matters yet.

## Try it

You need a Mac with Apple silicon (M1 or later) and VirtualBox 7.2 or later.

1. Download `os-0.7.0.ova` from the release.
2. In VirtualBox: **File → Import Appliance…**, then **Start**.
3. Log in as `alice`, password `alice`. You then choose a new password.

More help: [install guide](docs/user-guide/install.md).

## What it can do

- Boot to a shell in about 12 ms (inside the VM).
- Run in about 13 MB of RAM without the desktop.
- Be managed over SSH, and copy files with `scp`.
- Use the network: TCP/IP, TLS, DNS, a firewall.
- Run WebAssembly apps, with only the rights you give them. Real programs, built from their released sources, run and give the same output as on a Mac: SQLite, CPython, Lua, zstd, ripgrep, Go (TinyGo), C++.
- Update itself from a signed bundle, and roll back if the new version fails to boot.

## What it cannot do yet

- Run outside a VM: there is no image for real boards yet.
- Run on Windows, Linux on x86 or Intel Macs: the OVA needs Apple silicon.
- Use more than one CPU core.
- Run compiled (fast) WebAssembly out of the box: you first add your own signing key ([how](docs/user-guide/wasm.md)). Until then, apps run on the slower interpreter, and programs that use exceptions (such as Lua and C++) do not run.
- Update from 0.6.0: install 0.7.0 as a new VM.

The desktop still works, but gets no new features.

## Documentation

- [User guide](docs/user-guide/): install, shell, files, network, WebAssembly apps, updates.
- [Writing apps](docs/app-dev/getting-started.md).
- [Developing seOS](docs/os-dev/guide.md): building from source, commands, tests, source layout.
- [Design decisions](docs/adr/).

## Security

- The image has demo accounts `root`, `alice` and `bob`, with their names as passwords. Each must choose a new password at first login.
- The VM's ports (SSH 2222, web 8080 and 8443) are open only to your Mac, not to your network.
- [Threat model](docs/security/threat-model.md): who seOS defends against.
- [Known limits](docs/security/known-limits.md): what it does not protect yet.
- Found a security bug? See [SECURITY.md](SECURITY.md). Please do not open a public issue.

## License

MIT OR Apache-2.0, at your option ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). The seL4 kernel inside the image stays GPL-2.0. See [LICENSING.md](LICENSING.md).

seL4 is a trademark of LF Projects, LLC. seOS is not affiliated with or endorsed by the seL4 Foundation.

To contribute, read [CONTRIBUTING.md](CONTRIBUTING.md) and the [code of conduct](CODE_OF_CONDUCT.md).

## Contact

- **Bugs and feature ideas:** [Issues](https://github.com/neit-16/seOS/issues).
- **Code:** pull requests, see [CONTRIBUTING.md](CONTRIBUTING.md).
- **Questions and ideas:** [Discussions](https://github.com/neit-16/seOS/discussions).
- **Security problems:** privately, see [SECURITY.md](SECURITY.md).
- **Anything else:** the maintainer, [maivvtien@gmail.com](mailto:maivvtien@gmail.com).
