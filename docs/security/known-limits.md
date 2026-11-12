# Known security limits

Written for the release notes; each item says when it is addressed.

| Limit | Why | Until |
|---|---|---|
| **DMA without an IOMMU.** A driver that programs a device for DMA (today `fs` with the NVMe disk) can make the device read or write any physical memory, the kernel's included. | VirtualBox ARM offers no IOMMU (`IommuType_None`), and QEMU's would not match it. seL4's capability isolation does not cover device DMA. | No fix planned for the first release: drivers (`fs`, later `net`, `ui`'s USB) are trusted system processes. |
| **No file permissions yet.** Any program can read, write and remove any file. ext2 stores owner and mode bits; `fs` ignores them. | Users arrive. | earlier (permission layer in `fs`'s VFS, no change to the application interface). |
| **Any program can power the machine off** (`devices::SHUTDOWN`, `REBOOT`) and set `fs`'s write-back alarm (`devices::ALARM`, harmless). | No users yet. |. |
| **No journal on the disk.** A power cut loses up to a second of changes and, if it hits a write-back, can damage the file system. | ext2 without journal (ADR-21). | After the first release. |
| **Test hooks in test builds only.** `fs --selftest` accepts `CRASH` (it panics on purpose, to test its restart). | Testing the restart path. | Normal builds (`run`, `image`) start `fs` without `--selftest`. |
