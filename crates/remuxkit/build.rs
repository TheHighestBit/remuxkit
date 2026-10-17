use std::env;
use std::path::Path;

fn main() {
    let icon = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/remuxkit.ico");
    println!("cargo:rerun-if-changed={}", icon.display());

    // Explorer, pinned taskbar buttons and shortcuts take the icon from
    // the executable's resources
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon(&icon.to_string_lossy())
            // Task Manager and the taskbar's jump list name the app by this.
            // It would be the package description otherwise
            .set("FileDescription", "remuxkit")
            .compile()
            .expect("the Windows resources compile");
    }

    // wgpu's GL backend imports opengl32.dll. A loaded opengl32.dll costs
    // about 55 ms at every exit. Delay-loading defers the load to wgpu's
    // first call, so a child that runs ffmpeg never loads it
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:opengl32.dll");
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
}
