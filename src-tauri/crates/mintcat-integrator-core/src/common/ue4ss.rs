use crate::common::zip::{extract_zip_to_directory, is_valid_zip_file};
use crate::ReadSeek;
use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;
use zip::read::ZipArchive;

pub fn sanitize_dir_name(input: &str) -> String {
    let mut s: String = input
        .chars()
        .map(|c| {
            if c.is_control()
                || std::path::is_separator(c)
                || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                c
            }
        })
        .collect();

    s = s.trim().trim_matches('.').to_string();
    if s.is_empty() {
        s = "mod".to_string();
    }

    let base = s.split('.').next().unwrap_or(&s);
    let base_upper = base.to_ascii_uppercase();
    let is_reserved = matches!(base_upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || base_upper
            .strip_prefix("COM")
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n))
        || base_upper
            .strip_prefix("LPT")
            .and_then(|n| n.parse::<u8>().ok())
            .is_some_and(|n| (1..=9).contains(&n));

    if is_reserved {
        format!("_{}", s)
    } else {
        s
    }
}

/// Validate that `bytes` is a 64-bit Windows PE DLL before writing into `ue4ss/mods/`.
pub fn validate_pe_dll(bytes: &[u8], source_label: &str) -> Result<()> {
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        anyhow::bail!("Invalid DLL '{}': missing DOS MZ header", source_label);
    }
    let e_lfanew =
        u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let header_end = e_lfanew
        .checked_add(6)
        .filter(|&end| end <= bytes.len())
        .ok_or_else(|| anyhow::anyhow!("Invalid DLL '{}': truncated PE header", source_label))?;
    if &bytes[e_lfanew..e_lfanew + 4] != b"PE\0\0" {
        anyhow::bail!("Invalid DLL '{}': missing PE signature", source_label);
    }
    let _ = header_end;
    let machine = u16::from_le_bytes([bytes[e_lfanew + 4], bytes[e_lfanew + 5]]);
    if machine != 0x8664 {
        anyhow::bail!(
            "Unsupported DLL '{}' architecture (expected x64 0x8664, got 0x{:04X})",
            source_label,
            machine
        );
    }
    Ok(())
}

/// Install UE4SSL by extracting the entire zip to the target directory.
pub fn install_ue4ss(install_path: &Path, ue4ss_zip_path: Option<&Path>) -> Result<()> {
    let zip_path = ue4ss_zip_path
        .ok_or_else(|| anyhow::anyhow!("UE4SSL asset zip path is required (UE4SSL.zip)"))?;

    let install_path_str = install_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid install path"))?;
    let zip_path_str = zip_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid zip path"))?;

    if !zip_path.exists() {
        anyhow::bail!(
            "UE4SS zip file not found: {:?}. Please re-download the asset.",
            zip_path
        );
    }

    if !is_valid_zip_file(zip_path_str) {
        let file_size = fs::metadata(zip_path).map(|m| m.len()).unwrap_or(0);
        log::error!(
            "UE4SS zip is corrupted or incomplete: {:?} (size: {} bytes)",
            zip_path,
            file_size
        );
        let _ = fs::remove_file(zip_path);
        anyhow::bail!(
            "UE4SS zip file is corrupted (size: {} bytes). The cached file has been removed — please retry installation.",
            file_size
        );
    }

    log::info!("Installing UE4SS: extracting zip to {:?}", install_path);

    extract_zip_to_directory(zip_path_str, install_path_str)
        .map_err(|e| anyhow::anyhow!("Failed to extract UE4SSL zip to game directory: {}", e))?;

    let mods_path = install_path.join("ue4ss").join("mods");
    if !mods_path.exists() {
        fs::create_dir_all(&mods_path)
            .with_context(|| format!("Failed to create ue4ss mods directory: {:?}", mods_path))?;
    }

    Ok(())
}

pub fn ensure_ue4ss_config_directory(install_path: &Path) -> Result<()> {
    let ue4ss_dir = install_path.join("ue4ss");
    let config_dir = ue4ss_dir.join("config");
    fs::create_dir_all(&config_dir)
        .with_context(|| format!("Failed to create ue4ss config directory: {:?}", config_dir))?;
    Ok(())
}

pub fn ensure_drg_ue4ss_settings_file(install_path: &Path) -> Result<()> {
    ensure_ue4ss_settings_file(
        install_path,
        &[
            (
                "General",
                &[
                    ("UseCache", "1"),
                    ("InvalidateCacheIfDLLDiffers", "1"),
                    ("bUseUObjectArrayCache", "false"),
                ],
            ),
            (
                "Hooks",
                &[
                    ("HookProcessInternal", "1"),
                    ("HookProcessLocalScriptFunction", "0"),
                    ("HookLoadMap", "1"),
                    ("HookInitGameState", "0"),
                    ("HookCallFunctionByNameWithArguments", "1"),
                    ("HookBeginPlay", "1"),
                    ("HookLocalPlayerExec", "1"),
                    ("HookAActorTick", "0"),
                    ("HookProcessEvent", "1"),
                    ("HookUFunctionBind", "1"),
                ],
            ),
        ],
    )
}

pub fn ensure_rogue_core_ue4ss_settings_file(install_path: &Path) -> Result<()> {
    ensure_ue4ss_settings_file(
        install_path,
        &[
            (
                "EngineVersionOverride",
                &[("MajorVersion", "5"), ("MinorVersion", "6")],
            ),
            (
                "Hooks",
                &[
                    ("HookProcessInternal", "1"),
                    ("HookProcessLocalScriptFunction", "1"),
                    ("HookProcessEvent", "1"),
                    ("HookUFunctionBind", "1"),
                ],
            ),
        ],
    )
}

pub fn ensure_ue4ss_settings_file(
    install_path: &Path,
    required_sections: &[(&str, &[(&str, &str)])],
) -> Result<()> {
    let ue4ss_dir = install_path.join("ue4ss");
    fs::create_dir_all(&ue4ss_dir)
        .with_context(|| format!("Failed to create ue4ss directory: {:?}", ue4ss_dir))?;

    let settings_path = ue4ss_dir.join("UE4SS-settings.ini");
    let current = if settings_path.exists() {
        fs::read_to_string(&settings_path)
            .with_context(|| format!("Failed to read UE4SS settings file: {:?}", settings_path))?
    } else {
        String::new()
    };

    if let Some(updated) = ensure_ini_entries(&current, required_sections) {
        fs::write(&settings_path, updated)
            .with_context(|| format!("Failed to write UE4SS settings file: {:?}", settings_path))?;
    }

    Ok(())
}

fn ensure_ini_entries(
    content: &str,
    required_sections: &[(&str, &[(&str, &str)])],
) -> Option<String> {
    let mut lines = content.lines().map(str::to_string).collect::<Vec<_>>();
    let mut changed = false;

    for (section, entries) in required_sections {
        changed |= ensure_ini_section_entries(&mut lines, section, entries);
    }

    if !changed {
        return None;
    }

    let mut updated = lines.join("\n");
    if !updated.is_empty() {
        updated.push('\n');
    }
    Some(updated)
}

fn ensure_ini_section_entries(
    lines: &mut Vec<String>,
    section: &str,
    entries: &[(&str, &str)],
) -> bool {
    let Some((start, end)) = find_ini_section_bounds(lines, section) else {
        if !lines.is_empty() && lines.last().is_some_and(|line| !line.trim().is_empty()) {
            lines.push(String::new());
        }
        lines.push(format!("[{}]", section));
        lines.extend(
            entries
                .iter()
                .map(|(key, value)| format!("{key} = {value}")),
        );
        return true;
    };

    let mut changed = false;
    let mut missing = Vec::new();
    for (key, value) in entries {
        let desired = format!("{key} = {value}");
        if let Some(index) = find_ini_key_index(&lines[start + 1..end], key) {
            let line = &mut lines[start + 1 + index];
            if parse_ini_value(line) != Some(*value) {
                *line = desired;
                changed = true;
            }
        } else {
            missing.push(desired);
        }
    }

    if !missing.is_empty() {
        let mut insert_at = end;
        while insert_at > start + 1 && lines[insert_at - 1].trim().is_empty() {
            insert_at -= 1;
        }
        lines.splice(insert_at..insert_at, missing);
        changed = true;
    }

    changed
}

fn find_ini_section_bounds(lines: &[String], section: &str) -> Option<(usize, usize)> {
    let start = lines.iter().position(|line| {
        parse_ini_section(line).is_some_and(|current| current.eq_ignore_ascii_case(section))
    })?;
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(index, line)| parse_ini_section(line).map(|_| index))
        .unwrap_or(lines.len());
    Some((start, end))
}

fn find_ini_key_index(lines: &[String], key: &str) -> Option<usize> {
    lines.iter().position(|line| {
        parse_ini_key(line).is_some_and(|current| current.eq_ignore_ascii_case(key))
    })
}

fn parse_ini_section(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('[') && trimmed.ends_with(']') {
        Some(trimmed[1..trimmed.len() - 1].trim())
    } else {
        None
    }
}

fn parse_ini_key(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with(';') || trimmed.starts_with('#') {
        return None;
    }
    trimmed.split_once('=').map(|(key, _)| key.trim())
}

fn parse_ini_value(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.starts_with(';') || trimmed.starts_with('#') {
        return None;
    }
    trimmed.split_once('=').map(|(_, value)| value.trim())
}

fn write_atomic_bytes(target: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create parent directory: {:?}", parent))?;
    }
    let tmp_path = target.with_extension("tmp_write");
    {
        let mut file = File::create(&tmp_path)
            .with_context(|| format!("Failed to create temp file: {:?}", tmp_path))?;
        file.write_all(bytes)
            .with_context(|| format!("Failed to write temp file: {:?}", tmp_path))?;
        file.flush()
            .with_context(|| format!("Failed to flush temp file: {:?}", tmp_path))?;
    }
    if target.exists() {
        let _ = fs::remove_file(target);
    }
    fs::rename(&tmp_path, target)
        .with_context(|| format!("Failed to promote {:?} -> {:?}", tmp_path, target))?;
    Ok(())
}

/// Returns true if the zip contains a JS script mod (e.g. path ending with `js/main.js`).
pub fn zip_contains_js_mod(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return false;
    };
    for i in 0..archive.len() {
        let Ok(entry) = archive.by_index(i) else {
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().replace('\\', "/").to_ascii_lowercase();
        if name == "js/main.js" || name.ends_with("/js/main.js") {
            return true;
        }
    }
    false
}

#[allow(dead_code)]
pub fn install_ue4ss_js_mod(install_path: &Path, zip_path: &Path) -> Result<()> {
    let mods_dir = install_path.join("ue4ss").join("mods");
    if !mods_dir.exists() {
        fs::create_dir_all(&mods_dir)
            .with_context(|| format!("Failed to create ue4ss mods directory: {:?}", mods_dir))?;
    }
    let mods_dir_str = mods_dir
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid ue4ss mods path"))?;
    let zip_path_str = zip_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Invalid zip path"))?;
    extract_zip_to_directory(zip_path_str, mods_dir_str)
        .map_err(|e| anyhow::anyhow!("Failed to extract JS mod zip to ue4ss/mods: {}", e))?;
    Ok(())
}

/// Install JS mod from a zip, extracting the `js/` subtree to `ue4ss/mods/{name}/js/` (case-insensitive).
pub fn install_ue4ss_js_mod_from_zip_targeted(
    install_path: &Path,
    mod_name: &str,
    zip_path: &Path,
) -> Result<()> {
    let mods_dir = install_path.join("ue4ss").join("mods");
    let sanitized = sanitize_dir_name(mod_name);
    let mod_dir = mods_dir.join(&sanitized);

    let file =
        File::open(zip_path).with_context(|| format!("Failed to open zip: {:?}", zip_path))?;
    let mut archive = ZipArchive::new(file).context("Failed to parse zip")?;

    let mut js_bases: Vec<String> = Vec::new();
    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .with_context(|| format!("Failed to read zip entry at index {}", i))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name().map(|p| p.to_owned()) else {
            continue;
        };
        let norm = safe_path.to_string_lossy().replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if lower == "js/main.js" {
            js_bases.push(String::new());
        } else if let Some(pos) = lower.rfind("/js/main.js") {
            let base = format!("{}/", &lower[..pos]);
            if !js_bases.contains(&base) {
                js_bases.push(base);
            }
        }
    }

    if js_bases.is_empty() {
        return Ok(());
    }

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("Failed to read zip entry at index {}", i))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name().map(|p| p.to_owned()) else {
            continue;
        };
        let norm = safe_path.to_string_lossy().replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        let matched_base = js_bases.iter().find(|base| {
            let prefix = format!("{base}js/");
            lower.starts_with(&prefix)
        });
        let Some(base) = matched_base else {
            continue;
        };
        let relative = &norm[base.len()..];
        let target = mod_dir.join(relative);
        let mut content = Vec::new();
        entry.read_to_end(&mut content)?;
        write_atomic_bytes(&target, &content)?;
    }

    log::info!("Installed JS mod from zip: {:?} -> {:?}", zip_path, mod_dir);
    Ok(())
}

/// Install a standalone `.js` file as `ue4ss/mods/{name}/js/main.js`.
pub fn install_ue4ss_js_file(install_path: &Path, mod_name: &str, js_path: &Path) -> Result<()> {
    let bytes =
        fs::read(js_path).with_context(|| format!("Failed to read JS mod file: {:?}", js_path))?;
    let target = install_path
        .join("ue4ss")
        .join("mods")
        .join(sanitize_dir_name(mod_name))
        .join("js")
        .join("main.js");
    write_atomic_bytes(&target, &bytes)?;
    Ok(())
}

pub fn dir_contains_js_mod(path: &Path) -> bool {
    path.join("js").join("main.js").exists()
}

pub fn install_ue4ss_js_mod_from_dir(
    install_path: &Path,
    mod_name: &str,
    mod_dir: &Path,
) -> Result<()> {
    let mods_dir = install_path.join("ue4ss").join("mods");
    let sanitized = sanitize_dir_name(mod_name);
    let target_js_dir = mods_dir.join(&sanitized).join("js");
    let source_js_dir = mod_dir.join("js");

    fs::create_dir_all(&target_js_dir)
        .with_context(|| format!("Failed to create JS mod directory: {:?}", target_js_dir))?;
    copy_dir_recursive(&source_js_dir, &target_js_dir)
        .with_context(|| format!("Failed to copy JS mod from {:?}", source_js_dir))?;

    Ok(())
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    if !dst.exists() {
        fs::create_dir_all(dst)?;
    }
    for entry in
        fs::read_dir(src).with_context(|| format!("Failed to read directory: {:?}", src))?
    {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)
                .with_context(|| format!("Failed to copy {:?} to {:?}", src_path, dst_path))?;
        }
    }
    Ok(())
}

fn is_ignored_native_zip_entry(norm_lower: &str) -> bool {
    norm_lower.starts_with("__macosx/")
        || norm_lower.ends_with("/.ds_store")
        || norm_lower == ".ds_store"
        || norm_lower.ends_with(".pak")
        || norm_lower.ends_with(".ushaderbytecode")
        || norm_lower == "assetregistry.bin"
        || norm_lower.ends_with("/assetregistry.bin")
        || norm_lower.starts_with("js/")
        || norm_lower.contains("/js/")
}

fn parent_prefix(path: &str) -> &str {
    match path.rfind('/') {
        Some(idx) => &path[..=idx],
        None => "",
    }
}

/// Install a native C++ DLL mod from a ZIP archive, validating PE headers and preserving
/// sibling config/dependency files under the DLL's root directory.
pub fn install_ue4ss_native_mod_from_zip(
    install_path: &Path,
    mod_name: &str,
    zip_path: &Path,
) -> Result<bool> {
    let file =
        File::open(zip_path).with_context(|| format!("Failed to open zip: {:?}", zip_path))?;
    let mut archive = ZipArchive::new(file).context("Failed to parse zip")?;

    let mut entries: Vec<(String, String, Vec<u8>)> = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("Failed to read zip entry at index {}", i))?;
        if entry.is_dir() {
            continue;
        }
        let Some(safe_path) = entry.enclosed_name().map(|p| p.to_owned()) else {
            continue;
        };
        let norm = safe_path.to_string_lossy().replace('\\', "/");
        let lower = norm.to_ascii_lowercase();
        if is_ignored_native_zip_entry(&lower) {
            continue;
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        entries.push((norm, lower, bytes));
    }

    let mut main_candidates: Vec<(usize, String, String, Vec<u8>)> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, lower, _))| *lower == "main.dll" || lower.ends_with("/main.dll"))
        .map(|(idx, (norm, lower, bytes))| {
            let depth = lower.matches('/').count();
            (
                depth,
                format!("{}#{}", idx, norm),
                lower.clone(),
                bytes.clone(),
            )
        })
        .collect();
    main_candidates.sort_by_key(|(depth, _, _, _)| *depth);

    let mod_dir = install_path
        .join("ue4ss")
        .join("mods")
        .join(sanitize_dir_name(mod_name));

    if let Some((_, _, main_lower, main_bytes)) = main_candidates.first() {
        validate_pe_dll(&main_bytes, &format!("{} (main.dll)", mod_name))?;
        let root_prefix = parent_prefix(main_lower);
        write_atomic_bytes(&mod_dir.join("main.dll"), &main_bytes)?;

        for (norm, lower, bytes) in &entries {
            if !lower.starts_with(root_prefix) || lower == main_lower {
                continue;
            }
            let rel = &norm[root_prefix.len()..];
            if rel.is_empty() {
                continue;
            }
            if Path::new(rel)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
            {
                validate_pe_dll(bytes, rel)?;
            }
            write_atomic_bytes(&mod_dir.join(rel), bytes)?;
        }
        return Ok(true);
    }

    let dll_entries: Vec<&(String, String, Vec<u8>)> = entries
        .iter()
        .filter(|(_, lower, _)| {
            Path::new(lower)
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        })
        .collect();

    if dll_entries.is_empty() {
        return Ok(false);
    }

    if dll_entries.len() > 1 {
        let names = dll_entries
            .iter()
            .map(|(norm, _, _)| norm.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "Mod '{}' archive contains multiple DLLs without an explicit main.dll entry point: {}",
            mod_name,
            names
        );
    }

    let (dll_norm, dll_lower, dll_bytes) = dll_entries[0];
    validate_pe_dll(dll_bytes, dll_norm)?;
    write_atomic_bytes(&mod_dir.join("main.dll"), dll_bytes)?;

    let root_prefix = parent_prefix(dll_lower);
    for (norm, lower, bytes) in &entries {
        if !lower.starts_with(root_prefix) || lower == dll_lower {
            continue;
        }
        let rel = &norm[root_prefix.len()..];
        if !rel.is_empty() {
            write_atomic_bytes(&mod_dir.join(rel), bytes)?;
        }
    }

    Ok(true)
}

/// Install a native C++ DLL mod from a directory's `dll/` folder, preserving companion files.
pub fn install_ue4ss_native_mod_from_dir(
    install_path: &Path,
    mod_name: &str,
    dll_dir: &Path,
) -> Result<bool> {
    if !dll_dir.is_dir() {
        return Ok(false);
    }

    let mut files: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut main_entry: Option<usize> = None;
    let mut dll_indices: Vec<usize> = Vec::new();

    for entry in WalkDir::new(dll_dir).follow_links(true) {
        let entry = entry.with_context(|| format!("Failed to walk dll dir: {:?}", dll_dir))?;
        let path = entry.path();
        if path.is_dir() {
            continue;
        }
        let rel = path
            .strip_prefix(dll_dir)
            .with_context(|| format!("Failed to strip prefix for {:?}", path))?
            .to_path_buf();
        let bytes =
            fs::read(path).with_context(|| format!("Failed to read dll asset {:?}", path))?;
        let idx = files.len();
        let rel_norm = rel.to_string_lossy().replace('\\', "/");
        if rel_norm.eq_ignore_ascii_case("main.dll") {
            main_entry = Some(idx);
        }
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("dll"))
        {
            dll_indices.push(idx);
        }
        files.push((rel, bytes));
    }

    if dll_indices.is_empty() {
        return Ok(false);
    }

    let mod_dir = install_path
        .join("ue4ss")
        .join("mods")
        .join(sanitize_dir_name(mod_name));

    let entry_idx = if let Some(idx) = main_entry {
        idx
    } else if dll_indices.len() == 1 {
        dll_indices[0]
    } else {
        let names = dll_indices
            .iter()
            .map(|&idx| files[idx].0.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        anyhow::bail!(
            "Mod '{}' dll/ directory contains multiple DLLs without main.dll: {}",
            mod_name,
            names
        );
    };

    for &idx in &dll_indices {
        validate_pe_dll(&files[idx].1, &files[idx].0.to_string_lossy())?;
    }

    for (idx, (rel, bytes)) in files.iter().enumerate() {
        let target = if idx == entry_idx {
            mod_dir.join("main.dll")
        } else {
            mod_dir.join(rel)
        };
        write_atomic_bytes(&target, bytes)?;
    }

    Ok(true)
}

pub fn install_ue4ss_mod(
    install_path: &Path,
    mod_name: &str,
    mod_data: &mut Box<dyn ReadSeek>,
) -> Result<()> {
    let mut content = Vec::new();
    mod_data
        .read_to_end(&mut content)
        .context("Failed to read mod data")?;
    validate_pe_dll(&content, mod_name)?;

    let dll_path = install_path
        .join("ue4ss")
        .join("mods")
        .join(sanitize_dir_name(mod_name))
        .join("main.dll");
    write_atomic_bytes(&dll_path, &content)?;
    Ok(())
}

/// Atomically promote staged `dwmapi.dll` and `ue4ss/` into `binaries_dir`.
pub fn commit_ue4ss_stage(binaries_dir: &Path, stage_root: &Path) -> Result<()> {
    let staged_dwmapi = stage_root.join("dwmapi.dll");
    let live_dwmapi = binaries_dir.join("dwmapi.dll");
    if staged_dwmapi.is_file() {
        let bytes = fs::read(&staged_dwmapi)
            .with_context(|| format!("Failed to read staged {:?}", staged_dwmapi))?;
        write_atomic_bytes(&live_dwmapi, &bytes)?;
    }

    let staged_ue4ss = stage_root.join("ue4ss");
    let live_ue4ss = binaries_dir.join("ue4ss");
    let backup_ue4ss = binaries_dir.join("ue4ss.mintcat.bak");

    if staged_ue4ss.is_dir() {
        if backup_ue4ss.exists() {
            let _ = fs::remove_dir_all(&backup_ue4ss);
        }
        let had_live = live_ue4ss.exists();
        if had_live {
            fs::rename(&live_ue4ss, &backup_ue4ss)
                .with_context(|| format!("Failed to backup existing ue4ss dir {:?}", live_ue4ss))?;
        }

        if let Err(err) = fs::rename(&staged_ue4ss, &live_ue4ss) {
            if had_live {
                let _ = fs::rename(&backup_ue4ss, &live_ue4ss);
            }
            return Err(err)
                .with_context(|| format!("Failed to commit staged ue4ss dir to {:?}", live_ue4ss));
        }

        if had_live {
            let _ = fs::remove_dir_all(&backup_ue4ss);
        }
    }

    Ok(())
}

pub fn uninstall_ue4ss(install_path: &Path) -> Result<()> {
    let ue4ss_path = install_path.join("ue4ss");
    if ue4ss_path.exists() {
        fs::remove_dir_all(&ue4ss_path).context("Failed to remove ue4ss directory")?;
    }

    let ue4ss_dll = install_path.join("UE4SS.dll");
    if ue4ss_dll.exists() {
        fs::remove_file(&ue4ss_dll).context("Failed to remove UE4SS.dll")?;
    }

    let proxy_dll = install_path.join("dwmapi.dll");
    if proxy_dll.exists() {
        fs::remove_file(&proxy_dll).context("Failed to remove dwmapi.dll")?;
    }

    let ue4ss_mods = install_path.join("mods");
    if ue4ss_mods.exists() {
        fs::remove_dir_all(&ue4ss_mods).context("Failed to remove mods directory")?;
    }

    Ok(())
}
