//! Mobile mod-folder ordering, enabling/disabling, and archive/folder import helpers.

use crate::mod_archive::{self, NoHooks, ReadFail};
use crate::fomod;
use fnv_install::{ini_get, mod_order::ModLine, plugins, EngineHome, GameInstall};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);
const STAGING: &str = ".nvf-installing";

fn safe_profile_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// Reads mod rows in lowest-priority-first order (matching desktop `load_mod_rows`),
/// reconciling `mod-order.txt` (or the active `[Launcher] Profile` `modlist.txt` when
/// `mod-order.txt` does not exist yet) with actual folders in `home.mods()`.
pub(super) fn load_mod_rows(home: &EngineHome, ini: &str) -> Vec<ModLine> {
    let mods = home.mods();
    let mut found = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&mods) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(|s| s.to_string()) else { continue };
            if name.starts_with('.') || plugins::not_a_mod_folder(&name) {
                continue;
            }
            found.push(name);
        }
    }
    found.sort_by_key(|a| a.to_ascii_lowercase());

    let mod_order_path = home.root.join("mod-order.txt");
    let rows = if mod_order_path.is_file() {
        let text = std::fs::read_to_string(&mod_order_path).unwrap_or_default();
        fnv_install::mod_order::read_mod_order(&text)
    } else if let Some(profile) = ini_get(ini, "Launcher", "Profile").map(|s| s.trim().to_string()).filter(|p| safe_profile_name(p)) {
        let profile_list = home.root.join("profiles").join(profile).join("modlist.txt");
        std::fs::read_to_string(profile_list)
            .map(|text| fnv_install::mod_order::read_modlist(&text))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut order: Vec<ModLine> = Vec::new();
    for row in rows {
        if row.separator {
            order.push(row);
            continue;
        }
        if let Some(real) = found.iter().find(|n| n.eq_ignore_ascii_case(&row.name)) {
            if !order.iter().any(|m| !m.separator && m.name.eq_ignore_ascii_case(real)) {
                order.push(ModLine { name: real.clone(), ..row });
            }
        }
    }
    for name in found {
        if !order.iter().any(|m| !m.separator && m.name.eq_ignore_ascii_case(&name)) {
            order.push(ModLine::module(name, true));
        }
    }
    order
}

/// Enabled mod content roots in lowest-priority-first order (matching `plugins::mod_content_layers`).
pub(super) fn enabled_mod_layers(home: &EngineHome, ini: &str) -> Vec<PathBuf> {
    let mods = home.mods();
    if !mods.is_dir() {
        return Vec::new();
    }
    load_mod_rows(home, ini)
        .into_iter()
        .filter(|r| r.on && !r.separator)
        .map(|r| plugins::mod_content_root(&mods.join(r.name)))
        .collect()
}

pub(super) fn write_mod_order(home: &EngineHome, game: Option<&GameInstall>, rows: &[ModLine]) -> Result<(), String> {
    let path = home.root.join("mod-order.txt");
    fnv_install::guard_write(&path, game).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&home.root).map_err(|e| format!("{}: {e}", home.root.display()))?;
    fnv_install::write_whole(&path, fnv_install::mod_order::modlist_text(rows).as_bytes()).map_err(|e| e.to_string())
}

fn loose_mod_plugins(mods: &Path) -> HashSet<String> {
    let mut set = HashSet::new();
    if let Ok(rd) = std::fs::read_dir(mods) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if plugins::is_plugin(name) {
                        set.insert(name.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    set
}

fn plugins_in_folders<'a>(mods: &Path, folders: impl Iterator<Item = &'a str>) -> HashSet<String> {
    let mut set = HashSet::new();
    for name in folders {
        for (plugin, _) in plugins::plugins_in_tree(&mods.join(name)) {
            set.insert(plugin.to_ascii_lowercase());
        }
    }
    set
}

/// Unticks plugins in `plugins.txt` that exist only in disabled mod folders (not in any
/// enabled mod folder, not loose at top of `mods/`, and not in `Data/`).
pub(super) fn deactivate_disabled_folder_plugins(home: &EngineHome, game: Option<&GameInstall>, rows: &[ModLine]) -> Result<(), String> {
    if !rows.iter().any(|r| !r.separator && !r.on) {
        return Ok(());
    }
    let path = home.plugins_file();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    let mods = home.mods();
    let in_off = plugins_in_folders(&mods, rows.iter().filter(|r| !r.separator && !r.on).map(|r| r.name.as_str()));
    if in_off.is_empty() {
        return Ok(());
    }
    let mut active_elsewhere = plugins_in_folders(&mods, rows.iter().filter(|r| !r.separator && r.on).map(|r| r.name.as_str()));
    active_elsewhere.extend(loose_mod_plugins(&mods));

    let mut list = plugins::PluginList::parse(&text);
    let mut changed = false;
    for entry in &mut list.entries {
        if !entry.active || entry.name.eq_ignore_ascii_case("FalloutNV.esm") {
            continue;
        }
        let key = entry.name.to_ascii_lowercase();
        if in_off.contains(&key) && !active_elsewhere.contains(&key) && !game.is_some_and(|g| g.data_file(&entry.name).is_some()) {
            entry.active = false;
            changed = true;
        }
    }
    if changed {
        fnv_install::guard_write(&path, game).map_err(|e| e.to_string())?;
        fnv_install::write_whole(&path, list.to_text().as_bytes()).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Ensures every plugin inside `folder_name` has an entry in `plugins.txt` and is ticked on.
pub(super) fn activate_folder_plugins(home: &EngineHome, game: Option<&GameInstall>, folder_name: &str) -> Result<Vec<String>, String> {
    let found: Vec<String> = plugins::plugins_in_tree(&home.mods().join(folder_name))
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let path = home.plugins_file();
    let mut list = match std::fs::read_to_string(&path) {
        Ok(t) => plugins::PluginList::parse(&t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => plugins::PluginList::default(),
        Err(e) => return Err(e.to_string()),
    };
    list.add_new(&found);
    for entry in &mut list.entries {
        if found.iter().any(|n| n.eq_ignore_ascii_case(&entry.name)) {
            entry.active = true;
        }
    }
    std::fs::create_dir_all(&home.root).map_err(|e| format!("{}: {e}", home.root.display()))?;
    fnv_install::guard_write(&path, game).map_err(|e| e.to_string())?;
    fnv_install::write_whole(&path, list.to_text().as_bytes()).map_err(|e| e.to_string())?;
    Ok(found)
}

pub(super) fn plugin_only_in_disabled_folder(home: &EngineHome, game: Option<&GameInstall>, rows: &[ModLine], plugin_name: &str) -> bool {
    if plugin_name.eq_ignore_ascii_case("FalloutNV.esm") {
        return false;
    }
    if game.is_some_and(|g| g.data_file(plugin_name).is_some()) {
        return false;
    }
    let mods = home.mods();
    let key = plugin_name.to_ascii_lowercase();
    if loose_mod_plugins(&mods).contains(&key) {
        return false;
    }
    let in_on = plugins_in_folders(&mods, rows.iter().filter(|r| !r.separator && r.on).map(|r| r.name.as_str()));
    if in_on.contains(&key) {
        return false;
    }
    let in_off = plugins_in_folders(&mods, rows.iter().filter(|r| !r.separator && !r.on).map(|r| r.name.as_str()));
    in_off.contains(&key)
}

pub(super) fn folder_file_keys(folder: &Path) -> Vec<String> {
    let root = plugins::mod_content_root(folder);
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_symlink() {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(rel) = path.strip_prefix(&root) else { continue };
            let key = rel.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
            if !key.is_empty() && !crate::mod_archive::is_mo2_meta(&key) {
                out.push(key);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

struct StageCleanup(PathBuf);
impl Drop for StageCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct BackupGuard {
    backup: PathBuf,
    original: PathBuf,
    armed: bool,
}

impl BackupGuard {
    fn new(backup: PathBuf, original: PathBuf) -> Self {
        Self { backup, original, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn commit_remove(mut self) {
        self.armed = false;
        let _ = std::fs::remove_dir_all(&self.backup);
    }
}

impl Drop for BackupGuard {
    fn drop(&mut self) {
        if self.armed && self.backup.exists() && !self.original.exists() {
            let _ = std::fs::rename(&self.backup, &self.original);
        }
    }
}

pub(super) struct FileSnapshot {
    path: PathBuf,
    existed_before: bool,
    bytes: Option<Vec<u8>>,
}

impl FileSnapshot {
    pub(super) fn capture(path: PathBuf) -> Result<Self, String> {
        if path.is_file() {
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Self { path, existed_before: true, bytes: Some(bytes) })
        } else {
            let existed_before = path.exists();
            Ok(Self { path, existed_before, bytes: None })
        }
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    pub(super) fn restore(&self, game: Option<&GameInstall>) -> Result<(), String> {
        if let Some(bytes) = &self.bytes {
            fnv_install::guard_write(&self.path, game).map_err(|e| e.to_string())?;
            fnv_install::write_whole(&self.path, bytes).map_err(|e| e.to_string())?;
        } else if !self.existed_before && self.path.is_file() {
            fnv_install::guard_write(&self.path, game).map_err(|e| e.to_string())?;
            std::fs::remove_file(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        }
        Ok(())
    }
}

fn scan_matching_mod_entries(mods_dir: &Path, mod_name: &str) -> Result<Vec<(String, PathBuf)>, String> {
    let rd = match std::fs::read_dir(mods_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", mods_dir.display())),
    };
    let mut matches = Vec::new();
    for entry in rd {
        let entry = entry.map_err(|e| format!("{}: {e}", mods_dir.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if name.eq_ignore_ascii_case(mod_name) {
            matches.push((name, entry.path()));
        }
    }
    matches.sort_by(|(a, _), (b, _)| (a != mod_name).cmp(&(b != mod_name)).then_with(|| a.cmp(b)));
    Ok(matches)
}

fn copy_dir_safe(src: &Path, dest: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let mut stack = vec![(src.to_path_buf(), PathBuf::new())];
    while let Some((from, rel_dir)) = stack.pop() {
        for entry in std::fs::read_dir(&from).map_err(|e| format!("{}: {e}", from.display()))?.flatten() {
            let path = entry.path();
            if path.is_symlink() {
                return Err(format!("{} is a link", path.display()));
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            let rel_str = if rel_dir.as_os_str().is_empty() {
                name_str.to_string()
            } else {
                format!("{}/{}", rel_dir.to_string_lossy(), name_str)
            };
            let rel = mod_archive::rel_path(&rel_str)?;
            let to = mod_archive::place_in(dest, &rel)?;
            if path.is_dir() {
                std::fs::create_dir_all(&to).map_err(|e| format!("{}: {e}", to.display()))?;
                stack.push((path, rel));
            } else if path.is_file() {
                std::fs::copy(&path, &to).map_err(|e| format!("{}: {e}", path.display()))?;
            }
        }
    }
    Ok(())
}

fn extract_tar_mobile(src: &Path, dest: &Path, gzip: bool, limit: u64) -> Result<(), ReadFail> {
    let bad = |e: &dyn std::fmt::Display| format!("{}: {e}", src.display());
    let f = std::fs::File::open(src).map_err(|e| ReadFail::Unreadable(bad(&e)))?;
    if gzip {
        mod_archive::unpack_tar_with(flate2::read::GzDecoder::new(f), dest, limit, &bad, &mut NoHooks)
    } else {
        mod_archive::unpack_tar_with(f, dest, limit, &bad, &mut NoHooks)
    }
}

fn extract_supported_archive(src: &Path, dest: &Path, limit: u64) -> Result<(), String> {
    std::fs::create_dir_all(dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    let name = src.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    let kind = mod_archive::archive_kind(src);
    if kind == Some("zip") || name.ends_with(".zip") || name.ends_with(".fomod") {
        return match mod_archive::extract_zip_with(src, dest, limit, &mut NoHooks) {
            Ok(()) => mod_archive::reject_links(dest),
            Err(ReadFail::Refused(e) | ReadFail::Unreadable(e)) => Err(e),
        };
    }
    let gzip = kind == Some("gz") || name.ends_with(".tar.gz") || name.ends_with(".tgz") || name.ends_with(".taz");
    if gzip || name.ends_with(".tar") {
        return match extract_tar_mobile(src, dest, gzip, limit) {
            Ok(()) => mod_archive::reject_links(dest),
            Err(ReadFail::Refused(e) | ReadFail::Unreadable(e)) => Err(e),
        };
    }
    if matches!(kind, Some("7z" | "rar" | "bz2" | "xz"))
        || [".7z", ".rar", ".bz2", ".tbz2", ".xz", ".txz", ".cab", ".tar.bz2", ".tar.xz", ".tar.zst"]
            .iter()
            .any(|s| name.ends_with(s))
    {
        return Err("This archive format is not supported on Android yet. Unpack it first and import the folder or a .zip/.tar.gz archive.".into());
    }
    Err("Select a mod folder or a .zip, .fomod, .tar, or .tar.gz archive.".into())
}

fn unwrap_nested_archive(dir: &Path, limit: u64) -> Result<(), String> {
    let mut archives = Vec::new();
    let mut others = 0usize;
    let Ok(rd) = std::fs::read_dir(dir) else { return Ok(()) };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name == "__macosx" || name.starts_with('.') {
            continue;
        }
        if path.is_file() && mod_archive::is_archive(&path) {
            archives.push(path);
        } else {
            others += 1;
        }
    }
    if archives.len() == 1 && others == 0 {
        let inner = &archives[0];
        let sub = dir.join("_nvf_inner");
        extract_supported_archive(inner, &sub, limit)?;
        std::fs::remove_file(inner).map_err(|e| format!("{}: {e}", inner.display()))?;
        for entry in std::fs::read_dir(&sub).map_err(|e| format!("{}: {e}", sub.display()))?.flatten() {
            let to = dir.join(entry.file_name());
            std::fs::rename(entry.path(), &to).map_err(|e| format!("{}: {e}", to.display()))?;
        }
        let _ = std::fs::remove_dir_all(&sub);
    }
    Ok(())
}

/// Imports a mod folder, `.zip`/`.fomod`/`.tar`/`.tar.gz` archive, or single `.esp`/`.esm`/`.bsa`/`.ba2`
/// into `home.mods()/<name>`, updates `mod-order.txt` (enabled at bottom / highest priority), and
/// updates `plugins.txt` so the imported mod's plugins are present and active.
pub(super) fn import_mod(
    home: &EngineHome,
    game: Option<&GameInstall>,
    ini: &str,
    src: &Path,
    explicit_name: Option<&str>,
    replace: bool,
) -> Result<(String, Vec<String>), String> {
    import_mod_with_hooks(
        home,
        game,
        ini,
        src,
        explicit_name,
        replace,
        &mut |from, to| std::fs::rename(from, to),
        &mut |snap, g| snap.restore(g),
    )
}

#[cfg(test)]
pub(super) fn import_mod_with_rename(
    home: &EngineHome,
    game: Option<&GameInstall>,
    ini: &str,
    src: &Path,
    explicit_name: Option<&str>,
    replace: bool,
    move_path: &mut MovePath<'_>,
) -> Result<(String, Vec<String>), String> {
    import_mod_with_hooks(home, game, ini, src, explicit_name, replace, move_path, &mut |snap, g| {
        snap.restore(g)
    })
}

pub(super) type MovePath<'a> = dyn FnMut(&Path, &Path) -> std::io::Result<()> + 'a;
pub(super) type RestoreSnapshot<'a> = dyn FnMut(&FileSnapshot, Option<&GameInstall>) -> Result<(), String> + 'a;

#[allow(clippy::too_many_arguments)]
pub(super) fn import_mod_with_hooks(
    home: &EngineHome,
    game: Option<&GameInstall>,
    ini: &str,
    src: &Path,
    explicit_name: Option<&str>,
    replace: bool,
    move_path: &mut MovePath<'_>,
    restore_snapshot: &mut RestoreSnapshot<'_>,
) -> Result<(String, Vec<String>), String> {
    if src.as_os_str().is_empty() || !src.exists() {
        return Err("The selected mod folder or archive was not found.".into());
    }
    if src.is_symlink() {
        return Err("Symbolic links cannot be imported as mods.".into());
    }

    let raw_name = explicit_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            if src.is_dir() {
                src.file_name().and_then(|n| n.to_str()).unwrap_or("Mod").to_string()
            } else {
                mod_archive::archive_stem(src)
            }
        });
    let mut mod_name = mod_archive::clean_name(&raw_name)?;
    if plugins::not_a_mod_folder(&mod_name) || !fnv_install::mod_order::is_listable(&mod_name) {
        mod_name = mod_archive::clean_name(&format!("{mod_name} Mod"))?;
        if plugins::not_a_mod_folder(&mod_name) || !fnv_install::mod_order::is_listable(&mod_name) {
            return Err("That mod name cannot be used.".into());
        }
    }

    let mods_dir = home.mods();
    let dest = mods_dir.join(&mod_name);
    fnv_install::guard_write(&dest, game).map_err(|e| e.to_string())?;

    let matches = scan_matching_mod_entries(&mods_dir, &mod_name)?;
    let existing = if !matches.is_empty() {
        if !replace {
            return Err(format!("A mod folder named '{}' already exists.", matches[0].0));
        }
        if matches.len() > 1 {
            let names: Vec<&str> = matches.iter().map(|(n, _)| n.as_str()).collect();
            return Err(format!(
                "Multiple case-variant mod folders exist for '{mod_name}' ({}).",
                names.join(", ")
            ));
        }
        let (existing_name, existing_path) = matches.into_iter().next().unwrap();
        if existing_path.is_symlink() {
            return Err("Symbolic links cannot be replaced as mods.".into());
        }
        if !existing_path.is_dir() {
            return Err(format!("A non-folder entry named '{existing_name}' already exists."));
        }
        fnv_install::guard_write(&existing_path, game).map_err(|e| e.to_string())?;
        Some(existing_path)
    } else if dest.exists() {
        if !replace {
            return Err(format!("A mod folder named '{mod_name}' already exists."));
        }
        if dest.is_symlink() {
            return Err("Symbolic links cannot be replaced as mods.".into());
        }
        if !dest.is_dir() {
            return Err(format!("A non-folder entry named '{mod_name}' already exists."));
        }
        Some(dest.clone())
    } else {
        None
    };

    let staging_root = mods_dir.join(STAGING);
    std::fs::create_dir_all(&staging_root).map_err(|e| format!("{}: {e}", staging_root.display()))?;
    let stage_dir = staging_root.join(format!("{}-{}", std::process::id(), STAGE_SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&stage_dir).map_err(|e| format!("{}: {e}", stage_dir.display()))?;
    let _cleanup = StageCleanup(stage_dir.clone());

    let stage_raw = stage_dir.join("raw");
    let stage_out = stage_dir.join("out");
    if src.is_dir() {
        copy_dir_safe(src, &stage_raw)?;
    } else {
        let file_name = src.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !mod_archive::is_archive(src) && mod_archive::is_game_file(file_name) {
            std::fs::create_dir_all(&stage_raw).map_err(|e| format!("{}: {e}", stage_raw.display()))?;
            std::fs::copy(src, stage_raw.join(file_name)).map_err(|e| format!("{}: {e}", src.display()))?;
        } else {
            let limit = mod_archive::unpack_limit(src).max(1 << 20);
            extract_supported_archive(src, &stage_raw, limit)?;
            unwrap_nested_archive(&stage_raw, limit)?;
        }
    }
    mod_archive::reject_links(&stage_raw)?;

    let hoisted = mod_archive::hoist(&stage_raw);
    if hoisted == stage_raw {
        std::fs::rename(&stage_raw, &stage_out).map_err(|e| format!("{}: {e}", stage_out.display()))?;
    } else {
        copy_dir_safe(&hoisted, &stage_out)?;
    }
    mod_archive::surface_hidden_plugins(&stage_out)?;
    if !mod_archive::has_game_files(&stage_out) {
        return Err("The selected folder or archive contains no Fallout: New Vegas plugins or mod files.".into());
    }

    let mod_order_snap = FileSnapshot::capture(home.root.join("mod-order.txt"))?;
    let plugins_snap = FileSnapshot::capture(home.plugins_file())?;

    let mut backup_guard = if let Some(existing_path) = existing {
        let backup_path = staging_root.join(format!(
            "backup-{}-{}",
            std::process::id(),
            STAGE_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        move_path(&existing_path, &backup_path).map_err(|e| format!("{}: {e}", existing_path.display()))?;
        Some(BackupGuard::new(backup_path, existing_path))
    } else {
        None
    };

    if let Err(install_err) = move_path(&stage_out, &dest) {
        if let Some(mut guard) = backup_guard.take() {
            guard.disarm();
            if let Err(restore_err) = move_path(&guard.backup, &guard.original) {
                return Err(format!(
                    "{}: {install_err}; failed to restore previous mod, backup preserved at '{}': {restore_err}",
                    dest.display(),
                    guard.backup.display()
                ));
            }
        }
        return Err(format!("{}: {install_err}", dest.display()));
    }

    let meta_result: Result<Vec<String>, String> = (|| {
        let mut rows = load_mod_rows(home, ini);
        if let Some(existing_row) = rows.iter_mut().find(|r| !r.separator && r.name.eq_ignore_ascii_case(&mod_name)) {
            existing_row.name = mod_name.clone();
            existing_row.on = true;
        } else {
            rows.push(ModLine::module(mod_name.clone(), true));
        }
        write_mod_order(home, game, &rows)?;
        if let Some(g) = game {
            plugins::sync(home, g).map_err(|e| e.to_string())?;
        }
        activate_folder_plugins(home, game, &mod_name)
    })();

    match meta_result {
        Ok(added_plugins) => {
            if let Some(guard) = backup_guard.take() {
                guard.commit_remove();
            }
            Ok((mod_name, added_plugins))
        }
        Err(meta_err) => {
            let mut rollback_errs = Vec::new();
            if let Err(e) = restore_snapshot(&mod_order_snap, game) {
                rollback_errs.push(format!("mod-order.txt rollback failed: {e}"));
            }
            if let Err(e) = restore_snapshot(&plugins_snap, game) {
                rollback_errs.push(format!("plugins.txt rollback failed: {e}"));
            }
            let combined_err = if rollback_errs.is_empty() {
                meta_err
            } else {
                format!("{meta_err}; {}", rollback_errs.join("; "))
            };
            let remove_err = move_path(&dest, &stage_out).err().and_then(|_| std::fs::remove_dir_all(&dest).err());
            if let Some(rm_err) = remove_err {
                if let Some(mut guard) = backup_guard.take() {
                    guard.disarm();
                    return Err(format!(
                        "{combined_err}; failed to remove staged mod '{}' ({rm_err}); previous mod backup preserved at '{}'",
                        dest.display(),
                        guard.backup.display()
                    ));
                }
                return Err(format!("{combined_err}; failed to remove staged mod '{}': {rm_err}", dest.display()));
            }
            if let Some(mut guard) = backup_guard.take() {
                guard.disarm();
                if let Err(restore_err) = move_path(&guard.backup, &guard.original) {
                    return Err(format!(
                        "{combined_err}; failed to restore previous mod, backup preserved at '{}': {restore_err}",
                        guard.backup.display()
                    ));
                }
            }
            Err(combined_err)
        }
    }
}


#[derive(serde::Serialize, Clone)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum FomodStepResult {
    Ready { name: String, plugins: Vec<String>, native_plugins: Vec<String> },
    Wizard { session: String, view: crate::fomod::WizardStepView },
    ChooseRoot { session: String, name: String, roots: Vec<String> },
    Error { message: String },
}

enum FomodSession {
    Wizard { wizard: fomod::Wizard, source: PathBuf },
    ChooseRoot { name: String, roots: Vec<PathBuf>, temp: Option<PathBuf>, source: PathBuf },
}

fn fomod_sessions() -> &'static Mutex<HashMap<String, FomodSession>> {
    static S: OnceLock<Mutex<HashMap<String, FomodSession>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn new_session_id() -> String {
    format!("fomod-{}-{}", std::process::id(), STAGE_SEQ.fetch_add(1, Ordering::Relaxed))
}

fn facts_for_home(home: &EngineHome, _game: Option<&GameInstall>, ini: &str) -> fomod::FactsInput {
    let mut present = HashSet::new();
    let mut active = HashSet::new();
    let mut paths = HashSet::new();
    if let Some(game) = crate::launch::game_from_ini(ini) {
        let list = plugins::PluginList::parse(&std::fs::read_to_string(home.plugins_file()).unwrap_or_default());
        for p in list.entries.iter() { present.insert(p.name.clone()); if p.active { active.insert(p.name.clone()); } }
        if let Ok(rd) = std::fs::read_dir(&game.data) {
            for e in rd.flatten() { if let Some(n)=e.file_name().to_str() { present.insert(n.to_string()); } }
        }
    }
    let mods_dir = home.mods();
    if let Ok(rd) = std::fs::read_dir(&mods_dir) {
        for e in rd.flatten() {
            let p=e.path();
            if p.is_dir() {
                for (name, _) in plugins::plugins_in_tree(&p) { present.insert(name); }
            }
        }
    }
    // collect loose file paths from enabled mod layers
    for layer in enabled_mod_layers(home, ini) { collect_rel_paths(&layer, &layer, &mut paths, 0); }
    fomod::FactsInput { active, present, paths }
}

fn collect_rel_paths(base: &Path, dir: &Path, out: &mut HashSet<String>, depth: u8) {
    if depth > 6 { return; }
    let Ok(rd) = std::fs::read_dir(dir) else { return; };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_symlink() { continue; }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else { continue; };
        if name.starts_with('.') { continue; }
        if p.is_dir() { collect_rel_paths(base, &p, out, depth+1); }
        else if p.is_file() {
            if let Ok(rel) = p.strip_prefix(base) { out.insert(rel.to_string_lossy().replace('\\', "/").to_ascii_lowercase()); }
            out.insert(name.to_ascii_lowercase());
        }
    }
}

fn finalize_staged_plan(home: &EngineHome, game: Option<&GameInstall>, ini: &str, plan: fomod::Plan, replace: bool) -> Result<(String, Vec<String>), String> {
    let mod_name = mod_archive::clean_name(&plan.name)?;
    let mods_dir = home.mods();
    std::fs::create_dir_all(&mods_dir).map_err(|e| format!("{}: {e}", mods_dir.display()))?;
    let dest = mods_dir.join(&mod_name);
    fnv_install::guard_write(&dest, game).map_err(|e| e.to_string())?;
    let recycle = mods_dir.join(STAGING).join("recycle");
    if dest.exists() {
        if !replace { return Err(format!("A mod folder named '{mod_name}' already exists.")); }
        std::fs::create_dir_all(&recycle).map_err(|e| format!("{}: {e}", recycle.display()))?;
        let _ = fomod::replace_plan(&mods_dir, &plan, &recycle)?;
    } else {
        let _ = fomod::place_plan(&mods_dir, &plan)?;
    }
    let mut rows = load_mod_rows(home, ini);
    if let Some(existing_row) = rows.iter_mut().find(|r| !r.separator && r.name.eq_ignore_ascii_case(&mod_name)) {
        existing_row.name = mod_name.clone(); existing_row.on = true;
    } else { rows.push(ModLine::module(mod_name.clone(), true)); }
    write_mod_order(home, game, &rows)?;
    if let Some(g) = game { plugins::sync(home, g).map_err(|e| e.to_string())?; }
    let added = activate_folder_plugins(home, game, &mod_name)?;
    Ok((mod_name, added))
}

fn finalize_staged_tree(home: &EngineHome, game: Option<&GameInstall>, ini: &str, name: &str, from: &Path, replace: bool) -> Result<(String, Vec<String>), String> {
    let mod_name = mod_archive::clean_name(name)?;
    let mods_dir = home.mods();
    std::fs::create_dir_all(&mods_dir).map_err(|e| format!("{}: {e}", mods_dir.display()))?;
    let dest = mods_dir.join(&mod_name);
    fnv_install::guard_write(&dest, game).map_err(|e| e.to_string())?;
    let recycle = mods_dir.join(STAGING).join("recycle");
    if dest.exists() {
        if !replace { return Err(format!("A mod folder named '{mod_name}' already exists.")); }
        std::fs::create_dir_all(&recycle).map_err(|e| format!("{}: {e}", recycle.display()))?;
        let _ = fomod::replace_tree(&mods_dir, &mod_name, from, &recycle)?;
    } else {
        let _ = fomod::place_tree(&mods_dir, &mod_name, from)?;
    }
    let mut rows = load_mod_rows(home, ini);
    if let Some(existing_row) = rows.iter_mut().find(|r| !r.separator && r.name.eq_ignore_ascii_case(&mod_name)) {
        existing_row.name = mod_name.clone(); existing_row.on = true;
    } else { rows.push(ModLine::module(mod_name.clone(), true)); }
    write_mod_order(home, game, &rows)?;
    if let Some(g) = game { plugins::sync(home, g).map_err(|e| e.to_string())?; }
    let added = activate_folder_plugins(home, game, &mod_name)?;
    Ok((mod_name, added))
}

pub(super) fn import_mod_smart(home: &EngineHome, game: Option<&GameInstall>, ini: &str, src: &Path, explicit_name: Option<&str>, replace: bool) -> Result<FomodStepResult, String> {
    let facts = facts_for_home(home, game, ini);
    // FOMOD choices can outlive the SAF staging folder, so keep a private copy for the session.
    let session = new_session_id();
    let source_dir = home.mods().join(STAGING).join("fomod-sessions").join(&session);
    let source = source_dir.join("source");
    let staged = match fomod::stage(src, facts) {
        Ok(s) => s,
        Err(e) => {
            let (name, plugins_added) = import_mod(home, game, ini, src, explicit_name, replace)?;
            let native = crate::mod_archive::native_plugin_files(&home.mods().join(&name));
            let _ = e;
            return Ok(FomodStepResult::Ready { name, plugins: plugins_added, native_plugins: native });
        }
    };
    match staged {
        fomod::Staged::Plan(plan) => {
            let (name, plugins_added) = finalize_staged_plan(home, game, ini, plan, replace)?;
            let native = crate::mod_archive::native_plugin_files(&home.mods().join(&name));
            Ok(FomodStepResult::Ready { name, plugins: plugins_added, native_plugins: native })
        }
        fomod::Staged::Tree { name, from, temp } => {
            let (name, plugins_added) = finalize_staged_tree(home, game, ini, &name, &from, replace)?;
            if let Some(t) = temp { let _ = std::fs::remove_dir_all(t); }
            let native = crate::mod_archive::native_plugin_files(&home.mods().join(&name));
            Ok(FomodStepResult::Ready { name, plugins: plugins_added, native_plugins: native })
        }
        fomod::Staged::Wizard(wizard) => {
            std::fs::create_dir_all(&source).map_err(|e| format!("{}: {e}", source.display()))?;
            if src.is_dir() {
                copy_dir_safe(src, &source)?;
            } else if let Some(t) = wizard.temp_path() {
                copy_dir_safe(&t, &source)?;
                let _ = std::fs::remove_dir_all(t);
            } else {
                let _ = std::fs::remove_dir_all(&source_dir);
                return Err("The FOMOD installer could not be kept open.".into());
            }
            let mut wizard = match fomod::stage(&source, facts_for_home(home, game, ini)) {
                Ok(fomod::Staged::Wizard(w)) => w,
                _ => { let _ = std::fs::remove_dir_all(&source_dir); return Err("The FOMOD installer could not be reopened.".into()); }
            };
            let view = wizard.view();
            fomod_sessions().lock().unwrap().insert(session.clone(), FomodSession::Wizard { wizard, source: source_dir });
            Ok(FomodStepResult::Wizard { session, view })
        }
        fomod::Staged::ChooseRoot { name, temp, .. } => {
            std::fs::create_dir_all(&source).map_err(|e| format!("{}: {e}", source.display()))?;
            if src.is_dir() {
                copy_dir_safe(src, &source)?;
            } else if let Some(t) = temp.as_ref() {
                copy_dir_safe(t, &source)?;
                let _ = std::fs::remove_dir_all(t);
            } else {
                let _ = std::fs::remove_dir_all(&source_dir);
                return Err("The FOMOD installer could not be kept open.".into());
            }
            let staged_again = fomod::stage(&source, facts_for_home(home, game, ini));
            let (roots, temp) = match staged_again {
                Ok(fomod::Staged::ChooseRoot { roots, temp, .. }) => (roots, temp),
                _ => { let _ = std::fs::remove_dir_all(&source_dir); return Err("The FOMOD installer could not be reopened.".into()); }
            };
            let roots_s: Vec<String> = roots.iter().map(|p| p.file_name().and_then(|n| n.to_str()).unwrap_or("mod").to_string()).collect();
            fomod_sessions().lock().unwrap().insert(session.clone(), FomodSession::ChooseRoot { name: name.clone(), roots, temp, source: source_dir });
            Ok(FomodStepResult::ChooseRoot { session, name, roots: roots_s })
        }
    }
}

pub(super) fn fomod_set_option(_home: &EngineHome, session: &str, group: usize, option: usize) -> Result<FomodStepResult, String> {
    let mut sessions = fomod_sessions().lock().unwrap();
    let Some(sess) = sessions.get_mut(session) else { return Err("FOMOD session not found.".into()); };
    match sess {
        FomodSession::Wizard { wizard, .. } => { wizard.toggle_option(group, option)?; let view = wizard.view(); Ok(FomodStepResult::Wizard { session: session.to_string(), view }) }
        _ => Err("This FOMOD session has no options.".into()),
    }
}
pub(super) fn fomod_next(_home: &EngineHome, session: &str) -> Result<FomodStepResult, String> {
    let mut sessions = fomod_sessions().lock().unwrap();
    let Some(sess) = sessions.get_mut(session) else { return Err("FOMOD session not found.".into()); };
    match sess {
        FomodSession::Wizard { wizard, .. } => { wizard.next_step()?; let view = wizard.view(); Ok(FomodStepResult::Wizard { session: session.to_string(), view }) }
        _ => Err("This FOMOD session has no steps.".into()),
    }
}
pub(super) fn fomod_back(_home: &EngineHome, session: &str) -> Result<FomodStepResult, String> {
    let mut sessions = fomod_sessions().lock().unwrap();
    let Some(sess) = sessions.get_mut(session) else { return Err("FOMOD session not found.".into()); };
    match sess {
        FomodSession::Wizard { wizard, .. } => { wizard.back_step(); let view = wizard.view(); Ok(FomodStepResult::Wizard { session: session.to_string(), view }) }
        _ => Err("This FOMOD session has no steps.".into()),
    }
}
pub(super) fn fomod_cancel(_home: &EngineHome, session: &str) -> Result<(), String> {
    let mut sessions = fomod_sessions().lock().unwrap();
    if let Some(sess) = sessions.remove(session) {
        match sess {
            FomodSession::Wizard { wizard, source } => { let _ = wizard.temp_path().as_ref().map(|p| std::fs::remove_dir_all(p)); let _ = std::fs::remove_dir_all(source); }
            FomodSession::ChooseRoot { temp, source, .. } => { if let Some(p) = temp { let _ = std::fs::remove_dir_all(p); } let _ = std::fs::remove_dir_all(source); }
        }
    }
    Ok(())
}
pub(super) fn fomod_install(home: &EngineHome, game: Option<&GameInstall>, ini: &str, session: &str, replace: bool) -> Result<FomodStepResult, String> {
    let (plan, session_source) = {
        let mut sessions = fomod_sessions().lock().unwrap();
        let Some(sess) = sessions.get_mut(session) else { return Err("FOMOD session not found.".into()); };
        match sess {
            FomodSession::Wizard { wizard, source } => {
                let plan = wizard.take_plan()?;
                if let Some(temp) = wizard.temp_path() { let _ = std::fs::remove_dir_all(temp); }
                (plan, Some(source.clone()))
            }
            _ => return Err("This FOMOD session is not a wizard.".into()),
        }
    };
    fomod_sessions().lock().unwrap().remove(session);
    let (name, plugins_added) = finalize_staged_plan(home, game, ini, plan, replace)?;
    if let Some(source) = session_source { let _ = std::fs::remove_dir_all(source); }
    let native = crate::mod_archive::native_plugin_files(&home.mods().join(&name));
    Ok(FomodStepResult::Ready { name, plugins: plugins_added, native_plugins: native })
}
pub(super) fn fomod_choose_root(home: &EngineHome, game: Option<&GameInstall>, ini: &str, session: &str, root_name: &str, replace: bool) -> Result<FomodStepResult, String> {
    let mut sessions = fomod_sessions().lock().unwrap();
    let Some(sess) = sessions.remove(session) else { return Err("FOMOD session not found.".into()); };
    match sess {
        FomodSession::ChooseRoot { roots, temp, source, .. } => {
            let Some(root) = roots.into_iter().find(|p| p.file_name().and_then(|n| n.to_str()).map(|n| n.eq_ignore_ascii_case(root_name)).unwrap_or(false)) else {
                return Err("Selected mod option was not found.".into());
            };
            let name = root.file_name().and_then(|n| n.to_str()).unwrap_or(root_name);
            let (name, plugins_added) = finalize_staged_tree(home, game, ini, name, &root, replace)?;
            if let Some(p) = temp { let _ = std::fs::remove_dir_all(p); }
            let _ = std::fs::remove_dir_all(source);
            let native = crate::mod_archive::native_plugin_files(&home.mods().join(&name));
            Ok(FomodStepResult::Ready { name, plugins: plugins_added, native_plugins: native })
        }
        other => { sessions.insert(session.to_string(), other); Err("This FOMOD session has no root choice.".into()) }
    }
}

pub(super) fn remove_mod(home: &EngineHome, game: Option<&GameInstall>, ini: &str, name: &str) -> Result<(), String> {
    let mut rows = load_mod_rows(home, ini);
    let Some(i) = rows.iter().position(|r| !r.separator && r.name.eq_ignore_ascii_case(name)) else {
        return Err("The mod folder list has changed.".into());
    };
    let folder_name = rows.remove(i).name;
    write_mod_order(home, game, &rows)?;
    let dest = home.mods().join(&folder_name);
    fnv_install::guard_write(&dest, game).map_err(|e| e.to_string())?;
    if dest.exists() {
        if dest.is_symlink() { return Err("Symbolic links cannot be removed as mods.".into()); }
        std::fs::remove_dir_all(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    }
    if let Some(g) = game {
        plugins::sync(home, g).map_err(|e| e.to_string())?;
    }
    deactivate_disabled_folder_plugins(home, game, &rows)?;
    Ok(())
}
