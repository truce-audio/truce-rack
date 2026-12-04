//! Tell the linker where to find lilv at link time.
//!
//! `lilv-sys` links against `lilv-0` but doesn't probe for the
//! library — on macOS Homebrew installs to `/opt/homebrew/opt/lilv/lib`
//! (Apple Silicon) or `/usr/local/opt/lilv/lib` (Intel), neither
//! of which clang searches by default. We emit a `rustc-link-search`
//! hint per platform.

fn main() {
    #[cfg(target_os = "macos")]
    {
        let mut candidates = vec![
            "/opt/homebrew/opt/lilv/lib".to_string(), // Apple Silicon Homebrew
            "/usr/local/opt/lilv/lib".to_string(),    // Intel Homebrew
            "/opt/local/lib".to_string(),             // MacPorts
        ];
        // User-level Homebrew (sudo-less untar install at ~/homebrew).
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(
                std::path::Path::new(&home)
                    .join("homebrew/opt/lilv/lib")
                    .display()
                    .to_string(),
            );
        }
        // Custom prefixes: honour `brew --prefix lilv` when brew is on PATH.
        if let Ok(output) =
            std::process::Command::new("brew").args(["--prefix", "lilv"]).output()
        {
            if output.status.success() {
                let prefix = String::from_utf8_lossy(&output.stdout).trim().to_string();
                if !prefix.is_empty() {
                    candidates.push(format!("{prefix}/lib"));
                }
            }
        }
        for path in &candidates {
            if std::path::Path::new(path).exists() {
                println!("cargo:rustc-link-search=native={path}");
            }
        }
    }
    // Linux + Windows: lilv-sys's link directive plus the standard
    // ld search path already cover the common install locations.
}
