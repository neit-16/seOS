# Host tools for building and running the OS (ADR-18). Install all with: brew bundle
tap "messense/macos-cross-toolchains"
brew "rustup"          # keg-only: see README if `cargo` is not found
brew "messense/macos-cross-toolchains/aarch64-unknown-linux-gnu"
brew "cmake"
brew "ninja"
brew "python"
brew "dtc"
brew "cpio"            # GNU cpio: the elfloader archive needs --append
brew "mtools"          # FAT32 boot partition without mounting
brew "e2fsprogs"       # ext2 system partition (mke2fs) and disk checks (e2fsck, debugfs); keg-only
brew "qemu"
cask "virtualbox"      # 7.2+, for vbox-create and vbox-test
