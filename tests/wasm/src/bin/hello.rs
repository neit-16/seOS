//! Prints a greeting and its arguments, then exits with code 3 (`run`'s exit code test).
fn main() {
    let args: Vec<String> = std::env::args().collect();
    println!("hello from wasm");
    for (i, a) in args.iter().enumerate() {
        println!("arg {i}: {a}");
    }
    std::process::exit(3);
}
