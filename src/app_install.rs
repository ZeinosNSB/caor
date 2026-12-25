//! Cross-platform `caor app-install [--uninstall]` installer for Herdr App.
//!
//! Inspired by `herdr-nvim`'s Rust self-installer:
//! - Discovers `HERDR_APP_HOME` and `herdr-app` on Linux and macOS.
//! - Uses exclusive `File::lock()` + `.caor-owned` ownership marks (never clobbers foreign mods).
//! - Installs `mods/caor` and `mods/caor-workspace` into immutable `gen/<stamp>/`
//!   generations with atomic `main.js` pointer switching and `.main.js.prev` rollback.
//! - Runs `herdr-app check` before swapping when `herdr-app` is available.
//! - Performs surgical, reversible JSON patching of the user's active layout
//!   (`--layout patch`, default) so `herdr-nvim` and custom mods remain untouched,
//!   or installs full CAOR layouts/themes (`--layout full`).

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};

const OWNER_MARK: &str = ".caor-owned";
const LAUNCHER_ID: &str = "caor-workspace-launcher";
const USAGE: &str = "usage: caor app-install [--home DIR] [--app-bin PATH] [--source DIR] [--layout patch|full]\n       \
                     caor app-install --uninstall [--home DIR]";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LayoutMode {
    #[default]
    Patch,
    Full,
}

#[derive(Debug, Default)]
pub struct Request {
    pub uninstall: bool,
    pub home: Option<PathBuf>,
    pub app_bin: Option<PathBuf>,
    pub source: Option<PathBuf>,
    pub layout: LayoutMode,
}

pub fn run_cli(args: &[OsString]) -> Result<()> {
    let req = parse_args(args)?;
    let home = locate_app_home(req.home.as_deref())?;
    if req.uninstall {
        uninstall(&home)?;
        println!(
            "caor: uninstalled Herdr App mods and layout entries from {}",
            home.display()
        );
        return Ok(());
    }
    let source = locate_source(req.source.as_deref())?;
    let app_bin = locate_app_bin(req.app_bin.as_deref());
    let caor_bin = std::env::current_exe()
        .and_then(|p| p.canonicalize())
        .context("cannot resolve current caor binary path")?;
    let report = install(&home, &source, app_bin.as_deref(), &caor_bin, req.layout)?;
    println!(
        "caor: installed mods (gen {}) into {}",
        report.generation,
        home.display()
    );
    if let Some(layout_path) = report.layout_patched {
        println!("caor: updated layout {}", layout_path.display());
    }
    Ok(())
}

fn parse_args(args: &[OsString]) -> Result<Request> {
    let mut req = Request::default();
    let mut iter = args.iter();
    while let Some(raw) = iter.next() {
        let arg = raw.to_string_lossy();
        let mut next_val = |flag: &str| -> Result<String> {
            iter.next()
                .map(|v| v.to_string_lossy().into_owned())
                .with_context(|| format!("{flag} requires a value\n{USAGE}"))
        };
        match arg.as_ref() {
            "--uninstall" => req.uninstall = true,
            "--home" => req.home = Some(PathBuf::from(next_val("--home")?)),
            "--app-bin" => req.app_bin = Some(PathBuf::from(next_val("--app-bin")?)),
            "--source" => req.source = Some(PathBuf::from(next_val("--source")?)),
            "--layout" => match next_val("--layout")?.as_str() {
                "patch" => req.layout = LayoutMode::Patch,
                "full" => req.layout = LayoutMode::Full,
                other => bail!("--layout must be patch or full, not {other}\n{USAGE}"),
            },
            "-h" | "--help" => bail!("{USAGE}"),
            other => bail!("unknown argument {other}\n{USAGE}"),
        }
    }
    Ok(req)
}

fn locate_app_home(explicit: Option<&Path>) -> Result<PathBuf> {
    let path = if let Some(p) = explicit {
        p.to_path_buf()
    } else if let Some(env) = std::env::var_os("HERDR_APP_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(env)
    } else {
        let home = std::env::var_os("HOME").context("HOME is not set; pass --home DIR")?;
        Path::new(&home).join(".config/herdr-app")
    };
    let meta = fs::symlink_metadata(&path).with_context(|| {
        format!(
            "Herdr App home not found at {}; pass --home DIR",
            path.display()
        )
    })?;
    ensure!(
        meta.file_type().is_dir(),
        "Herdr App home {} must be a non-symlink directory",
        path.display()
    );
    Ok(path.canonicalize().unwrap_or(path))
}

fn locate_app_bin(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    if let Some(env) = std::env::var_os("HERDR_APP_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("herdr-app");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let system = PathBuf::from("/Applications/Herdr.app/Contents/MacOS/herdr-app");
        if system.is_file() {
            return Some(system);
        }
        if let Some(home) = std::env::var_os("HOME") {
            let user = Path::new(&home).join("Applications/Herdr.app/Contents/MacOS/herdr-app");
            if user.is_file() {
                return Some(user);
            }
        }
    }
    None
}

fn has_caor_mods(dir: &Path) -> bool {
    dir.join("mods/caor/main.js").is_file() && dir.join("mods/caor-workspace/main.js").is_file()
}

fn locate_source(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        ensure!(
            has_caor_mods(p),
            "source directory {} is missing mods/caor or mods/caor-workspace",
            p.display()
        );
        return Ok(p.canonicalize().unwrap_or_else(|_| p.to_path_buf()));
    }
    let mut candidates = Vec::new();
    if let Some(share) = std::env::var_os("CAOR_SHARE_DIR").filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(share));
    }
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(Path::new(&home).join(".local/share/caor/dist"));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        candidates.push(parent.to_path_buf());
    }
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd);
    }
    for cand in candidates {
        if has_caor_mods(&cand) {
            return Ok(cand.canonicalize().unwrap_or(cand));
        }
    }
    bail!("cannot locate CAOR mods bundle; pass --source DIR or reinstall with scripts/install.sh");
}

struct InstallLock(File);

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_lock(app_home: &Path) -> Result<InstallLock> {
    let mods_dir = app_home.join("mods");
    ensure_real_dir(&mods_dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(mods_dir.join(".caor-install.lock"))?;
    lock.try_lock()
        .context("another caor app-install is running")?;
    Ok(InstallLock(lock))
}

fn ensure_real_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                m.file_type().is_dir(),
                "refusing symlink or non-directory at {}",
                path.display()
            );
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn assert_caor_owned(mod_dir: &Path) -> Result<()> {
    if !mod_dir.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(mod_dir)?;
    ensure!(
        meta.file_type().is_dir(),
        "refusing symlinked mod directory {}",
        mod_dir.display()
    );
    if mod_dir.join(OWNER_MARK).is_file() {
        return Ok(());
    }
    // Allow seamless migration of pre-existing CAOR mods installed before `.caor-owned`.
    let mod_json = mod_dir.join("mod.json");
    if let Ok(raw) = fs::read_to_string(&mod_json)
        && let Ok(val) = serde_json::from_str::<Value>(&raw)
        && let Some(title) = val.get("title").and_then(Value::as_str)
        && (title.contains("CAOR") || title == "Orchestration")
    {
        return Ok(());
    }
    bail!(
        "refusing to overwrite foreign mod directory {} (missing {OWNER_MARK})",
        mod_dir.display()
    );
}

fn fnv1a_stamp(dir: &Path) -> Result<String> {
    let mut files = Vec::new();
    collect_files(dir, dir, &mut files)?;
    files.sort();
    let mut hash: u64 = 0xcbf29ce484222325;
    for rel in files {
        for b in rel.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        let data = fs::read(dir.join(&rel))?;
        for b in data {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    Ok(format!("{hash:016x}"))
}

fn collect_files(root: &Path, cur: &Path, out: &mut Vec<String>) -> Result<()> {
    for entry in fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing symlink inside source mod: {}",
            path.display()
        );
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .into_owned();
            out.push(rel);
        }
    }
    Ok(())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)?;
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing symlink in bundle: {}",
            from.display()
        );
        if meta.is_dir() {
            copy_tree(&from, &to)?;
        } else if meta.is_file() {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

fn atomic_write(path: &Path, content: &[u8], mode: u32) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "refusing to overwrite symlink {}",
            path.display()
        );
    }
    let parent = path.parent().context("path has no parent")?;
    let mut tmp = tempfile::Builder::new()
        .prefix(".caor-tmp-")
        .tempfile_in(parent)?;
    tmp.write_all(content)?;
    tmp.as_file().sync_all()?;
    fs::set_permissions(tmp.path(), fs::Permissions::from_mode(mode))?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn install_mod_generation(
    app_home: &Path,
    mod_name: &str,
    src_mod: &Path,
    extra_controller: Option<&Path>,
    app_bin: Option<&Path>,
) -> Result<String> {
    let mod_dir = app_home.join("mods").join(mod_name);
    assert_caor_owned(&mod_dir)?;
    ensure_real_dir(&mod_dir)?;
    let gen_root = mod_dir.join("gen");
    ensure_real_dir(&gen_root)?;

    let stage = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&gen_root)?;
    copy_tree(src_mod, stage.path())?;
    if let Some(controller) = extra_controller {
        fs::copy(controller, stage.path().join("controller.js"))?;
    }
    let stamp = fnv1a_stamp(stage.path())?;
    let gen_dir = gen_root.join(&stamp);
    if !gen_dir.exists() {
        fs::rename(stage.keep(), &gen_dir)?;
    }

    if let Some(bin) = app_bin {
        let status = Command::new(bin)
            .args(["check"])
            .arg(&gen_dir)
            .env("HERDR_APP_HOME", app_home)
            .stdin(Stdio::null())
            .status();
        if let Ok(st) = status {
            ensure!(
                st.success(),
                "herdr-app check failed for {mod_name} generation {stamp}"
            );
        }
    }

    let mod_json = fs::read(gen_dir.join("mod.json"))?;
    atomic_write(&mod_dir.join("mod.json"), &mod_json, 0o644)?;
    let pointer = format!(
        "export * from \"./gen/{stamp}/main.js\";\nexport {{ default }} from \"./gen/{stamp}/main.js\";\n"
    );
    let main_js = mod_dir.join("main.js");
    if main_js.is_file()
        && let Ok(existing) = fs::read_to_string(&main_js)
        && existing != pointer
    {
        atomic_write(&mod_dir.join(".main.js.prev"), existing.as_bytes(), 0o644)?;
    }
    atomic_write(&main_js, pointer.as_bytes(), 0o644)?;
    atomic_write(
        &mod_dir.join(OWNER_MARK),
        format!("caor {}\n", env!("CARGO_PKG_VERSION")).as_bytes(),
        0o644,
    )?;
    Ok(stamp)
}

pub struct InstallReport {
    pub generation: String,
    pub layout_patched: Option<PathBuf>,
}

pub fn install(
    app_home: &Path,
    source: &Path,
    app_bin: Option<&Path>,
    caor_bin: &Path,
    layout_mode: LayoutMode,
) -> Result<InstallReport> {
    let _lock = acquire_lock(app_home)?;
    let _ = install_mod_generation(app_home, "caor", &source.join("mods/caor"), None, app_bin)?;
    let generation = install_mod_generation(
        app_home,
        "caor-workspace",
        &source.join("mods/caor-workspace"),
        Some(&source.join("mods/caor/main.js")),
        app_bin,
    )?;

    atomic_write(
        &app_home.join("operator-bridge-binary"),
        format!("{}\n", caor_bin.display()).as_bytes(),
        0o600,
    )?;

    let layout_patched = match layout_mode {
        LayoutMode::Patch => patch_active_layout(app_home, source)?,
        LayoutMode::Full => install_full_layouts(app_home, source)?,
    };

    Ok(InstallReport {
        generation,
        layout_patched,
    })
}

fn install_full_layouts(app_home: &Path, source: &Path) -> Result<Option<PathBuf>> {
    let layouts_dir = app_home.join("layouts");
    ensure_real_dir(&layouts_dir)?;
    for name in ["caor-workspace.json", "caor.json"] {
        let src = source.join("layouts").join(name);
        if src.is_file() {
            atomic_write(&layouts_dir.join(name), &fs::read(&src)?, 0o644)?;
        }
    }
    let themes_dir = app_home.join("themes");
    ensure_real_dir(&themes_dir)?;
    for name in ["caor-day.json", "caor-night.json"] {
        let src = source.join("themes").join(name);
        if src.is_file() {
            atomic_write(&themes_dir.join(name), &fs::read(&src)?, 0o644)?;
        }
    }
    Ok(Some(layouts_dir.join("caor-workspace.json")))
}

fn find_active_layout(app_home: &Path) -> Option<PathBuf> {
    let layouts = app_home.join("layouts");
    if !layouts.is_dir() {
        return None;
    }
    for cfg in ["config.json", "settings.json"] {
        if let Ok(raw) = fs::read_to_string(app_home.join(cfg))
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(name) = val.get("layout").and_then(Value::as_str)
        {
            let p = layouts.join(format!("{name}.json"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let main_layout = layouts.join("main.json");
    if main_layout.is_file() {
        return Some(main_layout);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&layouts)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    entries.sort();
    entries.into_iter().next()
}

fn launcher_block() -> Value {
    json!({
        "id": LAUNCHER_ID,
        "type": "block",
        "content": {
            "mod": "caor-workspace",
            "props": {
                "part": "owner",
                "caor_added": true
            }
        }
    })
}

fn has_caor_workspace(node: &Value) -> bool {
    if node.pointer("/content/mod").and_then(Value::as_str) == Some("caor-workspace") {
        return true;
    }
    if let Some(children) = node.get("children").and_then(Value::as_array)
        && children.iter().any(has_caor_workspace)
    {
        return true;
    }
    false
}

fn insert_into_status_row(node: &mut Value) -> bool {
    if node.get("id").and_then(Value::as_str) == Some("status-row")
        && let Some(children) = node.get_mut("children").and_then(Value::as_array_mut)
    {
        children.push(launcher_block());
        return true;
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            if insert_into_status_row(child) {
                return true;
            }
        }
    }
    false
}

fn remove_caor_added(node: &mut Value) -> bool {
    let mut removed = false;
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        let before = children.len();
        children.retain(|c| {
            !(c.get("id").and_then(Value::as_str) == Some(LAUNCHER_ID)
                && c.pointer("/content/props/caor_added")
                    .and_then(Value::as_bool)
                    == Some(true))
        });
        if children.len() != before {
            removed = true;
        }
        for child in children {
            if remove_caor_added(child) {
                removed = true;
            }
        }
    }
    removed
}

fn patch_active_layout(app_home: &Path, source: &Path) -> Result<Option<PathBuf>> {
    let Some(layout_path) = find_active_layout(app_home) else {
        return install_full_layouts(app_home, source);
    };
    let raw = fs::read_to_string(&layout_path)?;
    let mut doc: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in layout {}", layout_path.display()))?;
    if has_caor_workspace(&doc) {
        return Ok(Some(layout_path));
    }
    if !insert_into_status_row(&mut doc)
        && let Some(children) = doc.get_mut("children").and_then(Value::as_array_mut)
    {
        children.push(launcher_block());
    }
    let formatted = serde_json::to_string_pretty(&doc)?;
    atomic_write(&layout_path, format!("{formatted}\n").as_bytes(), 0o644)?;
    Ok(Some(layout_path))
}

pub fn uninstall(app_home: &Path) -> Result<()> {
    let _lock = acquire_lock(app_home)?;
    let layouts_dir = app_home.join("layouts");
    if layouts_dir.is_dir() {
        for entry in fs::read_dir(&layouts_dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(mut doc) = serde_json::from_str::<Value>(&raw)
                && remove_caor_added(&mut doc)
            {
                let formatted = serde_json::to_string_pretty(&doc)?;
                atomic_write(&path, format!("{formatted}\n").as_bytes(), 0o644)?;
            }
        }
    }
    for mod_name in ["caor-workspace", "caor"] {
        let mod_dir = app_home.join("mods").join(mod_name);
        if mod_dir.join(OWNER_MARK).is_file() {
            fs::remove_dir_all(&mod_dir)?;
        }
    }
    let bridge_pin = app_home.join("operator-bridge-binary");
    if bridge_pin.is_file() {
        let _ = fs::remove_file(&bridge_pin);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_and_uninstall_converges_and_preserves_herdr_nvim_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("bundle");
        fs::create_dir_all(src.join("mods/caor")).unwrap();
        fs::create_dir_all(src.join("mods/caor-workspace")).unwrap();
        fs::write(
            src.join("mods/caor/mod.json"),
            r#"{"title":"Orchestration"}"#,
        )
        .unwrap();
        fs::write(src.join("mods/caor/main.js"), "export default class O {}").unwrap();
        fs::write(
            src.join("mods/caor-workspace/mod.json"),
            r#"{"title":"CAOR Orchestration"}"#,
        )
        .unwrap();
        fs::write(
            src.join("mods/caor-workspace/main.js"),
            "export default class W {}",
        )
        .unwrap();

        let app_home = tmp.path().join("herdr-app");
        fs::create_dir_all(app_home.join("layouts")).unwrap();
        let layout_path = app_home.join("layouts/main.json");
        let original = json!({
            "type": "column",
            "children": [
                { "id": "files", "content": { "mod": "herdr-nvim" } },
                { "id": "status-row", "type": "row", "children": [{ "id": "clock" }] }
            ]
        });
        fs::write(
            &layout_path,
            serde_json::to_string_pretty(&original).unwrap(),
        )
        .unwrap();

        let fake_bin = tmp.path().join("caor");
        fs::write(&fake_bin, b"#!/bin/sh\n").unwrap();

        // First install
        let r1 = install(&app_home, &src, None, &fake_bin, LayoutMode::Patch).unwrap();
        assert!(
            app_home
                .join("mods/caor-workspace/gen")
                .join(&r1.generation)
                .join("controller.js")
                .is_file()
        );
        assert!(app_home.join("mods/caor-workspace/main.js").is_file());
        assert!(app_home.join("operator-bridge-binary").is_file());

        // Idempotent second install does not duplicate launcher block
        let _r2 = install(&app_home, &src, None, &fake_bin, LayoutMode::Patch).unwrap();
        let patched: Value =
            serde_json::from_str(&fs::read_to_string(&layout_path).unwrap()).unwrap();
        assert_eq!(patched["children"][0]["content"]["mod"], "herdr-nvim");
        assert_eq!(
            patched["children"][1]["children"].as_array().unwrap().len(),
            2
        );

        // Uninstall cleanly removes CAOR mods and launcher block, preserving herdr-nvim
        uninstall(&app_home).unwrap();
        assert!(!app_home.join("mods/caor-workspace").exists());
        assert!(!app_home.join("operator-bridge-binary").exists());
        let restored: Value =
            serde_json::from_str(&fs::read_to_string(&layout_path).unwrap()).unwrap();
        assert_eq!(restored["children"][0]["content"]["mod"], "herdr-nvim");
        assert_eq!(
            restored["children"][1]["children"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
}
