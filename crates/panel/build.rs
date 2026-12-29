//! Compiles `assets/DryPathPanel.ico` and a `VS_VERSION_INFO` resource into a native Win32
//! `.res` file and links it into `DryPathPanel.exe` without requiring `rc.exe` or external
//! build-dependencies.

use std::env;
use std::fs;
use std::path::PathBuf;

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_VERSION: u16 = 16;
const MEM_FLAGS: u16 = 0x1030; // MOVEABLE | PURE | DISCARDABLE
const LANG_EN_US: u16 = 0x0409;
const VFT_APP: u32 = 0x0000_0001;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("assets").join("DryPathPanel.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows")
        || env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc")
    {
        return;
    }

    let ico = fs::read(&ico_path).expect("failed to read assets/DryPathPanel.ico");
    let version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let res = build_panel_res(&ico, &version);

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let res_path = out_dir.join("DryPathPanel.res");
    fs::write(&res_path, res).expect("failed to write compiled panel resources");

    println!("cargo:rustc-link-arg-bin=DryPathPanel={}", res_path.display());
}

fn push_res_entry(out: &mut Vec<u8>, type_id: u16, name_id: u16, data: &[u8]) {
    // 32-byte Win32 RES header (numeric Type + numeric Name).
    out.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&type_id.to_le_bytes()); // Type
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&name_id.to_le_bytes()); // Name
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&MEM_FLAGS.to_le_bytes()); // MemoryFlags
    out.extend_from_slice(&LANG_EN_US.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics

    out.extend_from_slice(data);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn build_panel_res(ico: &[u8], version: &str) -> Vec<u8> {
    assert!(ico.len() >= 6, "invalid .ico: too short");
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    assert_eq!(reserved, 0, "invalid .ico reserved field");
    assert_eq!(ico_type, 1, "expected ICO image type");
    assert!(count > 0, "expected at least one icon image");
    assert!(ico.len() >= 6 + count * 16, "truncated .ico directory");

    let mut res = Vec::with_capacity(ico.len() + 1024);

    // Mandatory 32-byte null header identifying a 32-bit .res file.
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    let mut group_data = Vec::with_capacity(6 + count * 14);
    group_data.extend_from_slice(&ico[0..6]);

    for i in 0..count {
        let dir_off = 6 + i * 16;
        let entry = &ico[dir_off..dir_off + 16];
        let bytes_in_res =
            u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let image_off =
            u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        assert!(
            image_off + bytes_in_res <= ico.len(),
            "truncated .ico image entry {i}"
        );

        let icon_id = (i + 1) as u16;
        push_res_entry(&mut res, RT_ICON, icon_id, &ico[image_off..image_off + bytes_in_res]);

        // GRPICONDIRENTRY: first 12 bytes of ICONDIRENTRY + 2-byte resource ID.
        group_data.extend_from_slice(&entry[0..12]);
        group_data.extend_from_slice(&icon_id.to_le_bytes());
    }

    push_res_entry(&mut res, RT_GROUP_ICON, 1, &group_data);

    let ver_block = build_vs_version_info(
        version,
        VFT_APP,
        "DryPath Audio Control Panel",
        "DryPathPanel",
        "DryPathPanel.exe",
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
    buf.extend_from_slice(&0u16.to_le_bytes());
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
    fixed.extend_from_slice(&0xFEEF_04BD_u32.to_le_bytes());
    fixed.extend_from_slice(&0x0001_0000_u32.to_le_bytes());
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((pat as u32) << 16) | (rev as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((maj as u32) << 16) | (min as u32)).to_le_bytes());
    fixed.extend_from_slice(&(((pat as u32) << 16) | (rev as u32)).to_le_bytes());
    fixed.extend_from_slice(&0x0000_003F_u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0x0004_0004_u32.to_le_bytes());
    fixed.extend_from_slice(&file_type.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());
    fixed.extend_from_slice(&0u32.to_le_bytes());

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
