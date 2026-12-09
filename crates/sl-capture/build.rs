fn main() {
    println!("cargo:rerun-if-changed=src/macos_sc_vt.m");

    #[cfg(target_os = "macos")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("src/macos_sc_vt.m")
            .flag("-fobjc-arc")
            .flag("-Wall")
            .flag("-Wextra")
            .flag("-Wno-unused-parameter")
            .flag("-Wno-deprecated-declarations")
            .compile("sl_macos_sc_vt");

        for framework in [
            "ScreenCaptureKit",
            "VideoToolbox",
            "CoreMedia",
            "CoreVideo",
            "CoreGraphics",
            "Foundation",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
