// SPDX-License-Identifier: GPL-3.0-only

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=R1_RELEASE");
    println!("cargo:rerun-if-env-changed=R1_CHANNEL");
    println!("cargo:rerun-if-env-changed=R1_LAUNCHER_VERSION");
    if Path::new(".git/HEAD").exists() {
        println!("cargo:rerun-if-changed=.git/HEAD");
    }

    let git_hash = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let exact_tag = Command::new("git")
        .args(["describe", "--tags", "--exact-match"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().trim_start_matches('v').to_string())
        .filter(|s| !s.is_empty());

    let is_release = env::var("R1_RELEASE").ok().as_deref() == Some("1");
    let version = env::var("R1_LAUNCHER_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or(exact_tag)
        .unwrap_or_else(|| {
            if is_release {
                env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| git_hash.clone())
            } else {
                git_hash.clone()
            }
        });

    let channel = if is_release {
        "release".to_string()
    } else {
        env::var("R1_CHANNEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "dev".to_string())
    };

    println!("cargo:rustc-env=R1_GIT={git_hash}");
    println!("cargo:rustc-env=R1_BUILD_CHANNEL={channel}");
    println!("cargo:rustc-env=R1_VERSION={version}");

    #[cfg(target_os = "windows")]
    embed_windows_icon();
}

#[cfg(target_os = "windows")]
fn embed_windows_icon() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let candidates = [
        "assets/icon/r1xo-icon.ico",
    ];
    for icon in candidates {
        if Path::new(icon).is_file() {
            println!("cargo:rerun-if-changed={icon}");
            let mut res = winres::WindowsResource::new();
            res.set_icon(icon);
            if let Err(err) = res.compile() {
                println!("cargo:warning=winres icon embed skipped: {err}");
            }
            break;
        }
    }
}
