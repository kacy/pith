// `cfg(sanitize = "...")` is unstable even where `-Zsanitizer` is accepted, so
// the sanitizer a build was made with is passed on as a plain cfg instead:
// `pith_tsan` for thread, `pith_asan` for address. cargo hands build scripts
// the target's cfgs, and `-Zsanitizer=thread` adds `sanitize="thread"`.
//
// `pith_direct_tls` says that one instruction reads a thread-local, so no frame can keep the
// address of one. a function that reads one may be inlined only then (see
// `concurrency/green/mod.rs`). x86-64 linux does it with `%fs:`. arm reads the address of the
// thread into a register first, macos calls a function for it, and a sanitizer wants the
// address as well.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(pith_tsan)");
    println!("cargo:rustc-check-cfg=cfg(pith_asan)");
    println!("cargo:rustc-check-cfg=cfg(pith_direct_tls)");
    let sanitizers = std::env::var("CARGO_CFG_SANITIZE").unwrap_or_default();
    for sanitizer in sanitizers.split(',') {
        match sanitizer {
            "thread" => println!("cargo:rustc-cfg=pith_tsan"),
            "address" => println!("cargo:rustc-cfg=pith_asan"),
            _ => {}
        }
    }
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    let is_linux = target("CARGO_CFG_TARGET_OS") == "linux";
    if is_linux && target("CARGO_CFG_TARGET_ARCH") == "x86_64" && sanitizers.is_empty() {
        println!("cargo:rustc-cfg=pith_direct_tls");
    }
}
