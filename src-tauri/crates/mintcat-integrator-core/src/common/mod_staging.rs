use crate::common::audio_pak::{
    audio_pak_filename, cleanup_obsolete_audio_paks, verify_audio_only_from_bytes,
    verify_audio_only_pak_file, zip_contains_file_name,
};
use crate::common::ue4ss::{
    commit_ue4ss_stage, dir_contains_js_mod, install_ue4ss_js_file, install_ue4ss_js_mod_from_dir,
    install_ue4ss_js_mod_from_zip_targeted, install_ue4ss_mod, install_ue4ss_native_mod_from_dir,
    install_ue4ss_native_mod_from_zip, uninstall_ue4ss, zip_contains_js_mod,
};
use crate::common::unpacked_mod::UnpackedMod;
use crate::common::zip::{is_zip_header, read_zip_entries_by_extension};
use crate::{ModInfo, ReadSeek};
use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};

/// Callback target for game-specific `.pak` and unpacked-directory ingestion.
pub trait ModPayloadSink {
    fn game_pak_stem(&self) -> &str;
    fn process_pak_reader(&mut self, reader: &mut Box<dyn ReadSeek>) -> Result<()>;
    fn process_unpacked_dir(&mut self, path: &Path) -> Result<()>;
}

/// Manages temporary staging paths for an installation transaction so existing game files
/// remain untouched until the merged bundle is finalized, then commits changes atomically.
pub struct InstallStage {
    paks_dir: PathBuf,
    binaries_dir: PathBuf,
    staging_pak_path: PathBuf,
    live_pak_path: PathBuf,
    ue4ss_stage_dir: PathBuf,
    audio_stage_dir: PathBuf,
    staged_audio_paks: Vec<(PathBuf, PathBuf)>,
    kept_audio_names: HashSet<String>,
    hook_stage: Option<(PathBuf, PathBuf)>,
    has_full_ue4ss_runtime: bool,
    committed: bool,
}

impl InstallStage {
    pub fn prepare(
        paks_dir: PathBuf,
        binaries_dir: PathBuf,
        live_pak_name: impl AsRef<Path>,
        hook_dll_name: Option<&str>,
    ) -> Result<Self> {
        fs::create_dir_all(&paks_dir)
            .with_context(|| format!("Failed to ensure Paks directory: {:?}", paks_dir))?;
        fs::create_dir_all(&binaries_dir)
            .with_context(|| format!("Failed to ensure Binaries directory: {:?}", binaries_dir))?;

        let live_pak_name = live_pak_name.as_ref();
        let staging_pak_path = paks_dir.join(format!("{}.tmp", live_pak_name.to_string_lossy()));
        let live_pak_path = paks_dir.join(live_pak_name);
        let ue4ss_stage_dir = binaries_dir.join(".mintcat_ue4ss_stage");
        let audio_stage_dir = paks_dir.join(".mintcat_audio_stage");
        let hook_stage = hook_dll_name.map(|name| {
            (
                binaries_dir.join(format!(".{}.tmp", name)),
                binaries_dir.join(name),
            )
        });

        remove_file_if_exists(&staging_pak_path)?;
        remove_dir_if_exists(&ue4ss_stage_dir)?;
        remove_dir_if_exists(&audio_stage_dir)?;
        if let Some((ref staged_hook, _)) = hook_stage {
            remove_file_if_exists(staged_hook)?;
        }

        Ok(Self {
            paks_dir,
            binaries_dir,
            staging_pak_path,
            live_pak_path,
            ue4ss_stage_dir,
            audio_stage_dir,
            staged_audio_paks: Vec::new(),
            kept_audio_names: HashSet::new(),
            hook_stage,
            has_full_ue4ss_runtime: false,
            committed: false,
        })
    }

    pub fn staging_pak_path(&self) -> &Path {
        &self.staging_pak_path
    }

    pub fn live_pak_path(&self) -> &Path {
        &self.live_pak_path
    }

    pub fn ue4ss_stage_dir(&self) -> &Path {
        &self.ue4ss_stage_dir
    }

    pub fn mark_full_ue4ss_runtime_staged(&mut self) {
        self.has_full_ue4ss_runtime = true;
    }

    pub fn stage_hook_dll(&self, bytes: &[u8]) -> Result<()> {
        let Some((staged_hook, _)) = &self.hook_stage else {
            anyhow::bail!("Hook DLL staging is not configured for this game");
        };
        fs::write(staged_hook, bytes)
            .with_context(|| format!("Failed to stage hook dll: {:?}", staged_hook))?;
        Ok(())
    }

    pub fn stage_audio_bytes(&mut self, filename: String, data: &[u8]) -> Result<()> {
        fs::create_dir_all(&self.audio_stage_dir).with_context(|| {
            format!(
                "Failed to create staged audio directory: {:?}",
                self.audio_stage_dir
            )
        })?;
        let staged_path = self.audio_stage_dir.join(&filename);
        let target_path = self.paks_dir.join(&filename);
        fs::write(&staged_path, data)
            .with_context(|| format!("Failed to stage audio pak: {:?}", staged_path))?;
        self.staged_audio_paks.push((staged_path, target_path));
        self.kept_audio_names.insert(filename);
        Ok(())
    }

    pub fn stage_audio_file(&mut self, filename: String, src: &Path) -> Result<()> {
        fs::create_dir_all(&self.audio_stage_dir).with_context(|| {
            format!(
                "Failed to create staged audio directory: {:?}",
                self.audio_stage_dir
            )
        })?;
        let staged_path = self.audio_stage_dir.join(&filename);
        let target_path = self.paks_dir.join(&filename);
        fs::copy(src, &staged_path)
            .with_context(|| format!("Failed to stage audio pak {:?} -> {:?}", src, staged_path))?;
        self.staged_audio_paks.push((staged_path, target_path));
        self.kept_audio_names.insert(filename);
        Ok(())
    }

    /// Atomically commit all staged outputs after bundle finalization succeeds.
    pub fn commit(mut self, remove_legacy_mods_p_pak: bool, ue4ss_enabled: bool) -> Result<()> {
        commit_file_with_backup(&self.staging_pak_path, &self.live_pak_path)?;

        if remove_legacy_mods_p_pak {
            let legacy_pak_path = self.paks_dir.join("mods_P.pak");
            if legacy_pak_path != self.live_pak_path && legacy_pak_path.exists() {
                fs::remove_file(&legacy_pak_path).with_context(|| {
                    format!("Failed to remove legacy mod pak: {:?}", legacy_pak_path)
                })?;
            }
        }

        for (staged_path, target_path) in &self.staged_audio_paks {
            commit_file_with_backup(staged_path, target_path)?;
        }
        cleanup_obsolete_audio_paks(&self.paks_dir, &self.kept_audio_names)?;

        if let Some((ref staged_hook, ref live_hook)) = self.hook_stage {
            if staged_hook.exists() {
                commit_file_with_backup(staged_hook, live_hook)?;
            }
        }

        if ue4ss_enabled {
            if self.has_full_ue4ss_runtime {
                commit_ue4ss_stage(&self.binaries_dir, &self.ue4ss_stage_dir)?;
            } else if self.ue4ss_stage_dir.join("ue4ss").is_dir() {
                merge_partial_ue4ss_stage(&self.binaries_dir, &self.ue4ss_stage_dir)?;
            }
        } else {
            uninstall_ue4ss(&self.binaries_dir)?;
        }

        self.committed = true;
        let _ = remove_dir_if_exists(&self.audio_stage_dir);
        let _ = remove_dir_if_exists(&self.ue4ss_stage_dir);
        Ok(())
    }
}

impl Drop for InstallStage {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let _ = remove_file_if_exists(&self.staging_pak_path);
        let _ = remove_dir_if_exists(&self.audio_stage_dir);
        let _ = remove_dir_if_exists(&self.ue4ss_stage_dir);
        if let Some((ref staged_hook, _)) = self.hook_stage {
            let _ = remove_file_if_exists(staged_hook);
        }
    }
}

pub fn process_mod_entry<S: ModPayloadSink>(
    sink: &mut S,
    stage: &mut InstallStage,
    mod_info: &ModInfo,
    ue4ss_enabled: bool,
) -> Result<()> {
    let path = Path::new(&mod_info.pak_path);

    if mod_info.is_unpacked {
        return process_directory_mod_entry(sink, stage, mod_info, path, ue4ss_enabled)
            .with_context(|| format!("Failed to process directory mod: {}", mod_info.name));
    }

    if is_zip_header(path)? {
        return process_zip_mod_entry(sink, stage, mod_info, path, ue4ss_enabled);
    }

    process_single_file_mod_entry(sink, stage, mod_info, path, ue4ss_enabled)
}

fn process_zip_mod_entry<S: ModPayloadSink>(
    sink: &mut S,
    stage: &mut InstallStage,
    mod_info: &ModInfo,
    zip_path: &Path,
    ue4ss_enabled: bool,
) -> Result<()> {
    if mod_info.is_audio_only {
        match try_stage_audio_zip(stage, sink.game_pak_stem(), mod_info, zip_path) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                log::info!(
                    "Audio-only verification failed for '{}', falling back to normal processing",
                    mod_info.name
                );
            }
            Err(e) => {
                log::warn!(
                    "Audio direct copy failed for '{}', falling back: {:#}",
                    mod_info.name,
                    e
                );
            }
        }
    }

    let mut processed_any = false;
    let paks = read_zip_entries_by_extension(zip_path, "pak")
        .with_context(|| format!("Failed to read .pak entries from {:?}", zip_path))?;
    for (entry_name, data) in paks {
        let mut cursor: Box<dyn ReadSeek> = Box::new(Cursor::new(data));
        sink.process_pak_reader(&mut cursor).with_context(|| {
            format!(
                "Failed to process pak '{}' in archive for mod '{}'",
                entry_name, mod_info.name
            )
        })?;
        processed_any = true;
    }

    if ue4ss_enabled {
        if install_ue4ss_native_mod_from_zip(stage.ue4ss_stage_dir(), &mod_info.name, zip_path)
            .with_context(|| format!("Failed to process native DLL mod: {}", mod_info.name))?
        {
            processed_any = true;
        }
        if zip_contains_js_mod(zip_path) {
            install_ue4ss_js_mod_from_zip_targeted(
                stage.ue4ss_stage_dir(),
                &mod_info.name,
                zip_path,
            )
            .with_context(|| format!("Failed to install JS mod: {}", mod_info.name))?;
            processed_any = true;
        }
    } else if !read_zip_entries_by_extension(zip_path, "dll")?.is_empty()
        || zip_contains_js_mod(zip_path)
    {
        processed_any = true;
    }

    if !processed_any {
        anyhow::bail!(
            "Mod archive '{}' ({:?}) does not contain any recognized .pak, .dll, or js/ content",
            mod_info.name,
            zip_path
        );
    }

    Ok(())
}

fn process_single_file_mod_entry<S: ModPayloadSink>(
    sink: &mut S,
    stage: &mut InstallStage,
    mod_info: &ModInfo,
    path: &Path,
    ue4ss_enabled: bool,
) -> Result<()> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());

    match ext.as_deref() {
        Some("dll") => {
            if ue4ss_enabled {
                let file = fs::File::open(path)
                    .with_context(|| format!("Failed to open dll mod: {:?}", path))?;
                let mut reader: Box<dyn ReadSeek> = Box::new(BufReader::new(file));
                install_ue4ss_mod(stage.ue4ss_stage_dir(), &mod_info.name, &mut reader)
                    .with_context(|| format!("Failed to install dll mod: {}", mod_info.name))?;
            }
            Ok(())
        }
        Some("js") => {
            if ue4ss_enabled {
                install_ue4ss_js_file(stage.ue4ss_stage_dir(), &mod_info.name, path)
                    .with_context(|| format!("Failed to install JS mod: {}", mod_info.name))?;
            }
            Ok(())
        }
        _ => {
            if mod_info.is_audio_only {
                match try_stage_audio_file(stage, sink.game_pak_stem(), mod_info, path) {
                    Ok(true) => return Ok(()),
                    Ok(false) => {
                        log::info!(
                            "Audio-only verification failed for '{}', falling back to normal processing",
                            mod_info.name
                        );
                    }
                    Err(e) => {
                        log::warn!(
                            "Audio direct copy failed for '{}', falling back: {:#}",
                            mod_info.name,
                            e
                        );
                    }
                }
            }

            let file = fs::File::open(path)
                .with_context(|| format!("Failed to open pak mod: {:?}", path))?;
            let mut reader: Box<dyn ReadSeek> = Box::new(BufReader::new(file));
            sink.process_pak_reader(&mut reader)
                .with_context(|| format!("Failed to process pak for mod: {}", mod_info.name))
        }
    }
}

fn process_directory_mod_entry<S: ModPayloadSink>(
    sink: &mut S,
    stage: &mut InstallStage,
    mod_info: &ModInfo,
    path: &Path,
    ue4ss_enabled: bool,
) -> Result<()> {
    let mut processed_any = false;

    if UnpackedMod::is_valid_unpacked_mod(path) {
        sink.process_unpacked_dir(path)
            .with_context(|| format!("Failed to process unpacked content: {}", mod_info.name))?;
        processed_any = true;
    }

    let pak_dir = path.join("pak");
    if pak_dir.is_dir() {
        let mut pak_files: Vec<PathBuf> = fs::read_dir(&pak_dir)
            .with_context(|| format!("Failed to read pak directory: {:?}", pak_dir))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| has_extension_ignore_ascii_case(p, "pak"))
            .collect();
        pak_files.sort();

        for entry_path in pak_files {
            let file = fs::File::open(&entry_path)
                .with_context(|| format!("Failed to open pak: {:?}", entry_path))?;
            let mut reader: Box<dyn ReadSeek> = Box::new(BufReader::new(file));
            sink.process_pak_reader(&mut reader)
                .with_context(|| format!("Failed to process pak: {:?}", entry_path))?;
            processed_any = true;
        }
    }

    if dir_contains_js_mod(path) {
        if ue4ss_enabled {
            install_ue4ss_js_mod_from_dir(stage.ue4ss_stage_dir(), &mod_info.name, path)
                .with_context(|| format!("Failed to install JS mod: {}", mod_info.name))?;
        }
        processed_any = true;
    }

    let dll_dir = path.join("dll");
    if dll_dir.is_dir() {
        if ue4ss_enabled {
            if install_ue4ss_native_mod_from_dir(stage.ue4ss_stage_dir(), &mod_info.name, &dll_dir)
                .with_context(|| format!("Failed to install native DLL mod: {}", mod_info.name))?
            {
                processed_any = true;
            }
        } else if dir_contains_extension_file(&dll_dir, "dll")? {
            processed_any = true;
        }
    }

    if !processed_any {
        anyhow::bail!("No recognized mod content in directory: {:?}", path);
    }

    Ok(())
}

fn try_stage_audio_zip(
    stage: &mut InstallStage,
    game_pak_stem: &str,
    mod_info: &ModInfo,
    zip_path: &Path,
) -> Result<bool> {
    if !read_zip_entries_by_extension(zip_path, "dll")?.is_empty() {
        return Ok(false);
    }
    if zip_contains_js_mod(zip_path) {
        return Ok(false);
    }
    if zip_contains_file_name(zip_path, "AssetRegistry.bin")? {
        return Ok(false);
    }

    let paks = read_zip_entries_by_extension(zip_path, "pak")?;
    if paks.len() != 1 {
        return Ok(false);
    }

    let pak_data = &paks[0].1;
    if !verify_audio_only_from_bytes(pak_data)? {
        return Ok(false);
    }

    let filename = audio_pak_filename(game_pak_stem, &mod_info.name);
    stage.stage_audio_bytes(filename, pak_data)?;
    Ok(true)
}

fn try_stage_audio_file(
    stage: &mut InstallStage,
    game_pak_stem: &str,
    mod_info: &ModInfo,
    pak_path: &Path,
) -> Result<bool> {
    if !verify_audio_only_pak_file(pak_path)? {
        return Ok(false);
    }
    let filename = audio_pak_filename(game_pak_stem, &mod_info.name);
    stage.stage_audio_file(filename, pak_path)?;
    Ok(true)
}

fn commit_file_with_backup(staged_path: &Path, target_path: &Path) -> Result<()> {
    let backup_path = backup_path_for(target_path);
    remove_file_if_exists(&backup_path)?;

    let had_target = target_path.exists();
    if had_target {
        fs::rename(target_path, &backup_path).with_context(|| {
            format!(
                "Failed to backup existing target {:?} to {:?}",
                target_path, backup_path
            )
        })?;
    }

    if let Err(err) = fs::rename(staged_path, target_path) {
        if had_target {
            let _ = fs::rename(&backup_path, target_path);
        }
        return Err(err).with_context(|| {
            format!(
                "Failed to commit staged file {:?} -> {:?}",
                staged_path, target_path
            )
        });
    }

    if had_target {
        let _ = remove_file_if_exists(&backup_path);
    }
    Ok(())
}

fn backup_path_for(target_path: &Path) -> PathBuf {
    let file_name = target_path
        .file_name()
        .map(|n| format!("{}.mintcat.bak", n.to_string_lossy()))
        .unwrap_or_else(|| "mintcat.bak".to_string());
    target_path.with_file_name(file_name)
}

fn merge_partial_ue4ss_stage(binaries_dir: &Path, stage_root: &Path) -> Result<()> {
    let staged_ue4ss = stage_root.join("ue4ss");
    let live_ue4ss = binaries_dir.join("ue4ss");
    fs::create_dir_all(&live_ue4ss)
        .with_context(|| format!("Failed to ensure live ue4ss dir: {:?}", live_ue4ss))?;

    let settings_src = staged_ue4ss.join("UE4SS-settings.ini");
    if settings_src.is_file() {
        let bytes = fs::read(&settings_src)?;
        let tmp = live_ue4ss.join(".UE4SS-settings.ini.tmp");
        fs::write(&tmp, bytes)?;
        commit_file_with_backup(&tmp, &live_ue4ss.join("UE4SS-settings.ini"))?;
    }

    let mods_src = staged_ue4ss.join("mods");
    if mods_src.is_dir() {
        let live_mods = live_ue4ss.join("mods");
        fs::create_dir_all(&live_mods)?;
        copy_dir_overwrite(&mods_src, &live_mods)?;
    }

    Ok(())
}

fn copy_dir_overwrite(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst).with_context(|| format!("Failed to create dir: {:?}", dst))?;
    for entry in fs::read_dir(src).with_context(|| format!("Failed to read dir: {:?}", src))? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if src_path.is_dir() {
            copy_dir_overwrite(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path)
                .with_context(|| format!("Failed to copy {:?} -> {:?}", src_path, dst_path))?;
        }
    }
    Ok(())
}

fn has_extension_ignore_ascii_case(path: &Path, ext: &str) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

fn dir_contains_extension_file(dir: &Path, ext: &str) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if has_extension_ignore_ascii_case(&entry.path(), ext) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn remove_file_if_exists(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_file(path)
            .with_context(|| format!("Failed to remove file: {:?}", path))?;
    }
    Ok(())
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    if path.exists() {
        fs::remove_dir_all(path)
            .with_context(|| format!("Failed to remove directory: {:?}", path))?;
    }
    Ok(())
}

