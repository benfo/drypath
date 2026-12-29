//! Links the COM export definition (`DryPath.def`) and embeds a native Win32
//! `VS_VERSION_INFO` resource into `DryPath.dll` without external build dependencies.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_VERSION: u16 = 16;
const MEM_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
const LANG_EN_US: u16 = 0x0409;
const VFT_DLL: u32 = 0x0000_0002;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let def_path = manifest_dir.join("DryPath.def");
    println!("cargo:rerun-if-changed={}", def_path.display());
    println!("cargo:rustc-cdylib-link-arg=/DEF:{}", def_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let res = build_version_res(
        &version,
        VFT_DLL,
        "DryPath Audio ASIO Driver",
        "DryPath",
        "DryPath.dll",
    );

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res_path = out_dir.join("drypath_driver.res");
    fs::write(&res_path, res).expect("failed to write compiled version resource");
    println!("cargo:rustc-cdylib-link-arg={}", res_path.display());
}

fn push_res_entry(out: &mut Vec<u8>, type_id: u16, name_id: u16, data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&32u32.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&MEM_FLAGS.to_le_bytes());
    out.extend_from_slice(&LANG_EN_US.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn build_version_res(
    version: &str,
    file_type: u32,
    file_description: &str,
    internal_name: &str,
    original_filename: &str,
) -> Vec<u8> {
    let mut res = Vec::with_capacity(1024);
    // Mandatory 32-byte null header identifying a 32-bit .res file.
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    let ver_block = build_vs_version_info(
        version,
        file_type,
        file_description,
        internal_name,
        original_filename,
    );
    push_res_entry(&mut res, RT_VERSION, 1, &ver_block);
    res
}

fn parse_version_parts(version: &str) -> (u16, u16, u16, u16) {
    let clean = version.split('-').next().unwrap_or(version);
    let mut parts = clean.split('.').map(|s| s.parse::<u16>().unwrap_or(0));
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

fn encode_utf16_nul(s: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16().chain(std::iter::once(0)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn build_version_node(
    key: &str,
    value_type: u16,
    value_len_field: u16,
    value_bytes: &[u8],
    children: &[Vec<u8>],
) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength placeholder
    buf.extend_from_slice(&value_len_field.to_le_bytes());
    buf.extend_from_slice(&value_type.to_le_bytes());
    buf.extend_from_slice(&encode_utf16_nul(key));
    if !value_bytes.is_empty() || !children.is_empty() {
        pad4(&mut buf);
    }
    buf.extend_from_slice(value_bytes);
    for child in children {
        pad4(&mut buf);
        buf.extend_from_slice(child);
    }
    let len = buf.len() as u16;
    buf[0..2].copy_from_slice(&len.to_le_bytes());
    buf
}

fn build_string_entry(key: &str, value: &str) -> Vec<u8> {
    let val_bytes = encode_utf16_nul(value);
    let val_words = (val_bytes.len() / 2) as u16;
    build_version_node(key, 1, val_words, &val_bytes, &[])
}

fn build_vs_version_info(
    version: &str,
    file_type: u32,
    file_description: &str,
    internal_name: &str,
    original_filename: &str,
) -> Vec<u8> {
    let (maj, min, pat, rev) = parse_version_parts(version);
    let file_ver_dotted = format!("{maj}.{min}.{pat}.{rev}");

    let mut fixed = Vec::with_capacity(52);
    fixed.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes()); // dwSignature
    fixed.extend_from_slice(&0x0001_0000_u32.to_le_bytes()); // dwStrucVersion
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((pat as u32) << 16) | (rev as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((pat as u32) << 16) | (rev as u32)).to_le_bytes());
    fixed.extend_from_slice(&0x0000_003F_u32.to_le_bytes()); // dwFileFlagsMask
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileFlags
    fixed.extend_from_slice(&0x0004_0004_u32.to_le_bytes()); // VOS_NT_WINDOWS32
    fixed.extend_from_slice(&file_type.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    fixed.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS

    let strings = vec![
        build_string_entry("CompanyName", "DryPath Audio"),
        build_string_entry("FileDescription", file_description),
        build_string_entry("FileVersion", &file_ver_dotted),
        build_string_entry("InternalName", internal_name),
        build_string_entry(
            "LegalCopyright",
            "Copyright (C) DryPath Audio Contributors. Licensed under GPL-3.0-or-later.",
        ),
        build_string_entry("OriginalFilename", original_filename),
        build_string_entry("ProductName", "DryPath Audio"),
        build_string_entry("ProductVersion", version),
    ];
    let string_table = build_version_node("040904b0", 1, 0, &[], &strings);
    let string_file_info = build_version_node("StringFileInfo", 1, 0, &[], &[string_table]);

    let translation_val = [0x09u8, 0x04, 0xB0, 0x04];
    let var_node = build_version_node("Translation", 0, 4, &translation_val, &[]);
    let var_file_info = build_version_node("VarFileInfo", 1, 0, &[], &[var_node]);

    build_version_node(
        "VS_VERSION_INFO",
        0,
        fixed.len() as u16,
        &fixed,
        &[string_file_info, var_file_info],
    )
}
