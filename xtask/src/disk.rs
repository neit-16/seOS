//! Disk images: GPT, the A/B layout, the partitions and what goes in them.

use super::*;

/// CRC-32 (IEEE), as GPT requires.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

/// A zeroed disk of `sectors` 512-byte sectors with a GPT holding one EFI system partition
/// over sectors `first..=last` (protective MBR, primary and backup tables).
/// A partition of the GPT: type, name, first and last sector.
pub(crate) type Part = ([u8; 16], &'static str, u64, u64);

/// GPT partition types, in GPT byte order (the first three fields little-endian).
pub(crate) const ESP_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
/// ADR-62: the A/B disk's own types; `abi::disk` and `boot/chooser` have the same.
pub(crate) const DATA_TYPE: [u8; 16] = [
    0x7a, 0xda, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x01,
];
pub(crate) const SYS_A_TYPE: [u8; 16] = [
    0x00, 0x5a, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0a, 0x01,
];
pub(crate) const SYS_B_TYPE: [u8; 16] = [
    0x00, 0x5b, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x01,
];
pub(crate) const STATE_TYPE: [u8; 16] = [
    0xa7, 0x57, 0x05, 0x5e, 0x6e, 0x6d, 0x6b, 0x4c, 0x9a, 0x3a, 0x00, 0x00, 0x00, 0x00, 0x05, 0x01,
];
pub(crate) const BOOT_A_TYPE: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0a, 0x01,
];
pub(crate) const BOOT_B_TYPE: [u8; 16] = [
    0x9e, 0x3e, 0x6c, 0x6f, 0x8a, 0x2b, 0x1d, 0x4b, 0x9c, 0x55, 0x5e, 0x05, 0xb0, 0x07, 0x0b, 0x01,
];

pub(crate) fn gpt(sectors: u64, parts: &[Part]) -> Vec<u8> {
    const DISK_ID: [u8; 16] = *b"sel4-os-disk-id!";
    let mut disk = vec![0u8; (sectors * 512) as usize];

    let mbr = &mut disk[446..512];
    mbr[4] = 0xee; // protective partition covering the whole disk
    mbr[8..12].copy_from_slice(&1u32.to_le_bytes());
    mbr[12..16].copy_from_slice(&((sectors - 1).min(u32::MAX as u64) as u32).to_le_bytes());
    mbr[64..66].copy_from_slice(&[0x55, 0xaa]);

    let mut entries = vec![0u8; 128 * 128];
    for (k, &(kind, name, first, last)) in parts.iter().enumerate() {
        let e = &mut entries[k * 128..(k + 1) * 128];
        e[0..16].copy_from_slice(&kind);
        // A unique partition GUID, fixed so that builds are reproducible.
        let mut id = *b"seos-part-......";
        id[10..10 + name.len().min(6)].copy_from_slice(&name.as_bytes()[..name.len().min(6)]);
        id[15] = b'0' + k as u8;
        e[16..32].copy_from_slice(&id);
        e[32..40].copy_from_slice(&first.to_le_bytes());
        e[40..48].copy_from_slice(&last.to_le_bytes());
        for (i, c) in name.encode_utf16().enumerate() {
            e[56 + 2 * i..58 + 2 * i].copy_from_slice(&c.to_le_bytes());
        }
    }
    let entries_crc = crc32(&entries);

    let header = |at: u64, other: u64, table: u64| {
        let mut h = [0u8; 92];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&at.to_le_bytes());
        h[32..40].copy_from_slice(&other.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&(sectors - 34).to_le_bytes());
        h[56..72].copy_from_slice(&DISK_ID);
        h[72..80].copy_from_slice(&table.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        h
    };
    let mut put = |lba: u64, bytes: &[u8]| {
        let at = (lba * 512) as usize;
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(1, &header(1, sectors - 1, 2));
    put(2, &entries);
    put(sectors - 33, &entries);
    put(sectors - 1, &header(sectors - 1, 1, sectors - 33));
    disk
}

/// ADR-62: the A/B disk, as (first, last) sectors, 1 MiB aligned.
pub(crate) struct Layout {
    pub(crate) esp: (u64, u64),
    pub(crate) state: (u64, u64),
    pub(crate) boot_a: (u64, u64),
    pub(crate) boot_b: (u64, u64),
    pub(crate) data: (u64, u64),
    pub(crate) sys_a: (u64, u64),
    pub(crate) sys_b: (u64, u64),
}

pub(crate) const STATE_SECTORS: u64 = 1 << 11;
pub(crate) const BOOT_SECTORS: u64 = 8 << 11;

/// A system slot: `/bin`, `/sbin` and `/usr` (about 20 MB; the test suites are on the data
/// partition, in `/usr/local`).
pub(crate) fn sys_slot_sectors() -> u64 {
    48 << 11
}

/// ESP, slots' state, boot slots A and B, the data partition, system slots A and B (at the
/// end, before the backup GPT).
pub(crate) fn layout() -> Result<Layout> {
    let sectors = disk_sectors();
    let slot = sys_slot_sectors();
    let esp = (ESP_FIRST, ESP_FIRST + ESP_SECTORS - 1);
    let state = (esp.1 + 1, esp.1 + STATE_SECTORS);
    let boot_a = (state.1 + 1, state.1 + BOOT_SECTORS);
    let boot_b = (boot_a.1 + 1, boot_a.1 + BOOT_SECTORS);
    let end = (sectors - 34) / 2048 * 2048;
    let data_min = boot_b.1 + 1 + (32 << 11);
    if end < data_min + 2 * slot {
        return Err(format!("a {} MiB disk is too small", sectors >> 11));
    }
    Ok(Layout {
        esp,
        state,
        boot_a,
        boot_b,
        data: (boot_b.1 + 1, end - 2 * slot - 1),
        sys_a: (end - 2 * slot, end - slot - 1),
        sys_b: (end - slot, end - 1),
    })
}

/// A disk image (ADR-21): GPT with an EFI system partition (FAT32, holding
/// \EFI\BOOT\BOOTAA64.EFI when `efi` is given) and the system partition (ext2 made by mke2fs
/// from a small tree: /etc/fs, /home, /tmp).
/// `efi`: the EFI image and the machine it is for (`vbox`, `qemu-efi`); none for QEMU's
/// `-kernel` disks.
pub(crate) fn disk_image(path: &Path, efi: Option<(&Path, Platform)>) -> Result {
    // the kind of machine, in the slot's os-release (`update` compares bundles').
    let variant = efi.map_or(Platform::Qemu.name(), |(_, p)| p.name());
    let efi = efi.map(|(e, _)| e);
    for (t, hint) in [
        ("mformat", "brew install mtools"),
        ("mke2fs", "brew install e2fsprogs"),
    ] {
        if !has_tool(t) {
            return Err(format!("{t} is required ({hint})"));
        }
    }
    let sectors = disk_sectors();
    let l = layout()?;
    let dir = path.parent().unwrap().to_path_buf();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // The system partition: mke2fs into its own file, then copied into place.
    let tree = dir.join("rootfs");
    let _ = fs::remove_dir_all(&tree);
    for d in ["bin", "etc", "home", "tmp"] {
        fs::create_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
    }
    let write = |p: &str, data: &[u8]| fs::write(tree.join(p), data).map_err(|e| e.to_string());
    // ADR-62: in the system slot, which an update replaces (`/etc` stays).
    fs::create_dir_all(tree.join("usr/lib")).map_err(|e| e.to_string())?;
    write(
        "usr/lib/os-release",
        format!(
            "NAME=seOS\nID=seos\nVERSION_ID={VERSION}\nVARIANT_ID={variant}\nPRETTY_NAME=\"seOS {VERSION}\"\n"
        )
        .as_bytes(),
    )?;
    write(
        "etc/fs",
        b"# Block cache size of fs, in KiB (at most 2024).\ncache_kib=2048\n",
    )?;
    write(
        "etc/ui",
        b"# Screen size in pixels (at least 640 x 480), applied at the next login screen.\n# Above 1920 x 1080, raise ui's memory in /etc/services: the framebuffer takes\n# width x height x 4 bytes, rounded up to a power of two (8 MiB here).\nwidth = 1920\nheight = 1080\n",
    )?;
    write(
        "etc/apps",
        "# The desktop's application menu, one per line: name | command | icon.\n\
         Terminal | terminal | ▣\n\
         Text Editor | editor | ▤\n\
         File Manager | files | ▦\n\
         System Info | sysinfo | ◉\n\
         Paint | paint-demo | ◆\n"
            .as_bytes(),
    )?;
    // new inbound connections blocked, except the web servers', mDNS and
    // ping. `fw allow …` adds rules; `fw reload` after editing.
    write(
        "etc/firewall",
        b"# The packet filter. First matching rule wins; see `fw` and the user guide.\n\
          in = deny\n\
          out = allow\n\
          log = on\n\
          allow = in tcp port 22      # sshd\n\
          allow = in tcp port 80      # httpd\n\
          allow = in tcp port 8443    # httpd --tls\n\
          allow = in udp port 5353    # mDNS (<hostname>.local)\n\
          allow = in icmp             # ping\n",
    )?;
    // the daemons svcmgr runs at boot.
    write(
        "etc/services",
        b"# Changes to the system services (restart, memory; see services.md) and the daemons\n\
          # that svcmgr starts at boot and again when they end.\n\
          \n\
          [daemon httpd]\n\
          binary = /bin/httpd\n\
          args = --tls 8443\n\
          user = root\n\
          restart = always\n\
          \n\
          [daemon sshd]\n\
          binary = /bin/sshd\n\
          user = root\n\
          restart = always\n",
    )?;
    write(
        "etc/shrc",
        b"# Run by the shell when it starts, one command per line.\nexport EDITOR=edit\n",
    )?;
    install_programs(&tree)?;
    // what only tests use (the WASI test suite, applications), not in release disks.
    // ADR-63: test bundles for `update verify`: whole, altered, untrusted.
    if !reproducible() {
        let tests = tree.join("usr/local/share/update-tests");
        fs::create_dir_all(&tests).map_err(|e| e.to_string())?;
        let boot = b"seOS update test: a boot image\n".repeat(160);
        let (records, _) = sys_records(
            &[
                vec![0u8; 4096],
                vec![1u8; 4096],
                vec![0u8; 8192],
                vec![3u8; 4096],
            ]
            .concat(),
        );
        let key = aotc::update_key()?;
        let good = bundle_bytes("999.0.1-test", variant, &boot, &records, 8, &key);
        let old = bundle_bytes("0.0.1", variant, &boot, &records, 8, &key);
        let other = if variant == "vbox" {
            "qemu-efi"
        } else {
            "vbox"
        };
        let foreign = bundle_bytes("999.0.1-test", other, &boot, &records, 8, &key);
        let mut bad = good.clone();
        bad[update::HEADER + 10] ^= 1;
        let untrusted = bundle_bytes("999.0.1-test", variant, &boot, &records, 8, &[9u8; 32]);
        for (name, b) in [
            ("good", &good),
            ("bad", &bad),
            ("untrusted", &untrusted),
            ("old", &old),
            ("foreign", &foreign),
        ] {
            fs::write(tests.join(format!("{name}.upd")), b).map_err(|e| e.to_string())?;
        }
    }
    if !reproducible() {
        wasi::install(&tree)?;
    }
    // the WebAssembly specification tests (`cargo xtask spec` only).
    if spec::wanted() {
        spec::install(&tree)?;
    }
    // real WebAssembly software (`cargo xtask workloads` only).
    if workloads::wanted() {
        workloads::install(&tree)?;
    }
    install_accounts(&tree)?;
    if reproducible() {
        set_times(&tree)?;
    }
    // ADR-62: `/bin`, `/sbin` and `/usr` go to system slot A (ext2, read-only at
    // run time); the rest, with those three empty, to the data partition (ext3). They are moved
    // out of the tree for `mke2fs`, then back (`budget` measures the whole tree).
    let systree = dir.join("systree");
    let _ = fs::remove_dir_all(&systree);
    fs::create_dir_all(&systree).map_err(|e| e.to_string())?;
    // `/usr/local`: the machine's own programs (`/usr/local/bin`) and, on test disks, the test
    // suites, on the data partition; the slot has it empty (which `ls /usr` shows).
    let local = dir.join("local");
    let _ = fs::remove_dir_all(&local);
    fs::create_dir_all(tree.join("usr/local/bin")).map_err(|e| e.to_string())?;
    let mv = |a: &Path, b: &Path| fs::rename(a, b).map_err(|e| format!("{}: {e}", a.display()));
    mv(&tree.join("usr/local"), &local)?;
    for d in ["bin", "sbin", "usr"] {
        mv(&tree.join(d), &systree.join(d))?;
        fs::create_dir(tree.join(d)).map_err(|e| e.to_string())?;
    }
    fs::create_dir(systree.join("usr/local")).map_err(|e| e.to_string())?;
    mv(&local, &tree.join("usr/local"))?;
    let sys = dir.join("sys.img");
    let _ = fs::remove_file(&sys);
    let made = sh(tool("mke2fs")
        .args([
            "-q",
            "-t",
            "ext2",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-L",
            "seos-sys",
            "-F",
        ])
        .args(if reproducible() {
            vec![
                "-U",
                "5e05e050-0000-4000-8000-000000000003",
                "-E",
                "hash_seed=5e05e050-0000-4000-8000-000000000004",
            ]
        } else {
            vec![]
        })
        .arg("-d")
        .arg(&systree)
        .arg(&sys)
        .arg(format!("{}k", (l.sys_a.1 + 1 - l.sys_a.0) / 2)))
    .and_then(|()| set_owners(&systree, &sys));
    made?;
    // ADR-64: on test disks that boot through the chooser, this very system as a
    // bundle (`update_tests`: A to B and back).
    if let Some(efi) = efi.filter(|_| !reproducible()) {
        let boot = fs::read(efi).map_err(|e| e.to_string())?;
        let (records, blocks) = sys_records(&fs::read(&sys).map_err(|e| e.to_string())?);
        let bundle = bundle_bytes(
            UPDATE_TEST_VERSION,
            variant,
            &boot,
            &records,
            blocks,
            &aotc::update_key()?,
        );
        fs::write(tree.join("usr/local/share/update-tests/real.upd"), bundle)
            .map_err(|e| e.to_string())?;
    }
    let part = dir.join("system.img");
    let _ = fs::remove_file(&part);
    let kib = (l.data.1 + 1 - l.data.0) / 2; // 512-byte sectors
    sh(tool("mke2fs")
        .args([
            "-q",
            // ADR-52: ext3, a 4 MiB journal (fs writes metadata through it).
            "-t",
            "ext3",
            "-J",
            "size=4",
            "-b",
            "4096",
            "-O",
            "^dir_index",
            "-L",
            "seOS",
            "-F",
        ])
        .args(if reproducible() {
            vec![
                "-U",
                "5e05e050-0000-4000-8000-000000000001",
                "-E",
                "hash_seed=5e05e050-0000-4000-8000-000000000002",
            ]
        } else {
            vec![]
        })
        .arg("-d")
        .arg(&tree)
        .arg(&part)
        .arg(format!("{kib}k")))?;
    set_owners(&tree, &part)?;
    // The tree whole again (the data partition is made).
    mv(&tree.join("usr/local"), &local)?;
    for d in ["bin", "sbin", "usr"] {
        fs::remove_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
        mv(&systree.join(d), &tree.join(d))?;
    }
    fs::remove_dir(tree.join("usr/local")).map_err(|e| e.to_string())?;
    mv(&local, &tree.join("usr/local"))?;
    let mut disk = gpt(
        sectors,
        &[
            (ESP_TYPE, "EFI", l.esp.0, l.esp.1),
            (STATE_TYPE, "seos-state", l.state.0, l.state.1),
            (BOOT_A_TYPE, "seos-boot-a", l.boot_a.0, l.boot_a.1),
            (BOOT_B_TYPE, "seos-boot-b", l.boot_b.0, l.boot_b.1),
            (DATA_TYPE, "seos-data", l.data.0, l.data.1),
            (SYS_A_TYPE, "seos-sys-a", l.sys_a.0, l.sys_a.1),
            (SYS_B_TYPE, "seos-sys-b", l.sys_b.0, l.sys_b.1),
        ],
    );
    let mut put = |first: u64, bytes: &[u8]| {
        let at = (first * 512) as usize;
        disk[at..at + bytes.len()].copy_from_slice(bytes);
    };
    put(l.data.0, &fs::read(&part).map_err(|e| e.to_string())?);
    put(l.sys_a.0, &fs::read(&sys).map_err(|e| e.to_string())?);
    // The UEFI boot (VirtualBox, `qemu-efi`): the elfloader's image in boot slot A, which the
    // chooser on the ESP starts.
    if let Some(efi) = efi {
        let image = fs::read(efi).map_err(|e| e.to_string())?;
        if image.len() as u64 > BOOT_SECTORS * 512 {
            return Err(format!(
                "{}: {} bytes, over a boot slot",
                efi.display(),
                image.len()
            ));
        }
        put(l.boot_a.0, &image);
    }
    fs::write(path, disk).map_err(|e| e.to_string())?;
    let esp = format!("{}@@{}", path.display(), ESP_FIRST * 512);
    let mtools = |t: &str, args: &[&str]| sh(Command::new(t).arg("-i").arg(&esp).args(args));
    let size = (l.esp.1 - l.esp.0 + 1).to_string();
    let hidden = ESP_FIRST.to_string();
    mtools(
        "mformat",
        &[
            "-F", "-v", "SEL4", "-N", "5E05E050", "-T", &size, "-H", &hidden, "-h", "1", "-s",
            "63", "::",
        ],
    )?;
    if efi.is_some() {
        let chooser = chooser()?;
        mtools("mmd", &["::/EFI", "::/EFI/BOOT"])?;
        mtools(
            "mcopy",
            &[&chooser.display().to_string(), "::/EFI/BOOT/BOOTAA64.EFI"],
        )?;
    }
    Ok(())
}

/// ADR-62: `boot/chooser`, the UEFI application that starts a boot slot (its own
/// workspace and target, `aarch64-unknown-uefi`).
pub(crate) fn chooser() -> Result<PathBuf> {
    let dir = root().join("boot/chooser");
    sh(cargo().current_dir(&dir).args(["build", "-q", "--release"]))?;
    Ok(dir.join("target/aarch64-unknown-uefi/release/chooser.efi"))
}

/// Demo commands installed as `#!/bin/demo` stubs (the others are self-test programs).
pub(crate) const DEMO_COMMANDS: &[&str] = &[
    "hello",
    "exit",
    "counter",
    "spin",
    "crash",
    "greet",
    "typing",
    "parent",
    "wx",
    "hog",
    "input-demo",
];
/// Graphical programs installed as `#!/bin/desk` stubs.
pub(crate) const DESK_COMMANDS: &[&str] = &[
    "session",
    "terminal",
    "files",
    "editor",
    "sysinfo",
    "paint-demo",
    "hello-window",
    "hang",
];
/// Measurement commands installed as `#!/bin/bench` stubs.
pub(crate) const BENCH_COMMANDS: &[&str] = &[
    "fsbench",
    "cpubench",
    "grab",
    "shrink",
    "membench",
    // programs asking `fs` at once.
    "ipcload",
    "ptytest",
    "fscrash",
    "blkcrash",
    // file system churn for the power cut test.
    "fsload",
    "usbtest",
    "mkbig",
    "netbench",
    "netcrash",
    "nettest",
    "pipebench",
    "sectest",
    "stress",
    "fuzz",
    "soak",
    // idle sleeps counting missed timer interrupts (`cargo xtask timers`).
    "timers",
];

/// `/bin`: `core` and a `#!/bin/core` stub per command of apps/coreutils/commands.txt,
/// the shell, `demo` with its stubs; `/home/sample`, a program to install by copying it.
pub(crate) fn install_programs(tree: &Path) -> Result {
    let copy = |elf: &str, to: &str| {
        fs::copy(app_elf(elf), tree.join(to))
            .map(drop)
            .map_err(|e| format!("{}: {e}", app_elf(elf).display()))
    };
    copy("coreutils", "bin/core")?;
    copy("shell", "bin/shell")?;
    copy("demo", "bin/demo")?;
    // Headless: no desktop programs (the edge device's disk).
    if !headless() {
        copy("desk", "bin/desk")?;
    }
    copy("bench", "bin/bench")?;
    copy("fetch", "bin/fetch")?;
    copy("httpd", "bin/httpd")?;
    copy("sshd", "bin/sshd")?;
    copy("wasm", "bin/wasm")?;
    // ADR-42: signed modules compiled ahead of time, on Wasmtime.
    copy("aot", "bin/aot")?;
    // test modules for `run` (tests/wasm, Rust for wasm32-wasip1) in /usr/share/wasm.
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(root().join("tests/wasm/Cargo.toml")))?;
    let modules = tree.join("usr/share/wasm");
    fs::create_dir_all(&modules).map_err(|e| e.to_string())?;
    for m in [
        "hello", "trap", "probe", "files", "escape", "beat", "netprobe", "crash", "tick", "simd",
        "cpu",
    ] {
        let built = root().join(format!("tests/wasm/target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, modules.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // ADR-43: WASI Preview 2 components (wasm32-wasip2) in /usr/share/wasm/p2.
    const P2: [&str; 6] = ["hello", "files", "escape2", "probe2", "netprobe2", "crash"];
    let mut build = cargo();
    build.args(["build", "-q", "--release", "--target", "wasm32-wasip2"]);
    for m in P2 {
        build.args(["--bin", m]);
    }
    sh(build
        .arg("--manifest-path")
        .arg(root().join("tests/wasm/Cargo.toml")))?;
    fs::create_dir_all(modules.join("p2")).map_err(|e| e.to_string())?;
    for m in P2 {
        let built = root().join(format!("tests/wasm/target/wasm32-wasip2/release/{m}.wasm"));
        fs::copy(&built, modules.join(format!("p2/{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // beat's manifest (a daemon in the tests); escape's box, with a symbolic link
    // out of it to /etc (fs follows none).
    fs::write(
        modules.join("beat.toml"),
        "# What beat.wasm is given.\ndirs = [\"/var/lib/beat:/\"]\nmemory_mib = 2\n",
    )
    .map_err(|e| e.to_string())?;
    // ADR-62: the escape tests make links in it: on the data partition.
    let boxed = tree.join("usr/local/share/wasm/box");
    fs::create_dir_all(&boxed).map_err(|e| e.to_string())?;
    fs::write(boxed.join("inside.txt"), "inside the box\n").map_err(|e| e.to_string())?;
    let _ = fs::remove_file(boxed.join("out"));
    std::os::unix::fs::symlink("/etc", boxed.join("out")).map_err(|e| e.to_string())?;
    // the examples (examples/wasm), with their manifests and pages.
    let examples = root().join("examples/wasm");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(examples.join("Cargo.toml")))?;
    let shown = modules.join("examples");
    fs::create_dir_all(shown.join("www")).map_err(|e| e.to_string())?;
    fs::create_dir_all(tree.join("var/lib/counter")).map_err(|e| e.to_string())?;
    for m in ["web", "counter", "wc", "grep"] {
        let built = examples.join(format!("target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, shown.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    // ADR-43: a WASI 0.2 HTTP component (examples/wasm-http).
    let http = root().join("examples/wasm-http");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip2",
            "--manifest-path",
        ])
        .arg(http.join("Cargo.toml")))?;
    fs::copy(
        http.join("target/wasm32-wasip2/release/hello_http.wasm"),
        shown.join("hello_http.wasm"),
    )
    .map_err(|e| format!("hello_http.wasm: {e}"))?;
    for f in ["web.toml", "counter.toml", "www/index.html"] {
        fs::copy(examples.join(f), shown.join(f)).map_err(|e| format!("{f}: {e}"))?;
    }
    // ADR-44: the packet-filter plugins (examples/wasm-netfilter), and the configs
    // the tests load them with.
    let plugins = root().join("examples/wasm-netfilter");
    sh(cargo()
        .args([
            "build",
            "-q",
            "--release",
            "--target",
            "wasm32-wasip1",
            "--manifest-path",
        ])
        .arg(plugins.join("Cargo.toml")))?;
    let nf = modules.join("netfilter");
    fs::create_dir_all(&nf).map_err(|e| e.to_string())?;
    for m in ["block", "ratelimit", "count", "faulty"] {
        let built = plugins.join(format!("target/wasm32-wasip1/release/{m}.wasm"));
        fs::copy(&built, nf.join(format!("{m}.wasm")))
            .map_err(|e| format!("{}: {e}", built.display()))?;
    }
    for (name, text) in [
        (
            "test-blocked.txt",
            "# The tests' list: QEMU's DNS address.\n10.0.2.3/32\n",
        ),
        ("trap.txt", "trap\n"),
        ("loop.txt", "loop\n"),
        ("rate.txt", "100\n"),
    ] {
        fs::write(nf.join(name), text).map_err(|e| e.to_string())?;
    }
    // ADR-42: test disks carry each module compiled for /bin/aot, signed with the
    // development key `/etc/aot-keys` names (release disks: neither).
    if !reproducible() {
        let key = aotc::dev_key()?;
        aotc::sign_dir(&modules, &key)?;
        aotc::sign_dir(&modules.join("p2"), &key)?;
        aotc::sign_dir(&nf, &key)?;
        aotc::sign_dir(&shown, &key)?;
        fs::write(
            tree.join("etc/aot-keys"),
            format!(
                "# Keys trusted to sign compiled WebAssembly modules (ADR-42), one per line.
{}",
                aotc::key_line(&key, "xtask development key")
            ),
        )
        .map_err(|e| e.to_string())?;
    }
    // The module the fuzzer found: 638,280 imports claimed in 86 bytes.
    fs::copy(
        root().join("tests/wasm/bad/import-count.wasm"),
        modules.join("bad-imports.wasm"),
    )
    .map_err(|e| e.to_string())?;
    copy("sample", "home/sample")?;
    copy("login", "bin/login")?;
    fs::create_dir_all(tree.join("sbin")).map_err(|e| e.to_string())?;
    copy("net", "sbin/net")?;
    copy("svcmgr", "sbin/svcmgr")?;
    let commands = fs::read_to_string(root().join("apps/coreutils/commands.txt"))
        .map_err(|e| e.to_string())?;
    let core = commands
        .lines()
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split('\t').next())
        .filter(|n| !n.is_empty())
        .map(|n| (n, "core"));
    let others = DEMO_COMMANDS
        .iter()
        .map(|&n| (n, "demo"))
        .chain(BENCH_COMMANDS.iter().map(|&n| (n, "bench")))
        .chain(
            DESK_COMMANDS
                .iter()
                .filter(|_| !headless())
                .map(|&n| (n, "desk")),
        )
        .chain(["sudo", "passwd", "useradd", "userdel"].map(|n| (n, "login")))
        // ssh-keygen shares sshd's binary (its ed25519).
        .chain([("ssh-keygen", "sshd")])
        // `run app.wasm` is /bin/wasm.
        .chain([("run", "wasm")]);
    for (name, target) in core.chain(others) {
        fs::write(tree.join("bin").join(name), format!("#!/bin/{target}\n"))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// The demo accounts (passwords in docs/user-guide/accounts.md, to be changed at the
/// first login): name, uid, gid, home, password.
pub(crate) const ACCOUNTS: &[(&str, u32, u32, &str, &str)] = &[
    ("root", 0, 0, "/root", "root"),
    ("alice", 1000, 100, "/home/alice", "alice"),
    ("bob", 1001, 100, "/home/bob", "bob"),
];

/// `/etc/users` (Argon2id hashes with random salts, the cost `login` uses), `/etc/names`,
/// `/etc/groups` (`admin` may use sudo) and the home directories.
pub(crate) fn install_accounts(tree: &Path) -> Result {
    let mut users = String::from("# name:uid:gid:home:argon2id$m=KiB,t=passes$salt$hash:flags\n");
    let mut names = String::from("# name:uid:gid:home (readable by everyone; see /etc/users)\n");
    let hex = |b: &[u8]| -> String { b.iter().map(|x| format!("{x:02x}")).collect() };
    let mut urandom = fs::File::open("/dev/urandom").map_err(|e| e.to_string())?;
    for &(name, uid, gid, home, password) in ACCOUNTS {
        let mut salt = [0u8; 16];
        if reproducible() {
            // Release: the same salts every build. These passwords must be changed at the first
            // login anyway (`change`), and every copy of the OVA has the same ones.
            fixed_bytes(&format!("salt {name}"), &mut salt);
        } else {
            urandom.read_exact(&mut salt).map_err(|e| e.to_string())?;
        }
        let params = argon2::Params::new(8192, 3, 1, Some(32)).map_err(|e| e.to_string())?;
        let a = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params);
        let mut out = [0u8; 32];
        a.hash_password_into(password.as_bytes(), &salt, &mut out)
            .map_err(|e| e.to_string())?;
        users.push_str(&format!(
            "{name}:{uid}:{gid}:{home}:argon2id$m=8192,t=3${}${}:change\n",
            hex(&salt),
            hex(&out)
        ));
        names.push_str(&format!("{name}:{uid}:{gid}:{home}\n"));
        fs::create_dir_all(tree.join(home.trim_start_matches('/'))).map_err(|e| e.to_string())?;
    }
    let write = |p: &str, data: &str| fs::write(tree.join(p), data).map_err(|e| e.to_string());
    write("etc/users", &users)?;
    write("etc/names", &names)?;
    write(
        "etc/groups",
        "# name:gid:members\nroot:0:\nadmin:10:alice\nusers:100:alice,bob\n",
    )?;
    for d in ["var/log", "var/lib", "var/www"] {
        fs::create_dir_all(tree.join(d)).map_err(|e| e.to_string())?;
    }
    // The first boot's seed (devices mixes it with its own entropy; fs replaces it every boot).
    let mut seed = [0u8; 32];
    if reproducible() {
        fixed_bytes("random seed", &mut seed);
    } else {
        urandom.read_exact(&mut seed).map_err(|e| e.to_string())?;
    }
    fs::write(tree.join("var/lib/random-seed"), seed).map_err(|e| e.to_string())?;
    // M1 step 8: a private file of bob's that alice tries to read.
    fs::write(tree.join("home/bob/notes.txt"), "bob's private notes\n")
        .map_err(|e| e.to_string())?;
    fs::write(
        tree.join("var/www/index.html"),
        "<!doctype html>\n<title>seOS</title>\n<h1>Hello from seOS</h1>\n<p>Served by httpd on seL4.</p>\n",
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

/// Owners and permissions in the system partition (`mke2fs -d` copies the host's): everything
/// root's, `/etc/users` and `/root` private, homes their users', `/tmp` for everyone.
pub(crate) fn set_owners(tree: &Path, part: &Path) -> Result {
    let mut script = String::new();
    let mut stack = vec![tree.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for e in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            let path = e.path();
            let rel = format!("/{}", path.strip_prefix(tree).unwrap().display());
            // Not followed: a symbolic link stays one (the earlier box/out -> /etc), and the
            // Mac's own files are never walked.
            let kind = e.file_type().map_err(|e| e.to_string())?;
            let is_dir = kind.is_dir();
            let mode = match rel.as_str() {
                _ if kind.is_symlink() => 0o120777,
                "/etc/users" | "/var/lib/random-seed" | "/home/bob/notes.txt" => 0o100600,
                // The network service's image: init starts it, nobody else needs it.
                "/sbin/net" => 0o100700,
                // The daemons' supervisor: login starts it as root.
                "/sbin/svcmgr" => 0o100700,
                "/root" => 0o40700,
                "/tmp" => 0o41777,
                _ if is_dir => 0o40755,
                _ if rel.starts_with("/bin/") || rel == "/home/sample" => 0o100755,
                _ => 0o100644,
            };
            let (uid, gid) = ACCOUNTS
                .iter()
                .find(|a| rel == a.3 || rel.starts_with(&format!("{}/", a.3)))
                .map_or((0, 0), |a| (a.1, a.2));
            script.push_str(&format!(
                "sif {rel} uid {uid}\nsif {rel} gid {gid}\nsif {rel} mode 0{mode:o}\n"
            ));
            if is_dir {
                stack.push(path);
            }
        }
    }
    script.push_str("sif / uid 0\nsif / gid 0\nsif / mode 040755\n");
    let file = part.with_extension("owners");
    fs::write(&file, script).map_err(|e| e.to_string())?;
    let out = tool("debugfs")
        .arg("-w")
        .arg("-f")
        .arg(&file)
        .arg(part)
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("debugfs: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(())
}

/// ADR-52: the power cut in the middle of writes, three times on the same disk at
/// different moments of `fsload`'s churn. After each: the host replays the journal and
/// `e2fsck` is clean, and a file `sync`ed before the cut reads back whole. Each next boot
/// mounts what the last cut left (seOS's own replay). `session(name, steps)` boots the disk
/// and cuts the power when the steps end; `check(path)` is `host_check` on that disk.
pub(crate) fn power_cut_during_writes(
    session: &dyn Fn(&str, &[Step]) -> Result,
    check: &dyn Fn(&str) -> Result<String>,
) -> Result {
    for (k, ms) in [700u64, 1900, 3100].into_iter().enumerate() {
        let save: &'static str = Box::leak(
            format!("echo kept-{k} > /root/kept.txt; sync; echo synced-{k}\r").into_boxed_str(),
        );
        let synced: &'static str = Box::leak(format!("synced-{k}").into_boxed_str());
        let wait: &'static dyn Fn() -> Result = Box::leak(Box::new(move || {
            thread::sleep(Duration::from_millis(ms));
            Ok(())
        }));
        session(
            &format!("power-cut-writes-{k}"),
            &[
                Step::Expect("login: "),
                Step::Send("root\r"),
                Step::Expect("Password: "),
                Step::Send("root-pw\r"),
                Step::Expect("/root> "),
                Step::Send(save),
                Step::Expect(synced),
                Step::Expect("> "),
                Step::Send("fsload 60\r"),
                Step::Expect("fsload: running"),
                // The session ends by cutting the VM's power in the middle of the churn.
                Step::Do(wait),
            ],
        )?;
        let kept = check("/root/kept.txt")?;
        if kept != format!("kept-{k}\n") {
            return Err(format!(
                "power cut {k} ({ms} ms into the writes): /root/kept.txt holds {kept:?}"
            ));
        }
        println!("power cut during writes {k} ({ms} ms in): e2fsck clean, the synced file whole");
    }
    println!("power cut during writes test: PASS");
    Ok(())
}

/// Checks the system partition of a raw disk image with the host's e2fsprogs: `e2fsck` replays
/// its journal and finds no error, and `debugfs` reads `path` from it. Returns that file's contents.
pub(crate) fn host_check(disk: &Path, path: &str) -> Result<String> {
    // ADR-62: the data partition; the system slot is checked too, below.
    let l = layout()?;
    let (first, last) = l.data;
    let raw = fs::read(disk).map_err(|e| format!("{}: {e}", disk.display()))?;
    let part = disk.with_extension("check.img");
    fs::write(
        &part,
        &raw[(first * 512) as usize..((last + 1) * 512) as usize],
    )
    .map_err(|e| e.to_string())?;
    // ADR-52: the journal replayed first (nothing else repaired), as the next mount
    // would; then the strict check.
    let replay = tool("e2fsck")
        .args(["-y", "-E", "journal_only"])
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    if !replay.status.success() {
        return Err(format!(
            "e2fsck could not replay the journal of {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&replay.stdout)
        ));
    }
    let fsck = tool("e2fsck")
        .arg("-fn")
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    if !fsck.status.success() {
        return Err(format!(
            "e2fsck found errors on {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&fsck.stdout)
        ));
    }
    let cat = tool("debugfs")
        .args(["-R", &format!("cat {path}")])
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    // System slot A: read-only at run time, so as it was made.
    let (first, last) = l.sys_a;
    fs::write(
        &part,
        &raw[(first * 512) as usize..((last + 1) * 512) as usize],
    )
    .map_err(|e| e.to_string())?;
    let sys = tool("e2fsck")
        .arg("-fn")
        .arg(&part)
        .output()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&part);
    if !sys.status.success() {
        return Err(format!(
            "e2fsck found errors on system slot A of {}:\n{}",
            disk.display(),
            String::from_utf8_lossy(&sys.stdout)
        ));
    }
    Ok(String::from_utf8_lossy(&cat.stdout).into_owned())
}

/// VirtualBox boot disk: the disk image with the EFI loader built for VirtualBox's DTS.
/// The boot disk of an EFI platform (`vbox` or `qemu-efi`): GPT, the EFI elfloader in the EFI
/// partition, the system partition.
/// Every file and directory under `dir` gets `RELEASE_EPOCH` as its time (`mke2fs -d` copies
/// the host's).
pub(crate) fn set_times(dir: &Path) -> Result {
    let t = std::time::UNIX_EPOCH + Duration::from_secs(RELEASE_EPOCH);
    for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let (path, kind) = (entry.path(), entry.file_type().map_err(|e| e.to_string())?);
        // A symbolic link is left as it is: following one (the earlier box/out -> /etc) would
        // reach the Mac's own files.
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            set_times(&path)?;
        }
        fs::File::open(&path)
            .and_then(|f| f.set_modified(t))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}
