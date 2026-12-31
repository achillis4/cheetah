fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    // CEF's library and resources sit next to the executable.
    println!("cargo::rustc-link-arg-bins=-Wl,-rpath,$ORIGIN");
}
