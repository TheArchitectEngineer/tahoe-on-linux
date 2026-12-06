fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rustc-link-arg={dir}/libSystem.tbd");
    println!("cargo:rerun-if-changed=libSystem.tbd");
}
