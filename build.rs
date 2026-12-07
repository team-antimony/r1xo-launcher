// SPDX-License-Identifier: GPL-3.0-only

use std::env;
use std::path::Path;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=R1_RELEASE");
    println!("cargo:rerun-if-env-changed=R1_CHANNEL");

    let git_hash = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let channel = if env::var("R1_RELEASE").ok().as_deref() == Some("1") {
        "release".to_string()
    } else {
        env::var("R1_CHANNEL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "dev".to_string())
    };

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.5.0".to_string());

    println!("cargo:rustc-env=R1_GIT={git_hash}");
    println!("cargo:rustc-env=R1_BUILD_CHANNEL={channel}");
    println!("cargo:rustc-env=R1_VERSION={pkg_version}");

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
