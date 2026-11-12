//! A sample application in its own binary (`docs/app-dev/getting-started.md`): the disk image
//! ships it as `/home/sample`; copying it into `/bin` installs it.
#![no_std]
#![no_main]

use libos::println;

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    let name = args.get(0).unwrap_or("sample");
    println!(
        "Hello from {name}, a program on the disk (cwd {}).",
        libos::cwd()
    );
    for (i, a) in args.iter().enumerate().skip(1) {
        println!("  argument {i}: {a}");
    }
    0
}
