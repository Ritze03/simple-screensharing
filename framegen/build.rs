// Compiles the vendored frame-gen library (third_party/frame-gen-ritz) and the C shim with the system C++ compiler. Needs nothing else: the
// SPIR-V is committed (third_party/frame-gen-ritz/regen-spirv.sh regenerates it), the Vulkan headers are vendored (third_party/vulkan-headers) and
// libvulkan is not linked (the library gets function pointers).
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("..").join("third_party");
    let fg = root.join("frame-gen-ritz");
    println!("cargo:rerun-if-changed=csrc");
    println!("cargo:rerun-if-changed={}", fg.display());
    cc::Build::new()
        .cpp(true)
        .std("c++17")
        .include(fg.join("spv"))
        .include(&fg)
        .include(root.join("vulkan-headers"))
        .include("csrc")
        .file(fg.join("framegen.cpp"))
        .file("csrc/fgc.cpp")
        .opt_level(2) // the library's own passes are GPU work, but record() is hot enough that an unoptimised debug build is noticeable
        .define("NDEBUG", None) // asserts abort; the library reports every failure as `false`, and so do we
        // makepkg's LTO (-flto=auto in CXXFLAGS/LDFLAGS) makes GCC emit slim LTO bytecode objects, which rustc's linker (rust-lld) cannot read: every fgc_* symbol is then undefined at link time.
        // cc appends CXXFLAGS after our flags, so -fno-lto would lose against -flto=auto; fat objects also carry normal machine code, which any linker can use.
        .flag_if_supported("-ffat-lto-objects")
        .flag_if_supported("-Wno-missing-field-initializers")
        .warnings(false)
        .compile("framegen_c");
}
