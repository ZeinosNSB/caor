//! Cross-platform `caor app-install [--uninstall]` installer for Herdr App.
//!
//! Inspired by `herdr-nvim`'s Rust self-installer:
//! - Discovers `HERDR_APP_HOME` and `herdr-app` on Linux and macOS.
//! - Uses exclusive `File::lock()` + `.caor-owned` ownership marks (never clobbers foreign mods).
//! - Stages and checks (`herdr-app check`) both `mods/caor` and `mods/caor-workspace`
//!   before atomically switching `main.js` pointers (with `.main.js.prev` rollback).
//! - Performs surgical, reversible JSON patching of the user's active layout
//!   (`--layout patch`, default) so `herdr-nvim` and custom mods remain untouched,
//!   or installs full CAOR layouts/themes (`--layout full`).

use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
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
    pub help: bool,
    pub uninstall: bool,
    pub home: Option<PathBuf>,
    pub app_bin: Option<PathBuf>,
    pub source: Option<PathBuf>,
    pub layout: LayoutMode,
}

pub fn run_cli(args: &[OsString]) -> Result<()> {
    let req = parse_args(args)?;
    if req.help {
        println!("{USAGE}");
        return Ok(());
    }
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
    let app_bin = locate_app_bin(req.app_bin.as_deref())?;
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
        let mut next_os = |flag: &str| -> Result<OsString> {
            iter.next()
                .cloned()
                .with_context(|| format!("{flag} requires a value\n{USAGE}"))
        };
        match arg.as_ref() {
            "--uninstall" => req.uninstall = true,
            "--home" => req.home = Some(PathBuf::from(next_os("--home")?)),
            "--app-bin" => req.app_bin = Some(PathBuf::from(next_os("--app-bin")?)),
            "--source" => req.source = Some(PathBuf::from(next_os("--source")?)),
            "--layout" => {
                let mode = next_os("--layout")?;
                match mode.to_string_lossy().as_ref() {
                    "patch" => req.layout = LayoutMode::Patch,
                    "full" => req.layout = LayoutMode::Full,
                    other => bail!("--layout must be patch or full, not {other}\n{USAGE}"),
                }
            }
            "-h" | "--help" => {
                req.help = true;
                return Ok(req);
            }
            other => bail!("unknown argument {other}\n{USAGE}"),
        }
    }
    Ok(req)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

fn is_real_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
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

fn locate_app_bin(explicit: Option<&Path>) -> Result<Option<PathBuf>> {
    if let Some(p) = explicit {
        ensure!(
            p.is_file(),
            "--app-bin path {} does not exist or is not a file",
            p.display()
        );
        return Ok(Some(p.to_path_buf()));
    }
    if let Some(env) = std::env::var_os("HERDR_APP_BIN").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(env);
        if p.is_file() {
            return Ok(Some(p));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("herdr-app");
            if cand.is_file() {
                return Ok(Some(cand));
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let system = PathBuf::from("/Applications/Herdr.app/Contents/MacOS/herdr-app");
        if system.is_file() {
            return Ok(Some(system));
        }
        if let Some(home) = std::env::var_os("HOME") {
            let user = Path::new(&home).join("Applications/Herdr.app/Contents/MacOS/herdr-app");
            if user.is_file() {
                return Ok(Some(user));
            }
        }
    }
    Ok(None)
}

fn has_caor_mods(dir: &Path) -> bool {
    is_real_file(&dir.join("mods/caor/main.js"))
        && is_real_file(&dir.join("mods/caor-workspace/main.js"))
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
            ensure!(
                is_real_dir(path),
                "refusing symlink created concurrently at {}",
                path.display()
            );
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

fn assert_caor_owned(mod_dir: &Path) -> Result<()> {
    match fs::symlink_metadata(mod_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
        Ok(meta) => ensure!(
            meta.file_type().is_dir(),
            "refusing symlinked or non-directory mod path {}",
            mod_dir.display()
        ),
    }
    if is_real_file(&mod_dir.join(OWNER_MARK)) {
        return Ok(());
    }
    // Allow seamless migration of pre-existing CAOR mods installed before `.caor-owned`.
    let mod_json = mod_dir.join("mod.json");
    if is_real_file(&mod_json)
        && let Ok(raw) = fs::read_to_string(&mod_json)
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
        hash ^= 0;
        hash = hash.wrapping_mul(0x100000001b3);
        let data = fs::read(dir.join(&rel))?;
        for b in data {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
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
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

struct StagedMod {
    mod_dir: PathBuf,
    gen_dir: PathBuf,
    stamp: String,
}

/// Phase 1: validates ownership, copies into a temp stage, runs `herdr-app check`
/// BEFORE moving into `gen/<stamp>/`, and writes `.caor-owned` early.
fn stage_mod_generation(
    app_home: &Path,
    mod_name: &str,
    src_mod: &Path,
    extra_controller: Option<&Path>,
    app_bin: Option<&Path>,
) -> Result<StagedMod> {
    let mod_dir = app_home.join("mods").join(mod_name);
    assert_caor_owned(&mod_dir)?;
    ensure_real_dir(&mod_dir)?;
    atomic_write(
        &mod_dir.join(OWNER_MARK),
        format!("caor {}\n", env!("CARGO_PKG_VERSION")).as_bytes(),
        0o644,
    )?;
    let gen_root = mod_dir.join("gen");
    ensure_real_dir(&gen_root)?;

    let stage = tempfile::Builder::new()
        .prefix(".stage-")
        .tempdir_in(&gen_root)?;
    copy_tree(src_mod, stage.path())?;
    if let Some(controller) = extra_controller {
        ensure!(
            is_real_file(controller),
            "refusing symlink or missing controller at {}",
            controller.display()
        );
        fs::copy(controller, stage.path().join("controller.js"))?;
    }
    let stamp = fnv1a_stamp(stage.path())?;

    // Check staged generation BEFORE promoting to `gen/<stamp>/` so TempDir auto-cleans on failure.
    if let Some(bin) = app_bin {
        let status = Command::new(bin)
            .args(["check"])
            .arg(stage.path())
            .env("HERDR_APP_HOME", app_home)
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("failed to run {} check", bin.display()))?;
        ensure!(
            status.success(),
            "herdr-app check failed for {mod_name} generation {stamp}"
        );
    }

    let gen_dir = gen_root.join(&stamp);
    match fs::symlink_metadata(&gen_dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::rename(stage.path(), &gen_dir)?;
            let _ = stage.keep();
        }
        Ok(m) => {
            ensure!(
                m.file_type().is_dir(),
                "refusing non-directory or symlink at generation path {}",
                gen_dir.display()
            );
        }
        Err(e) => return Err(e.into()),
    }

    Ok(StagedMod {
        mod_dir,
        gen_dir,
        stamp,
    })
}

/// Phase 2: atomically updates `mod.json` and flips `main.js` pointer.
fn switch_mod_generation(staged: &StagedMod) -> Result<()> {
    let mod_json = fs::read(staged.gen_dir.join("mod.json"))?;
    atomic_write(&staged.mod_dir.join("mod.json"), &mod_json, 0o644)?;
    let pointer = format!(
        "export * from \"./gen/{}/main.js\";\nexport {{ default }} from \"./gen/{}/main.js\";\n",
        staged.stamp, staged.stamp
    );
    let main_js = staged.mod_dir.join("main.js");
    if is_real_file(&main_js)
        && let Ok(existing) = fs::read_to_string(&main_js)
        && existing != pointer
    {
        atomic_write(
            &staged.mod_dir.join(".main.js.prev"),
            existing.as_bytes(),
            0o644,
        )?;
    }
    atomic_write(&main_js, pointer.as_bytes(), 0o644)?;
    Ok(())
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
    // Install only `caor-workspace` (place: "none", embeds `mods/caor/main.js` as `controller.js`).
    // Never install the legacy `mods/caor` ("place": "right") panel, which forces an un-toggleable sidebar.
    let staged_ws = stage_mod_generation(
        app_home,
        "caor-workspace",
        &source.join("mods/caor-workspace"),
        Some(&source.join("mods/caor/main.js")),
        app_bin,
    )?;

    switch_mod_generation(&staged_ws)?;

    // Clean up legacy `.caor-owned` `mods/caor` panel if present from an earlier install.
    let legacy_caor = app_home.join("mods/caor");
    if is_real_dir(&legacy_caor) && is_real_file(&legacy_caor.join(OWNER_MARK)) {
        let _ = fs::remove_dir_all(&legacy_caor);
    }

    atomic_write(
        &app_home.join("operator-bridge-binary"),
        format!("{}\n", caor_bin.display()).as_bytes(),
        0o600,
    )?;

    let layout_patched = match layout_mode {
        LayoutMode::Patch => patch_active_layout(app_home, source, app_bin)?,
        LayoutMode::Full => install_full_layouts(app_home, source)?,
    };

    Ok(InstallReport {
        generation: staged_ws.stamp,
        layout_patched,
    })
}

fn install_full_layouts(app_home: &Path, source: &Path) -> Result<Option<PathBuf>> {
    let layouts_dir = app_home.join("layouts");
    ensure_real_dir(&layouts_dir)?;
    let mut primary = None;
    for name in ["caor-workspace.json", "caor.json"] {
        let src = source.join("layouts").join(name);
        if is_real_file(&src) {
            let dst = layouts_dir.join(name);
            atomic_write(&dst, &fs::read(&src)?, 0o644)?;
            if name == "caor-workspace.json" {
                primary = Some(dst);
            }
        }
    }
    let themes_dir = app_home.join("themes");
    ensure_real_dir(&themes_dir)?;
    for name in ["caor-day.json", "caor-night.json"] {
        let src = source.join("themes").join(name);
        if is_real_file(&src) {
            atomic_write(&themes_dir.join(name), &fs::read(&src)?, 0o644)?;
        }
    }
    Ok(primary)
}

fn is_safe_layout_name(name: &str) -> bool {
    let trimmed = name.strip_suffix(".json").unwrap_or(name);
    if trimmed.is_empty() || trimmed.contains('/') || trimmed.contains('\\') {
        return false;
    }
    let mut comps = Path::new(trimmed).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

fn active_layout_from_herdr(app_home: &Path, app_bin: Option<&Path>) -> Option<String> {
    let bin = app_bin?;
    let out = Command::new(bin)
        .arg("status")
        .env("HERDR_APP_HOME", app_home)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val: Value = serde_json::from_slice(&out.stdout).ok()?;
    val.get("layout")
        .and_then(Value::as_str)
        .filter(|s| is_safe_layout_name(s))
        .map(str::to_owned)
}

fn find_active_layout(app_home: &Path, app_bin: Option<&Path>) -> Option<PathBuf> {
    let layouts = app_home.join("layouts");
    if !is_real_dir(&layouts) {
        return None;
    }
    if let Some(name) = active_layout_from_herdr(app_home, app_bin) {
        let file_name = if name.ends_with(".json") {
            name
        } else {
            format!("{name}.json")
        };
        let p = layouts.join(file_name);
        if is_real_file(&p) {
            return Some(p);
        }
    }
    for cfg in ["config.json", "settings.json"] {
        let cfg_path = app_home.join(cfg);
        if is_real_file(&cfg_path)
            && let Ok(raw) = fs::read_to_string(&cfg_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(name) = val.get("layout").and_then(Value::as_str)
            && is_safe_layout_name(name)
        {
            let file_name = if name.ends_with(".json") {
                name.to_owned()
            } else {
                format!("{name}.json")
            };
            let p = layouts.join(file_name);
            if is_real_file(&p) {
                return Some(p);
            }
        }
    }
    let main_layout = layouts.join("main.json");
    if is_real_file(&main_layout) {
        return Some(main_layout);
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&layouts)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json") && is_real_file(p))
        .collect();
    entries.sort();
    entries.into_iter().next()
}

fn launcher_block() -> Value {
    json!({
        "id": LAUNCHER_ID,
        "type": "block",
        "size": { "px": 134 },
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
    if node.get("id").and_then(Value::as_str) == Some(LAUNCHER_ID)
        || node.pointer("/content/mod").and_then(Value::as_str) == Some("caor-workspace")
    {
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

fn remove_legacy_caor_panel(node: &mut Value) -> bool {
    let mut removed = false;
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        let before = children.len();
        children.retain(|c| c.pointer("/content/mod").and_then(Value::as_str) != Some("caor"));
        if children.len() != before {
            removed = true;
        }
        for child in children {
            if remove_legacy_caor_panel(child) {
                removed = true;
            }
        }
    }
    removed
}

fn patch_active_layout(
    app_home: &Path,
    source: &Path,
    app_bin: Option<&Path>,
) -> Result<Option<PathBuf>> {
    let Some(layout_path) = find_active_layout(app_home, app_bin) else {
        return install_full_layouts(app_home, source);
    };
    let raw = fs::read_to_string(&layout_path)?;
    let mut doc: Value = serde_json::from_str(&raw)
        .with_context(|| format!("invalid JSON in layout {}", layout_path.display()))?;
    let removed_legacy = remove_legacy_caor_panel(&mut doc);
    if has_caor_workspace(&doc) {
        if removed_legacy {
            let formatted = serde_json::to_string_pretty(&doc)?;
            atomic_write(&layout_path, format!("{formatted}\n").as_bytes(), 0o644)?;
        }
        return Ok(Some(layout_path));
    }
    let inserted = if insert_into_status_row(&mut doc) {
        true
    } else if let Some(children) = doc.get_mut("children").and_then(Value::as_array_mut) {
        children.push(launcher_block());
        true
    } else {
        false
    };
    ensure!(
        inserted,
        "cannot patch layout {} (no status-row or root children); retry with --layout full",
        layout_path.display()
    );
    let formatted = serde_json::to_string_pretty(&doc)?;
    atomic_write(&layout_path, format!("{formatted}\n").as_bytes(), 0o644)?;
    Ok(Some(layout_path))
}

pub fn uninstall(app_home: &Path) -> Result<()> {
    let mods_dir = app_home.join("mods");
    let _lock = if is_real_dir(&mods_dir) {
        Some(acquire_lock(app_home)?)
    } else {
        None
    };
    let layouts_dir = app_home.join("layouts");
    if is_real_dir(&layouts_dir) {
        for entry in fs::read_dir(&layouts_dir)?.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") || !is_real_file(&path) {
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
    if is_real_dir(&mods_dir) {
        for mod_name in ["caor-workspace", "caor"] {
            let mod_dir = mods_dir.join(mod_name);
            if is_real_dir(&mod_dir) && is_real_file(&mod_dir.join(OWNER_MARK)) {
                fs::remove_dir_all(&mod_dir)?;
            }
        }
    }
    let bridge_pin = app_home.join("operator-bridge-binary");
    if is_real_file(&bridge_pin) {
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

    #[test]
    fn rejects_layout_path_traversal_in_config() {
        assert!(is_safe_layout_name("main"));
        assert!(is_safe_layout_name("caor-workspace.json"));
        assert!(!is_safe_layout_name("../../escape"));
        assert!(!is_safe_layout_name("/etc/passwd"));
        assert!(!is_safe_layout_name(""));
    }
}
