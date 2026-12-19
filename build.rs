fn main() -> std::io::Result<()> {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=assets/windows.manifest");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rerun-if-changed=src/media_foundation.c");
        cc::Build::new()
            .file("src/media_foundation.c")
            .compile("mihari_media_foundation");
        // alhazen-core imports its Media Foundation entry points from mfplat.dll.
        println!("cargo:rustc-link-lib=delayimp");
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfplat.dll");
    }
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            // Keep the console PE subsystem so command shells wait for CLI commands.
            // Windows 11 24H2+ skips allocating a console when none is inherited.
            .set_manifest_file("assets/windows.manifest")
            .set_icon("assets/icon.ico")
            .compile()?;
    }
    Ok(())
}
