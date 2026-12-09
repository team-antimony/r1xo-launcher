// SPDX-License-Identifier: GPL-3.0-only

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=R1_RELEASE");
    println!("cargo:rerun-if-env-changed=R1_CHANNEL");
    println!("cargo:rerun-if-env-changed=R1_LAUNCHER_VERSION");
    if Path::new("../.git/HEAD").exists() {
        println!("cargo:rerun-if-changed=../.git/HEAD");
    }

    let git_hash = env::var("R1_LAUNCHER_VERSION")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            // Prefer the 7-char commit shorthand of the latest tagged release commit.
            let tag = Command::new("git")
                .args(["describe", "--tags", "--abbrev=0"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let target = tag.as_deref().unwrap_or("HEAD");
            Command::new("git")
                .args(["rev-parse", "--short=7", target])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "unknown".to_string());

    let channel = if env::var("R1_RELEASE").ok().as_deref() == Some("1") {
        "release".to_string()
    } else {
        env::var("R1_CHANNEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "dev".to_string())
    };

    println!("cargo:rustc-env=R1_GIT={git_hash}");
    println!("cargo:rustc-env=R1_BUILD_CHANNEL={channel}");
    println!("cargo:rustc-env=R1_VERSION={git_hash}");

    #[cfg(target_os = "windows")]
    embed_windows_icon();
}

#[cfg(target_os = "windows")]
fn embed_windows_icon() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let candidates = [
        "../branding/r1xo/r1xo-icon.ico",
        "../branding/r1xo/ico/r1xo_client.ico",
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
