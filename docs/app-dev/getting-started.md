# Writing a program

Programs use `libos` only (ADR-4): no seL4 types, no `std`. A whole program:

```rust
#![no_std]
#![no_main]

use core::time::Duration;
use libos::println;

libos::entry!(main);

fn main(args: libos::Args) -> i64 {
    let who = args.get(1).unwrap_or("world");
    println!("Hello, {who}!");
    libos::sleep(Duration::from_millis(500)).ok();
    println!("{} s since 1970", libos::wall_clock().unwrap_or(0));
    0 // the exit code
}
```

Today programs live in `apps/demo` (one multi-call binary, ADR-11: the program name picks the command) and are listed in `PROGRAMS` in `servers/init/src/process.rs`; they load from disk.

## The API

| Area | Items |
|---|---|
| Entry | `entry!`, `Args` (`get`, `iter`), `exit` |
| Console | `print!`, `println!`, `eprintln!`, `read_line`, `stdin`, `stdout`, `stderr` |
| Processes | `spawn`, `wait`, `kill`, `getpid`, `Pid` |
| Time | `now` (monotonic, no system call), `sleep`, `wall_clock` |
| Memory | heap (`alloc`: `Vec`, `Box`, `String`, `try_reserve` to see out-of-memory), `grow` |
| Handles | `Handle` (`read`, `write`, `control`, `call`, `from_slot`), `connected`, `connect_shm` |
| Errors | `Error`, `Result` |

33 public items, budget 80 for the first release. Every fallible call returns `libos::Result`.

A panic prints its message on stderr and exits with code 101. A fault (bad memory access, executing data) is reported by `init`, which then ends the program; others keep running.
