//! Releases: licences, update bundles, the OVA.

use super::*;

/// every dependency's license, from `cargo metadata`, must allow seOS's
/// license (MIT OR Apache-2.0): permissive licenses, or MPL-2.0 (file-level).
/// Vendored outside Cargo: directory, its license, and words its `LICENSE` holds.
pub(crate) const VENDORED: &[(&str, &str, &str)] =
    &[("tests/wasi-testsuite", "Apache-2.0", "Apache License")];

pub(crate) fn licenses() -> Result {
    let out = cargo()
        .args(["metadata", "--format-version", "1"])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let json = String::from_utf8_lossy(&out.stdout);
    let (mut ok, mut bad) = (0, Vec::new());
    // Packages (not their dependency lists) start `{"name":..,"version":..,"id":..,"license":`.
    for chunk in json.split("{\"name\":\"").skip(1) {
        let field = |key: &str| -> Option<&str> {
            let at = chunk.find(&format!("\"{key}\":"))? + key.len() + 3;
            let rest = &chunk[at..];
            rest.strip_prefix('"')
                .map(|r| &r[..r.find('"').unwrap_or(0)])
        };
        let Some(id) = field("id") else { continue };
        if !chunk.contains("\"license\":")
            || id.starts_with("path+file") && !id.contains("/vendor/")
        {
            continue; // seOS's own crates
        }
        let name = &chunk[..chunk.find('"').unwrap_or(0)];
        match field("license") {
            Some(l) if license_allowed(l) => ok += 1,
            l => bad.push(format!("{name} ({})", l.unwrap_or("no license field"))),
        }
    }
    // what is vendored outside Cargo (test material, not in release disks).
    for &(dir, license, text) in VENDORED {
        let found = fs::read_to_string(root().join(dir).join("LICENSE")).unwrap_or_default();
        if !license_allowed(license) || !found.contains(text) {
            bad.push(format!("{dir} ({license}: no LICENSE saying so)"));
        } else {
            ok += 1;
        }
    }
    if !bad.is_empty() {
        return Err(format!(
            "licenses: not allowed with MIT OR Apache-2.0: {}",
            bad.join(", ")
        ));
    }
    println!(
        "licenses: PASS ({ok} dependencies and vendored test suites, all permissive or MPL-2.0)"
    );
    Ok(())
}

/// Whether an SPDX expression (`A OR B`, `A AND B`, `A WITH exception`, parentheses, the old
/// `A/B`) leaves seOS free to license its own code as it chooses.
pub(crate) fn license_allowed(expr: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "MIT",
        "Apache-2.0",
        "BSD-1-Clause",
        "BSD-2-Clause",
        "BSD-3-Clause",
        "0BSD",
        "ISC",
        "Unlicense",
        "Zlib",
        "MPL-2.0",
        "Unicode-3.0",
        "Unicode-DFS-2016",
        "CDLA-Permissive-2.0",
        "OFL-1.1",
        "BSL-1.0",
    ];
    let spaced = expr
        .replace('(', " ( ")
        .replace(')', " ) ")
        .replace('/', " OR ");
    let tokens: Vec<&str> = spaced.split_whitespace().collect();
    // or := and (OR and)*; and := atom (AND atom)*; atom := ( or ) | id [WITH id]
    fn or(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        let mut v = and(t, i, ok);
        while t.get(*i) == Some(&"OR") {
            *i += 1;
            v |= and(t, i, ok);
        }
        v
    }
    fn and(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        let mut v = atom(t, i, ok);
        while t.get(*i) == Some(&"AND") {
            *i += 1;
            v &= atom(t, i, ok);
        }
        v
    }
    fn atom(t: &[&str], i: &mut usize, ok: &dyn Fn(&str) -> bool) -> bool {
        match t.get(*i) {
            Some(&"(") => {
                *i += 1;
                let v = or(t, i, ok);
                *i += 1; // ")"
                v
            }
            Some(id) => {
                *i += 1;
                if t.get(*i) == Some(&"WITH") {
                    *i += 2; // an exception only adds permissions
                }
                ok(id)
            }
            None => false,
        }
    }
    let mut i = 0;
    let v = or(&tokens, &mut i, &|id| ALLOWED.contains(&id));
    v && i == tokens.len()
}

#[test]
pub(crate) fn license_expressions() {
    assert!(license_allowed("MIT OR Apache-2.0"));
    assert!(license_allowed("MIT/Apache-2.0"));
    assert!(license_allowed("(MIT OR Apache-2.0) AND Unicode-3.0"));
    assert!(license_allowed(
        "Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT"
    ));
    assert!(license_allowed("MIT OR Apache-2.0 OR LGPL-2.1-or-later"));
    assert!(!license_allowed("GPL-2.0-only"));
    assert!(!license_allowed("MIT AND SSPL-1.0"));
    assert!(!license_allowed(""));
}

/// ADR-63: the system slot's image as update records: each non-zero 4 KiB block,
/// its number first; and the slot's size in blocks.
pub(crate) fn sys_records(image: &[u8]) -> (Vec<u8>, u64) {
    let mut out = Vec::new();
    for (n, block) in image.chunks(update::BLOCK).enumerate() {
        if block.iter().any(|&b| b != 0) {
            out.extend_from_slice(&(n as u32).to_le_bytes());
            out.extend_from_slice(block);
            out.resize(out.len() + update::BLOCK - block.len(), 0);
        }
    }
    (out, image.len().div_ceil(update::BLOCK) as u64)
}

/// A whole bundle: the signed header, the boot image padded to a page, the system records.
pub(crate) fn bundle_bytes(
    version: &str,
    platform: &str,
    boot: &[u8],
    records: &[u8],
    blocks: u64,
    secret: &[u8; 32],
) -> Vec<u8> {
    let mut out = update::sign(version, platform, boot, records, blocks, secret).to_vec();
    out.extend_from_slice(boot);
    out.resize(out.len().next_multiple_of(update::BLOCK), 0);
    out.extend_from_slice(records);
    out
}

/// ADR-63: `cargo xtask update-bundle [--platform vbox|qemu-efi] [--key <file>]`:
/// the release build's boot image and system slot as an update bundle, signed with the
/// 32-byte Ed25519 secret in `<file>` (default: the development key). A bundle is for one
/// machine: the boot image carries its device tree.
pub(crate) fn update_bundle(platform: Platform, key: Option<&str>) -> Result {
    if platform == Platform::Qemu {
        return Err(
            "update-bundle: --platform vbox or qemu-efi (machines that boot from the disk)".into(),
        );
    }
    release_mode();
    let disk = image(platform, true, false)?;
    let dir = disk.parent().unwrap();
    let boot = fs::read(dir.join("BOOTAA64.EFI")).map_err(|e| e.to_string())?;
    let sys = fs::read(dir.join("sys.img")).map_err(|e| e.to_string())?;
    let (records, blocks) = sys_records(&sys);
    let secret: [u8; 32] = match key {
        Some(path) => fs::read(path)
            .map_err(|e| format!("{path}: {e}"))?
            .try_into()
            .map_err(|_| format!("{path}: not 32 bytes"))?,
        None => aotc::update_key()?,
    };
    let out = root().join(format!(
        "target/dist/updates/seos-{VERSION}-{}.upd",
        platform.name()
    ));
    fs::create_dir_all(out.parent().unwrap()).map_err(|e| e.to_string())?;
    let bytes = bundle_bytes(VERSION, platform.name(), &boot, &records, blocks, &secret);
    fs::write(&out, &bytes).map_err(|e| e.to_string())?;
    println!(
        "{}: seOS {VERSION} for {} ({} KB: boot image {} KB, system {} of {} blocks)",
        out.display(),
        platform.name(),
        bytes.len() / 1000,
        boot.len() / 1000,
        records.len() / update::RECORD,
        blocks
    );
    Ok(())
}

/// What a release is built with: a 256 MiB disk, the same bytes from the same sources, no
/// test files (`release`, and `update-bundle`, whose bundles carry a release).
pub(crate) fn release_mode() {
    let _ = DISK_SIZE_MIB.set(256);
    let _ = REPRODUCIBLE.set(true);
    // SAFETY: xtask is single-threaded here; the tools started from now on inherit these.
    unsafe {
        env::set_var("E2FSPROGS_FAKE_TIME", RELEASE_EPOCH.to_string());
        env::set_var("SOURCE_DATE_EPOCH", RELEASE_EPOCH.to_string());
    }
}

pub(crate) fn make_release() -> Result {
    release_mode();
    let disk = image(Platform::Vbox, true, false)?;
    let name = format!("os-{VERSION}");
    let out = root().join("target/dist").join(&name);
    let _ = fs::remove_dir_all(&out);
    let work = root().join("target/dist/ova");
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let vmdk = format!("{name}-disk1.vmdk");
    sh(Command::new("qemu-img")
        .args(["convert", "-q", "-f", "raw", "-O", "vmdk"])
        .args(["-o", "subformat=streamOptimized"])
        .arg(&disk)
        .arg(work.join(&vmdk)))?;
    fix_vmdk_cid(&work.join(&vmdk))?;
    // The firmware's variables: as VirtualBox makes them, with the boot manager's 5 s wait
    // (`Timeout`) set to 0 (support/vbox/README.md): Start to the login screen in about 1.5 s.
    let nvram = format!("{name}.nvram");
    let blob = Command::new("gzip")
        .arg("-dc")
        .arg(root().join("support/vbox/seOS.nvram.gz"))
        .output()
        .map_err(|e| e.to_string())?;
    fs::write(work.join(&nvram), blob.stdout).map_err(|e| e.to_string())?;
    let capacity = fs::metadata(&disk).map_err(|e| e.to_string())?.len();
    let ovf = format!("{name}.ovf");
    fs::write(work.join(&ovf), ovf_descriptor(&vmdk, &nvram, capacity))
        .map_err(|e| e.to_string())?;
    let sha = |p: &Path| -> Result<String> {
        use sha2::{Digest, Sha256};
        let data = fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(Sha256::digest(&data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect())
    };
    let mf = format!("{name}.mf");
    let manifest = format!(
        "SHA256({ovf})= {}\nSHA256({vmdk})= {}\nSHA256({nvram})= {}\n",
        sha(&work.join(&ovf))?,
        sha(&work.join(&vmdk))?,
        sha(&work.join(&nvram))?
    );
    fs::write(work.join(&mf), manifest).map_err(|e| e.to_string())?;
    set_times(&work)?;
    // OVF 1.0: the descriptor first, then the manifest, then the files in reference order
    // (VirtualBox reads the NVRAM before the disk, as its own export orders them).
    let ova = out.join(format!("{name}.ova"));
    sh(Command::new("tar")
        .args(["--format", "ustar", "--uid", "0", "--gid", "0"])
        .args(["--uname", "root", "--gname", "root", "-cf"])
        .arg(&ova)
        .arg("-C")
        .arg(&work)
        .args([&ovf, &mf, &nvram, &vmdk]))?;
    for doc in ["RELEASE_NOTES.md", "CHANGELOG.md"] {
        fs::copy(root().join(doc), out.join(doc)).map_err(|e| format!("{doc}: {e}"))?;
    }
    fs::write(out.join("THIRD_PARTY_LICENSES.md"), third_party_licenses()?)
        .map_err(|e| e.to_string())?;
    let mut sums = String::new();
    let mut files: Vec<_> = fs::read_dir(&out)
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect();
    files.sort();
    for f in &files {
        sums.push_str(&format!("{}  {f}\n", sha(&out.join(f))?));
    }
    fs::write(out.join("SHA256SUMS"), sums).map_err(|e| e.to_string())?;
    let size = fs::metadata(&ova).map_err(|e| e.to_string())?.len();
    println!("{} ({} KB, budget 20 MB)", ova.display(), size / 1000);
    println!("METRIC ova_bytes={size}");
    if size > 20_000_000 {
        return Err(format!("the OVA is {size} bytes: over 20 MB"));
    }
    Ok(())
}

/// The OVF for the release VM: VirtualBox's own format (`vbox:Machine`, from an exported VM),
/// with the README section 6 devices; serial port off (`init` adapts to the layout without it),
/// audio off, the firmware's variables. Must match kernel/vbox-arm.dts otherwise (ADR-16).
pub(crate) fn ovf_descriptor(vmdk: &str, nvram: &str, capacity: u64) -> String {
    format!(
        r#"<?xml version="1.0"?>
<Envelope ovf:version="1.0" xml:lang="en-US" xmlns="http://schemas.dmtf.org/ovf/envelope/1" xmlns:ovf="http://schemas.dmtf.org/ovf/envelope/1" xmlns:rasd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData" xmlns:vssd="http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_VirtualSystemSettingData" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xmlns:vbox="http://www.virtualbox.org/ovf/machine">
  <References>
    <File ovf:id="file1" ovf:href="{nvram}"/>
    <File ovf:id="file2" ovf:href="{vmdk}"/>
  </References>
  <DiskSection>
    <Info>List of the virtual disks used in the package</Info>
    <Disk ovf:capacity="{capacity}" ovf:diskId="vmdisk1" ovf:fileRef="file2" ovf:format="http://www.vmware.com/interfaces/specifications/vmdk.html#streamOptimized" vbox:uuid="5e05e050-0000-4000-8000-0000000000d1"/>
  </DiskSection>
  <NetworkSection>
    <Info>Logical networks used in the package</Info>
    <Network ovf:name="NAT">
      <Description>Logical network used by this appliance.</Description>
    </Network>
  </NetworkSection>
  <VirtualSystem ovf:id="seOS">
    <Info>A virtual machine</Info>
    <ProductSection>
      <Info>Meta-information about the installed software</Info>
      <Product>seOS</Product>
      <Vendor>seOS project</Vendor>
      <Version>{VERSION}</Version>
      <FullVersion>{VERSION}</FullVersion>
    </ProductSection>
    <AnnotationSection>
      <Info>A human-readable annotation</Info>
      <Annotation>seOS {VERSION}: a small general-purpose operating system on the seL4 microkernel, written in Rust. Import, then Start: the login screen comes in seconds. Accounts: see the release notes.</Annotation>
    </AnnotationSection>
    <OperatingSystemSection ovf:id="0">
      <Info>The kind of installed guest operating system</Info>
      <Description>Other</Description>
      <vbox:OSType ovf:required="false">Other_arm64</vbox:OSType>
    </OperatingSystemSection>
    <VirtualHardwareSection>
      <Info>Virtual hardware requirements for a virtual machine</Info>
      <System>
        <vssd:ElementName>Virtual Hardware Family</vssd:ElementName>
        <vssd:InstanceID>0</vssd:InstanceID>
        <vssd:VirtualSystemIdentifier>seOS</vssd:VirtualSystemIdentifier>
        <vssd:VirtualSystemType>virtualbox-2.2</vssd:VirtualSystemType>
      </System>
      <Item>
        <rasd:Caption>1 virtual CPU</rasd:Caption>
        <rasd:Description>Number of virtual CPUs</rasd:Description>
        <rasd:ElementName>1 virtual CPU</rasd:ElementName>
        <rasd:InstanceID>1</rasd:InstanceID>
        <rasd:ResourceType>3</rasd:ResourceType>
        <rasd:VirtualQuantity>1</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:AllocationUnits>MegaBytes</rasd:AllocationUnits>
        <rasd:Caption>1024 MB of memory</rasd:Caption>
        <rasd:Description>Memory Size</rasd:Description>
        <rasd:ElementName>1024 MB of memory</rasd:ElementName>
        <rasd:InstanceID>2</rasd:InstanceID>
        <rasd:ResourceType>4</rasd:ResourceType>
        <rasd:VirtualQuantity>1024</rasd:VirtualQuantity>
      </Item>
      <Item>
        <rasd:Caption>NVRAM</rasd:Caption>
        <rasd:Description>NVRAM pathname</rasd:Description>
        <rasd:ElementName>NVRAM</rasd:ElementName>
        <rasd:HostResource>ovf:/file/file1</rasd:HostResource>
        <rasd:InstanceID>6</rasd:InstanceID>
        <rasd:ResourceType>32768</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:Address>0</rasd:Address>
        <rasd:Caption>nvmeController0</rasd:Caption>
        <rasd:Description>NVMe Controller</rasd:Description>
        <rasd:ElementName>nvmeController0</rasd:ElementName>
        <rasd:InstanceID>3</rasd:InstanceID>
        <rasd:ResourceSubType>NVMe</rasd:ResourceSubType>
        <rasd:ResourceType>20</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:AddressOnParent>0</rasd:AddressOnParent>
        <rasd:Caption>disk1</rasd:Caption>
        <rasd:Description>Disk Image</rasd:Description>
        <rasd:ElementName>disk1</rasd:ElementName>
        <rasd:HostResource>ovf:/disk/vmdisk1</rasd:HostResource>
        <rasd:InstanceID>4</rasd:InstanceID>
        <rasd:Parent>3</rasd:Parent>
        <rasd:ResourceType>17</rasd:ResourceType>
      </Item>
      <Item>
        <rasd:AutomaticAllocation>true</rasd:AutomaticAllocation>
        <rasd:Caption>Ethernet adapter on 'NAT'</rasd:Caption>
        <rasd:Connection>NAT</rasd:Connection>
        <rasd:ElementName>Ethernet adapter on 'NAT'</rasd:ElementName>
        <rasd:InstanceID>5</rasd:InstanceID>
        <rasd:ResourceType>10</rasd:ResourceType>
      </Item>
    </VirtualHardwareSection>
    <vbox:Machine ovf:required="false" version="1.20-macosx" uuid="{{5e05e050-0000-4000-8000-0000000000a1}}" name="seOS" OSType="Other_arm64" snapshotFolder="Snapshots">
      <ovf:Info>Complete VirtualBox machine configuration in VirtualBox format</ovf:Info>
      <Hardware>
        <Memory RAMSize="1024"/>
        <HID Pointing="USBTablet" Keyboard="USBKeyboard"/>
        <Display controller="QemuRamFB" VRAMSize="16"/>
        <Firmware type="EFI"/>
        <USB>
          <Controllers>
            <Controller name="xHCI" type="XHCI"/>
          </Controllers>
        </USB>
        <Network>
          <Adapter slot="0" enabled="true" type="virtio">
            <NAT localhost-reachable="true">
              <Forwarding name="http" proto="1" hostip="127.0.0.1" hostport="8080" guestport="80"/>
              <Forwarding name="https" proto="1" hostip="127.0.0.1" hostport="8443" guestport="8443"/>
              <Forwarding name="ssh" proto="1" hostip="127.0.0.1" hostport="2222" guestport="22"/>
            </NAT>
          </Adapter>
        </Network>
        <UART>
          <Port slot="0" enabled="false" IOAddress="0x3f8" IRQ="4" hostMode="Disconnected"/>
        </UART>
        <AudioAdapter enabled="false"/>
        <StorageControllers>
          <StorageController name="NVMe" type="NVMe" PortCount="1" useHostIOCache="false" Bootable="true">
            <AttachedDevice type="HardDisk" hotpluggable="false" port="0" device="0">
              <Image uuid="{{5e05e050-0000-4000-8000-0000000000d1}}"/>
            </AttachedDevice>
          </StorageController>
        </StorageControllers>
      </Hardware>
      <Platform architecture="ARM">
        <Chipset type="ARMv8Virtual"/>
        <CPU/>
        <arm>
          <CPU/>
        </arm>
      </Platform>
    </vbox:Machine>
  </VirtualSystem>
</Envelope>
"#
    )
}

/// Every crate built into the system, with its licence (from `cargo metadata`'s package
/// list), and the material that is not a crate.
pub(crate) fn third_party_licenses() -> Result<String> {
    let out = cargo()
        .args(["tree", "--workspace", "-e", "normal", "--prefix", "none"])
        .args(["--format", "{p}\t{l}"])
        .current_dir(root())
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout);
    let mut rows: Vec<&str> = text
        .lines()
        .filter(|l| !l.contains("(/") && !l.contains("(*)") && l.contains('\t'))
        .collect();
    rows.sort();
    rows.dedup();
    let mut md = format!(
        "# Third-party licences in seOS {VERSION}\n\n\
         ## Not crates\n\n\
         | Material | Licence |\n|---|---|\n\
         | seL4 microkernel (in the boot image) | GPL-2.0-only; source: https://github.com/seL4/seL4 at the version pinned in `kernel/` |\n\
         | seL4 elfloader (`BOOTAA64.EFI`) | BSD-2-Clause (seL4_tools) |\n\
         | GNU Unifont 17.0.05 subset (`crates/font`) | SIL OFL 1.1 |\n\n\
         ## Crates (name, version, licence)\n\n| Crate | Licence |\n|---|---|\n"
    );
    for r in rows {
        let (p, l) = r.split_once('\t').unwrap_or((r, ""));
        md.push_str(&format!("| {p} | {l} |\n"));
    }
    Ok(md)
}

pub(crate) fn image(platform: Platform, release: bool, selftest: bool) -> Result<PathBuf> {
    let loader = build(platform, release, selftest)?;
    let dir = root().join("target").join(platform.name());
    let efi = dir.join("BOOTAA64.EFI");
    sh(Command::new(format!("{}objcopy", cross_prefix()?))
        .args(["-O", "binary"])
        .arg(&loader)
        .arg(&efi))?;
    let disk = dir.join("disk.img");
    disk_image(&disk, Some((&efi, platform)))?;
    Ok(disk)
}
