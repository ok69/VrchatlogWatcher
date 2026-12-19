fn main() -> std::io::Result<()> {
    const ICON: &str = "assets/branding/vrchatlogwatcher.ico";
    println!("cargo:rerun-if-changed={ICON}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon_with_id(ICON, "1")
            .compile()?;
    }
    Ok(())
}
