# Contributing to seOS

1. Read [LICENSING.md](LICENSING.md). Your contribution is licensed as seOS is (MIT). Sign off each commit (`git commit -s`): the `Signed-off-by` line certifies the [Developer Certificate of Origin](https://developercertificate.org/), that you wrote the change or have the right to submit it under this license.
2. Set up the tools: see "First-time setup" in the [README](README.md).
3. Before a pull request: `cargo fmt --all`, then `cargo xtask check` (formatting, Clippy, host tests, Kani proof), and `cargo xtask test` (QEMU) for changes that run on seOS.
4. A change that adds a dependency: `cargo xtask licenses` must pass, and the dependency budget (`cargo xtask budget`) must hold.
5. Architecture decisions are recorded in [`docs/adr/`](docs/adr/). A new design choice gets a new ADR.
