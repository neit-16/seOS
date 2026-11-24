//! `AOT_MODULES="name=path;..."`: the precompiled modules (aotc's output) linked into the
//! program's text segment, each in its own section aligned to 64 KiB.
use std::{env, fs, path::Path};

fn main() {
    println!("cargo:rerun-if-env-changed=AOT_MODULES");
    let spec = env::var("AOT_MODULES").unwrap_or_default();
    let mut out = String::new();
    let mut table = String::from("static MODULES: &[(&str, &[u8])] = &[\n");
    for (i, item) in spec.split(';').filter(|s| !s.is_empty()).enumerate() {
        let (name, path) = item.split_once('=').expect("AOT_MODULES: name=path");
        println!("cargo:rerun-if-changed={path}");
        let len = fs::metadata(path).expect(path).len();
        out += &format!(
            "#[unsafe(link_section = \".text.cwasm{i}\")]\n\
             static M{i}: Code<[u8; {len}]> = Code(*include_bytes!({path:?}));\n"
        );
        table += &format!("    ({name:?}, &M{i}.0),\n");
    }
    table += "];\n";
    fs::write(
        Path::new(&env::var("OUT_DIR").unwrap()).join("modules.rs"),
        out + &table,
    )
    .unwrap();
}
