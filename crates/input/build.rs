fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=objc/input_mac.m");
        #[cfg(target_os = "macos")]
        {
            cc::Build::new()
                .file("objc/input_mac.m")
                .flag("-fobjc-arc")
                .flag("-Wno-deprecated-declarations")
                .compile("velodesk_input_mac");
        }

        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=ApplicationServices");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
