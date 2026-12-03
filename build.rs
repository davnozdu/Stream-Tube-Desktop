fn main() {
    // Commit this build came from: fork releases are tagged macos-v<version>-<commit>,
    // and the app uses the commit to notice a new build that has the same version.
    let sha = std::env::var("STREAMTUBE_BUILD_SHA")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::process::Command::new("git")
                .args(["rev-parse", "--short=7", "HEAD"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
        .unwrap_or_default();
    println!("cargo:rustc-env=STREAMTUBE_BUILD_SHA={sha}");
    println!("cargo:rerun-if-env-changed=STREAMTUBE_BUILD_SHA");

    // application icon (resource id 1 is what the window and taskbar use)
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=assets/streamtube.rc");
        println!("cargo:rerun-if-changed=assets/streamtube.ico");
        println!("cargo:rerun-if-changed=assets/accent");
        let _ = embed_resource::compile("assets/streamtube.rc", embed_resource::NONE);
    }
}
