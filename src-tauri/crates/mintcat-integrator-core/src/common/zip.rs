use anyhow::{Context, Result};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use zip::read::ZipArchive;

/// Check whether a file starts with a standard ZIP header signature
/// (local file header `PK\x03\x04`, empty EOCD `PK\x05\x06`, or spanned `PK\x07\x08`).
pub fn is_zip_header(path: &Path) -> Result<bool> {
    let mut file =
        File::open(path).with_context(|| format!("Failed to open file header: {:?}", path))?;
    let mut buf = [0u8; 4];
    let n = file
        .read(&mut buf)
        .with_context(|| format!("Failed to read file header: {:?}", path))?;
    if n < 4 {
        return Ok(false);
    }
    Ok(buf == [0x50, 0x4B, 0x03, 0x04]
        || buf == [0x50, 0x4B, 0x05, 0x06]
        || buf == [0x50, 0x4B, 0x07, 0x08])
}

/// Read all non-directory ZIP entries whose extension matches `extension` (case-insensitive).
pub fn read_zip_entries_by_extension(
    zip_path: &Path,
    extension: &str,
) -> Result<Vec<(String, Vec<u8>)>> {
    let expected_ext = extension.trim_start_matches('.');
    let file =
        File::open(zip_path).with_context(|| format!("Failed to open ZIP file: {:?}", zip_path))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("Failed to parse ZIP archive: {:?}", zip_path))?;

    let mut result = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("Failed to access entry at index {} in {:?}", i, zip_path))?;
        if entry.is_dir() {
            continue;
        }
        let normalized_name = entry.name().replace('\\', "/");
        if Path::new(&normalized_name)
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(expected_ext))
        {
            let mut contents = Vec::new();
            entry
                .read_to_end(&mut contents)
                .with_context(|| format!("Failed to read ZIP entry '{}'", normalized_name))?;
            result.push((normalized_name, contents));
        }
    }

    Ok(result)
}

pub fn read_files_from_zip_by_extension(
    zip_path: &str,
    extension: &str,
) -> Result<Vec<(String, Vec<u8>)>> {
    read_zip_entries_by_extension(Path::new(zip_path), extension)
}

/// Validates that a file is a valid ZIP archive by checking if it can be parsed.
pub fn is_valid_zip_file(path: &str) -> bool {
    match File::open(path) {
        Ok(file) => ZipArchive::new(file).is_ok(),
        Err(_) => false,
    }
}

/// Extracts all files from a ZIP archive to a specified directory
/// preserving the directory structure.
pub fn extract_zip_to_directory(zip_path: &str, output_dir: &str) -> Result<()> {
    let file = File::open(zip_path).with_context(|| format!("Failed to open ZIP: {}", zip_path))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("Failed to parse ZIP: {}", zip_path))?;
    let output_path = Path::new(output_dir);

    if !output_path.exists() {
        fs::create_dir_all(output_path)
            .with_context(|| format!("Failed to create extract directory: {:?}", output_path))?;
    }

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .with_context(|| format!("Failed to access entry {} in {}", i, zip_path))?;
        let Some(entry_path) = entry.enclosed_name().map(|p| p.to_owned()) else {
            continue;
        };

        let full_path = output_path.join(&entry_path);

        if entry.is_dir() {
            fs::create_dir_all(&full_path)?;
        } else {
            if let Some(parent) = full_path.parent() {
                if !parent.exists() {
                    fs::create_dir_all(parent)?;
                }
            }

            let mut outfile = File::create(&full_path)
                .with_context(|| format!("Failed to create extracted file: {:?}", full_path))?;
            std::io::copy(&mut entry, &mut outfile)
                .with_context(|| format!("Failed to extract file: {:?}", full_path))?;
        }
    }

    Ok(())
}
