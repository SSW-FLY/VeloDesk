fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rerun-if-changed=objc/capture_mac.m");
        #[cfg(target_os = "macos")]
        {
            cc::Build::new()
                .file("objc/capture_mac.m")
                .flag("-fobjc-arc")
                .flag("-Wno-deprecated-declarations")
                .compile("velodesk_capture_mac");
        }

        println!("cargo:rustc-link-lib=framework=ScreenCaptureKit");
        println!("cargo:rustc-link-lib=framework=CoreGraphics");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=Foundation");
        println!("cargo:rustc-link-lib=framework=AppKit");
    }
}
