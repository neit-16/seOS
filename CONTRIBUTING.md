# Contributing to seOS

1. Read [LICENSING.md](LICENSING.md). Your contribution is licensed as seOS is (MIT OR Apache-2.0). Sign off each commit (`git commit -s`): the `Signed-off-by` line certifies the [Developer Certificate of Origin](https://developercertificate.org/), that you wrote the change or have the right to submit it under this license.
2. Set up the tools: see "Setup" in the [developer guide](docs/os-dev/guide.md#setup).
3. Before a pull request: `cargo fmt --all`, then `cargo xtask check` (formatting, Clippy, host tests, Kani proof), and `cargo xtask test --headless` (QEMU) for changes that run on seOS.
   - **The merge gates run on the headless build** (`test --headless`, `bench`, `budget`): seOS is for edge devices, managed over SSH.
   - **The desktop is frozen**: its code stays and must still build (`cargo xtask build`), but it is no merge gate, and its bugs are not fixed unless they break the build.
4. A change that adds a dependency: `cargo xtask licenses` must pass, and the dependency budget (`cargo xtask budget`) must hold.
5. Architecture decisions are recorded in [`docs/adr/`](docs/adr/). A new design choice gets a new ADR.

## Where to talk

- A bug or a feature idea: open an [issue](https://github.com/neit-16/seOS/issues/new/choose).
- A question, or an idea to discuss before you write code: [Discussions](https://github.com/neit-16/seOS/discussions).
- A security problem: never in public; see [SECURITY.md](SECURITY.md).
- Anything else: email the maintainer at [maivvtien@gmail.com](mailto:maivvtien@gmail.com).
