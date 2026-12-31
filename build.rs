fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    println!("cargo:rerun-if-changed=src/camera/macos.m");
    println!("cargo:rerun-if-changed=src/audio_macos.m");
    println!("cargo:rerun-if-changed=src/Info.plist");
    println!(
        "cargo:rustc-link-arg-bin=termegle=-Wl,-sectcreate,__TEXT,__info_plist,src/Info.plist"
    );

    cc::Build::new()
        .file("src/camera/macos.m")
        .file("src/audio_macos.m")
        .flag("-fobjc-arc")
        .flag("-fblocks")
        .compile("termegle_macos");

    println!("cargo:rustc-link-lib=objc");
    for framework in [
        "Foundation",
        "Vision",
        "CoreGraphics",
        "CoreVideo",
        "CoreMedia",
        "AVFoundation",
        "AudioToolbox",
        "CoreAudio",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
