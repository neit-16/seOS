//! Traps (`unreachable`): `run` must end with an error, and the system go on.
fn main() {
    println!("about to trap");
    #[cfg(target_arch = "wasm32")]
    core::arch::wasm32::unreachable();
}
