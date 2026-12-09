// Passes our linker script to the linker. Doing it here rather than in
// .cargo/config.toml gives an absolute path, and makes cargo relink when
// linker.ld changes (it would not notice otherwise).

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg-bins=-T{dir}/linker.ld");
    println!("cargo:rerun-if-changed=linker.ld");
}
