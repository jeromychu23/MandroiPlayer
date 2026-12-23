use std::process::Command;

fn git_output(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn main() {
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-changed=.git/index");
    println!("cargo:rerun-if-env-changed=MANDROIPLAYER_BUILD_CHANNEL");

    let git_sha = git_output(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let git_short = git_output(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty = match git_output(&["status", "--porcelain"]) {
        Some(_) => "dirty",
        None => "clean",
    };
    let channel = std::env::var("MANDROIPLAYER_BUILD_CHANNEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "local-dev-prototype".into());

    println!("cargo:rustc-env=MANDROIPLAYER_GIT_SHA={git_sha}");
    println!("cargo:rustc-env=MANDROIPLAYER_GIT_SHORT={git_short}");
    println!("cargo:rustc-env=MANDROIPLAYER_GIT_DIRTY={dirty}");
    println!("cargo:rustc-env=MANDROIPLAYER_BUILD_CHANNEL={channel}");
}
