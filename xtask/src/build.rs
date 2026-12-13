//! Fetching seL4 and the tools; building the kernel, `init`, the programs and the boot image.

use super::*;

pub(crate) fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd
}

/// Clones `repo` at its pinned commit if missing, and refuses any other commit.
pub(crate) fn fetch(repo: &Repo) -> Result<PathBuf> {
    let dir = root().join(repo.dir);
    if !dir.exists() {
        // Only the pinned commit, not the whole history: much faster on a first setup.
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        sh(git(&dir).args(["init", "-q"]))?;
        let fetched = sh(git(&dir).args(["fetch", "-q", "--depth", "1", repo.url, repo.commit]));
        if let Err(e) = fetched.and_then(|()| sh(git(&dir).args(["checkout", "-q", "FETCH_HEAD"])))
        {
            let _ = fs::remove_dir_all(&dir);
            return Err(e);
        }
    }
    let head = stdout(git(&dir).args(["rev-parse", "HEAD"]))?;
    if head != repo.commit {
        return Err(format!(
            "{} is at {head}, expected {}; delete it to refetch",
            repo.dir, repo.commit
        ));
    }
    Ok(dir)
}

/// Applies kernel/patches (ADR-17) to a clean seL4 checkout, or checks they are exactly what is applied.
pub(crate) fn patch_kernel(src: &Path) -> Result {
    apply_patches(src, "kernel/patches")
}

/// The same for seL4_tools (the elfloader): kernel/patches-tools.
pub(crate) fn patch_tools(src: &Path) -> Result {
    apply_patches(src, "kernel/patches-tools")
}

pub(crate) fn apply_patches(src: &Path, dir: &str) -> Result {
    let mut patches: Vec<PathBuf> = fs::read_dir(root().join(dir))
        .map_err(|e| e.to_string())?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "patch"))
        .collect();
    patches.sort();
    let quiet_diff = |cmd: &mut Command| {
        cmd.args(["diff", "--quiet"])
            .status()
            .is_ok_and(|s| s.success())
    };
    // Find how many of the patches the checkout already has (a clean checkout has none), by
    // building HEAD + the first k patches in a scratch index and comparing; then apply the rest.
    // Anything else is a local change we must not overwrite.
    let index = root().join(format!("target/{}-expected.index", dir.replace('/', "-")));
    fs::create_dir_all(root().join("target")).map_err(|e| e.to_string())?;
    let scratch = || {
        let mut cmd = git(src);
        cmd.env("GIT_INDEX_FILE", &index);
        cmd
    };
    sh(scratch().args(["read-tree", "HEAD"]))?;
    let mut applied = None;
    for k in 0..=patches.len() {
        if k > 0 {
            sh(scratch().args(["apply", "--cached"]).arg(&patches[k - 1]))?;
        }
        if quiet_diff(&mut scratch()) {
            applied = Some(k);
        }
    }
    let k = applied.ok_or(format!(
        "{} has changes other than {dir}; delete it to refetch",
        src.display()
    ))?;
    // One at a time: later patches touch lines next to earlier ones.
    patches[k..]
        .iter()
        .try_for_each(|p| sh(git(src).arg("apply").arg(p)))
}

/// Host tools: the program to probe and how to install it (macOS; the README has Linux names).
pub(crate) const TOOLS: &[(&str, &str)] = &[
    ("cmake", "brew install cmake"),
    ("ninja", "brew install ninja"),
    ("python3", "brew install python"),
    ("dtc", "brew install dtc"),
    ("mformat", "brew install mtools"),
    ("mke2fs", "brew install e2fsprogs"),
    ("qemu-system-aarch64", "brew install qemu"),
];

/// Checks every host tool, fetches the pinned seL4 sources, applies the kernel patches and
/// creates the Python venv. `brew bundle` installs all the tools at once.
pub(crate) fn setup() -> Result {
    let mut missing: Vec<&str> = TOOLS
        .iter()
        .filter(|(tool, _)| !has_tool(tool))
        .map(|&(_, hint)| hint)
        .collect();
    if cross_prefix().is_err() {
        missing.push("brew install messense/macos-cross-toolchains/aarch64-unknown-linux-gnu");
    }
    if !missing.is_empty() {
        return Err(format!(
            "missing tools; install them all with `brew bundle`, or one by one:\n  {}",
            missing.join("\n  ")
        ));
    }
    let src = fetch(&SEL4)?;
    patch_kernel(&src)?;
    patch_tools(&fetch(&SEL4_TOOLS)?)?;
    fetch(&UTIL_LIBS)?;
    build_path()?; // venv and GNU cpio
    match stdout(Command::new("VBoxManage").arg("--version")) {
        Ok(v) if !v.is_empty() => println!("VirtualBox {v}"),
        _ => {
            println!("VirtualBox not found: only needed for vbox-*; brew install --cask virtualbox")
        }
    }
    println!("setup done; next: cargo xtask run");
    Ok(())
}

pub(crate) fn kernel_install() -> PathBuf {
    if assured() {
        return assured_dir().join("kernel/install");
    }
    root().join("target/kernel/install")
}

/// PATH for the kernel build: the Python venv with seL4's build dependencies, and GNU cpio
/// (the elfloader archive needs `cpio --append`, which macOS's bsdcpio lacks).
pub(crate) fn build_path() -> Result<String> {
    let root = root();
    let venv = root.join(".venv");
    let stamp = venv.join("xtask-deps.txt");
    if fs::read_to_string(&stamp).ok().as_deref() != Some(&PY_DEPS.join(" ")) {
        if !venv.join("bin/python").exists() {
            sh(Command::new("python3").args(["-m", "venv"]).arg(&venv))?;
        }
        sh(Command::new(venv.join("bin/pip"))
            .args(["install", "-q"])
            .args(PY_DEPS))?;
        fs::write(&stamp, PY_DEPS.join(" ")).map_err(|e| e.to_string())?;
    }
    let mut dirs = vec![venv.join("bin")];
    dirs.extend(
        ["/opt/homebrew/opt/cpio/bin", "/usr/local/opt/cpio/bin"]
            .map(PathBuf::from)
            .into_iter()
            .filter(|d| d.exists()),
    );
    let path = env::join_paths(
        dirs.into_iter()
            .chain(env::split_paths(&env::var_os("PATH").unwrap_or_default())),
    )
    .map_err(|e| e.to_string())?;
    let path = path.to_string_lossy().into_owned();
    let cpio = stdout(Command::new("cpio").arg("--version").env("PATH", &path));
    if !cpio.is_ok_and(|v| v.contains("GNU")) {
        return Err("GNU cpio is required (brew install cpio)".into());
    }
    Ok(path)
}

pub(crate) fn cross_prefix() -> Result<&'static str> {
    // linux-gnu first: the EFI elfloader links as a shared object.
    ["aarch64-linux-gnu-", "aarch64-elf-"]
        .into_iter()
        .find(|p| has_tool(&format!("{p}gcc")))
        .ok_or_else(|| {
            "an aarch64 cross compiler is required (aarch64-linux-gnu-gcc or aarch64-elf-gcc)"
                .into()
        })
}

/// Configures (when an input changed) and builds `target` of the CMake project `src`.
pub(crate) fn cmake_ninja(src: &Path, build: &Path, defs: &[String], target: &str) -> Result {
    let root = root();
    let path = build_path()?;
    let mut inputs = vec![
        root.join("kernel/config.cmake"),
        root.join("kernel/assured.cmake"),
        root.join("kernel/CMakeLists.txt"),
        root.join("kernel/vbox-arm.dts"),
        qemu_dtb(),
    ];
    inputs.extend(
        fs::read_dir(root.join("kernel/patches"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path()),
    );
    let ninja_file = build.join("build.ninja");
    // `cmake -C` only seeds the cache, so a changed input needs a fresh build directory.
    if !ninja_file.exists() || inputs.iter().any(|i| mtime(i) > mtime(&ninja_file)) {
        let _ = fs::remove_dir_all(build);
        sh(Command::new("cmake")
            .env("PATH", &path)
            .args(["-G", "Ninja", "-C"])
            .arg(kernel_config())
            .arg("-S")
            .arg(src)
            .arg("-B")
            .arg(build)
            .arg(format!("-DCROSS_COMPILER_PREFIX={}", cross_prefix()?))
            .args(defs)
            .stdout(Stdio::null()))?;
    }
    // Quiet on success; ninja prints compiler errors on stdout, so show it on failure.
    let out = Command::new("ninja")
        .env("PATH", &path)
        .arg("-C")
        .arg(build)
        .arg(target)
        .output()
        .map_err(|e| format!("ninja: {e}"))?;
    if !out.status.success() {
        let log = String::from_utf8_lossy(&out.stdout);
        return Err(with_tail(format!("ninja {target} failed"), &log));
    }
    Ok(())
}

/// Builds and installs the standalone kernel: libsel4 and its config for the Rust crates.
pub(crate) fn build_libsel4() -> Result {
    let src = kernel_src()?;
    let prefix = format!("-DCMAKE_INSTALL_PREFIX={}", kernel_install().display());
    cmake_ninja(
        &src,
        &kernel_install().with_file_name("build"),
        &[prefix],
        "install",
    )
}

pub(crate) fn mtime(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

pub(crate) fn cargo() -> Command {
    let mut cmd = Command::new(env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cmd.current_dir(root());
    if assured() {
        cmd.env("CARGO_TARGET_DIR", cargo_target());
    }
    cmd
}

/// `cargo <subcommand>` for `init` on the root task target. It embeds the programs it starts,
/// so `build_apps` must have run.
pub(crate) fn cargo_sel4(subcommand: &str) -> Command {
    let mut cmd = cargo();
    cmd.env("SEL4_PREFIX", kernel_install())
        .env("DEMO_ELF", app_elf("demo"))
        .env("UI_ELF", app_elf("ui"))
        .env("DEVICES_ELF", app_elf("devices"))
        .env("FS_ELF", app_elf("fs"))
        .env("NIC_ELF", app_elf("nic"))
        .env("BLK_ELF", app_elf("blk"))
        .env("USB_ELF", app_elf("usb"))
        .env("DMAGUARD_ELF", app_elf("dmaguard"))
        .env("SYSINIT_ELF", app_elf("sysinit"))
        .env("LOGIN_SHA256", digest("login").0)
        .env("LOGIN_LEN", digest("login").1.to_string())
        .env("NET_SHA256", digest("net").0)
        .env("NET_LEN", digest("net").1.to_string())
        .env("SVCMGR_SHA256", digest("svcmgr").0)
        .env("SVCMGR_LEN", digest("svcmgr").1.to_string())
        .args([
            subcommand,
            "-Zunstable-options",
            "-p",
            "init",
            "--target",
            TARGET,
        ])
        .args([
            "-Zbuild-std=core,alloc,compiler_builtins",
            "-Zbuild-std-features=compiler-builtins-mem",
        ]);
    cmd
}

/// SHA-256 (hex) and length of a program `init` trusts by its image: `login` runs as root
/// (ADR-23), `net` gets the network card (ADR-24). Zeros when it is not built yet (`check`
/// before `build`).
pub(crate) fn digest(program: &str) -> (String, usize) {
    use sha2::{Digest, Sha256};
    match fs::read(app_elf(program)) {
        Ok(elf) => {
            let hash: String = Sha256::digest(&elf)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            (hash, elf.len())
        }
        Err(_) => ("0".repeat(64), 0),
    }
}

/// `cargo <subcommand>` for the programs `init` starts (always release: they are embedded).
pub(crate) fn cargo_app(subcommand: &str) -> Command {
    let mut cmd = cargo();
    cmd.env("SEL4_PREFIX", kernel_install())
        // The release's version, for what programs show (System Info).
        .env("SEOS_VERSION", VERSION)
        // ADR-63: the key `update` trusts.
        .env(
            "SEOS_UPDATE_KEY",
            aotc::update_public_hex().unwrap_or_default(),
        )
        .args([subcommand, "-Zunstable-options", "--target", APP_TARGET])
        .args([
            "-p",
            "demo",
            "-p",
            "desk",
            "-p",
            "ui",
            "-p",
            "devices",
            "-p",
            "shell",
            "-p",
            "fs",
            "-p",
            "coreutils",
            "-p",
            "sample",
            "-p",
            "bench",
            "-p",
            "login",
            "-p",
            "net",
            "-p",
            "nic",
            "-p",
            "blk",
            "-p",
            "usb",
            "-p",
            "dmaguard",
            "-p",
            "sysinit",
            "-p",
            "fetch",
            "-p",
            "httpd",
            "-p",
            "svcmgr",
            "-p",
            "sshd",
            "-p",
            "wasm",
        ])
        .args([
            "--release",
            "-Zbuild-std=core,alloc,compiler_builtins",
            "-Zbuild-std-features=compiler-builtins-mem",
        ]);
    cmd
}

/// A program `init` embeds: the sample programs (`demo`) and the system servers.
pub(crate) fn app_elf(name: &str) -> PathBuf {
    cargo_target()
        .join(APP_TARGET)
        .join("release")
        .join(format!("{name}.elf"))
}

pub(crate) fn build_apps() -> Result {
    // Before `cargo_app` uses it: a release without its update key stops here.
    aotc::update_public_hex()?;
    sh(&mut cargo_app("build"))
}

/// `selftest`: `init` runs its self-tests and prints METRIC lines (test, budget, bench).
pub(crate) fn build_init(release: bool, selftest: bool) -> Result<PathBuf> {
    build_apps()?;
    let mut cmd = cargo_sel4("build");
    if release {
        cmd.arg("--release");
    }
    let features: Vec<&str> = [("selftest", selftest), ("headless", headless())]
        .into_iter()
        .filter_map(|(f, on)| on.then_some(f))
        .collect();
    if !features.is_empty() {
        cmd.args(["--features", &features.join(",")]);
    }
    sh(&mut cmd)?;
    let profile = if release { "release" } else { "debug" };
    Ok(cargo_target().join(TARGET).join(profile).join("init.elf"))
}

/// Builds kernel, init and the elfloader image that carries both (ADR-15); returns the image.
pub(crate) fn build(platform: Platform, release: bool, selftest: bool) -> Result<PathBuf> {
    build_libsel4()?;
    let init = build_init(release, selftest)?;
    boot_image(platform, &init)
}

pub(crate) fn boot_image(platform: Platform, init: &Path) -> Result<PathBuf> {
    let root = root();
    patch_tools(&fetch(&SEL4_TOOLS)?)?;
    fetch(&UTIL_LIBS)?;
    let dir = root.join("target").join(format!(
        "{}{}{}",
        platform.name(),
        mem_suffix(),
        if assured() { "-assured" } else { "" }
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // A fixed path, so a different init needs no reconfigure. Not fs::copy: on macOS it keeps the
    // source's mtime, and ninja would then miss a switch back to an older init.
    let rootserver = dir.join("rootserver.elf");
    fs::read(init)
        .and_then(|elf| fs::write(&rootserver, elf))
        .map_err(|e| format!("{}: {e}", init.display()))?;
    let mut defs = vec![
        format!("-DROOTSERVER={}", rootserver.display()),
        format!("-DSEL4_DIR={}", kernel_src()?.display()),
    ];
    if platform != Platform::Vbox {
        if !qemu_disk().exists() {
            disk_image(&qemu_disk(), None)?;
        }
        dump_qemu_dtb()?;
        defs.push(format!("-DQEMU_DTB={}", qemu_dtb().display()));
    } else {
        defs.push(format!(
            "-DKernelCustomDTS={}",
            root.join("kernel/vbox-arm.dts").display()
        ));
    }
    if platform != Platform::Qemu {
        defs.push("-DElfloaderImage=efi".into());
    }
    let build = dir.join("boot");
    cmake_ninja(&root.join("kernel"), &build, &defs, "elfloader")?;
    Ok(build.join("elfloader/elfloader"))
}

/// `--assured` (ADR-53): seL4 17.0.0 without its patches, configured as the verified
/// MCS configuration (`kernel/assured.cmake`), at EL2 on QEMU TCG; built apart (`assured_dir`).
/// Must match `QEMU_MEMORY` in kernel/assured.cmake.
pub(crate) const ASSURED_MIB: usize = 768;
pub(crate) static ASSURED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub(crate) fn assured() -> bool {
    ASSURED.load(Ordering::Relaxed)
}

/// Where the assured build keeps everything it builds (`target/assured/`): its own kernel source,
/// kernel, libsel4, cargo target and boot image, so it never rebuilds the usual ones.
pub(crate) fn assured_dir() -> PathBuf {
    root().join("target/assured")
}

/// The kernel source: the pinned checkout with kernel/patches applied, or (assured) the same
/// commit exported without them.
pub(crate) fn kernel_src() -> Result<PathBuf> {
    let src = fetch(&SEL4)?;
    if !assured() {
        patch_kernel(&src)?;
        return Ok(src);
    }
    let clean = assured_dir().join("seL4");
    if !clean.join("CMakeLists.txt").exists() {
        fs::create_dir_all(&clean).map_err(|e| e.to_string())?;
        // HEAD is the pinned commit; the patches are working-tree changes, left out.
        let tar = git(&src)
            .args(["archive", "--format=tar", "HEAD"])
            .output()
            .map_err(|e| e.to_string())?;
        if !tar.status.success() {
            return Err("git archive of kernel/seL4 failed".into());
        }
        let mut untar = Command::new("tar")
            .arg("-x")
            .arg("-C")
            .arg(&clean)
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        untar
            .stdin
            .take()
            .unwrap()
            .write_all(&tar.stdout)
            .map_err(|e| e.to_string())?;
        if !untar.wait().map_err(|e| e.to_string())?.success() {
            return Err("tar -x of the clean kernel failed".into());
        }
    }
    Ok(clean)
}

/// The kernel configuration `cmake -C` loads.
pub(crate) fn kernel_config() -> PathBuf {
    root().join(if assured() {
        "kernel/assured.cmake"
    } else {
        "kernel/config.cmake"
    })
}

/// cargo's target folder.
pub(crate) fn cargo_target() -> PathBuf {
    if assured() {
        assured_dir().join("cargo")
    } else {
        root().join("target")
    }
}
