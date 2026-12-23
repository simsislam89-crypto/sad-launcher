//! Resolving version inheritance, building the java command line, and launching.

use crate::config::{self, Config};
use crate::minecraft::{
    self, java_major_for, maven_path, rules_allow, ArgItem, Arguments, VersionJson,
};
use crate::shared::Shared;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

pub struct Resolved {
    pub id: String,
    pub json: VersionJson,
    pub client_jar: PathBuf,
    pub natives_dir: PathBuf,
    pub java_major: u32,
}

pub fn resolve(game: &Path, id: &str) -> Result<Resolved> {
    let (json, jar_id) = load_chain(game, id, 0)?;
    let client_jar = game
        .join("versions")
        .join(&jar_id)
        .join(format!("{jar_id}.jar"));
    let natives_dir = game.join("versions").join(id).join("natives");
    let java_major = java_major_for(&json);
    Ok(Resolved {
        id: id.to_string(),
        json,
        client_jar,
        natives_dir,
        java_major,
    })
}

fn load_chain(game: &Path, id: &str, depth: usize) -> Result<(VersionJson, String)> {
    if depth > 6 {
        bail!("Слишком глубокая цепочка версий");
    }
    let path = game
        .join("versions")
        .join(id)
        .join(format!("{id}.json"));
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("Нет файла версии: {}", path.display()))?;
    let mut version: VersionJson =
        serde_json::from_str(&text).context("Файл версии не читается")?;
    if version.id.is_empty() {
        version.id = id.to_string();
    }
    let Some(parent_id) = version.inherits_from.clone() else {
        let jar_id = version.jar.clone().unwrap_or_else(|| version.id.clone());
        return Ok((version, jar_id));
    };

    let (parent, parent_jar) = load_chain(game, &parent_id, depth + 1)?;
    let child_id = version.id.clone();
    let child_has_client = version
        .downloads
        .as_ref()
        .and_then(|d| d.client.as_ref())
        .is_some();
    let child_jar = version.jar.clone();

    let mut merged = parent.clone();
    merged.id = child_id.clone();
    if !version.kind.is_empty() {
        merged.kind = version.kind.clone();
    }
    if !version.main_class.is_empty() {
        merged.main_class = version.main_class.clone();
    }
    if version.minecraft_arguments.is_some() {
        merged.minecraft_arguments = version.minecraft_arguments.clone();
    }
    if let Some(args) = &version.arguments {
        let base = merged.arguments.get_or_insert_with(Arguments::default);
        base.game.extend(args.game.iter().cloned());
        base.jvm.extend(args.jvm.iter().cloned());
    }
    merged.libraries.extend(version.libraries.iter().cloned());
    if version.asset_index.is_some() {
        merged.asset_index = version.asset_index.clone();
    }
    if version.assets.is_some() {
        merged.assets = version.assets.clone();
    }
    if child_has_client {
        merged.downloads = version.downloads.clone();
    }
    if version.java_version.is_some() {
        merged.java_version = version.java_version.clone();
    }
    merged.jar = child_jar.clone();

    let jar_id = if let Some(jar) = child_jar {
        jar
    } else if child_has_client {
        child_id
    } else {
        parent_jar
    };
    Ok((merged, jar_id))
}

pub fn launch(shared: &Arc<Shared>, cfg: &Config, id: &str, connect: Option<&str>) -> Result<PathBuf> {
    if id.trim().is_empty() {
        bail!("Версия не выбрана");
    }
    if shared.is_game_running() {
        bail!("Игра уже запущена");
    }
    let game = cfg.game_dir();
    minecraft::ensure_layout(&game);
    let instance = cfg.instance_dir();
    if instance.join(crate::mods::PACK_PENDING).try_exists()? {
        bail!("Модпак установлен не полностью. Нажмите «Докачать» на старте");
    }
    let _ = std::fs::create_dir_all(instance.join("mods"));
    shared.set_game_target(instance.clone(), minecraft::describe_version(&game, id).1);

    shared.game_stopped_by_user.store(false, Ordering::SeqCst);
    shared.set_last_crash(None);
    let log_path = {
        let mut p = config::data_dir();
        p.push("logs");
        let _ = std::fs::create_dir_all(&p);
        p.push(format!("game-{}.log", crate::util::file_stamp()));
        p
    };
    shared.start_game_log(log_path.clone());

    // The hosted server's mods are the source of truth for the Madrid build:
    // anything its client is missing gets copied over — no «missing mods».
    // Other builds (modpacks, own builds) are never touched.
    let server_mods = crate::config::data_dir().join("server").join("mods");
    let madrid = cfg.active_profile.trim().is_empty() || cfg.active_profile == "default";
    if madrid && server_mods.is_dir() {
        let client_mods = cfg.mods_dir();
        let _ = std::fs::create_dir_all(&client_mods);
        let mut filled = 0u32;
        if let Ok(entries) = std::fs::read_dir(&server_mods) {
            for entry in entries.flatten() {
                let name = match entry.file_name().into_string() {
                    Ok(n) => n,
                    Err(_) => continue,
                };
                if !name.to_lowercase().ends_with(".jar") {
                    continue;
                }
                let from = server_mods.join(&name);
                let to = client_mods.join(&name);
                // A mod the player (or self-healing) switched off stays off.
                let disabled = client_mods.join(format!("{name}.disabled"));
                if !to.exists() && !disabled.exists() && from.is_file() {
                    if std::fs::copy(&from, &to).is_ok() {
                        filled += 1;
                    }
                }
            }
        }
        if filled > 0 {
            shared.push_game(format!(
                "[Madrid] клиенту добавлено модов с сервера: {filled}"
            ));
        }
    }

    // Jars that would kill ModLauncher before the first frame (a service
    // provider listed but missing — usually a build for another loader)
    // are switched off up front instead of crashing the game.
    let (loader, _, _) = minecraft::describe_version(&game, id);
    let off = preflight_mods(&cfg.mods_dir(), loader);
    if !off.is_empty() {
        let shown: Vec<&str> = off.iter().take(5).map(|s| s.as_str()).collect();
        shared.push_game(format!(
            "[Madrid] Отключено модов, несовместимых с {}: {} ({}{}) — они не дали бы игре запуститься",
            loader.label(),
            off.len(),
            shown.join(", "),
            if off.len() > 5 { ", …" } else { "" }
        ));
        shared.log(
            crate::shared::LogKind::Warn,
            format!("Перед запуском отключено несовместимых модов: {}", off.len()),
        );
    }

    let resolved = resolve(&game, id)?;
    if resolved.json.main_class.is_empty() {
        bail!("В файле версии нет mainClass");
    }
    let java = java_for(cfg, id, resolved.java_major).ok_or_else(|| {
        anyhow!(
            "Нужна Java {} — нажми «Играть», лаунчер скачает её сам.",
            resolved.java_major
        )
    })?;

    std::fs::create_dir_all(&resolved.natives_dir)?;
    for lib in &resolved.json.libraries {
        if !rules_allow(&lib.rules) {
            continue;
        }
        if let Some(natives) = &lib.natives {
            if let Some(template) = natives.get(crate::platform::MOJANG_OS) {
                let key = template.replace("${arch}", "64");
                let artifact = lib
                    .downloads
                    .as_ref()
                    .and_then(|d| d.classifiers.as_ref())
                    .and_then(|c| c.get(&key));
                if let Some(art) = artifact {
                    let rel = art
                        .path
                        .clone()
                        .or_else(|| maven_path(&format!("{}:{key}", lib.name)))
                        .unwrap_or_default();
                    let jar = game.join("libraries").join(rel);
                    if jar.exists() {
                        let _ = minecraft::extract_natives(
                            &jar,
                            &resolved.natives_dir,
                            lib.extract.as_ref(),
                        );
                    }
                }
            }
        }
    }

    let (args, actual_mem) = build_args(shared, cfg, &resolved, connect.map(|s| s.to_string()))?;
    fps_defaults(&instance);
    if !madrid && matches!(loader, crate::loader::Loader::Forge | crate::loader::Loader::NeoForge) {
        quiet_version_check(&instance);
    }
    let effects_cfg = crate::effects::load();
    // The vanilla jar's name is the Minecraft version; its shaders feed the
    // live fullbright / fog of the effects pack.
    let mc = resolved.client_jar.file_stem().and_then(|s| s.to_str()).unwrap_or(&resolved.id).to_string();
    let jar = resolved.client_jar.is_file().then_some(resolved.client_jar.as_path());
    if let Err(e) = crate::effects::apply_to_instance(&instance, &mc, &effects_cfg, jar) {
        shared.log(crate::shared::LogKind::Warn, format!("Эффекты не применились: {e:#}"));
    }
    if !cfg!(test) {
        crate::util::prefer_dedicated_gpu(&java.path);
    }
    // No console + ABOVE_NORMAL priority on Windows: the game wins CPU time
    // over background apps (browser tabs, updaters), never over the system.
    let mut cmd = crate::platform::game_command(&java.path);
    cmd.args(&args);
    cmd.current_dir(&instance);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Java не запустилась: {}", java.path))?;

    shared.push_game(format!(
        "[Madrid] {} · Java {} · {} МБ",
        resolved.id, java.version, actual_mem
    ));
    shared.log(
        crate::shared::LogKind::Info,
        format!("Запуск {} на Java {} ({} МБ)", resolved.id, java.version, actual_mem),
    );

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, tx);
    }
    let spawned_pid = child.id();
    shared.set_game(Some(child));
    shared.set_game_pid(spawned_pid);
    shared.game_running.store(true, Ordering::SeqCst);

    if let Ok(mut m) = shared.missing_mods.lock() {
        *m = None;
    }
    {
        let shared = shared.clone();
        std::thread::spawn(move || {
            // Watches for «missing dependencies» so the launcher can fetch
            // them and restart, instead of leaving an error screen.
            let mut parser = crate::deps::MissingParser::default();
            while let Ok(line) = rx.recv() {
                let before = parser.pairs.len();
                let new_id = parser.feed(&line);
                if new_id || parser.pairs.len() != before {
                    if let Ok(mut m) = shared.missing_mods.lock() {
                        *m = Some((parser.found.clone(), parser.pairs.clone(), std::time::Instant::now()));
                    }
                }
                shared.push_game(line);
            }
        });
    }
    {
        let shared = shared.clone();
        let log_path_watch = log_path.clone();
        let launched_mods_dir = cfg.mods_dir();
        let launched_instance = instance.clone();
        let started_at = std::time::Instant::now();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(400));
            let mut guard = match shared.game.lock() {
                Ok(g) => g,
                Err(_) => break,
            };
            let Some(child) = guard.as_mut() else {
                break;
            };
            if child.id() != spawned_pid {
                break;
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    *guard = None;
                    drop(guard);
                    shared.game_running.store(false, Ordering::SeqCst);
                    shared.set_game_pid(0);
                    shared.game_lan_port.store(0, Ordering::SeqCst);
                    shared.push_game(format!("[Madrid] Игра завершилась · {status}"));
                    let by_user = shared.game_stopped_by_user.load(Ordering::SeqCst);
                    if !status.success() && !by_user {
                        heal_broken_mod(shared.clone(), &log_path_watch, &launched_mods_dir);
                        let crash = diagnose_crash(
                            &log_path_watch,
                            &launched_instance,
                            status.code(),
                            started_at.elapsed(),
                        );
                        shared.push_game(format!("[Madrid] Причина вылета: {} — {}", crash.title, crash.hint));
                        shared.set_last_crash(Some(crash));
                    }
                    break;
                }
                Ok(None) => {}
                Err(e) => {
                    *guard = None;
                    drop(guard);
                    shared.game_running.store(false, Ordering::SeqCst);
                    shared.set_game_pid(0);
                    shared.game_lan_port.store(0, Ordering::SeqCst);
                    shared.push_game(format!("[Madrid] Ошибка процесса: {e}"));
                    break;
                }
            }
        });
    }

    Ok(log_path)
}

/// Java that runs version `id`: exact major first, loader rules after.
pub fn java_for(cfg: &Config, id: &str, major: u32) -> Option<crate::java::JavaInfo> {
    let (loader, _, _) = minecraft::describe_version(&cfg.game_dir(), id);
    crate::java::pick_fitting(&cfg.java_path, major, loader)
}

/// Checks every required jar (`client_jar`, rule-allowed libraries, natives jars
/// and `-p` module-path entries) exists and starts with a valid ZIP header.
pub fn missing_required_files(game: &Path, resolved: &Resolved) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut check_jar = |p: PathBuf| {
        if seen.insert(p.clone()) && !minecraft::is_valid_zip_file(&p) {
            missing.push(p);
        }
    };

    check_jar(resolved.client_jar.clone());

    for lib in &resolved.json.libraries {
        if !rules_allow(&lib.rules) {
            continue;
        }
        let artifact = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref());
        let natives_only = lib.natives.is_some() && artifact.is_none();
        if !natives_only {
            let rel = artifact
                .and_then(|a| a.path.clone())
                .or_else(|| maven_path(&lib.name));
            if let Some(rel) = rel {
                check_jar(game.join("libraries").join(rel));
            }
        }
        if let Some(template) = lib.natives.as_ref().and_then(|n| n.get(crate::platform::MOJANG_OS)) {
            let key = template.replace("${arch}", "64");
            let art = lib
                .downloads
                .as_ref()
                .and_then(|d| d.classifiers.as_ref())
                .and_then(|c| c.get(&key));
            let rel = art
                .and_then(|a| a.path.clone())
                .or_else(|| maven_path(&format!("{}:{key}", lib.name)));
            if let Some(rel) = rel {
                check_jar(game.join("libraries").join(rel));
            }
        }
    }

    if let Some(args) = &resolved.json.arguments {
        let jvm = collect_args(&args.jvm);
        let libs_str = game.join("libraries").display().to_string();
        let mut iter = jvm.iter();
        while let Some(arg) = iter.next() {
            let val = if arg == "-p" || arg == "--module-path" {
                iter.next().map(|s| s.as_str())
            } else {
                arg.strip_prefix("--module-path=")
            };
            if let Some(raw) = val {
                let expanded = raw
                    .replace("${library_directory}", &libs_str)
                    .replace("${classpath_separator}", crate::platform::CLASSPATH_SEP);
                for entry in expanded.split(crate::platform::CLASSPATH_SEP) {
                    let trimmed = entry.trim();
                    if !trimmed.is_empty() {
                        check_jar(PathBuf::from(trimmed));
                    }
                }
            }
        }
    }

    missing
}

/// True when `id` is structurally complete on disk (`client_jar`, libraries and `-p` modules).
pub fn version_ready(game: &Path, id: &str) -> bool {
    match resolve(game, id) {
        Ok(r) => missing_required_files(game, &r).is_empty(),
        Err(_) => false,
    }
}

/// Whether version `id` can start right now without downloading anything.
pub fn ready_to_launch(cfg: &Config, id: &str) -> bool {
    let game = cfg.game_dir();
    match resolve(&game, id) {
        Ok(r) => {
            minecraft::assets_ready(&game, &r.json)
                && java_for(cfg, id, r.java_major).is_some()
                && missing_required_files(&game, &r).is_empty()
        }
        Err(_) => false,
    }
}

pub fn stop(shared: &Arc<Shared>) -> bool {
    shared.game_stopped_by_user.store(true, Ordering::SeqCst);
    if let Ok(mut guard) = shared.game.lock() {
        if let Some(mut child) = guard.take() {
            let _ = child.kill();
            let _ = child.wait();
            shared.game_running.store(false, Ordering::SeqCst);
            shared.set_game_pid(0);
            shared.game_lan_port.store(0, Ordering::SeqCst);
            shared.push_game("[Madrid] Остановлено пользователем");
            return true;
        }
    }
    false
}

fn spawn_reader<R: std::io::Read + Send + 'static>(
    mut reader: R,
    tx: std::sync::mpsc::Sender<String>,
) {
    std::thread::spawn(move || {
        use std::io::BufRead;
        let mut buf = std::io::BufReader::new(&mut reader);
        let mut line = String::new();
        loop {
            line.clear();
            match buf.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let text = line.trim_end_matches(['\r', '\n']).to_string();
                    if !text.is_empty() && tx.send(text).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
}

/// Effective client `-Xmx` memory in MiB:
/// honours modpack `recommendedRam` when it safely fits the machine's RAM,
/// and clamps over-configured `-Xmx` so the JVM never fails at startup.
pub fn effective_memory_mb(cfg_mem: u32, pack_rec: u32, host_ram_mb: Option<u32>) -> u32 {
    let base = cfg_mem.clamp(512, 32768);
    if let Some(total) = host_ram_mb {
        let ceiling = ((total as u64 * 3 / 4) as u32).clamp(512, 32768);
        let safe_max = total.saturating_sub(2048).max(2048).min(ceiling);
        let auto_ceiling = total.saturating_sub(3072).max(2048).min(ceiling);
        let wanted = if pack_rec > base {
            pack_rec.min(auto_ceiling).max(base)
        } else {
            base
        };
        wanted.clamp(512, safe_max)
    } else {
        base.max(pack_rec).clamp(512, 32768)
    }
}

pub fn initial_heap_mb(mem: u32) -> u32 {
    (mem / 4).clamp(512, 1024)
}

fn build_args(
    _shared: &Arc<Shared>,
    cfg: &Config,
    resolved: &Resolved,
    connect: Option<String>,
) -> Result<(Vec<String>, u32)> {
    let game = cfg.game_dir();
    let instance = cfg.instance_dir();
    let assets = game.join("assets");
    let libraries = game.join("libraries");
    let nickname = cfg.nickname_or_default();
    let uuid = minecraft::offline_uuid(&nickname);

    let asset_index = resolved
        .json
        .asset_index
        .as_ref()
        .map(|a| a.id.clone())
        .or_else(|| resolved.json.assets.clone())
        .unwrap_or_else(|| "legacy".into());

    let mut map: HashMap<&str, String> = HashMap::new();
    map.insert("auth_player_name", nickname);
    map.insert("version_name", resolved.id.clone());
    map.insert("game_directory", instance.display().to_string());
    map.insert("assets_root", assets.display().to_string());
    map.insert("assets_index_name", asset_index);
    map.insert("auth_uuid", uuid.replace('-', ""));
    map.insert("auth_access_token", "0".into());
    map.insert("clientid", String::new());
    map.insert("auth_xuid", String::new());
    map.insert("user_type", "legacy".into());
    map.insert("version_type", {
        if resolved.json.kind.is_empty() {
            "release".into()
        } else {
            resolved.json.kind.clone()
        }
    });
    map.insert("user_properties", "{}".into());
    map.insert("natives_directory", resolved.natives_dir.display().to_string());
    map.insert("launcher_name", "SadLauncher".into());
    map.insert("launcher_version", config::VERSION.into());
    map.insert("classpath_separator", crate::platform::CLASSPATH_SEP.into());
    map.insert("library_directory", libraries.display().to_string());
    map.insert("classpath", classpath(resolved, &game)?);

    let pack_rec = crate::profiles::get_active_profile(cfg).recommended_ram_mb;
    let mem = effective_memory_mb(cfg.memory_mb, pack_rec, crate::platform::total_ram_mb());
    let xms = initial_heap_mb(mem);
    let mut out: Vec<String> = vec![
        format!("-Xmx{mem}M"),
        format!("-Xms{xms}M"),
        "-Dfile.encoding=UTF-8".into(),
        "-Dminecraft.launcher.brand=SadLauncher".into(),
        format!("-Dminecraft.launcher.version={}", config::VERSION),
    ];
    if let Some(session_port) = crate::session::port() {
        out.extend([
            "-Dminecraft.api.auth.host=https://authserver.mojang.com".into(),
            "-Dminecraft.api.account.host=https://api.mojang.com".into(),
            format!("-Dminecraft.api.session.host=http://127.0.0.1:{session_port}"),
            format!("-Dminecraft.api.services.host=http://127.0.0.1:{session_port}"),
            format!("-Dminecraft.api.discovery.host=http://127.0.0.1:{session_port}/discovery"),
        ]);
    }
    out.extend(client_flags(mem as u64));
    out.push("-XX:+HeapDumpOnOutOfMemoryError".into());
    out.push(format!(
        "-XX:ErrorFile={}",
        config::data_dir().join("logs").join("jvm-crash-%p.log").display()
    ));

    let mut jvm_args = match &resolved.json.arguments {
        Some(args) if !args.jvm.is_empty() => collect_args(&args.jvm),
        _ => {
            let mut legacy: Vec<String> = Vec::new();
            // macOS: LWJGL must own the main thread or no window opens.
            // 1.13+ version files carry this rule themselves; old ones don't.
            if cfg!(target_os = "macos") {
                legacy.push("-XstartOnFirstThread".into());
            }
            legacy.extend([
                "-Djava.library.path=${natives_directory}".into(),
                "-cp".into(),
                "${classpath}".into(),
            ]);
            legacy
        }
    };
    // Legacy vanilla parent + modern loader child can supply `arguments.jvm`
    // without `-Djava.library.path` or `-cp` — ensure both are present.
    let has_lib_path = jvm_args.iter().any(|a| a.starts_with("-Djava.library.path="));
    if !has_lib_path {
        jvm_args.push("-Djava.library.path=${natives_directory}".into());
    }
    let has_cp = jvm_args.iter().any(|a| a == "-cp" || a == "-classpath");
    if !has_cp {
        jvm_args.push("-cp".into());
        jvm_args.push("${classpath}".into());
    }
    let jar_name = resolved
        .client_jar
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    for arg in jvm_args {
        out.push(fix_ignore_list(subst(&arg, &map), &jar_name));
    }

    out.push(resolved.json.main_class.clone());

    let game_args = match &resolved.json.arguments {
        Some(args) if !args.game.is_empty() => collect_args(&args.game),
        _ => resolved
            .json
            .minecraft_arguments
            .clone()
            .unwrap_or_default()
            .split_whitespace()
            .map(String::from)
            .collect(),
    };
    for arg in game_args {
        out.push(subst(&arg, &map));
    }

    let mc_ver = resolved
        .client_jar
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| crate::loader::parse_version_id(&resolved.id).1);

    // Live tests only (`MADRID_DEV_WORLD=<world>`): straight into a
    // singleplayer world, where debug keys such as F3+T work.
    if connect.is_none() && mc_release(&mc_ver) >= (1, 20) {
        if let Some(world) = std::env::var("MADRID_DEV_WORLD").ok().filter(|w| !w.trim().is_empty()) {
            out.push("--quickPlaySingleplayer".into());
            out.push(world);
        }
    }

    // The game joins a server only when asked explicitly — the «На сервер»
    // button, a friend code, never silently.
    if let Some(addr) = connect {
        let trimmed = addr.trim().to_string();
        if !trimmed.is_empty() {
            if mc_release(&mc_ver) >= (1, 20) {
                out.push("--quickPlayMultiplayer".into());
                out.push(trimmed);
            } else {
                let (host, port) = split_host_port(&trimmed);
                out.push("--server".into());
                out.push(host.to_string());
                out.push("--port".into());
                out.push(port.to_string());
            }
        }
    }
    Ok((out, mem))
}

fn split_host_port(addr: &str) -> (&str, &str) {
    match addr.rsplit_once(':') {
        Some((h, p)) if !h.is_empty() && p.parse::<u16>().is_ok() => (h.trim_matches(['[', ']']), p),
        _ => (addr, "25565"),
    }
}

/// Forge/NeoForge (1.17+) put `${version_name}.jar` into `-DignoreList` so the
/// vanilla client jar stays off the module layer. The official launcher copies
/// that jar under the loader's id; we keep it shared as `1.20.1.jar`, so its
/// real file name must be in the list — otherwise it loads as module
/// `_1._20._1` next to the patched `minecraft` and the game dies with
/// «Modules minecraft and _1._20._1 export package …».
fn fix_ignore_list(arg: String, jar_name: &str) -> String {
    let Some(list) = arg.strip_prefix("-DignoreList=") else {
        return arg;
    };
    if jar_name.is_empty() || list.split(',').any(|item| item == jar_name) {
        return arg;
    }
    format!("{arg},{jar_name}")
}

/// (major, minor) release of a version id like `1.20.1-forge-47.3.0`
/// or `fabric-loader-0.15.3-1.20.1`.
fn mc_release(id: &str) -> (u32, u32) {
    let (_, mc, _) = crate::loader::parse_version_id(id);
    let base = mc.split('-').next().unwrap_or(&mc);
    let mut parts = base.split('.');
    let a = parts.next().and_then(|p| p.parse().ok()).unwrap_or(1);
    let b = parts.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    (a, b)
}

/// A new build starts without the FPS caps vanilla ships with: vsync off,
/// «Макс. FPS» unlimited (260), and semi-blocking chunk updates so nearby
/// chunks render immediately without holes. Only when options.txt does not
/// exist yet — whatever the player set in the game is never touched.
fn fps_defaults(instance: &Path) {
    let options = instance.join("options.txt");
    if options.exists() {
        return;
    }
    let _ = std::fs::create_dir_all(instance);
    let _ = std::fs::write(options, "enableVsync:false\nmaxFps:260\nprioritizeChunkUpdates:1\n");
}

/// JVM flags for the game client: low-latency G1 tuned for smooth frame
/// pacing and fast chunk mesh building without server-style pauses.
pub fn client_flags(mem_mb: u64) -> Vec<String> {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(2);
    let parallel = (cores / 2).clamp(2, 8);
    let conc = (parallel / 4).clamp(1, 2);
    let region = if mem_mb >= 8192 { "32M" } else { "16M" };
    vec![
        "-XX:+UnlockExperimentalVMOptions".into(),
        "-XX:+UseG1GC".into(),
        "-XX:MaxGCPauseMillis=30".into(),
        "-XX:G1NewSizePercent=20".into(),
        "-XX:G1MaxNewSizePercent=35".into(),
        format!("-XX:G1HeapRegionSize={region}"),
        "-XX:G1ReservePercent=15".into(),
        "-XX:InitiatingHeapOccupancyPercent=20".into(),
        "-XX:G1MixedGCCountTarget=4".into(),
        "-XX:+ParallelRefProcEnabled".into(),
        "-XX:+DisableExplicitGC".into(),
        format!("-XX:ParallelGCThreads={parallel}"),
        format!("-XX:ConcGCThreads={conc}"),
        "-XX:ReservedCodeCacheSize=400M".into(),
        "-XX:-UsePerfData".into(),
        "-XX:+PerfDisableSharedMem".into(),
    ]
}

/// Aikar-style G1 tuning scaled to the machine: short pauses, all cores
/// on parallel phases — the max-FPS set for the client and the server.
pub fn perf_gc_flags(mem_mb: u64) -> Vec<String> {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .max(2);
    let parallel = cores.min(12);
    let conc = (cores / 4).clamp(1, 6);
    // Bigger heap — bigger regions: fewer GC cycles on large allocations.
    let region = if mem_mb >= 8192 { "32M" } else { "16M" };
    vec![
        "-XX:+UnlockExperimentalVMOptions".into(),
        "-XX:+UseG1GC".into(),
        "-XX:MaxGCPauseMillis=40".into(),
        "-XX:G1NewSizePercent=30".into(),
        "-XX:G1MaxNewSizePercent=40".into(),
        format!("-XX:G1HeapRegionSize={region}"),
        "-XX:G1ReservePercent=15".into(),
        "-XX:+ParallelRefProcEnabled".into(),
        "-XX:+DisableExplicitGC".into(),
        format!("-XX:ParallelGCThreads={parallel}"),
        format!("-XX:ConcGCThreads={conc}"),
        "-XX:+AlwaysPreTouch".into(),
    ]
}

fn collect_args(items: &[ArgItem]) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        match item {
            ArgItem::Plain(s) => out.push(s.clone()),
            ArgItem::Conditional { rules, value } => {
                if !rules_allow(rules) {
                    continue;
                }
                match value {
                    serde_json::Value::String(s) => out.push(s.clone()),
                    serde_json::Value::Array(list) => {
                        for v in list {
                            if let Some(s) = v.as_str() {
                                out.push(s.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    out
}

fn classpath(resolved: &Resolved, game: &Path) -> Result<String> {
    let mut entries: Vec<String> = Vec::new();
    let mut seen_paths: HashMap<String, usize> = HashMap::new();
    let mut seen_coords: HashMap<(String, String, String), usize> = HashMap::new();
    for lib in &resolved.json.libraries {
        if !rules_allow(&lib.rules) {
            continue;
        }
        let artifact = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref());
        if lib.natives.is_some() && artifact.is_none() {
            continue;
        }
        let rel = artifact
            .and_then(|a| a.path.clone())
            .or_else(|| maven_path(&lib.name));
        let Some(rel) = rel else {
            continue;
        };
        let path = game.join("libraries").join(rel);
        if path.exists() {
            let text = path.display().to_string();
            let coord = minecraft::maven_coord_key(&lib.name);
            if let Some(key) = coord {
                if let Some(&idx) = seen_coords.get(&key) {
                    // Loader library overrides vanilla library with same group:artifact:classifier.
                    entries[idx] = text.clone();
                    seen_paths.insert(text, idx);
                    continue;
                }
                let idx = entries.len();
                seen_coords.insert(key, idx);
                seen_paths.insert(text.clone(), idx);
                entries.push(text);
            } else if !seen_paths.contains_key(&text) {
                let idx = entries.len();
                seen_paths.insert(text.clone(), idx);
                entries.push(text);
            }
        }
    }
    if !resolved.client_jar.exists() {
        bail!(
            "Клиент версии не найден: {}",
            resolved.client_jar.display()
        );
    }
    let jar = resolved.client_jar.display().to_string();
    if !seen_paths.contains_key(&jar) {
        entries.push(jar);
    }
    Ok(entries.join(crate::platform::CLASSPATH_SEP))
}

fn subst(text: &str, map: &HashMap<&str, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let key = &after[..end];
            out.push_str(map.get(key).map(|s| s.as_str()).unwrap_or(""));
            rest = &after[end + 1..];
        } else {
            out.push_str(&rest[start..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

const SERVICE_FILES: [&str; 2] = [
    "META-INF/services/cpw.mods.modlauncher.api.ITransformationService",
    "META-INF/services/net.minecraftforge.forgespi.locating.IModLocator",
];

/// Service providers a jar declares for ModLauncher whose classes are not
/// inside the jar (including `META-INF/versions/` multi-release entries and
/// nested `META-INF/jarjar/*.jar`).
pub fn missing_providers(jar: &Path) -> Vec<String> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(jar) else { return Vec::new() };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::new(file)) else { return Vec::new() };
    let mut providers: Vec<String> = Vec::new();
    for service in SERVICE_FILES {
        if let Ok(mut entry) = zip.by_name(service) {
            let mut text = String::new();
            if entry.read_to_string(&mut text).is_ok() {
                providers.extend(
                    text.lines()
                        .map(|l| l.split('#').next().unwrap_or("").trim().to_string())
                        .filter(|l| !l.is_empty()),
                );
            }
        }
    }
    if providers.is_empty() {
        return Vec::new();
    }

    let mut all_names: Vec<String> = Vec::with_capacity(zip.len());
    let mut jarjar_entries: Vec<String> = Vec::new();
    for name in zip.file_names() {
        let s = name.to_string();
        if s.starts_with("META-INF/jarjar/") && s.to_ascii_lowercase().ends_with(".jar") {
            jarjar_entries.push(s.clone());
        }
        all_names.push(s);
    }

    let mut still_missing = Vec::new();
    for p in providers {
        let rel = format!("{}.class", p.replace('.', "/"));
        let direct_or_mr = all_names.iter().any(|n| {
            n == &rel
                || (n.starts_with("META-INF/versions/")
                    && n.ends_with(&rel)
                    && n.as_bytes().get(n.len().saturating_sub(rel.len() + 1)) == Some(&b'/'))
        });
        if !direct_or_mr {
            still_missing.push((p, rel));
        }
    }
    if still_missing.is_empty() || jarjar_entries.is_empty() {
        return still_missing.into_iter().map(|(p, _)| p).collect();
    }

    for jname in jarjar_entries {
        let Ok(mut entry) = zip.by_name(&jname) else { continue };
        let mut buf = Vec::new();
        if entry.read_to_end(&mut buf).is_err() {
            continue;
        }
        let Ok(inner) = zip::ZipArchive::new(std::io::Cursor::new(buf)) else { continue };
        let inner_names: std::collections::HashSet<String> = inner.file_names().map(str::to_string).collect();
        still_missing.retain(|(_, rel)| !inner_names.contains(rel));
        if still_missing.is_empty() {
            break;
        }
    }
    still_missing.into_iter().map(|(p, _)| p).collect()
}

fn has_valid_mods_toml(zip: &mut zip::ZipArchive<std::io::BufReader<std::fs::File>>, name: &str) -> bool {
    use std::io::Read;
    let Ok(mut entry) = zip.by_name(name) else {
        return false;
    };
    let mut text = String::new();
    if entry.read_to_string(&mut text).is_err() {
        return false;
    }
    let trimmed = text.trim();
    !trimmed.is_empty() && (trimmed.contains("modLoader") || trimmed.contains("[[mods]]"))
}

fn has_sinytra_connector(mods_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(mods_dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let low = name.to_ascii_lowercase();
        if !low.ends_with(".jar") || (!low.contains("connector") && !low.contains("sinytra")) {
            continue;
        }
        let Ok(file) = std::fs::File::open(&path) else { continue };
        let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::new(file)) else { continue };
        if let Ok(mut entry) = zip.by_name("META-INF/mods.toml") {
            let mut text = String::new();
            if std::io::Read::read_to_string(&mut entry, &mut text).is_ok() {
                let low_toml = text.to_ascii_lowercase();
                if low_toml.contains("connectormod") || low_toml.contains("sinytra") {
                    return true;
                }
            }
        }
        if zip.by_name("META-INF/neoforge.mods.toml").is_ok() {
            return true;
        }
    }
    false
}

/// Whether a jar cannot load on `loader` at all: a Fabric/Quilt-only mod
/// in a Forge/NeoForge build (unless Sinytra Connector is installed), a
/// broken archive, or a declared ModLauncher service provider that is missing.
#[allow(dead_code)]
pub fn incompatible(jar: &Path, loader: crate::loader::Loader) -> bool {
    incompatible_ex(jar, loader, false)
}

pub fn incompatible_ex(jar: &Path, loader: crate::loader::Loader, allow_fabric: bool) -> bool {
    use crate::loader::Loader;
    let Ok(file) = std::fs::File::open(jar) else { return false };
    let Ok(mut zip) = zip::ZipArchive::new(std::io::BufReader::new(file)) else {
        return true; // not a zip: every loader dies on it
    };
    let valid_forge_toml = has_valid_mods_toml(&mut zip, "META-INF/mods.toml");
    let valid_neo_toml = has_valid_mods_toml(&mut zip, "META-INF/neoforge.mods.toml");
    let fabric = zip.by_name("fabric.mod.json").is_ok() || zip.by_name("quilt.mod.json").is_ok();
    drop(zip);
    let wrong_loader = match loader {
        Loader::Forge => fabric && !valid_forge_toml && !allow_fabric,
        Loader::NeoForge => fabric && !valid_forge_toml && !valid_neo_toml && !allow_fabric,
        _ => false,
    };
    wrong_loader || (matches!(loader, Loader::Forge | Loader::NeoForge) && !missing_providers(jar).is_empty())
}

/// Disables (renames to `.disabled`) jars that would stop the game.
/// Returns their file names.
/// Forge/NeoForge ask every mod's update URL at start and then show
/// «update available» for Forge and the mods. A pack pins exact versions
/// on purpose — updating one mod by hand breaks it — so in pack builds the
/// check is switched off (`config/fml.toml: versionCheck = false`): no
/// misleading prompt and ~100 fewer HTTP requests while the game loads.
/// Only this one key is touched; everything else in the file stays.
pub fn quiet_version_check(instance: &Path) {
    let path = instance.join("config").join("fml.toml");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    if let Some(new) = with_version_check_off(&text) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&path, new);
    }
}

/// `fml.toml` text with `versionCheck = false`; None when already so.
fn with_version_check_off(text: &str) -> Option<String> {
    let mut found = false;
    let mut changed = false;
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let key = line.trim_start();
        if key.starts_with("versionCheck") && key[12..].trim_start().starts_with('=') {
            found = true;
            let value = key.split_once('=').map(|(_, v)| v.trim()).unwrap_or("");
            if !value.starts_with("false") {
                let indent = &line[..line.len() - key.len()];
                out.push(format!("{indent}versionCheck = false"));
                changed = true;
                continue;
            }
        }
        out.push(line.to_string());
    }
    if !found {
        // Top-level key: it must come before any [table] header.
        out.insert(0, "versionCheck = false".to_string());
        changed = true;
    }
    changed.then(|| out.join("
") + "
")
}

pub fn preflight_mods(mods_dir: &Path, loader: crate::loader::Loader) -> Vec<String> {
    let mut off = Vec::new();
    let Ok(entries) = std::fs::read_dir(mods_dir) else { return off };
    let allow_fabric = matches!(loader, crate::loader::Loader::Forge | crate::loader::Loader::NeoForge)
        && has_sinytra_connector(mods_dir);
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()).map(str::to_string) else { continue };
        if !name.to_lowercase().ends_with(".jar") || !path.is_file() {
            continue;
        }
        if incompatible_ex(&path, loader, allow_fabric)
            && std::fs::rename(&path, mods_dir.join(format!("{name}.disabled"))).is_ok()
        {
            off.push(name);
        }
    }
    off
}

/// Classifies a non-zero game exit log into `(title, hint, can_repair)`.
pub fn diagnose_crash_text(text: &str, exit_code: Option<i32>, ran_for: Duration) -> (String, String, bool) {
    let low = text.to_ascii_lowercase();
    if low.contains("outofmemoryerror")
        || low.contains("could not reserve enough space")
        || low.contains("paging file is too small")
        || low.contains("unable to allocate")
    {
        return (
            "Не хватило оперативной памяти".into(),
            "Увеличь или уменьши выделенную ОЗУ (4–6 ГБ) в Настройках и закрой тяжёлые программы.".into(),
            false,
        );
    }
    if low.contains("invalid maximum heap size")
        || low.contains("could not create the java virtual machine")
        || low.contains("unsupportedclassversionerror")
        || low.contains("has been compiled by a more recent version of the java runtime")
    {
        return (
            "Неподходящая версия или разрядность Java".into(),
            "Нажми «Починить версию» — лаунчер скачает 64-битную Java нужной версии.".into(),
            true,
        );
    }
    if low.contains("could not find or load main class")
        || low.contains("java.lang.module.findexception")
        || low.contains("resolutionexception")
        || low.contains("layerinstantiationexception")
        || low.contains("noclassdeffounderror")
        || low.contains("zipexception")
        || low.contains("error in opening zip file")
    {
        return (
            "Повреждены или отсутствуют файлы версии/библиотеки".into(),
            "Нажми «Починить версию» — лаунчер докачает недостающие библиотеки и загрузчик.".into(),
            true,
        );
    }
    if low.contains("glfw error")
        || low.contains("pixel format not accelerated")
        || low.contains("nvoglv64")
        || low.contains("atio6axx")
        || low.contains("ig75icd")
    {
        return (
            "Ошибка видеодрайвера OpenGL".into(),
            "Обнови драйвер видеокарты (NVIDIA / AMD / Intel) и попробуй запустить снова.".into(),
            false,
        );
    }
    if low.contains("missing or unsupported mandatory dependencies")
        || low.contains("missing required dependencies")
        || low.contains("requires mod")
    {
        let detail = text
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| {
                let llow = l.to_ascii_lowercase();
                !l.is_empty()
                    && (llow.contains("missing or unsupported mandatory dependencies")
                        || llow.contains("missing required dependencies")
                        || llow.contains("requires mod"))
            })
            .map(|l| crate::views::truncate(l, 150))
            .unwrap_or_else(|| {
                "Не все обязательные моды-зависимости скачаны. Попробуй «Докачать» или проверь лог.".into()
            });
        return (
            "Не хватает зависимостей модов".into(),
            detail,
            false,
        );
    }
    let detail = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| {
            !l.is_empty()
                && (l.contains("Caused by:")
                    || l.contains("ModLoadingException")
                    || l.contains("Missing or unsupported mandatory dependencies")
                    || l.contains("MixinApplyError")
                    || l.contains("Failed to complete lifecycle event")
                    || l.contains("Exception:"))
        })
        .map(|l| crate::views::truncate(l, 150))
        .unwrap_or_default();

    let code_str = exit_code.map(|c| format!("код {c}")).unwrap_or_else(|| "аварийный выход".into());
    if !detail.is_empty() {
        return (
            format!("Игра вылетела ({code_str})"),
            detail,
            false,
        );
    }
    if ran_for < Duration::from_secs(15) {
        (
            format!("Игра сразу вылетела ({code_str})"),
            "Открой лог игры, чтобы увидеть точную ошибку.".into(),
            true,
        )
    } else {
        (
            format!("Игра завершилась с ошибкой ({code_str})"),
            "Проверь лог игры на наличие конфликта модов.".into(),
            false,
        )
    }
}

fn diagnose_crash(log_path: &Path, _instance: &Path, exit_code: Option<i32>, ran_for: Duration) -> crate::shared::CrashInfo {
    let text = std::fs::read_to_string(log_path).unwrap_or_default();
    let tail = if text.len() > 256 * 1024 {
        let mut idx = text.len() - 256 * 1024;
        while !text.is_char_boundary(idx) && idx < text.len() {
            idx += 1;
        }
        &text[idx..]
    } else {
        text.as_str()
    };
    let (title, hint, can_repair) = diagnose_crash_text(tail, exit_code, ran_for);
    crate::shared::CrashInfo {
        title,
        hint,
        log_path: log_path.to_path_buf(),
        can_repair,
    }
}

/// When ModLauncher dies with `Provider ... not found`, the jar that carries
/// that provider is broken or from another loader — disable it automatically
/// so the next Играть has a chance to boot.
fn heal_broken_mod(shared: Arc<Shared>, log_path: &Path, mods_dir: &Path) {
    use std::io::BufRead;
    let Ok(file) = std::fs::File::open(log_path) else {
        return;
    };
    let mut provider = String::new();
    // map_while stops at the first read error instead of spinning on it.
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        if let Some(idx) = line.find("Provider ") {
            let rest = &line[idx + 9..];
            if let Some(end) = rest.find(" not found") {
                provider = rest[..end].to_string();
                break;
            }
        }
    }
    if provider.is_empty() {
        // «Mod candidate X.jar contains a corrupt or misconfigured toml»
        if let Ok(text) = std::fs::read_to_string(log_path) {
            if let Some(idx) = text.find("Mod candidate ") {
                let rest = &text[idx + 14..];
                if let Some(end) = rest.find(" contains a corrupt") {
                    let jar = crate::mods::sanitize(rest[..end].trim());
                    if !jar.is_empty()
                        && mods_dir.join(&jar).is_file()
                        && std::fs::rename(mods_dir.join(&jar), mods_dir.join(format!("{jar}.disabled"))).is_ok()
                    {
                        shared.push_game(format!("[Madrid] Мод {jar} повреждён или не для этого загрузчика — он отключён. Нажми «Играть» снова."));
                    }
                }
            }
        }
        return;
    }
    let needle = provider.replace('.', "/");
    let mut culprit = String::new();
    if let Ok(entries) = std::fs::read_dir(mods_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() || !path.extension().map(|e| e == "jar").unwrap_or(false) {
                continue;
            }
            if !missing_providers(&path).is_empty() {
                culprit = path.file_name().and_then(|s| s.to_str()).unwrap_or_default().to_string();
                break;
            }
            if let Ok(f) = std::fs::File::open(&path) {
                if let Ok(mut zip) = zip::ZipArchive::new(f) {
                    for i in 0..zip.len() {
                        if let Ok(name) = zip.by_index(i).map(|e| e.name().to_string()) {
                            if name.starts_with(&needle) {
                                culprit = path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or_default()
                                    .to_string();
                                break;
                            }
                        }
                    }
                }
            }
            if !culprit.is_empty() {
                break;
            }
        }
    }
    if culprit.is_empty() {
        return;
    }
    let from = mods_dir.join(&culprit);
    let to = mods_dir.join(format!("{culprit}.disabled"));
    if std::fs::rename(&from, &to).is_ok() {
        shared.push_game(format!(
            "[Madrid] Сборка не запускалась из-за битого мода {culprit} — он отключён. Нажми «Играть» снова."
        ));
        shared.log(
            crate::shared::LogKind::Warn,
            format!("Самолечение: отключён битый мод {culprit}"),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "отдельная MADRID_DEV_DATA и свежая установка 1.20.1 в MADRID_GAME"]
    fn live_vanilla_start_and_stop() {
        assert_eq!(std::env::var("MADRID_SECOND_INSTANCE").as_deref(), Ok("1"));
        let data = PathBuf::from(std::env::var_os("MADRID_DEV_DATA").unwrap());
        assert!(data.is_absolute() && config::data_dir().starts_with(&data));
        let cfg = Config {
            game_dir: std::env::var("MADRID_GAME").unwrap(),
            active_profile: format!("qa-vanilla-{}", std::process::id()),
            nickname: "Тест_Игрок".into(),
            loader: "vanilla".into(),
            memory_mb: 1024,
            ..Default::default()
        };
        assert!(cfg.game_dir().is_absolute() && cfg.instance_dir().starts_with(&data));
        let shared = crate::app::new_shared(cfg.clone());
        let instance = cfg.instance_dir();
        std::fs::create_dir_all(&instance).unwrap();
        crate::mods::mark_pack_pending(&instance).unwrap();
        let err = launch(&shared, &cfg, "1.20.1", None).unwrap_err();
        assert!(err.to_string().contains("не полностью") && !shared.is_game_running());
        std::fs::remove_file(instance.join(crate::mods::PACK_PENDING)).unwrap();
        assert!(ready_to_launch(&cfg, "1.20.1"));
        launch(&shared, &cfg, "1.20.1", None).expect("запуск Java");
        let start = std::time::Instant::now();
        let mut loaded = false;
        while shared.is_game_running() && start.elapsed().as_secs() < 100 {
            let log = shared.game_log_tail(300).join("\n");
            if log.contains("Created:") && log.contains("atlas") {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(300));
        }
        let stopped = stop(&shared);
        assert!(loaded && stopped, "Игра не дошла до загрузки текстур");
        assert!(!shared.is_game_running());
    }

    #[test]
    fn ignore_list_gets_the_shared_vanilla_jar() {
        let arg = "-DignoreList=bootstraplauncher,securejarhandler,forge-,1.20.1-forge-47.4.20.jar".to_string();
        assert_eq!(
            fix_ignore_list(arg, "1.20.1.jar"),
            "-DignoreList=bootstraplauncher,securejarhandler,forge-,1.20.1-forge-47.4.20.jar,1.20.1.jar"
        );
        let same = "-DignoreList=a,1.21.1.jar".to_string();
        assert_eq!(fix_ignore_list(same.clone(), "1.21.1.jar"), same);
        assert_eq!(fix_ignore_list("-Xmx4G".into(), "1.20.1.jar"), "-Xmx4G");
    }

    #[test]
    fn legacy_connect_splits_host_and_port() {
        assert_eq!(split_host_port("192.168.1.5:25565"), ("192.168.1.5", "25565"));
        assert_eq!(split_host_port("play.example.com"), ("play.example.com", "25565"));
        assert_eq!(split_host_port("[::1]:25570"), ("::1", "25570"));
    }

    fn make_fabric(path: &Path) {
        use std::io::Write;
        let f = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(f);
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"{}").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn version_check_is_switched_off_only_once() {
        let pack = "#Early window
earlyWindowControl = true
	versionCheck = true
[section]
x = 1
";
        let fixed = with_version_check_off(pack).unwrap();
        assert!(fixed.contains("	versionCheck = false"));
        assert!(fixed.contains("earlyWindowControl = true") && fixed.contains("[section]"));
        assert_eq!(with_version_check_off(&fixed), None);
        let created = with_version_check_off("").unwrap();
        assert_eq!(created, "versionCheck = false
");
    }

    #[test]
    fn jar_with_missing_provider_is_caught() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("madrid-preflight-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str, with_class: bool| {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            let mut zip = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(SERVICE_FILES[0], opts).unwrap();
            zip.write_all(b"toni.missingmodschecker.NeoBootstrap
").unwrap();
            if with_class {
                zip.start_file("toni/missingmodschecker/NeoBootstrap.class", opts).unwrap();
                zip.write_all(b"x").unwrap();
            }
            zip.finish().unwrap();
        };
        make("broken.jar", false);
        make("fine.jar", true);
        make_fabric(&dir.join("sodium-fabric.jar"));
        make_fabric(&dir.join("lib.jar"));
        let mut off = preflight_mods(&dir, crate::loader::Loader::Forge);
        off.sort();
        assert_eq!(off, vec!["broken.jar".to_string(), "lib.jar".to_string(), "sodium-fabric.jar".to_string()]);
        // A Fabric build keeps Fabric mods.
        std::fs::rename(dir.join("lib.jar.disabled"), dir.join("lib.jar")).unwrap();
        assert!(preflight_mods(&dir, crate::loader::Loader::Fabric).is_empty());
        assert!(dir.join("broken.jar.disabled").exists());
        assert!(dir.join("fine.jar").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_flags_skip_pretouch() {
        let f = client_flags(8192);
        assert!(!f.iter().any(|x| x == "-XX:+AlwaysPreTouch"));
        assert!(f.iter().any(|x| x == "-XX:+UseG1GC"));
    }

    #[test]
    fn mc_release_handles_all_loader_ids() {
        assert_eq!(mc_release("1.20.1-forge-47.4.10"), (1, 20));
        assert_eq!(mc_release("fabric-loader-0.15.3-1.20.1"), (1, 20));
        assert_eq!(mc_release("quilt-loader-0.20.0-1.21.1"), (1, 21));
        assert_eq!(mc_release("neoforge-21.1.77"), (1, 21));
        assert_eq!(mc_release("26.3"), (26, 3));
        assert_eq!(mc_release("1.19.4"), (1, 19));
    }

    /// Starts the installed Madrid Forge build and waits until Forge has
    /// built its module layers (where «Modules minecraft and _1._20._1
    /// export package …» used to kill it), then stops the game.
    /// `cargo test live_forge -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_forge_boots_past_module_layer() {
        let mut cfg = crate::config::load();
        cfg.active_profile = "default".into();
        let shared = crate::app::new_shared(cfg.clone());
        let id = "1.20.1-forge-47.4.28";
        launch(&shared, &cfg, id, None).expect("launch");
        let t = std::time::Instant::now();
        let mut verdict = None;
        while t.elapsed() < Duration::from_secs(240) {
            std::thread::sleep(Duration::from_millis(500));
            let tail = shared.game_log_tail(400).join("
");
            if tail.contains("ResolutionException") || tail.contains("export package") {
                verdict = Some(false);
                break;
            }
            let full = std::env::var("MADRID_FULL_BOOT").is_ok();
            if tail.contains("Launching target") && !full {
                verdict = Some(true);
                break;
            }
            if full && (tail.contains("Sound engine started") || tail.contains("OpenAL initialized")) {
                verdict = Some(true);
                break;
            }
            if full && (tail.contains("Crash report saved") || tail.contains("---- Minecraft Crash Report")) {
                verdict = Some(false);
                break;
            }
            if !shared.is_game_running() {
                break;
            }
        }
        let tail = shared.game_log_tail(30).join("
");
        stop(&shared);
        println!("verdict {verdict:?} after {:?}
{tail}", t.elapsed());
        assert_eq!(verdict, Some(true));
    }

    /// What «Играть» does end to end: start, catch missing dependencies,
    /// fetch them, start again — until the game reaches its main menu.
    /// `cargo test live_e2e -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_e2e_madrid_reaches_menu() {
        let mut cfg = crate::config::load();
        cfg.active_profile = "default".into();
        let shared = crate::app::new_shared(cfg.clone());
        let id = "1.20.1-forge-47.4.28";
        let spec = crate::loader::Spec::new("1.20.1", crate::loader::Loader::Forge, "");
        for attempt in 1..=4 {
            launch(&shared, &cfg, id, None).expect("launch");
            let t = std::time::Instant::now();
            let mut outcome = "timeout";
            while t.elapsed() < Duration::from_secs(240) {
                std::thread::sleep(Duration::from_millis(500));
                let missing = shared.missing_mods.lock().unwrap().clone();
                if let Some((ids, pairs, at)) = missing {
                    if at.elapsed() > Duration::from_millis(1500) {
                        stop(&shared);
                        std::thread::sleep(Duration::from_secs(2));
                        println!("attempt {attempt}: missing {ids:?}");
                        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
                        let res = crate::net::rt().block_on(crate::deps::fetch_missing(
                            &crate::net::client(), &cfg, &ids, &pairs, &spec, &cfg.mods_dir(), &cancel, &mut |_| {},
                        ));
                        println!("  fetched {res:?}");
                        outcome = "missing";
                        break;
                    }
                }
                let tail = shared.game_log_tail(300).join("
");
                if tail.contains("Sound engine started") {
                    outcome = "menu";
                    break;
                }
                if !shared.is_game_running() {
                    outcome = "exited";
                    break;
                }
            }
            println!("attempt {attempt}: {outcome} after {:?}", t.elapsed());
            if outcome == "menu" {
                stop(&shared);
                return;
            }
            if outcome != "missing" {
                stop(&shared);
                std::thread::sleep(Duration::from_secs(2));
                let tail = shared.game_log_tail(40).join("
");
                println!("{tail}");
                if outcome == "exited" {
                    // The launcher's self-healing runs on exit code 1.
                    std::thread::sleep(Duration::from_secs(2));
                    continue;
                }
                panic!("game did not reach the menu");
            }
        }
        panic!("no menu after 4 attempts");
    }

    fn write_test_zip(path: &Path, entry: &str, body: &[u8]) {
        use std::io::Write;
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        z.start_file(entry, zip::write::SimpleFileOptions::default()).unwrap();
        z.write_all(body).unwrap();
        z.finish().unwrap();
    }

    #[test]
    fn version_ready_and_classpath_catch_corrupt_jars_and_duplicates() {
        let game = std::env::temp_dir().join(format!("sad-vready-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&game);
        std::fs::create_dir_all(game.join("versions/1.20.1")).unwrap();
        std::fs::create_dir_all(game.join("versions/1.20.1-forge-47.4.28")).unwrap();

        let parent_json = r#"{
            "id": "1.20.1",
            "mainClass": "net.minecraft.client.main.Main",
            "libraries": [
                {"name": "org.ow2.asm:asm:9.5", "downloads": {"artifact": {"path": "org/ow2/asm/asm/9.5/asm-9.5.jar", "url": "https://x"}}}
            ]
        }"#;
        let child_json = r#"{
            "id": "1.20.1-forge-47.4.28",
            "inheritsFrom": "1.20.1",
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "arguments": {"jvm": ["-p", "${library_directory}/cpw/mods/bootstraplauncher/1.1.2/bootstraplauncher-1.1.2.jar"], "game": []},
            "libraries": [
                {"name": "org.ow2.asm:asm:9.7", "downloads": {"artifact": {"path": "org/ow2/asm/asm/9.7/asm-9.7.jar", "url": "https://x"}}},
                {"name": "cpw.mods:bootstraplauncher:1.1.2", "downloads": {"artifact": {"path": "cpw/mods/bootstraplauncher/1.1.2/bootstraplauncher-1.1.2.jar", "url": "https://x"}}}
            ]
        }"#;
        std::fs::write(game.join("versions/1.20.1/1.20.1.json"), parent_json).unwrap();
        std::fs::write(game.join("versions/1.20.1-forge-47.4.28/1.20.1-forge-47.4.28.json"), child_json).unwrap();

        let client_jar = game.join("versions/1.20.1/1.20.1.jar");
        let asm_old = game.join("libraries/org/ow2/asm/asm/9.5/asm-9.5.jar");
        let asm_new = game.join("libraries/org/ow2/asm/asm/9.7/asm-9.7.jar");
        let boot = game.join("libraries/cpw/mods/bootstraplauncher/1.1.2/bootstraplauncher-1.1.2.jar");
        for p in [&client_jar, &asm_old, &asm_new, &boot] {
            write_test_zip(p, "META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\n");
        }

        assert!(super::version_ready(&game, "1.20.1-forge-47.4.28"));
        let resolved = super::resolve(&game, "1.20.1-forge-47.4.28").unwrap();
        let cp = super::classpath(&resolved, &game).unwrap();
        assert!(cp.contains("asm-9.7.jar"));
        assert!(!cp.contains("asm-9.5.jar"));

        // Corrupt a library with HTML -> must fail readiness.
        std::fs::write(&asm_new, b"<html>502 Bad Gateway</html>").unwrap();
        assert!(!super::version_ready(&game, "1.20.1-forge-47.4.28"));

        // Restore jar, remove module-path jar -> must still fail readiness.
        write_test_zip(&asm_new, "META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\n");
        std::fs::remove_file(&boot).unwrap();
        assert!(!super::version_ready(&game, "1.20.1-forge-47.4.28"));
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn effective_memory_mb_respects_pack_and_host_limits() {
        assert_eq!(super::effective_memory_mb(4096, 6144, Some(2048)), 1536);
        assert_eq!(super::effective_memory_mb(4096, u32::MAX, Some(u32::MAX)), 32768);
        assert_eq!(super::initial_heap_mb(1024), 512);
        assert_eq!(super::initial_heap_mb(3072), 768);
        assert_eq!(super::initial_heap_mb(8192), 1024);
        assert_eq!(super::effective_memory_mb(4096, 6144, Some(16384)), 6144);
        assert_eq!(super::effective_memory_mb(4096, 6144, Some(8192)), 5120);
        assert_eq!(super::effective_memory_mb(4096, 6144, Some(4096)), 2048);
        assert_eq!(super::effective_memory_mb(8192, 4096, Some(16384)), 8192);
        assert_eq!(super::effective_memory_mb(4096, 6144, None), 6144);
    }

    #[test]
    fn diagnose_crash_text_classifies_failures() {
        let (t1, _, r1) = super::diagnose_crash_text("java.lang.OutOfMemoryError: Java heap space", Some(1), Duration::from_secs(20));
        assert!(t1.contains("памяти") && !r1);

        let (t2, _, r2) = super::diagnose_crash_text("Missing or unsupported mandatory dependencies: create", Some(1), Duration::from_secs(18));
        assert!(t2.contains("модов") && !r2);

        let (t3, _, r3) = super::diagnose_crash_text("", Some(-1073740791), Duration::from_secs(2));
        assert!(t3.contains("вылетела") && r3);

        let (t4, _, r4) = super::diagnose_crash_text("GLFW error 65542: WGL: The driver does not appear to support OpenGL", Some(1), Duration::from_secs(5));
        assert!(t4.contains("OpenGL") && !r4);

        let (t5, _, r5) = super::diagnose_crash_text("Error: Invalid maximum heap size: -Xmx4096M", Some(1), Duration::from_secs(1));
        assert!(t5.contains("Java") && r5);

        let (t6, _, r6) = super::diagnose_crash_text("java.util.zip.ZipException: error in opening zip file", Some(1), Duration::from_secs(2));
        assert!(r6, "expected can_repair=true for ZipException, got title={t6}");
    }

    #[test]
    fn sinytra_connector_and_multirelease_providers_are_respected() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("sad-sinytra-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Multi-release service provider must NOT be treated as missing.
        let mr_jar = dir.join("multirel.jar");
        {
            let f = std::fs::File::create(&mr_jar).unwrap();
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("META-INF/services/cpw.mods.modlauncher.api.IModLocator", opts).unwrap();
            z.write_all(b"com.example.MyLocator\n").unwrap();
            z.start_file("META-INF/versions/17/com/example/MyLocator.class", opts).unwrap();
            z.write_all(b"class").unwrap();
            z.finish().unwrap();
        }
        assert!(super::missing_providers(&mr_jar).is_empty());

        // Broken HTML disguised as jar must be flagged incompatible.
        let html_jar = dir.join("corrupt.jar");
        std::fs::write(&html_jar, b"<html>not a jar</html>").unwrap();
        assert!(super::incompatible(&html_jar, crate::loader::Loader::NeoForge));

        // With Sinytra Connector present, Forgified Fabric API is kept!
        write_test_zip(&dir.join("Connector-1.0.0.jar"), "META-INF/neoforge.mods.toml", b"modLoader=\"javafml\"\n[[mods]]\n");
        make_fabric(&dir.join("forgified-fabric-api-0.92.jar"));
        let disabled = super::preflight_mods(&dir, crate::loader::Loader::NeoForge);
        assert!(!disabled.contains(&"forgified-fabric-api-0.92.jar".to_string()));
        assert!(disabled.contains(&"corrupt.jar".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_parent_with_loader_child_keeps_natives_and_classpath() {
        let game = std::env::temp_dir().join(format!("sad-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&game);
        std::fs::create_dir_all(game.join("versions/1.12.2")).unwrap();
        std::fs::create_dir_all(game.join("versions/1.12.2-forge")).unwrap();

        let parent = r#"{"id":"1.12.2","mainClass":"net.minecraft.client.main.Main","minecraftArguments":"--username ${auth_player_name}","libraries":[]}"#;
        let child = r#"{"id":"1.12.2-forge","inheritsFrom":"1.12.2","mainClass":"net.minecraft.launchwrapper.Launch","arguments":{"jvm":["-Dfml.ignorePatchDiscrepancies=true"],"game":[]},"libraries":[]}"#;
        std::fs::write(game.join("versions/1.12.2/1.12.2.json"), parent).unwrap();
        std::fs::write(game.join("versions/1.12.2-forge/1.12.2-forge.json"), child).unwrap();
        write_test_zip(&game.join("versions/1.12.2/1.12.2.jar"), "META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\n");

        let resolved = super::resolve(&game, "1.12.2-forge").unwrap();
        let mut cfg = Config::default();
        cfg.game_dir = game.display().to_string();
        let shared = crate::app::new_shared(cfg.clone());
        let (args, _) = super::build_args(&shared, &cfg, &resolved, None).unwrap();
        assert!(args.iter().any(|a| a.starts_with("-Djava.library.path=")));
        assert!(args.iter().any(|a| a == "-cp"));
        assert!(args.iter().any(|a| a.starts_with("-Dminecraft.api.session.host=http://127.0.0.1:")));
        assert!(args.iter().any(|a| a.starts_with("-Dminecraft.api.services.host=http://127.0.0.1:")));
        assert!(args.iter().any(|a| a.starts_with("-Dminecraft.api.discovery.host=http://127.0.0.1:")));
        let _ = std::fs::remove_dir_all(&game);
    }
}
