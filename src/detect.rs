// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 team-antimony / r1xo contributors

//! Pure-Rust PE32 executable detection and retail build verification.
//!
//! Uses `pelite` directly against PE headers and `DataDirectory[2]` (the
//! resource directory) so binaries without a `.rsrc` section—such as retail
//! `codoMP_client_shipRetail.exe`, whose resources live inside `.tp3`—are
//! inspected identically on Windows, Linux, and macOS without Win32 APIs.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use pelite::image::{
    IMAGE_DATA_DIRECTORY, IMAGE_DIRECTORY_ENTRY_RESOURCE, IMAGE_DIRECTORY_ENTRY_SECURITY,
    IMAGE_NT_OPTIONAL_HDR32_MAGIC,
};
use pelite::pe32::{Pe, PeFile};
use pelite::resources::Resources;
use pelite::FileMap;
use sha2::{Digest, Sha256};

/// Expected structural and cryptographic identity of a supported retail binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetailBuildSpec {
    pub build_number: u32,
    pub canonical_name: String,
    pub version_label: String,
    pub machine: u16,
    pub file_size: u64,
    pub timestamp: u32,
    pub entry_point_rva: u32,
    pub required_sections: Vec<String>,
    pub require_security_dir: bool,
    pub retail_sha256: String,
}

/// Registry of supported retail builds keyed by numeric `build_number`.
#[derive(Debug, Clone)]
pub struct BuildRegistry {
    specs: HashMap<u32, RetailBuildSpec>,
    builtins: HashSet<u32>,
}

impl BuildRegistry {
    /// Creates a registry seeded with the built-in retail CoDOL 3.19.26.22 spec.
    pub fn new() -> Self {
        let mut specs = HashMap::new();
        let mut builtins = HashSet::new();

        let retail_319 = RetailBuildSpec {
            build_number: 1_649_370,
            canonical_name: "codoMP_client_shipRetail.exe".to_string(),
            version_label: "3.19.26.22".to_string(),
            machine: 0x014c, // IMAGE_FILE_MACHINE_I386
            file_size: 7_841_344,
            timestamp: 0x6096_930a,
            entry_point_rva: 0x0e5d_c690,
            required_sections: vec![".tp3".to_string(), ".tvm0".to_string()],
            require_security_dir: true,
            retail_sha256: "36997674b18f2896de5e9d755686f6922af10708f355175714058d0a0172b537"
                .to_string(),
        };

        builtins.insert(retail_319.build_number);
        specs.insert(retail_319.build_number, retail_319);

        Self { specs, builtins }
    }

    /// Registers an additional retail build from external metadata.
    ///
    /// Built-in specs cannot be overwritten; returns `false` if `spec.build_number`
    /// belongs to a built-in build.
    pub fn register_extra(&mut self, spec: RetailBuildSpec) -> bool {
        if self.builtins.contains(&spec.build_number) {
            return false;
        }
        self.specs.insert(spec.build_number, spec);
        true
    }

    /// Looks up a retail build spec by numeric build number in O(1) time.
    pub fn get(&self, build_number: u32) -> Option<&RetailBuildSpec> {
        self.specs.get(&build_number)
    }

    /// Returns `true` if `build_number` is registered.
    pub fn contains(&self, build_number: u32) -> bool {
        self.specs.contains_key(&build_number)
    }

    /// Number of registered retail builds.
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// Returns `true` if the registry contains no builds.
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }
}

impl Default for BuildRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Outcome of inspecting a single executable against `BuildRegistry`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExeStatus {
    VerifiedRetail {
        path: PathBuf,
        spec: RetailBuildSpec,
    },
    UnpackedOrModifiedRejected {
        path: PathBuf,
        build_number: u32,
        reason: String,
    },
    UnsupportedBuild {
        path: PathBuf,
        build_number: Option<u32>,
    },
}

/// Diagnostic entry for a non-selected executable encountered during directory scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedDiagnostic {
    pub path: PathBuf,
    pub build_number: Option<u32>,
    pub reason: String,
}

/// Result of scanning a game directory for a verified retail executable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetectionResult {
    Verified {
        selected: PathBuf,
        spec: RetailBuildSpec,
        ignored: Vec<RejectedDiagnostic>,
    },
    RejectedOnly {
        rejected: Vec<RejectedDiagnostic>,
    },
    NotFound,
}

/// Constant-time byte-slice comparison (no early exit on content mismatch).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Constant-time ASCII hex comparison (case-insensitive for `a-f`/`A-F`).
fn constant_time_hex_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (xb, yb) in a.bytes().zip(b.bytes()) {
        diff |= xb.to_ascii_lowercase() ^ yb.to_ascii_lowercase();
    }
    diff == 0
}

/// Inspects `path` in two stages:
/// 1. PE32 header + `DataDirectory[2]` `FileVersion` lookup (before any SHA-256 I/O).
/// 2. Structural checks + unpacked rejection + constant-time SHA-256 verification.
pub fn inspect_exe(path: &Path, registry: &BuildRegistry) -> ExeStatus {
    let meta = match fs::metadata(path) {
        Ok(m) if m.is_file() => m,
        _ => {
            return ExeStatus::UnsupportedBuild {
                path: path.to_path_buf(),
                build_number: None,
            };
        }
    };
    let file_size = meta.len();

    let map = match FileMap::open(path) {
        Ok(m) => m,
        Err(_) => {
            return ExeStatus::UnsupportedBuild {
                path: path.to_path_buf(),
                build_number: None,
            };
        }
    };

    let pe = match PeFile::from_bytes(map.as_ref()) {
        Ok(p) => p,
        Err(_) => {
            return ExeStatus::UnsupportedBuild {
                path: path.to_path_buf(),
                build_number: None,
            };
        }
    };

    // Stage 1: Resolve numeric build number via DataDirectory[2] resources
    // (never by `.rsrc` section name).
    let build_number = match extract_build_number(&pe) {
        Some(n) => n,
        None => {
            return ExeStatus::UnsupportedBuild {
                path: path.to_path_buf(),
                build_number: None,
            };
        }
    };

    // Stage 2: O(1) registry lookup before any hashing.
    let spec = match registry.get(build_number) {
        Some(s) => s.clone(),
        None => {
            return ExeStatus::UnsupportedBuild {
                path: path.to_path_buf(),
                build_number: Some(build_number),
            };
        }
    };

    // Stage 3: Structural + unpacked rejection checks before streaming SHA-256.
    if let Err(reason) = check_pe_structure(&pe, file_size, &spec) {
        return ExeStatus::UnpackedOrModifiedRejected {
            path: path.to_path_buf(),
            build_number,
            reason,
        };
    }

    // Release the file map before streaming SHA-256 so file handles stay tidy.
    drop(map);

    let actual_sha256 = match sha256_file_hex(path) {
        Ok(h) => h,
        Err(e) => {
            return ExeStatus::UnpackedOrModifiedRejected {
                path: path.to_path_buf(),
                build_number,
                reason: format!("failed to compute SHA-256: {e}"),
            };
        }
    };

    if !constant_time_hex_eq(&actual_sha256, &spec.retail_sha256) {
        return ExeStatus::UnpackedOrModifiedRejected {
            path: path.to_path_buf(),
            build_number,
            reason: format!(
                "SHA-256 mismatch (got {actual_sha256}, expected {})",
                spec.retail_sha256
            ),
        };
    }

    ExeStatus::VerifiedRetail {
        path: path.to_path_buf(),
        spec,
    }
}

/// Extracts the numeric build number from `VS_VERSION_INFO` via `DataDirectory[2]`.
///
/// TenProtect 3 zeroes `DataDirectory[2].Size` on retail `codoMP_client_shipRetail.exe`
/// while leaving `VirtualAddress` pointing at the resource directory inside `.tp3`.
/// Windows `GetFileVersionInfoA` ignores the zeroed size and reads from the containing
/// section; when `pe.resources()` fails on `Size == 0`, we mirror that behavior cleanly.
fn extract_build_number(pe: &PeFile<'_>) -> Option<u32> {
    if let Ok(resources) = pe.resources() {
        if let Some(build) = build_number_from_resources(resources) {
            return Some(build);
        }
    }

    let dd = pe.data_directory().get(IMAGE_DIRECTORY_ENTRY_RESOURCE)?;
    if dd.VirtualAddress == 0 || dd.Size != 0 {
        return None;
    }

    let sec = pe.section_headers().iter().find(|s| {
        let span = s.VirtualSize.max(s.SizeOfRawData);
        dd.VirtualAddress >= s.VirtualAddress
            && dd.VirtualAddress < s.VirtualAddress.saturating_add(span)
    })?;

    let sec_bytes = pe.get_section_bytes(sec).ok()?;
    let rel_off = (dd.VirtualAddress - sec.VirtualAddress) as usize;
    let res_bytes = sec_bytes.get(rel_off..)?;
    let synthetic_dir = IMAGE_DATA_DIRECTORY {
        VirtualAddress: dd.VirtualAddress,
        Size: res_bytes.len().min(u32::MAX as usize) as u32,
    };
    let resources = Resources::new(res_bytes, &synthetic_dir);
    build_number_from_resources(resources)
}

fn build_number_from_resources(resources: Resources<'_>) -> Option<u32> {
    let version_info = resources.version_info().ok()?;
    let file_info = version_info.file_info();

    for strings in file_info.strings.values() {
        if let Some(val) = strings.get("FileVersion") {
            let trimmed = val.trim();
            if let Ok(num) = trimmed.parse::<u32>() {
                return Some(num);
            }
        }
    }

    None
}

/// Verifies PE32 headers, section layout, `.rimp` absence, and Authenticode presence.
fn check_pe_structure(
    pe: &PeFile<'_>,
    file_size: u64,
    spec: &RetailBuildSpec,
) -> Result<(), String> {
    let file_hdr = pe.file_header();
    if file_hdr.Machine != spec.machine {
        return Err(format!(
            "unexpected PE machine 0x{:04x} (expected 0x{:04x})",
            file_hdr.Machine, spec.machine
        ));
    }

    let opt_hdr = pe.optional_header();
    if opt_hdr.Magic != IMAGE_NT_OPTIONAL_HDR32_MAGIC {
        return Err(format!(
            "unexpected optional header magic 0x{:04x}",
            opt_hdr.Magic
        ));
    }

    if file_size != spec.file_size {
        return Err(format!(
            "file size mismatch ({file_size} bytes, expected {} bytes)",
            spec.file_size
        ));
    }

    if file_hdr.TimeDateStamp != spec.timestamp {
        return Err(format!(
            "PE timestamp mismatch (0x{:08x}, expected 0x{:08x})",
            file_hdr.TimeDateStamp, spec.timestamp
        ));
    }

    if opt_hdr.AddressOfEntryPoint != spec.entry_point_rva {
        return Err(format!(
            "entry point RVA mismatch (0x{:08x}, expected 0x{:08x})",
            opt_hdr.AddressOfEntryPoint, spec.entry_point_rva
        ));
    }

    let mut present_sections: HashSet<String> = HashSet::new();
    for sec in pe.section_headers().iter() {
        if let Ok(name) = sec.name() {
            if name == ".rimp" {
                return Err("unpacked binary detected (forbidden .rimp section)".to_string());
            }
            present_sections.insert(name.to_string());
        }
    }

    for req in &spec.required_sections {
        if !present_sections.contains(req.as_str()) {
            return Err(format!("missing required retail section '{req}'"));
        }
    }

    if spec.require_security_dir {
        let sec_size = pe
            .data_directory()
            .get(IMAGE_DIRECTORY_ENTRY_SECURITY)
            .map(|d| d.Size)
            .unwrap_or(0);
        if sec_size == 0 {
            return Err("missing Authenticode security directory (DataDirectory[4].Size == 0)".to_string());
        }
    }

    Ok(())
}

/// Computes lowercase hex SHA-256 using an 8 KiB streaming buffer.
fn sha256_file_hex(path: &Path) -> std::io::Result<String> {
    let file = File::open(path)?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(bytes_to_hex_lower(&digest))
}

fn bytes_to_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Returns `true` if `file_name` is a launcher/server/helper binary that should
/// be skipped during game-directory autodetection.
fn should_skip_exe(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.starts_with("r1xo")
        || lower.starts_with("codomp_319")
        || lower == "iipshostapp.exe"
}

/// Scans top-level `*.exe` files in `dir` and selects a verified retail binary.
///
/// If both retail and unpacked/modified executables are present, the verified
/// retail binary is selected and the rejected binaries are recorded in `ignored`.
pub fn autodetect_in_dir(dir: &Path, registry: &BuildRegistry) -> DetectionResult {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return DetectionResult::NotFound,
    };

    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_exe = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("exe"))
            .unwrap_or(false);
        if !is_exe {
            continue;
        }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n,
            None => continue,
        };
        if should_skip_exe(name) {
            continue;
        }
        candidates.push(path);
    }

    candidates.sort();

    let mut verified: Vec<(PathBuf, RetailBuildSpec)> = Vec::new();
    let mut rejected: Vec<RejectedDiagnostic> = Vec::new();

    for path in candidates {
        match inspect_exe(&path, registry) {
            ExeStatus::VerifiedRetail { path, spec } => verified.push((path, spec)),
            ExeStatus::UnpackedOrModifiedRejected {
                path,
                build_number,
                reason,
            } => rejected.push(RejectedDiagnostic {
                path,
                build_number: Some(build_number),
                reason,
            }),
            ExeStatus::UnsupportedBuild { path, build_number } => {
                if let Some(bn) = build_number {
                    rejected.push(RejectedDiagnostic {
                        path,
                        build_number: Some(bn),
                        reason: format!("unsupported build {bn}"),
                    });
                }
            }
        }
    }

    if !verified.is_empty() {
        // Prefer canonical filename if multiple verified copies exist.
        let pos = verified
            .iter()
            .position(|(p, s)| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .map(|n| n.eq_ignore_ascii_case(&s.canonical_name))
                    .unwrap_or(false)
            })
            .unwrap_or(0);
        let (selected, spec) = verified.swap_remove(pos);
        for (extra_path, extra_spec) in verified {
            rejected.push(RejectedDiagnostic {
                path: extra_path,
                build_number: Some(extra_spec.build_number),
                reason: "secondary verified copy ignored".to_string(),
            });
        }
        return DetectionResult::Verified {
            selected,
            spec,
            ignored: rejected,
        };
    }

    if !rejected.is_empty() {
        return DetectionResult::RejectedOnly { rejected };
    }

    DetectionResult::NotFound
}

/// Shallowly scans common install roots (up to depth 2) for a verified retail
/// CoDOL 3.19 directory containing `codoMP_client_shipRetail.exe`.
pub fn scan_common_game_dirs(registry: &BuildRegistry) -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        for r in [r"C:\Games", r"D:\Games", r"D:\", r"E:\Games", r"E:\", r"C:\"] {
            let p = PathBuf::from(r);
            if p.is_dir() {
                roots.push(p);
            }
        }
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let base = PathBuf::from(profile);
            for sub in ["Desktop", "Downloads", "Games"] {
                let p = base.join(sub);
                if p.is_dir() {
                    roots.push(p);
                }
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home);
            for sub in ["Games", "Desktop", "Downloads"] {
                let p = base.join(sub);
                if p.is_dir() {
                    roots.push(p);
                }
            }
            if base.is_dir() {
                roots.push(base);
            }
        }
    }

    let check_dir = |dir: &Path| -> bool {
        if !dir.join("codoMP_client_shipRetail.exe").is_file() {
            return false;
        }
        matches!(autodetect_in_dir(dir, registry), DetectionResult::Verified { .. })
    };

    for root in roots {
        if check_dir(&root) {
            return Some(root);
        }
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let sub = entry.path();
            if !sub.is_dir() {
                continue;
            }
            if check_dir(&sub) {
                return Some(sub);
            }
            // One level deeper (e.g. Desktop\CODOL 3.19\game)
            if let Ok(inner) = fs::read_dir(&sub) {
                for sub_entry in inner.flatten() {
                    let deep = sub_entry.path();
                    if deep.is_dir() && check_dir(&deep) {
                        return Some(deep);
                    }
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("r1xo_detect_test_{label}_{nanos}"));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn constant_time_eq_handles_equal_and_different() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abcdef", b"abcde"));
        assert!(constant_time_hex_eq(
            "36997674B18F2896",
            "36997674b18f2896"
        ));
        assert!(!constant_time_hex_eq(
            "36997674b18f2896",
            "36997674b18f2897"
        ));
    }

    #[test]
    fn registry_contains_builtin_319_and_protects_from_overwrite() {
        let mut reg = BuildRegistry::new();
        assert_eq!(reg.len(), 1);
        let spec = reg
            .get(1_649_370)
            .expect("builtin 1649370 must exist")
            .clone();
        assert_eq!(spec.canonical_name, "codoMP_client_shipRetail.exe");
        assert_eq!(spec.version_label, "3.19.26.22");
        assert_eq!(spec.machine, 0x014c);
        assert_eq!(spec.file_size, 7_841_344);
        assert_eq!(spec.timestamp, 0x6096_930a);
        assert_eq!(spec.entry_point_rva, 0x0e5d_c690);
        assert_eq!(spec.required_sections, vec![".tp3", ".tvm0"]);
        assert!(spec.require_security_dir);

        // Built-in cannot be overwritten by register_extra.
        let mut spoof = spec.clone();
        spoof.retail_sha256 = "0".repeat(64);
        assert!(!reg.register_extra(spoof));
        assert_eq!(
            reg.get(1_649_370).unwrap().retail_sha256,
            spec.retail_sha256
        );

        // Extra build can be registered cleanly.
        let extra = RetailBuildSpec {
            build_number: 9_999_999,
            canonical_name: "codoMP_extra.exe".to_string(),
            version_label: "9.9.9.9".to_string(),
            machine: 0x014c,
            file_size: 1234,
            timestamp: 0x1234_5678,
            entry_point_rva: 0x1000,
            required_sections: vec![".text".to_string()],
            require_security_dir: false,
            retail_sha256: "a".repeat(64),
        };
        assert!(reg.register_extra(extra));
        assert!(reg.contains(9_999_999));
    }

    #[test]
    fn skip_filter_ignores_launcher_server_and_iips_host() {
        assert!(should_skip_exe("r1xo.exe"));
        assert!(should_skip_exe("r1xo-launcher.exe"));
        assert!(should_skip_exe("r1xo_dedrun.exe"));
        assert!(should_skip_exe("r1xo_dedrun_debug.exe"));
        assert!(should_skip_exe("codoMP_319.exe"));
        assert!(should_skip_exe("codoMP_319_debug.exe"));
        assert!(should_skip_exe("IIPSHostApp.exe"));
        assert!(!should_skip_exe("codoMP_client_shipRetail.exe"));
        assert!(!should_skip_exe("cod319_1649370_unpacked.exe"));
    }

    #[test]
    fn inspect_non_pe_and_missing_return_unsupported() {
        let reg = BuildRegistry::new();
        let dir = temp_test_dir("non_pe");
        let fake_exe = dir.join("not_a_pe.exe");
        fs::write(&fake_exe, b"not a valid PE binary").unwrap();

        assert_eq!(
            inspect_exe(&fake_exe, &reg),
            ExeStatus::UnsupportedBuild {
                path: fake_exe.clone(),
                build_number: None
            }
        );
        assert_eq!(autodetect_in_dir(&dir, &reg), DetectionResult::NotFound);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Builds a minimal synthetic PE32 with a `.tp3` or `.rimp` section and a
    /// `VS_VERSION_INFO` resource in `DataDirectory[2]` (no `.rsrc` section)
    /// to test that `detect.rs` resolves `FileVersion` without `.rsrc` and
    /// rejects unpacked/modified binaries.
    fn build_synthetic_pe32_with_version(
        build_str: &str,
        section_name: [u8; 8],
        timestamp: u32,
        entry_point: u32,
    ) -> Vec<u8> {
        let mut img = vec![0u8; 0x1000];
        // DOS header
        img[0..2].copy_from_slice(b"MZ");
        img[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());

        // PE signature at 0x80
        let pe_off = 0x80usize;
        img[pe_off..pe_off + 4].copy_from_slice(b"PE\0\0");

        // COFF FileHeader (20 bytes at pe_off + 4)
        let coff = pe_off + 4;
        img[coff..coff + 2].copy_from_slice(&0x014cu16.to_le_bytes()); // Machine i386
        img[coff + 2..coff + 4].copy_from_slice(&1u16.to_le_bytes()); // NumberOfSections
        img[coff + 4..coff + 8].copy_from_slice(&timestamp.to_le_bytes());
        img[coff + 16..coff + 18].copy_from_slice(&0x00e0u16.to_le_bytes()); // SizeOfOptionalHeader
        img[coff + 18..coff + 20].copy_from_slice(&0x0102u16.to_le_bytes()); // Characteristics

        // OptionalHeader32 (224 bytes at coff + 20)
        let opt = coff + 20;
        img[opt..opt + 2].copy_from_slice(&0x010bu16.to_le_bytes()); // PE32 magic
        img[opt + 16..opt + 20].copy_from_slice(&entry_point.to_le_bytes());
        img[opt + 28..opt + 32].copy_from_slice(&0x0040_0000u32.to_le_bytes()); // ImageBase
        img[opt + 32..opt + 36].copy_from_slice(&0x1000u32.to_le_bytes()); // SectionAlignment
        img[opt + 36..opt + 40].copy_from_slice(&0x0200u32.to_le_bytes()); // FileAlignment
        img[opt + 56..opt + 60].copy_from_slice(&0x2000u32.to_le_bytes()); // SizeOfImage
        img[opt + 60..opt + 64].copy_from_slice(&0x0400u32.to_le_bytes()); // SizeOfHeaders
        img[opt + 92..opt + 96].copy_from_slice(&16u32.to_le_bytes()); // NumberOfRvaAndSizes

        // DataDirectory[2] = Resource Directory at opt + 96 + 2*8 = opt + 112
        let res_rva = 0x1000u32;
        let res_raw = 0x0400usize;
        let res_blob = build_version_resource_dir(res_rva, build_str);
        let res_size = res_blob.len() as u32;
        img[opt + 112..opt + 116].copy_from_slice(&res_rva.to_le_bytes());
        img[opt + 116..opt + 120].copy_from_slice(&res_size.to_le_bytes());

        // Section header #1 at opt + 0x00e0
        let sec = opt + 0x00e0;
        img[sec..sec + 8].copy_from_slice(&section_name);
        img[sec + 8..sec + 12].copy_from_slice(&0x0c00u32.to_le_bytes()); // VirtualSize
        img[sec + 12..sec + 16].copy_from_slice(&res_rva.to_le_bytes()); // VirtualAddress
        img[sec + 16..sec + 20].copy_from_slice(&0x0c00u32.to_le_bytes()); // SizeOfRawData
        img[sec + 20..sec + 24].copy_from_slice(&(res_raw as u32).to_le_bytes()); // PointerToRawData
        img[sec + 36..sec + 40].copy_from_slice(&0x4000_0040u32.to_le_bytes());

        img[res_raw..res_raw + res_blob.len()].copy_from_slice(&res_blob);
        img
    }

    fn push_utf16_z(buf: &mut Vec<u8>, s: &str) {
        for u in s.encode_utf16() {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf.extend_from_slice(&0u16.to_le_bytes());
    }

    fn align4(buf: &mut Vec<u8>) {
        while !buf.len().is_multiple_of(4) {
            buf.push(0);
        }
    }

    fn build_version_info_bytes(build_str: &str) -> Vec<u8> {
        // Build String "FileVersion" -> build_str
        let mut str_entry = Vec::new();
        str_entry.extend_from_slice(&0u16.to_le_bytes()); // wLength
        let val_words = (build_str.encode_utf16().count() + 1) as u16;
        str_entry.extend_from_slice(&val_words.to_le_bytes()); // wValueLength (in UTF-16 words)
        str_entry.extend_from_slice(&1u16.to_le_bytes()); // wType = 1 (text)
        push_utf16_z(&mut str_entry, "FileVersion");
        align4(&mut str_entry);
        push_utf16_z(&mut str_entry, build_str);
        align4(&mut str_entry);
        let len = str_entry.len() as u16;
        str_entry[0..2].copy_from_slice(&len.to_le_bytes());

        // StringTable "040904b0"
        let mut str_table = Vec::new();
        str_table.extend_from_slice(&0u16.to_le_bytes());
        str_table.extend_from_slice(&0u16.to_le_bytes());
        str_table.extend_from_slice(&1u16.to_le_bytes());
        push_utf16_z(&mut str_table, "040904b0");
        align4(&mut str_table);
        str_table.extend_from_slice(&str_entry);
        let len = str_table.len() as u16;
        str_table[0..2].copy_from_slice(&len.to_le_bytes());

        // StringFileInfo
        let mut sfi = Vec::new();
        sfi.extend_from_slice(&0u16.to_le_bytes());
        sfi.extend_from_slice(&0u16.to_le_bytes());
        sfi.extend_from_slice(&1u16.to_le_bytes());
        push_utf16_z(&mut sfi, "StringFileInfo");
        align4(&mut sfi);
        sfi.extend_from_slice(&str_table);
        let len = sfi.len() as u16;
        sfi[0..2].copy_from_slice(&len.to_le_bytes());

        // VS_VERSION_INFO root
        let mut root = Vec::new();
        root.extend_from_slice(&0u16.to_le_bytes());
        root.extend_from_slice(&52u16.to_le_bytes()); // sizeof(VS_FIXEDFILEINFO)
        root.extend_from_slice(&0u16.to_le_bytes());
        push_utf16_z(&mut root, "VS_VERSION_INFO");
        align4(&mut root);
        // VS_FIXEDFILEINFO (52 bytes) with dwSignature = 0xFEEF04BD
        root.extend_from_slice(&0xfeef_04bdu32.to_le_bytes());
        root.extend_from_slice(&[0u8; 48]);
        align4(&mut root);
        root.extend_from_slice(&sfi);
        let len = root.len() as u16;
        root[0..2].copy_from_slice(&len.to_le_bytes());
        root
    }

    fn write_res_dir(buf: &mut Vec<u8>, id: u32, offset_to_data: u32) {
        // IMAGE_RESOURCE_DIRECTORY (16 bytes): 0 named, 1 id entry
        buf.extend_from_slice(&[0u8; 12]);
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        // IMAGE_RESOURCE_DIRECTORY_ENTRY (8 bytes)
        buf.extend_from_slice(&id.to_le_bytes());
        buf.extend_from_slice(&offset_to_data.to_le_bytes());
    }

    fn build_version_resource_dir(res_rva: u32, build_str: &str) -> Vec<u8> {
        let ver_bytes = build_version_info_bytes(build_str);
        // Layout:
        // 0x00: Type dir (RT_VERSION = 16) -> subdir 0x18 | 0x8000_0000
        // 0x18: Name dir (ID = 1)          -> subdir 0x30 | 0x8000_0000
        // 0x30: Lang dir (ID = 0x0409)     -> data entry 0x48
        // 0x48: IMAGE_RESOURCE_DATA_ENTRY (16 bytes) -> data at 0x58
        // 0x58: ver_bytes
        let mut out = Vec::new();
        write_res_dir(&mut out, 16, 0x8000_0018);
        write_res_dir(&mut out, 1, 0x8000_0030);
        write_res_dir(&mut out, 0x0409, 0x0000_0048);
        let data_rva = res_rva + 0x58;
        out.extend_from_slice(&data_rva.to_le_bytes());
        out.extend_from_slice(&(ver_bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&ver_bytes);
        out
    }

    #[test]
    fn synthetic_pe_without_rsrc_rejects_unpacked_for_known_build() {
        let reg = BuildRegistry::new();
        let dir = temp_test_dir("unpacked_reject");
        let unpacked = dir.join("cod319_1649370_unpacked.exe");
        let pe_bytes = build_synthetic_pe32_with_version(
            "1649370",
            *b".rimp\0\0\0",
            0x6096_930a,
            0x0084_27db,
        );
        fs::write(&unpacked, pe_bytes).unwrap();

        match inspect_exe(&unpacked, &reg) {
            ExeStatus::UnpackedOrModifiedRejected { build_number, .. } => {
                assert_eq!(build_number, 1_649_370);
            }
            other => panic!("expected UnpackedOrModifiedRejected, got {other:?}"),
        }

        match autodetect_in_dir(&dir, &reg) {
            DetectionResult::RejectedOnly { rejected } => {
                assert_eq!(rejected.len(), 1);
                assert_eq!(rejected[0].build_number, Some(1_649_370));
            }
            other => panic!("expected RejectedOnly, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn synthetic_pe_without_rsrc_resolves_registered_extra_build() {
        let dir = temp_test_dir("extra_ok");
        let exe_path = dir.join("codoMP_custom.exe");
        let pe_bytes = build_synthetic_pe32_with_version(
            "2000001",
            *b".tp3\0\0\0\0",
            0x1122_3344,
            0x0000_1234,
        );
        fs::write(&exe_path, &pe_bytes).unwrap();
        let digest = sha256_file_hex(&exe_path).unwrap();

        let mut reg = BuildRegistry::new();
        assert!(reg.register_extra(RetailBuildSpec {
            build_number: 2_000_001,
            canonical_name: "codoMP_custom.exe".to_string(),
            version_label: "4.0.0.1".to_string(),
            machine: 0x014c,
            file_size: pe_bytes.len() as u64,
            timestamp: 0x1122_3344,
            entry_point_rva: 0x0000_1234,
            required_sections: vec![".tp3".to_string()],
            require_security_dir: false,
            retail_sha256: digest,
        }));

        match inspect_exe(&exe_path, &reg) {
            ExeStatus::VerifiedRetail { path, spec } => {
                assert_eq!(path, exe_path);
                assert_eq!(spec.build_number, 2_000_001);
            }
            other => panic!("expected VerifiedRetail, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn synthetic_pe_with_zeroed_resource_dir_size_resolves_build_number() {
        // Mirrors TenProtect 3's retail header quirk where DataDirectory[2].Size == 0
        // while DataDirectory[2].VirtualAddress points into `.tp3`.
        let dir = temp_test_dir("zero_dd2_size");
        let exe_path = dir.join("codoMP_tp3_zero_size.exe");
        let mut pe_bytes = build_synthetic_pe32_with_version(
            "2000002",
            *b".tp3\0\0\0\0",
            0x2233_4455,
            0x0000_1234,
        );
        // Zero DataDirectory[2].Size at opt (0x80 + 4 + 20 = 0x98) + 116
        let dd2_size_off = 0x80 + 4 + 20 + 116;
        pe_bytes[dd2_size_off..dd2_size_off + 4].copy_from_slice(&0u32.to_le_bytes());
        fs::write(&exe_path, &pe_bytes).unwrap();
        let digest = sha256_file_hex(&exe_path).unwrap();

        let mut reg = BuildRegistry::new();
        assert!(reg.register_extra(RetailBuildSpec {
            build_number: 2_000_002,
            canonical_name: "codoMP_tp3_zero_size.exe".to_string(),
            version_label: "4.0.0.2".to_string(),
            machine: 0x014c,
            file_size: pe_bytes.len() as u64,
            timestamp: 0x2233_4455,
            entry_point_rva: 0x0000_1234,
            required_sections: vec![".tp3".to_string()],
            require_security_dir: false,
            retail_sha256: digest,
        }));

        match inspect_exe(&exe_path, &reg) {
            ExeStatus::VerifiedRetail { path, spec } => {
                assert_eq!(path, exe_path);
                assert_eq!(spec.build_number, 2_000_002);
            }
            other => panic!("expected VerifiedRetail with zeroed DD[2].Size, got {other:?}"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_gated_live_retail_and_unpacked_verification() {
        let reg = BuildRegistry::new();
        if let Some(dir) = std::env::var_os("R1XO_TEST_RETAIL_DIR") {
            let dir_path = PathBuf::from(dir);
            match autodetect_in_dir(&dir_path, &reg) {
                DetectionResult::Verified { selected, spec, .. } => {
                    assert_eq!(spec.build_number, 1_649_370);
                    assert!(selected.is_file());
                }
                other => panic!(
                    "expected Verified retail in {}, got {other:?}",
                    dir_path.display()
                ),
            }
        }
        if let Some(unpacked) = std::env::var_os("R1XO_TEST_UNPACKED_EXE") {
            let path = PathBuf::from(unpacked);
            match inspect_exe(&path, &reg) {
                ExeStatus::UnpackedOrModifiedRejected { build_number, .. } => {
                    assert_eq!(build_number, 1_649_370);
                }
                other => panic!(
                    "expected UnpackedOrModifiedRejected for {}, got {other:?}",
                    path.display()
                ),
            }
        }
    }
}
