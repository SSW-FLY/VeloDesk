fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=objc/codec_mac.m");
        cc::Build::new()
            .file("objc/codec_mac.m")
            .flag("-fobjc-arc")
            .flag("-Wno-deprecated-declarations")
            .compile("velodesk_codec_mac");

        println!("cargo:rustc-link-lib=framework=VideoToolbox");
        println!("cargo:rustc-link-lib=framework=CoreMedia");
        println!("cargo:rustc-link-lib=framework=CoreVideo");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
