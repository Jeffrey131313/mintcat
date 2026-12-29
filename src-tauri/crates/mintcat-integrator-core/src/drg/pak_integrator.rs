use crate::common::audio_pak::cleanup_audio_paks;
use crate::common::mod_bundle_writer::ModBundleWriter;
use crate::common::mod_staging::{process_mod_entry, InstallStage, ModPayloadSink};
use crate::common::ue4ss::{ensure_drg_ue4ss_settings_file, install_ue4ss, uninstall_ue4ss};
use crate::common::unpacked_mod::UnpackedMod;
use crate::drg::game_pak_patch;
use crate::drg::game_pak_patch::{
    get_deferred_paths, ESCAPE_MENU_PATH, MODDING_TAB_PATH, PATCH_PATHS, PCB_PATH,
    SERVER_LIST_ENTRY_PATH,
};
use crate::drg::installation::DRGInstallation;
use crate::drg::raw_asset::RawAsset;
use crate::progress::{json_value, text, InstallEvent, InstallProgress};
use crate::uasset_utils::asset_registry::{AssetRegistry, Readable as _, Writable as _};
use crate::uasset_utils::paths::PakPath;
use crate::{ModInfo, ReadSeek};
use anyhow::{Context, Result};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufReader, BufWriter, Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use unreal_asset::engine_version::EngineVersion;
use unreal_asset::AssetBuilder;
use zip::read::ZipArchive;

struct DrgBundleCore {
    installation: DRGInstallation,
    asset_registry: AssetRegistry,
    bundle: ModBundleWriter<BufWriter<fs::File>>,
    deferred_assets: HashMap<&'static str, RawAsset>, // 延迟加载并且等待被 Patch 的资产
    patch_paths: BTreeSet<String>,                    // DRG.zip 与宿主 Patch 资产保留路径（小写）
    added_paths: BTreeSet<String>,                    // 已由模组写入的资产路径（小写，防止重复写入）
    init_space_rig_assets: HashSet<String>,
    init_cave_assets: HashSet<String>,
}

pub struct PakIntegrator {
    core: DrgBundleCore,
    stage: InstallStage,
}

impl ModPayloadSink for DrgBundleCore {
    fn game_pak_stem(&self) -> &str {
        self.game_pak_stem()
    }

    fn process_pak_reader(&mut self, reader: &mut Box<dyn ReadSeek>) -> Result<()> {
        self.process_pak_files(reader)
    }

    fn process_unpacked_dir(&mut self, path: &Path) -> Result<()> {
        self.process_unpacked_mod(path)
    }
}

impl PakIntegrator {
    pub fn new<P: AsRef<Path>>(fsd_path_pak: P, compress_mod_pak: bool) -> Result<Self> {
        let pak_path = fsd_path_pak.as_ref();
        let installation = DRGInstallation::from_pak_path(pak_path)
            .context("Failed to determine game installation")?;
        let ar_path = installation.asset_registry_pak_path();

        let mut fsd_pak_reader = BufReader::new(
            fs::File::open(pak_path)
                .with_context(|| format!("Failed to open game pak: {:?}", pak_path))?,
        );
        let fsd_pak = repak::PakBuilder::new()
            .reader(&mut fsd_pak_reader)
            .context("Failed to parse game pak")?;

        let asset_registry = AssetRegistry::read(&mut Cursor::new(
            fsd_pak.get(ar_path, &mut fsd_pak_reader).with_context(|| {
                format!(
                    "Failed to read AssetRegistry.bin from game pak (path: {})",
                    ar_path
                )
            })?,
        ))
        .context("Failed to parse AssetRegistry")?;

        let mut deferred_assets = DrgBundleCore::init_deferred_assets();
        DrgBundleCore::load_deferred_assets_for_game_pak(
            &fsd_pak,
            &mut fsd_pak_reader,
            &mut deferred_assets,
        )?;

        let stage = InstallStage::prepare(
            installation.paks_path(),
            installation.binaries_directory(),
            &installation.mod_pak_name(),
            Some("x3daudio1_7.dll"),
        )?;

        let bundle = ModBundleWriter::new(
            BufWriter::new(
                fs::OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(stage.staging_pak_path())
                    .with_context(|| {
                        format!(
                            "Failed to create staged mod pak: {:?}",
                            stage.staging_pak_path()
                        )
                    })?,
            ),
            &fsd_pak.files(),
            compress_mod_pak,
        )
        .context("Failed to initialize mod bundle writer")?;

        Ok(Self {
            core: DrgBundleCore {
                installation,
                asset_registry,
                deferred_assets,
                bundle,
                patch_paths: BTreeSet::new(),
                added_paths: BTreeSet::new(),
                init_space_rig_assets: HashSet::new(),
                init_cave_assets: HashSet::new(),
            },
            stage,
        })
    }

    pub fn install(
        self,
        progress: &dyn InstallProgress,
        mods: &mut Vec<ModInfo>,
        skip_ue4ss: bool,
        ue4ss_zip_path: Option<&Path>,
        drg_zip_path: Option<&Path>,
    ) -> Result<()> {
        let Self {
            mut core,
            mut stage,
        } = self;
        let total_percent = 70.0;
        let mods_size = mods.len().max(1);
        let ue4ss_enabled = !skip_ue4ss;

        let pending_mint_files = if let Some(drg_zip) = drg_zip_path {
            let mut mint_files = BTreeMap::new();
            DrgBundleCore::collect_mint_files_from_drg_zip(drg_zip, &mut mint_files)?;
            core.reserve_patch_paths(&mint_files);
            let hook_bytes = DrgBundleCore::read_hook_dll_from_drg_zip(drg_zip)?;
            stage.stage_hook_dll(&hook_bytes)?;
            Some(mint_files)
        } else {
            None
        };

        // Stage UE4SS into a temporary tree first so existing files remain intact on failure
        if ue4ss_enabled {
            progress.emit(InstallEvent::StatusLog(text("backend.install.ue4ss")))?;
            install_ue4ss(stage.ue4ss_stage_dir(), ue4ss_zip_path)?;
            stage.mark_full_ue4ss_runtime_staged();
        }

        for (current_index, mod_info) in mods.iter_mut().enumerate() {
            progress.emit(InstallEvent::StatusLog(json_value(
                json!({ "key": "backend.install.process_mod_start", "name": mod_info.name }),
            )))?;

            let current_percent = (current_index as f32 / mods_size as f32) * total_percent + 10.0;
            progress.emit(InstallEvent::Percent(current_percent))?;

            let result = process_mod_entry(&mut core, &mut stage, mod_info, ue4ss_enabled);
            match result {
                Ok(_) => {
                    progress.emit(InstallEvent::StatusLog(json_value(json!({ "key": "backend.install.process_mod_success", "name": mod_info.name }))))?;
                }
                Err(e) => {
                    progress.emit(InstallEvent::Error(json_value(
                        json!({ "key": "backend.install.mod_failed", "name": mod_info.name }),
                    )))?;
                    return Err(anyhow::anyhow!(
                        "Mod install failed ({}): {:#}",
                        mod_info.name,
                        e
                    ));
                }
            }
        }

        if let Some(mut mint_files) = pending_mint_files {
            progress.emit(InstallEvent::StatusLog(text("backend.install.patch_pak")))?;
            progress.emit(InstallEvent::Percent(80.0))?;

            core.process_loose_asset_files(&mint_files)?;
            core.apply_mint_patch(&mut mint_files)?;
            core.apply_pcb_patch()?;
            core.apply_sandbox_patch()?;

            progress.emit(InstallEvent::StatusLog(text("backend.install.write_mod")))?;
            progress.emit(InstallEvent::Percent(90.0))?;

            core.write_mint_files(&mut mint_files)?;
        } else {
            progress.emit(InstallEvent::StatusLog(text("backend.install.write_mod")))?;
            progress.emit(InstallEvent::Percent(90.0))?;
        }

        if ue4ss_enabled {
            ensure_drg_ue4ss_settings_file(stage.ue4ss_stage_dir())?;
        }

        core.finalize_bundle()?;

        let mod_pak_path = stage.live_pak_path().to_path_buf();
        stage.commit(true, ue4ss_enabled)?;

        progress.emit(InstallEvent::StatusLog(text("backend.install.success")))?;
        progress.emit(InstallEvent::Percent(100.0))?;

        let metadata =
            fs::metadata(&mod_pak_path).context("Failed to get mod pak metadata after install")?;
        let mod_pak_timestamp = metadata
            .modified()
            .context("Failed to get mod pak modified time")?
            .duration_since(std::time::UNIX_EPOCH)
            .context("Failed to calculate timestamp")?
            .as_secs();

        progress.emit(InstallEvent::Success(mod_pak_timestamp))?;

        Ok(())
    }

    pub fn check_installed(fsd_path_pak: String, _timestamp: u64) -> Result<String> {
        let installation = DRGInstallation::from_pak_path(&fsd_path_pak)
            .context("Failed to determine DRG installation")?;

        let old_mod_pak_path = installation.paks_path().join("mods_P.pak");
        if old_mod_pak_path.exists() {
            return Ok("old_version_mint_installed".to_string());
        }

        let mod_pak_path = installation.paks_path().join(installation.mod_pak_name());
        if mod_pak_path.exists() {
            return Ok("mintcat_installed".to_string());
        }

        Ok("no_installed".to_string())
    }

    pub fn uninstall(fsd_path_pak: String, is_delete_ue4ss: bool) -> Result<()> {
        let installation = DRGInstallation::from_pak_path(&fsd_path_pak)
            .context("Failed to determine DRG installation")?;

        let old_mod_pak_path = installation.paks_path().join("mods_P.pak");
        let mod_pak_path = installation.paks_path().join(installation.mod_pak_name());
        let hook_dll_path = installation.binaries_directory().join("x3daudio1_7.dll");

        if old_mod_pak_path.exists() {
            fs::remove_file(&old_mod_pak_path)
                .with_context(|| format!("Failed to remove old mod pak: {:?}", old_mod_pak_path))?;
        }

        if mod_pak_path.exists() {
            fs::remove_file(&mod_pak_path)
                .with_context(|| format!("Failed to remove mod pak: {:?}", mod_pak_path))?;
        }

        cleanup_audio_paks(&installation.paks_path())?;

        if hook_dll_path.exists() {
            fs::remove_file(&hook_dll_path)
                .with_context(|| format!("Failed to remove hook dll: {:?}", hook_dll_path))?;
        }

        if is_delete_ue4ss {
            uninstall_ue4ss(&installation.binaries_directory())?;
        }

        Ok(())
    }
}

impl DrgBundleCore {
    fn format_soft_class(&self, path: &Path) -> String {
        let prefix = self.installation.content_prefix_for_path();
        let name = path.file_stem().unwrap().to_string_lossy();
        let relative = path
            .strip_prefix(prefix)
            .unwrap_or(path)
            .to_string_lossy()
            .strip_suffix("uasset")
            .unwrap_or(&*path.to_string_lossy())
            .to_string();
        format!("/Game/{}{}_C", relative, name)
    }

    fn init_deferred_assets() -> HashMap<&'static str, RawAsset> {
        let deferred_paths = get_deferred_paths();
        HashMap::from_iter(
            deferred_paths
                .iter()
                .map(|&path| (path, RawAsset::default())),
        )
    }

    fn load_deferred_assets_for_game_pak(
        pak: &repak::PakReader,
        reader: &mut (impl Read + Seek),
        assets: &mut HashMap<&str, RawAsset>,
    ) -> Result<()> {
        for (path, asset) in assets.iter_mut() {
            asset.uasset = match pak.get(&format!("{path}.uasset"), reader) {
                Ok(f) => Some(f),
                Err(repak::Error::MissingEntry(_)) => None,
                Err(e) => return Err(e).with_context(|| format!("Failed to read {}.uasset", path)),
            };
            asset.uexp = match pak.get(&format!("{path}.uexp"), reader) {
                Ok(f) => Some(f),
                Err(repak::Error::MissingEntry(_)) => None,
                Err(e) => return Err(e).with_context(|| format!("Failed to read {}.uexp", path)),
            };
        }
        Ok(())
    }

    fn game_pak_stem(&self) -> &str {
        self.installation
            .pak_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("FSD-WindowsNoEditor")
    }

    fn normalize_rel_path(path: &str) -> String {
        path.replace('\\', "/").trim_start_matches('/').to_string()
    }

    fn is_ignored_asset_path(path: &str) -> bool {
        let lower = Self::normalize_rel_path(path).to_ascii_lowercase();
        let file_name = lower.rsplit('/').next().unwrap_or(lower.as_str());
        file_name == "assetregistry.bin" || lower.ends_with(".ushaderbytecode")
    }

    fn is_reserved_or_added(&self, lower: &str) -> bool {
        self.patch_paths.contains(lower) || self.added_paths.contains(lower)
    }

    fn reserve_patch_paths(&mut self, mint_files: &BTreeMap<String, Vec<u8>>) {
        for path in mint_files.keys() {
            self.patch_paths
                .insert(Self::normalize_rel_path(path).to_ascii_lowercase());
        }
        self.patch_paths
            .insert(format!("{PCB_PATH}.uasset").to_ascii_lowercase());
        self.patch_paths
            .insert(format!("{PCB_PATH}.uexp").to_ascii_lowercase());
        for path in PATCH_PATHS.iter() {
            self.patch_paths
                .insert(format!("{path}.uasset").to_ascii_lowercase());
            self.patch_paths
                .insert(format!("{path}.uexp").to_ascii_lowercase());
        }
    }

    /// Process an unpacked mod directory (contains Content folder with uasset/uexp files)
    fn process_unpacked_mod(&mut self, mod_path: &Path) -> Result<()> {
        let mut unpacked_mod = UnpackedMod::new(mod_path)
            .with_context(|| format!("Failed to create unpacked mod: {:?}", mod_path))?;

        unpacked_mod
            .load_files(self.installation.content_prefix())
            .with_context(|| format!("Failed to load unpacked mod files: {:?}", mod_path))?;

        let mut filtered_files = BTreeMap::new();
        for (pak_path, data) in unpacked_mod.iter() {
            let normalized = Self::normalize_rel_path(pak_path);
            let lowercase = normalized.to_ascii_lowercase();
            if self.is_reserved_or_added(&lowercase) || Self::is_ignored_asset_path(&normalized) {
                continue;
            }
            filtered_files.insert(normalized, data.clone());
        }

        self.process_loose_asset_files(&filtered_files)?;

        for (pak_path, data) in &filtered_files {
            let lowercase = pak_path.to_ascii_lowercase();
            if !self.added_paths.insert(lowercase) {
                continue;
            }
            self.bundle
                .write_file(data, pak_path)
                .with_context(|| format!("Failed to write unpacked mod file: {}", pak_path))?;
        }

        Ok(())
    }

    fn process_pak_files(&mut self, pak_buf: &mut Box<dyn ReadSeek>) -> Result<()> {
        let pak = repak::PakBuilder::new()
            .reader(pak_buf)
            .context("Failed to parse mod pak")?;

        let mount = PakPath::new(pak.mount_point());
        let pak_files = self.normalize_pak_paths(&pak, &mount)?;

        self.process_init_asset(&pak_files)?;
        self.process_asset_registry(&pak, &pak_files, pak_buf)?;
        self.write_mod_assets(pak, pak_files, pak_buf)?;
        Ok(())
    }

    fn process_init_asset(&mut self, pak_files: &BTreeMap<PathBuf, String>) -> Result<()> {
        for pak_file in pak_files.keys() {
            if let Some(filename) = pak_file.file_name() {
                let lower = filename.to_string_lossy().to_ascii_lowercase();
                if lower == "initspacerig.uasset" {
                    self.init_space_rig_assets
                        .insert(self.format_soft_class(pak_file));
                }
                if lower == "initcave.uasset" {
                    self.init_cave_assets
                        .insert(self.format_soft_class(pak_file));
                }
            }
        }
        Ok(())
    }

    fn normalize_pak_paths(
        &self,
        pak: &repak::PakReader,
        mount: &PakPath,
    ) -> Result<BTreeMap<PathBuf, String>> {
        let mut normalized_map = BTreeMap::new();
        for p in pak.files() {
            let full_path = mount.join(&p);
            let normalized = full_path
                .strip_prefix("../../../")
                .with_context(|| format!("Invalid pak path: {}", p))?;
            let rel_str = Self::normalize_rel_path(normalized.as_str());
            let lowercase = rel_str.to_ascii_lowercase();
            if self.is_reserved_or_added(&lowercase) || Self::is_ignored_asset_path(&rel_str) {
                continue;
            }
            normalized_map.insert(PathBuf::from(rel_str), p);
        }
        Ok(normalized_map)
    }

    fn process_asset_registry(
        &mut self,
        pak: &repak::PakReader,
        pak_files: &BTreeMap<PathBuf, String>,
        pak_buf: &mut Box<dyn ReadSeek>,
    ) -> Result<()> {
        for (normalized, pak_path) in pak_files {
            if let Some("uasset" | "umap") = normalized.extension().and_then(|e| e.to_str()) {
                let uexp_key = normalized.with_extension("uexp");
                let Some(uexp_pak_path) = pak_files.get(&uexp_key) else {
                    continue;
                };
                let uasset = pak
                    .get(pak_path, pak_buf)
                    .with_context(|| format!("Failed to read uasset: {}", pak_path))?;
                let uexp = pak
                    .get(uexp_pak_path, pak_buf)
                    .with_context(|| format!("Failed to read uexp for: {}", uexp_pak_path))?;
                let asset = AssetBuilder::new(Cursor::new(uasset), EngineVersion::VER_UE4_27)
                    .bulk(Cursor::new(uexp))
                    .skip_data(true)
                    .build()
                    .with_context(|| format!("Failed to build asset: {}", pak_path))?;

                let reg_path = Self::normalize_rel_path(
                    &normalized.with_extension("").to_string_lossy(),
                );
                self.asset_registry
                    .populate(&reg_path, &asset)
                    .with_context(|| {
                        format!("Failed to populate asset registry for: {:?}", normalized)
                    })?;
            }
        }
        Ok(())
    }

    fn process_asset_registry_from_files(
        &mut self,
        files: &BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        for (path, uasset) in files {
            let normalized = PathBuf::from(path);
            if let Some("uasset" | "umap") = normalized.extension().and_then(|e| e.to_str()) {
                let uexp_path = Self::normalize_rel_path(
                    &normalized.with_extension("uexp").to_string_lossy(),
                );
                let Some(uexp) = files.get(&uexp_path) else {
                    continue;
                };

                let asset =
                    AssetBuilder::new(Cursor::new(uasset.as_slice()), EngineVersion::VER_UE4_27)
                        .bulk(Cursor::new(uexp.as_slice()))
                        .skip_data(true)
                        .build()
                        .with_context(|| format!("Failed to build asset: {}", path))?;

                let reg_path = Self::normalize_rel_path(
                    &normalized.with_extension("").to_string_lossy(),
                );
                self.asset_registry
                    .populate(&reg_path, &asset)
                    .with_context(|| {
                        format!("Failed to populate asset registry for: {:?}", normalized)
                    })?;
            }
        }
        Ok(())
    }

    fn process_loose_asset_files(&mut self, files: &BTreeMap<String, Vec<u8>>) -> Result<()> {
        let pak_files: BTreeMap<PathBuf, String> = files
            .keys()
            .map(|path| (PathBuf::from(path), path.clone()))
            .collect();

        self.process_init_asset(&pak_files)?;
        self.process_asset_registry_from_files(files)?;
        Ok(())
    }

    fn write_mod_assets(
        &mut self,
        pak: repak::PakReader,
        pak_files: BTreeMap<PathBuf, String>,
        pak_buf: &mut Box<dyn ReadSeek>,
    ) -> Result<()> {
        for (pak_file, pak_path) in pak_files {
            let rel_path = Self::normalize_rel_path(&pak_file.to_string_lossy());
            let lowercase = rel_path.to_ascii_lowercase();
            if self.is_reserved_or_added(&lowercase) || Self::is_ignored_asset_path(&rel_path) {
                continue;
            }

            let file_data = pak
                .get(&pak_path, pak_buf)
                .with_context(|| format!("Failed to read file from pak: {}", pak_path))?;
            self.bundle
                .write_file(&file_data, &rel_path)
                .with_context(|| format!("Failed to write mod file: {:?}", pak_file))?;

            self.added_paths.insert(lowercase);
        }
        Ok(())
    }

    fn apply_mint_patch(&mut self, mint_files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
        let mint_path = (
            "FSD/Content/_AssemblyStorm/ModIntegration/MI_SpawnMods.uasset",
            "FSD/Content/_AssemblyStorm/ModIntegration/MI_SpawnMods.uexp",
        );

        let mut asset = unreal_asset::Asset::new(
            Cursor::new(mint_files[mint_path.0].clone()),
            Some(Cursor::new(mint_files[mint_path.1].clone())),
            EngineVersion::VER_UE4_27,
            None,
            false,
        )
        .context("Failed to parse MI_SpawnMods asset")?;

        game_pak_patch::patch_init_actors(
            &mut asset,
            self.init_space_rig_assets.clone(),
            self.init_cave_assets.clone(),
        );
        self.bundle
            .write_asset(
                asset,
                "FSD/Content/_AssemblyStorm/ModIntegration/MI_SpawnMods",
            )
            .context("Failed to write MI_SpawnMods asset")?;

        Ok(())
    }

    #[allow(dead_code)]
    fn ue4ss_mod_entries(assets: &HashSet<String>) -> Vec<serde_json::Value> {
        let mut class_paths = assets.iter().cloned().collect::<Vec<_>>();
        class_paths.sort();
        class_paths
            .into_iter()
            .map(|class_path| json!({ "classPath": class_path }))
            .collect()
    }

    #[allow(dead_code)]
    fn write_ue4ss_mods_config(&self) -> Result<()> {
        let config_dir = self
            .installation
            .binaries_directory()
            .join("ue4ss")
            .join("config");
        fs::create_dir_all(&config_dir).with_context(|| {
            format!("Failed to create ue4ss config directory: {:?}", config_dir)
        })?;

        let mods_config = json!({
            "space_rig": Self::ue4ss_mod_entries(&self.init_space_rig_assets),
            "cave": Self::ue4ss_mod_entries(&self.init_cave_assets),
        });
        let mut content = serde_json::to_string_pretty(&mods_config)
            .context("Failed to serialize ue4ss mods config")?;
        content.push('\n');

        let mods_json_path = config_dir.join("mods.json");
        fs::write(&mods_json_path, content)
            .with_context(|| format!("Failed to write ue4ss mods config: {:?}", mods_json_path))?;
        Ok(())
    }

    fn apply_pcb_patch(&mut self) -> Result<()> {
        let mut asset = self.deferred_assets[PCB_PATH]
            .parse()
            .context("Failed to parse PCB asset")?;
        game_pak_patch::hook_pcb(&mut asset).context("Failed to apply PCB hook")?;
        self.bundle
            .write_asset(asset, &PCB_PATH)
            .context("Failed to write PCB asset")?;
        Ok(())
    }

    fn apply_sandbox_patch(&mut self) -> Result<()> {
        for path in PATCH_PATHS.iter() {
            let mut asset = self.deferred_assets[path]
                .parse()
                .with_context(|| format!("Failed to parse sandbox asset: {}", path))?;
            game_pak_patch::patch_sandbox(&mut asset)
                .with_context(|| format!("Failed to apply sandbox patch: {}", path))?;
            self.bundle
                .write_asset(asset, path)
                .with_context(|| format!("Failed to write sandbox asset: {}", path))?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    fn apply_escape_menu_patch(&mut self) -> Result<()> {
        let mut asset = self.deferred_assets[ESCAPE_MENU_PATH]
            .parse()
            .context("Failed to parse escape menu asset")?;
        game_pak_patch::patch_modding_tab(&mut asset)
            .context("Failed to apply escape menu patch")?;
        self.bundle
            .write_asset(asset, &ESCAPE_MENU_PATH)
            .context("Failed to write escape menu asset")?;
        Ok(())
    }

    #[allow(dead_code)]
    fn apply_modding_tab_patch(&mut self) -> Result<()> {
        let mut asset = self.deferred_assets[MODDING_TAB_PATH]
            .parse()
            .context("Failed to parse modding tab asset")?;
        game_pak_patch::patch_modding_tab_item(&mut asset)
            .context("Failed to apply modding tab patch")?;
        self.bundle
            .write_asset(asset, &MODDING_TAB_PATH)
            .context("Failed to write modding tab asset")?;
        Ok(())
    }

    #[allow(dead_code)]
    fn apply_server_list_entry_patch(&mut self) -> Result<()> {
        let mut asset = self.deferred_assets[SERVER_LIST_ENTRY_PATH]
            .parse()
            .context("Failed to parse server list entry asset")?;
        game_pak_patch::patch_server_list_entry(&mut asset)
            .context("Failed to apply server list entry patch")?;
        self.bundle
            .write_asset(asset, &SERVER_LIST_ENTRY_PATH)
            .context("Failed to write server list entry asset")?;
        Ok(())
    }

    fn write_mint_files(&mut self, mint_files: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
        let mint_path = (
            "FSD/Content/_AssemblyStorm/ModIntegration/MI_SpawnMods.uasset",
            "FSD/Content/_AssemblyStorm/ModIntegration/MI_SpawnMods.uexp",
        );
        mint_files.remove(mint_path.0);
        mint_files.remove(mint_path.1);
        for (path, data) in mint_files {
            self.bundle
                .write_file(&*data, &path)
                .with_context(|| format!("Failed to write mint file: {}", path))?;
        }
        Ok(())
    }

    /// 从 DRG.zip 读取 Paks/ 目录下全部文件，映射为 FSD/Content/ 下的 pak 路径。
    fn collect_mint_files_from_drg_zip(
        zip_path: &Path,
        files: &mut BTreeMap<String, Vec<u8>>,
    ) -> Result<()> {
        const ZIP_PREFIX: &str = "Paks/";
        const KEY_PREFIX: &str = "FSD/Content/";
        let file = fs::File::open(zip_path)
            .with_context(|| format!("Failed to open DRG zip: {:?}", zip_path))?;
        let mut archive = ZipArchive::new(file).context("Failed to parse DRG zip")?;
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).context("Failed to read zip entry")?;
            let name = entry.name().to_string();
            let name_normalized = name.replace('\\', "/");
            if !name_normalized.starts_with(ZIP_PREFIX) || name_normalized.ends_with('/') {
                continue;
            }
            if name_normalized.contains("__MACOSX") || name_normalized.contains(".DS_Store") {
                continue;
            }
            let suffix = name_normalized.trim_start_matches(ZIP_PREFIX);
            let key = format!("{KEY_PREFIX}{}", suffix);
            let mut content = Vec::new();
            entry
                .read_to_end(&mut content)
                .context("Failed to read zip entry content")?;
            files.insert(key, content);
        }
        Ok(())
    }

    /// Read DLLs/x3daudio1_7.dll from DRG.zip for staged commit.
    fn read_hook_dll_from_drg_zip(zip_path: &Path) -> Result<Vec<u8>> {
        const HOOK_ENTRY: &str = "DLLs/x3daudio1_7.dll";
        let file = fs::File::open(zip_path)
            .with_context(|| format!("Failed to open DRG zip: {:?}", zip_path))?;
        let mut archive = ZipArchive::new(file).context("Failed to parse DRG zip")?;
        let mut entry = archive
            .by_name(HOOK_ENTRY)
            .with_context(|| format!("Missing {} in DRG zip", HOOK_ENTRY))?;
        let mut content = Vec::new();
        entry
            .read_to_end(&mut content)
            .context("Failed to read hook dll from zip")?;
        Ok(content)
    }

    fn finalize_bundle(mut self) -> Result<()> {
        self.serialize_asset_registry()?;
        self.bundle.finish().context("Failed to finalize mod pak")?;
        Ok(())
    }

    fn serialize_asset_registry(&mut self) -> Result<()> {
        let mut buf = Vec::new();
        self.asset_registry
            .write(&mut buf)
            .context("Failed to serialize asset registry")?;
        self.bundle
            .write_file(&buf, self.installation.asset_registry_pak_path())
            .context("Failed to write asset registry to mod pak")?;
        Ok(())
    }
}
