//! Minecraft: version manifest, installation pipeline, and offline UUID.
//! Launching lives in `launch.rs`.

use crate::config::{self, Config};
use crate::loader::{Loader, Spec};
use crate::shared::{LogKind, Shared};
use anyhow::{anyhow, bail, Context, Result};

use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::Semaphore;

pub const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
pub const RESOURCES: &str = "https://resources.download.minecraft.net";
pub const LIBRARIES: &str = "https://libraries.minecraft.net";
pub const FORGE_PROMOS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
pub const FORGE_MAVEN: &str = "https://maven.minecraftforge.net/net/minecraftforge/forge";

pub fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!(
            "MinecraftLauncherMadrid/{} (Windows)",
            config::VERSION
        ))
        // No total timeout: big jars on slow links must finish. A stalled
        // read is what we cut off.
        .connect_timeout(std::time::Duration::from_secs(12))
        .read_timeout(std::time::Duration::from_secs(40))
        .build()
        .context("HTTP-клиент не создался")
}

// ---------------------------------------------------------------- manifest

#[derive(Clone, Serialize, Deserialize)]
pub struct Latest {
    pub release: String,
    pub snapshot: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct VersionSummary {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub url: String,
    #[serde(rename = "releaseTime")]
    pub release_time: String,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub latest: Latest,
    pub versions: Vec<VersionSummary>,
}

fn manifest_cache() -> PathBuf {
    let mut p = config::data_dir();
    p.push("meta");
    p.push("manifest.json");
    p
}

pub fn cached_manifest() -> Option<Manifest> {
    let text = std::fs::read_to_string(manifest_cache()).ok()?;
    serde_json::from_str(&text).ok()
}

pub async fn fetch_manifest(client: &reqwest::Client) -> Result<Manifest> {
    let manifest: Manifest = client
        .get(MANIFEST_URL)
        .send()
        .await
        .context("Манифест Mojang недоступен")?
        .error_for_status()?
        .json()
        .await
        .context("Манифест Mojang не читается")?;
    if let Ok(text) = serde_json::to_string(&manifest) {
        let _ = std::fs::write(manifest_cache(), text);
    }
    Ok(manifest)
}

pub fn spawn_manifest(shared: Arc<Shared>) {
    if shared.versions_loading.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::Builder::new()
        .name("mc-manifest".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build();
            let result = match rt {
                Ok(rt) => rt.block_on(async {
                    let client = http_client()?;
                    fetch_manifest(&client).await
                }),
                Err(e) => Err(anyhow!("{e}")),
            };
            match result {
                Ok(m) => {
                    let count = m.versions.len();
                    if let Ok(mut guard) = shared.versions.lock() {
                        *guard = m.versions;
                    }
                    if let Ok(mut err) = shared.versions_error.lock() {
                        err.clear();
                    }
                    shared.log(
                        LogKind::Info,
                        format!("Манифест Minecraft: {count} версий"),
                    );
                }
                Err(e) => {
                    if let Some(m) = cached_manifest() {
                        if let Ok(mut guard) = shared.versions.lock() {
                            *guard = m.versions;
                        }
                        shared.log(LogKind::Warn, "Манифест взят из кэша");
                    } else if let Ok(mut err) = shared.versions_error.lock() {
                        *err = e.to_string();
                    }
                }
            }
            shared.versions_loading.store(false, Ordering::SeqCst);
        })
        .ok();
}

// ---------------------------------------------------------------- installed

#[derive(Clone, Serialize)]
pub struct InstalledVersion {
    pub id: String,
    pub loader: String,
    pub mc: String,
    /// Exact loader build (Forge 47.4.28, Fabric 0.15.3); empty for vanilla.
    pub loader_version: String,
    pub size: u64,
    pub has_jar: bool,
    /// Vanilla folder installed solely as a parent for a modloader version.
    pub base_only: bool,
}

#[derive(Clone, Serialize, Deserialize, Default)]
pub struct Marker {
    pub loader: String,
    pub mc: String,
    #[serde(default)]
    pub loader_version: String,
    pub installed_at: String,
}

pub fn read_marker(game: &Path, id: &str) -> Option<Marker> {
    std::fs::read_to_string(game.join("versions").join(id).join("madrid.json"))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
}

/// Loader, release and loader build of a version folder: the madrid.json
/// marker wins, the folder name is the fallback.
pub fn describe_version(game: &Path, id: &str) -> (Loader, String, String) {
    let parsed = crate::loader::parse_version_id(id);
    match read_marker(game, id) {
        Some(m) if !m.mc.is_empty() => {
            let loader = Loader::parse(&m.loader);
            let lv = if m.loader_version.is_empty() && loader == parsed.0 {
                parsed.2
            } else {
                m.loader_version
            };
            (loader, m.mc, lv)
        }
        _ => parsed,
    }
}

pub fn installed_versions(cfg: &Config) -> Vec<InstalledVersion> {
    let game = cfg.game_dir();
    let dir = game.join("versions");
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return out;
    };
    let mut raw: Vec<(InstalledVersion, bool)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(id) = path.file_name().and_then(|s| s.to_str()).map(String::from) else {
            continue;
        };
        let json = path.join(format!("{id}.json"));
        if !json.exists() {
            continue;
        }
        let has_marker = read_marker(&game, &id).is_some();
        let (loader, mc, loader_version) = describe_version(&game, &id);
        let jar = path.join(format!("{id}.jar"));
        let has_jar = jar.exists();
        let mut size = std::fs::metadata(&json).map(|m| m.len()).unwrap_or(0);
        if let Ok(m) = std::fs::metadata(&jar) {
            size += m.len();
        }
        raw.push((
            InstalledVersion {
                id,
                loader: loader.id().to_string(),
                mc,
                loader_version,
                size,
                has_jar,
                base_only: false,
            },
            has_marker,
        ));
    }
    let modded_mcs: std::collections::HashSet<String> = raw
        .iter()
        .filter(|(v, _)| v.loader != "vanilla" && !v.mc.is_empty())
        .map(|(v, _)| v.mc.clone())
        .collect();
    for (mut v, has_marker) in raw {
        v.base_only = v.loader == "vanilla" && !has_marker && modded_mcs.contains(&v.mc);
        out.push(v);
    }
    out.sort_by(|a, b| b.mc.cmp(&a.mc).then(b.id.cmp(&a.id)));
    out
}

/// The installed list in the loader module's terms.
pub fn as_installed(list: &[InstalledVersion]) -> Vec<crate::loader::Installed> {
    list.iter()
        .map(|v| crate::loader::Installed {
            id: v.id.clone(),
            mc: v.mc.clone(),
            loader: Loader::parse(&v.loader),
            version: v.loader_version.clone(),
        })
        .collect()
}

// ---------------------------------------------------------------- version json

#[derive(Clone, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct VersionJson {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub main_class: String,
    pub minecraft_arguments: Option<String>,
    pub arguments: Option<Arguments>,
    pub libraries: Vec<Library>,
    pub asset_index: Option<AssetIndexRef>,
    pub assets: Option<String>,
    pub downloads: Option<Downloads>,
    pub java_version: Option<JavaVersion>,
    pub inherits_from: Option<String>,
    pub jar: Option<String>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Arguments {
    pub game: Vec<ArgItem>,
    pub jvm: Vec<ArgItem>,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum ArgItem {
    Plain(String),
    Conditional {
        #[serde(default)]
        rules: Vec<Rule>,
        value: serde_json::Value,
    },
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Rule {
    pub action: String,
    pub os: Option<OsRule>,
    pub features: Option<HashMap<String, bool>>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct OsRule {
    pub name: Option<String>,
    pub arch: Option<String>,
    pub version: Option<String>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Library {
    pub name: String,
    pub url: Option<String>,
    pub rules: Vec<Rule>,
    pub downloads: Option<LibDownloads>,
    pub natives: Option<HashMap<String, String>>,
    pub extract: Option<Extract>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct LibDownloads {
    pub artifact: Option<Artifact>,
    pub classifiers: Option<HashMap<String, Artifact>>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Artifact {
    pub path: Option<String>,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub url: String,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Extract {
    pub exclude: Vec<String>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct Downloads {
    pub client: Option<Artifact>,
    pub server: Option<Artifact>,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct AssetIndexRef {
    pub id: String,
    pub sha1: Option<String>,
    pub size: Option<u64>,
    pub total_size: Option<u64>,
    pub url: String,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct JavaVersion {
    pub component: String,
    pub major_version: u32,
}

#[derive(Clone, Deserialize, Default)]
pub struct AssetIndex {
    pub objects: HashMap<String, AssetObject>,
    #[serde(default, rename = "virtual")]
    pub virtual_: bool,
    #[serde(default)]
    pub map_to_resources: bool,
}

#[derive(Clone, Deserialize, Default)]
#[serde(default)]
pub struct AssetObject {
    pub hash: String,
    pub size: u64,
}

pub fn rules_allow(rules: &[Rule]) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut allow = false;
    for rule in rules {
        if !rule_matches(rule) {
            continue;
        }
        allow = rule.action == "allow";
    }
    allow
}

fn rule_matches(rule: &Rule) -> bool {
    if let Some(os) = &rule.os {
        if let Some(name) = &os.name {
            if name != crate::platform::MOJANG_OS {
                return false;
            }
        }
        if let Some(arch) = &os.arch {
            if arch != crate::platform::MOJANG_ARCH {
                return false;
            }
        }
        if os.version.is_some() {
            return false;
        }
    }
    if let Some(features) = &rule.features {
        for wanted in features.values() {
            if *wanted {
                return false;
            }
        }
    }
    true
}

/// Check both ends of a cached JAR without parsing thousands of entries.
pub fn is_valid_zip_file(path: &Path) -> bool {
    use std::io::{Seek, SeekFrom};
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    if !matches!(&magic, b"PK\x03\x04" | b"PK\x07\x08") {
        return false;
    }
    let mut end = [0; 22];
    if f.seek(SeekFrom::End(-22)).is_err() || f.read_exact(&mut end).is_err() {
        return false;
    }
    if &end[..4] == b"PK\x05\x06" && end[20..] == [0, 0] {
        return end[10..12] != [0, 0];
    }
    // Commented ZIPs have a variable-length trailer.
    zip_has_files(f)
}

/// Full ZIP central-directory check for critical downloaded archives.
pub fn is_valid_zip_archive(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0; 4];
    f.read_exact(&mut magic).is_ok() && matches!(&magic, b"PK\x03\x04" | b"PK\x07\x08") && zip_has_files(f)
}

fn zip_has_files(f: File) -> bool {
    zip::ZipArchive::new(std::io::BufReader::new(f))
        .is_ok_and(|archive| archive.file_names().any(|name| !name.ends_with('/')))
}

fn expects_zip_magic(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(ext.to_ascii_lowercase().as_str(), "jar" | "zip" | "mrpack" | "pack")
}

/// Parses Maven coordinates `group:artifact:version[:classifier][@ext]` into a relative path.
pub fn maven_path(name: &str) -> Option<String> {
    let (coord, ext) = name.split_once('@').unwrap_or((name, "jar"));
    let ext = if ext.trim().is_empty() { "jar" } else { ext.trim() };
    let parts: Vec<&str> = coord.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let (group, artifact, version) = (parts[0], parts[1], parts[2]);
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        return None;
    }
    let classifier = parts
        .get(3)
        .filter(|c| !c.is_empty())
        .map(|c| format!("-{c}"))
        .unwrap_or_default();
    Some(format!(
        "{}/{}/{}/{}-{}{}.{}",
        group.replace('.', "/"),
        artifact,
        version,
        artifact,
        version,
        classifier,
        ext
    ))
}

/// Identity key `(group, artifact, classifier)` without version/extension for
/// deduplicating loader vs vanilla libraries (loader wins on version conflicts).
pub fn maven_coord_key(name: &str) -> Option<(String, String, String)> {
    let (coord, _) = name.split_once('@').unwrap_or((name, "jar"));
    let parts: Vec<&str> = coord.split(':').collect();
    if parts.len() < 3 || parts[0].is_empty() || parts[1].is_empty() {
        return None;
    }
    Some((
        parts[0].to_string(),
        parts[1].to_string(),
        parts.get(3).copied().unwrap_or("").to_string(),
    ))
}

pub fn ensure_layout(game: &Path) {
    for sub in ["versions", "libraries", "assets/indexes", "assets/objects", "mods"] {
        let _ = std::fs::create_dir_all(game.join(sub));
    }
}

pub fn offline_uuid(name: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{name}").as_bytes());
    let mut d = hasher.finalize();
    d[6] = (d[6] & 0x0f) | 0x30;
    d[8] = (d[8] & 0x3f) | 0x80;
    let h: Vec<String> = d.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        h[0..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..16].concat()
    )
}

// ---------------------------------------------------------------- install

#[derive(Clone)]
pub enum InstallEvent {
    Stage(String),
    Progress {
        done: u64,
        total: u64,
        label: String,
    },
    Done {
        version: String,
    },
    Error(String),
}

/// Installs everything a build needs: the vanilla release, a Java that
/// can run it (downloaded when missing) and the loader the build asks for.
/// Idempotent — files already on disk are skipped.
pub async fn install<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    cfg: &Config,
    spec: &Spec,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<String> {
    let game = cfg.game_dir();
    ensure_layout(&game);
    let mc = spec.mc.trim();
    if mc.is_empty() {
        bail!("Не указана версия Minecraft");
    }
    let is_base = spec.loader != Loader::Vanilla;
    let version = install_vanilla(client, &game, mc, is_base, cancel, on).await?;

    // Assets (hundreds of MB, network-bound) and Java + the loader (the
    // Forge installer is ~30 s of CPU) do not depend on each other: they
    // run side by side. Before, the loader started only after the last
    // asset, so the end of every install was half a minute of waiting.
    let funnel = std::sync::Mutex::new(Funnel {
        on,
        assets_live: true,
        side: String::new(),
        side_stage: None,
    });
    let assets = async {
        let mut emit = |ev: InstallEvent| {
            if let Ok(mut f) = funnel.lock() {
                f.from_assets(ev)
            }
        };
        let r = install_assets(client, &game, &version, cancel, &mut emit).await;
        if let Ok(mut f) = funnel.lock() {
            f.assets_done();
        }
        r
    };
    let loader = async {
        let mut emit = |ev: InstallEvent| {
            if let Ok(mut f) = funnel.lock() {
                f.from_loader(ev)
            }
        };
        let java =
            ensure_java(client, cfg, java_major_for(&version), spec.loader, cancel, &mut emit).await?;
        let pair = match spec.loader {
            Loader::Vanilla => (mc.to_string(), String::new()),
            Loader::Forge => {
                install_forge(client, &game, mc, &spec.version, &java, cancel, &mut emit).await?
            }
            Loader::NeoForge => {
                install_neoforge(client, &game, mc, &spec.version, &java, cancel, &mut emit).await?
            }
            Loader::Fabric | Loader::Quilt => {
                install_meta_loader(client, &game, spec, cancel, &mut emit).await?
            }
        };
        Ok::<_, anyhow::Error>(pair)
    };
    let ((), (final_id, loader_version)) = tokio::try_join!(assets, loader)?;
    drop(funnel);

    let marker = Marker {
        loader: spec.loader.id().to_string(),
        mc: mc.to_string(),
        loader_version,
        installed_at: crate::util::now_stamp(),
    };
    let final_dir = game.join("versions").join(&final_id);
    std::fs::create_dir_all(&final_dir)?;
    if let Ok(text) = serde_json::to_string_pretty(&marker) {
        let _ = std::fs::write(final_dir.join("madrid.json"), text);
    }

    on(InstallEvent::Done {
        version: final_id.clone(),
    });
    Ok(final_id)
}

async fn install_vanilla<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    mc: &str,
    is_base: bool,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<VersionJson> {
    let stage = if is_base {
        format!("База {mc}")
    } else {
        format!("Minecraft {mc}")
    };
    on(InstallEvent::Stage(stage));
    let version_dir = game.join("versions").join(mc);
    std::fs::create_dir_all(&version_dir)?;
    let json_path = version_dir.join(format!("{mc}.json"));
    let cached = std::fs::read_to_string(&json_path)
        .ok()
        .filter(|t| serde_json::from_str::<VersionJson>(t).is_ok());
    let text = match cached {
        Some(t) => t,
        None => {
            let url = version_url(client, mc).await?;
            let text = client
                .get(&url)
                .send()
                .await
                .context("Файл версии недоступен")?
                .error_for_status()?
                .text()
                .await?;
            write_atomic(&json_path, text.as_bytes())?;
            text
        }
    };
    let version: VersionJson = serde_json::from_str(&text).context("Файл версии не читается")?;

    if let Some(dl) = version.downloads.as_ref().and_then(|d| d.client.as_ref()) {
        let jar = version_dir.join(format!("{mc}.jar"));
        if !is_valid_zip_file(&jar) {
            let _ = std::fs::remove_file(&jar);
            let dl_label = if is_base {
                format!("Базовый клиент {mc}")
            } else {
                "Клиент Minecraft".to_string()
            };
            on(InstallEvent::Stage(dl_label.clone()));
            let mut report = |done: u64, total: u64| {
                on(InstallEvent::Progress {
                    done,
                    total,
                    label: format!("{dl_label} · {}", crate::util::human_bytes(done)),
                })
            };
            download_file_progress(client, &dl.url, &jar, Some(cancel), &mut report).await?;
        }
    }

    install_libraries(client, game, &version, mc, cancel, on).await?;
    Ok(version)
}

/// Merges events of the two parallel branches of [`install`] into one
/// progress line: while assets download they own the bar, and the
/// loader branch shows as a short «+ Forge» tail of the label.
struct Funnel<'a, F> {
    on: &'a mut F,
    assets_live: bool,
    /// Short name of what the loader branch is doing («Forge», «Java»).
    side: String,
    /// Its last full stage text, replayed once the assets are done.
    side_stage: Option<String>,
}

impl<F: FnMut(InstallEvent) + Send> Funnel<'_, F> {
    fn from_assets(&mut self, ev: InstallEvent) {
        match ev {
            InstallEvent::Progress { done, total, label } if !self.side.is_empty() => {
                (self.on)(InstallEvent::Progress {
                    done,
                    total,
                    label: format!("{label} + {}", self.side),
                })
            }
            other => (self.on)(other),
        }
    }

    fn from_loader(&mut self, ev: InstallEvent) {
        if !self.assets_live {
            (self.on)(ev);
            return;
        }
        if let InstallEvent::Stage(s) = &ev {
            let short = short_stage(s);
            // «Установщик загрузчика работает» keeps the «Forge» it follows.
            if short != "загрузчик" || self.side.is_empty() {
                self.side = short;
            }
            self.side_stage = Some(s.clone());
        }
        // Loader progress (Java, libraries) stays in the background while
        // the asset bar runs; errors and the rest are not produced here.
    }

    fn assets_done(&mut self) {
        self.assets_live = false;
        if let Some(stage) = self.side_stage.take() {
            if !self.side.is_empty() {
                (self.on)(InstallEvent::Stage(stage));
            }
        }
    }
}

/// «Установщик Forge 1.20.1-47.4.28» → «Forge»: fits next to the asset count.
fn short_stage(stage: &str) -> String {
    if stage.contains("уже установлен") {
        return String::new();
    }
    for name in ["NeoForge", "Forge", "Fabric", "Quilt", "Java"] {
        if stage.contains(name) {
            return name.to_string();
        }
    }
    if stage.contains("загрузчик") {
        return "загрузчик".into();
    }
    String::new()
}

/// A Java the build can run on; Temurin is downloaded when none fits.
async fn ensure_java<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    cfg: &Config,
    required: u32,
    loader: Loader,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<crate::java::JavaInfo> {
    if let Some(j) = crate::java::pick_fitting(&cfg.java_path, required, loader) {
        return Ok(j);
    }
    on(InstallEvent::Stage(format!("Java {required} — скачиваю сам")));
    // Some majors have no Windows build any more (Java 16): the next LTS
    // the loader accepts runs the same game.
    let mut majors = vec![required];
    for lts in [17u32, 21, 25] {
        if lts > required && crate::loader::java_fits(lts, required, loader) {
            majors.push(lts);
            break;
        }
    }
    let mut last_err = None;
    for major in majors {
        let mut forward = |ev: crate::java::JavaEvent| {
            if let crate::java::JavaEvent::Progress { done, total } = ev {
                on(InstallEvent::Progress {
                    done,
                    total,
                    label: format!("Java {major} · {}", crate::util::human_bytes(done)),
                });
            }
        };
        match crate::java::download_runtime(client, major, cancel, &mut forward).await {
            Ok(_) => {
                last_err = None;
                break;
            }
            Err(e) if e.to_string().contains("Отменено") => return Err(e),
            Err(e) => last_err = Some(e),
        }
    }
    if let Some(e) = last_err {
        return Err(e);
    }
    crate::java::pick_fitting(&cfg.java_path, required, loader)
        .ok_or_else(|| anyhow!("Java {required} не нашлась после загрузки"))
}

async fn version_url(client: &reqwest::Client, id: &str) -> Result<String> {
    if let Some(m) = cached_manifest() {
        if let Some(v) = m.versions.iter().find(|v| v.id == id) {
            return Ok(v.url.clone());
        }
    }
    // Cache may predate a new release — ask Mojang directly.
    let manifest = fetch_manifest(client).await?;
    manifest
        .versions
        .iter()
        .find(|v| v.id == id)
        .map(|v| v.url.clone())
        .ok_or_else(|| anyhow!("Версия {id} не найдена в манифесте"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------- forge

/// Latest Forge build for a Minecraft release, via the official promotions list.
pub async fn forge_build(client: &reqwest::Client, mc: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Promos {
        promos: HashMap<String, String>,
    }
    let p: Promos = client
        .get(FORGE_PROMOS)
        .send()
        .await
        .context("Список сборок Forge недоступен")?
        .error_for_status()?
        .json()
        .await
        .context("Список сборок Forge не читается")?;
    let rec = format!("{mc}-recommended");
    let lat = format!("{mc}-latest");
    if let Some(b) = p.promos.get(&rec) {
        return Ok(b.clone());
    }
    if let Some(b) = p.promos.get(&lat) {
        return Ok(b.clone());
    }
    bail!("Для {mc} нет сборки Forge");
}

/// Cache path for a loader installer jar.
pub fn installer_path(name: &str) -> PathBuf {
    config::data_dir().join("meta").join("forge").join(name)
}

/// Downloads the first installer URL that answers with a valid jar; cached between runs.
async fn fetch_installer(
    client: &reqwest::Client,
    name: &str,
    urls: &[String],
) -> Result<PathBuf> {
    let dest = installer_path(name);
    if is_valid_zip_file(&dest) && std::fs::metadata(&dest).map(|m| m.len() > 1000).unwrap_or(false) {
        return Ok(dest);
    }
    let _ = std::fs::remove_file(&dest);
    let mut last = None;
    for url in urls {
        match download_file(client, url, &dest, None).await {
            Ok(()) if is_valid_zip_file(&dest) => return Ok(dest),
            Ok(()) => {
                let _ = std::fs::remove_file(&dest);
                last = Some(anyhow!("Установщик {name} скачался повреждённым"));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("нет адреса")))
        .with_context(|| format!("Установщик {name} не скачался"))
}

/// The official Forge installer for an exact build (shared with the server).
pub async fn forge_installer(client: &reqwest::Client, mc: &str, build: &str) -> Result<PathBuf> {
    fetch_installer(
        client,
        &format!("forge-{mc}-{build}-installer.jar"),
        &[
            format!("{FORGE_MAVEN}/{mc}-{build}/forge-{mc}-{build}-installer.jar"),
            format!("{FORGE_MAVEN}/{mc}-{build}-{mc}/forge-{mc}-{build}-{mc}-installer.jar"),
        ],
    )
    .await
}

fn ensure_launcher_profiles(game: &Path) {
    let path = game.join("launcher_profiles.json");
    if !path.exists() {
        let _ = std::fs::write(path, "{\"profiles\":{}}");
    }
}

/// Version folder already holding this loader build, if any.
fn find_installed_id(game: &Path, loader: Loader, mc: &str, version: &str) -> Option<String> {
    let entries = std::fs::read_dir(game.join("versions")).ok()?;
    entries.flatten().find_map(|e| {
        let id = e.file_name().into_string().ok()?;
        if !e.path().join(format!("{id}.json")).exists() {
            return None;
        }
        let (l, m, v) = describe_version(game, &id);
        (l == loader && m == mc && v == version).then_some(id)
    })
}

fn version_dirs(game: &Path) -> std::collections::HashSet<String> {
    std::fs::read_dir(game.join("versions"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

async fn ensure_version_libs<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    id: &str,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<()> {
    let text = std::fs::read_to_string(game.join("versions").join(id).join(format!("{id}.json")))?;
    let version: VersionJson = serde_json::from_str(&text).context("Профиль загрузчика не читается")?;
    install_libraries(client, game, &version, id, cancel, on).await
}

/// Installs the Forge client by driving the official installer headless
/// (`--installClient`). Legacy installers (≤ 1.12.2) are unpacked by hand.
async fn install_forge<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    mc: &str,
    version: &str,
    java: &crate::java::JavaInfo,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<(String, String)> {
    let build = if version.is_empty() {
        forge_build(client, mc).await?
    } else {
        version.to_string()
    };
    let expected = format!("{mc}-forge-{build}");
    let existing = find_installed_id(game, Loader::Forge, mc, &build).or_else(|| {
        game.join("versions")
            .join(&expected)
            .join(format!("{expected}.json"))
            .exists()
            .then(|| expected.clone())
    });
    if let Some(id) = existing {
        if crate::launch::version_ready(game, &id) {
            on(InstallEvent::Stage(format!("Forge {build} уже установлен")));
            return Ok((id, build));
        }
        on(InstallEvent::Stage(format!("Докачиваю файлы Forge {build}")));
        let _ = ensure_version_libs(client, game, &id, cancel, on).await;
        if crate::launch::version_ready(game, &id) {
            return Ok((id, build));
        }
        // Broken/incomplete Forge processor outputs — remove json and rerun installer cleanly.
        let _ = std::fs::remove_file(game.join("versions").join(&id).join(format!("{id}.json")));
    }
    on(InstallEvent::Stage(format!("Установщик Forge {mc}-{build}")));
    let installer = forge_installer(client, mc, &build).await?;
    let id = run_installer(client, game, &installer, java, &["--installClient"], &expected, cancel, on).await?;
    if !crate::launch::version_ready(game, &id) {
        ensure_version_libs(client, game, &id, cancel, on).await?;
    }
    Ok((id, build))
}

/// NeoForge: its own maven; MC 1.20.1 builds live under the `forge` artifact.
async fn install_neoforge<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    mc: &str,
    version: &str,
    java: &crate::java::JavaInfo,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<(String, String)> {
    const NEO: &str = "https://maven.neoforged.net/releases/net/neoforged";
    let legacy = crate::loader::neoforge_prefix(mc).is_none();
    let v = if version.is_empty() {
        neoforge_latest(client, mc).await?
    } else {
        version.to_string()
    };
    if let Some(id) = find_installed_id(game, Loader::NeoForge, mc, &v) {
        if crate::launch::version_ready(game, &id) {
            on(InstallEvent::Stage(format!("NeoForge {v} уже установлен")));
            return Ok((id, v));
        }
        on(InstallEvent::Stage(format!("Докачиваю файлы NeoForge {v}")));
        let _ = ensure_version_libs(client, game, &id, cancel, on).await;
        if crate::launch::version_ready(game, &id) {
            return Ok((id, v));
        }
        let _ = std::fs::remove_file(game.join("versions").join(&id).join(format!("{id}.json")));
    }
    let (name, url, expected) = if legacy {
        (
            format!("neoforge-{mc}-{v}-installer.jar"),
            format!("{NEO}/forge/{mc}-{v}/forge-{mc}-{v}-installer.jar"),
            format!("{mc}-forge-{v}"),
        )
    } else {
        (
            format!("neoforge-{v}-installer.jar"),
            format!("{NEO}/neoforge/{v}/neoforge-{v}-installer.jar"),
            format!("neoforge-{v}"),
        )
    };
    on(InstallEvent::Stage(format!("Установщик NeoForge {v}")));
    let installer = fetch_installer(client, &name, &[url]).await?;
    let id = run_installer(
        client,
        game,
        &installer,
        java,
        &["--install-client", "--installClient"],
        &expected,
        cancel,
        on,
    )
    .await?;
    if !crate::launch::version_ready(game, &id) {
        ensure_version_libs(client, game, &id, cancel, on).await?;
    }
    Ok((id, v))
}

async fn neoforge_latest(client: &reqwest::Client, mc: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Versions {
        versions: Vec<String>,
    }
    let api = "https://maven.neoforged.net/api/maven/versions/releases/net/neoforged";
    let (url, prefix, strip) = match crate::loader::neoforge_prefix(mc) {
        Some(p) => (format!("{api}/neoforge"), p, String::new()),
        None => (format!("{api}/forge"), format!("{mc}-"), format!("{mc}-")),
    };
    let list: Versions = client
        .get(url)
        .send()
        .await
        .context("NeoForge не отвечает")?
        .error_for_status()?
        .json()
        .await
        .context("Список NeoForge не читается")?;
    let matching: Vec<&String> = list.versions.iter().filter(|v| v.starts_with(&prefix)).collect();
    let best = matching
        .iter()
        .rev()
        .find(|v| !v.contains("beta") && !v.contains("alpha"))
        .or_else(|| matching.last())
        .ok_or_else(|| anyhow!("Для {mc} нет сборки NeoForge"))?;
    Ok(best.strip_prefix(strip.as_str()).unwrap_or(best).to_string())
}

/// Runs a Forge-family installer headless and returns the version id it
/// created. Tries each CLI flag spelling until one succeeds.
#[allow(clippy::too_many_arguments)]
async fn run_installer<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    installer: &Path,
    java: &crate::java::JavaInfo,
    flags: &[&str],
    expected: &str,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<String> {
    if let Some(id) = legacy_forge_install(game, installer)? {
        let text = std::fs::read_to_string(game.join("versions").join(&id).join(format!("{id}.json")))?;
        let version: VersionJson = serde_json::from_str(&text).context("Профиль Forge не читается")?;
        install_libraries(client, game, &version, &id, cancel, on).await?;
        let _ = std::fs::remove_file(installer);
        return Ok(id);
    }

    ensure_launcher_profiles(game);
    let before = version_dirs(game);
    // The installer fetches its libraries one by one (~10 s for Forge
    // 1.20.1); here they arrive in parallel first, and with everything on
    // disk it runs `--offline`, skipping its network checks too.
    let offline = prefetch_installer_libraries(client, game, installer, cancel, on).await;
    on(InstallEvent::Stage("Установщик загрузчика работает (до пары минут)…".into()));
    let mut last_log = String::new();
    let mut attempts: Vec<(&str, bool)> = Vec::new();
    for flag in flags {
        if offline {
            attempts.push((flag, true));
        }
        attempts.push((flag, false));
    }
    for (flag, offline) in attempts {
        if cancel.load(Ordering::Relaxed) {
            bail!("Отменено");
        }
        let java_path = java.path.clone();
        let mut args = vec![
            "-jar".to_string(),
            installer.display().to_string(),
            flag.to_string(),
            game.display().to_string(),
        ];
        if offline {
            args.push("--offline".into());
        }
        let out = tokio::task::spawn_blocking(move || crate::java::run_logged(&java_path, &args))
            .await
            .context("Установщик прервался")??;
        if !out.status.success() {
            last_log = out.log;
            continue;
        }
        let after = version_dirs(game);
        let created = after
            .difference(&before)
            .find(|id| game.join("versions").join(id).join(format!("{id}.json")).exists())
            .cloned();
        let id = match created {
            Some(id) => id,
            None if game.join("versions").join(expected).join(format!("{expected}.json")).exists() => {
                expected.to_string()
            }
            None => bail!("Установщик не создал профиль версии"),
        };
        // The installer jar is re-downloadable — keep the disk lean.
        let _ = std::fs::remove_file(installer);
        return Ok(id);
    }
    let tail: Vec<&str> = last_log.lines().filter(|l| !l.trim().is_empty()).collect();
    let tail = tail.iter().rev().take(6).rev().cloned().collect::<Vec<_>>();
    bail!("Установщик загрузчика завершился ошибкой:\n{}", tail.join("\n"))
}

/// Libraries named by a Forge/NeoForge installer (its install profile and
/// the version json inside) that are not on disk yet, as (url, dest).
/// Entries with an empty url live inside the installer jar itself.
fn installer_library_jobs(game: &Path, installer: &Path) -> Result<Vec<(String, PathBuf)>> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Libs {
        libraries: Vec<Library>,
        json: Option<String>,
    }
    let mut zip = zip::ZipArchive::new(File::open(installer)?).context("Установщик битый")?;
    let mut read = |name: &str| -> Option<Libs> {
        let mut entry = zip.by_name(name.trim_start_matches('/')).ok()?;
        let mut text = String::new();
        entry.read_to_string(&mut text).ok()?;
        serde_json::from_str(&text).ok()
    };
    let profile = read("install_profile.json").ok_or_else(|| anyhow!("Нет install_profile.json"))?;
    let inner = read(profile.json.as_deref().unwrap_or("version.json")).unwrap_or_default();
    let mut jobs = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for lib in profile.libraries.iter().chain(inner.libraries.iter()) {
        if !rules_allow(&lib.rules) {
            continue;
        }
        let Some(art) = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref()) else {
            continue;
        };
        let (Some(path), false) = (art.path.as_ref(), art.url.is_empty()) else {
            continue;
        };
        if !art.url.starts_with("https://") || path.contains("..") {
            continue;
        }
        let dest = game.join("libraries").join(path);
        if is_valid_zip_file(&dest) || !seen.insert(dest.clone()) {
            continue;
        }
        let _ = std::fs::remove_file(&dest);
        jobs.push((art.url.clone(), dest));
    }
    Ok(jobs)
}

/// Downloads the installer's libraries in parallel. True when every one
/// is on disk afterwards (then the installer can run offline).
async fn prefetch_installer_libraries<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    installer: &Path,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> bool {
    let jobs = match installer_library_jobs(game, installer) {
        Ok(j) => j,
        Err(_) => return false,
    };
    let total = jobs.len() as u64;
    if total == 0 {
        return true;
    }
    on(InstallEvent::Stage(format!("Библиотеки загрузчика · {total}")));
    let sem = Arc::new(Semaphore::new(32));
    let mut set = tokio::task::JoinSet::new();
    for (url, dest) in jobs {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        let client = client.clone();
        let Ok(permit) = sem.clone().acquire_owned().await else {
            return false;
        };
        set.spawn(async move {
            let _permit = permit;
            download_file(&client, &url, &dest, None).await.is_ok()
        });
    }
    let (mut done, mut all_ok) = (0u64, true);
    while let Some(res) = set.join_next().await {
        done += 1;
        all_ok &= res.unwrap_or(false);
        on(InstallEvent::Progress {
            done,
            total,
            label: format!("Библиотеки загрузчика · {done}/{total}"),
        });
    }
    all_ok
}

/// Pre-1.13 Forge installers carry the whole version JSON inside
/// install_profile.json; unpack it and the universal jar directly.
fn legacy_forge_install(game: &Path, installer: &Path) -> Result<Option<String>> {
    let file = File::open(installer)?;
    let mut zip = zip::ZipArchive::new(file).context("Установщик Forge битый")?;
    let profile: serde_json::Value = {
        let Ok(mut entry) = zip.by_name("install_profile.json") else {
            return Ok(None);
        };
        let mut text = String::new();
        entry.read_to_string(&mut text)?;
        serde_json::from_str(&text).context("install_profile.json не читается")?
    };
    let Some(info) = profile.get("versionInfo") else {
        return Ok(None);
    };
    let id = info
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("В профиле Forge нет id"))?
        .to_string();
    let dir = game.join("versions").join(&id);
    std::fs::create_dir_all(&dir)?;
    write_atomic(&dir.join(format!("{id}.json")), serde_json::to_string_pretty(info)?.as_bytes())?;
    let install = profile.get("install");
    let coords = install.and_then(|i| i.get("path")).and_then(|v| v.as_str());
    let inner = install.and_then(|i| i.get("filePath")).and_then(|v| v.as_str());
    if let (Some(coords), Some(inner)) = (coords, inner) {
        if let Some(rel) = maven_path(coords) {
            let dest = game.join("libraries").join(rel);
            if !dest.exists() {
                let mut entry = zip.by_name(inner).context("В установщике нет universal-jar")?;
                let mut buf = Vec::with_capacity(entry.size() as usize);
                entry.read_to_end(&mut buf)?;
                write_atomic(&dest, &buf)?;
            }
        }
    }
    Ok(Some(id))
}

/// Fabric and Quilt publish ready launcher profiles on their meta servers.
async fn install_meta_loader<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    spec: &Spec,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<(String, String)> {
    let (meta, prefix) = match spec.loader {
        Loader::Quilt => ("https://meta.quiltmc.org/v3", "quilt-loader"),
        _ => ("https://meta.fabricmc.net/v2", "fabric-loader"),
    };
    let label = spec.loader.label();
    let mc = spec.mc.as_str();
    let lv = if spec.version.is_empty() {
        #[derive(Deserialize)]
        struct Entry {
            loader: LoaderRef,
        }
        #[derive(Deserialize)]
        struct LoaderRef {
            version: String,
            #[serde(default)]
            stable: Option<bool>,
        }
        let list: Vec<Entry> = client
            .get(format!("{meta}/versions/loader/{mc}"))
            .send()
            .await
            .with_context(|| format!("{label} не отвечает"))?
            .error_for_status()?
            .json()
            .await
            .with_context(|| format!("Список {label} не читается"))?;
        list.iter()
            .find(|e| e.loader.stable.unwrap_or(true))
            .or_else(|| list.first())
            .map(|e| e.loader.version.clone())
            .ok_or_else(|| anyhow!("{label} не поддерживает Minecraft {mc}"))?
    } else {
        spec.version.clone()
    };
    on(InstallEvent::Stage(format!("{label} {lv}")));
    let guess = format!("{prefix}-{lv}-{mc}");
    let guess_path = game.join("versions").join(&guess).join(format!("{guess}.json"));
    let text = match std::fs::read_to_string(&guess_path) {
        Ok(t) => t,
        Err(_) => client
            .get(format!("{meta}/versions/loader/{mc}/{lv}/profile/json"))
            .send()
            .await
            .with_context(|| format!("{label} не отвечает"))?
            .error_for_status()
            .with_context(|| format!("{label} {lv} не поддерживает Minecraft {mc}"))?
            .text()
            .await?,
    };
    let version: VersionJson = serde_json::from_str(&text)
        .with_context(|| format!("Профиль {label} не читается"))?;
    let id = if version.id.is_empty() { guess } else { version.id.clone() };
    write_atomic(
        &game.join("versions").join(&id).join(format!("{id}.json")),
        text.as_bytes(),
    )?;
    install_libraries(client, game, &version, &id, cancel, on).await?;
    Ok((id, lv))
}

// Server files: eula accepted, offline mode on, our port, no GUI surprises.
pub fn prepare_server_dir(server: &Path, port: u16) {
    let _ = std::fs::create_dir_all(server.join("mods"));
    let _ = std::fs::write(server.join("eula.txt"), "# accepted by Sad Launcher\neula=true\n");
    // autosave every 20 s (in ticks): a sudden power cut loses seconds, not the world
    let props = format!(
        "# managed by Sad Launcher\nonline-mode=false\nserver-port={port}\nquery.port={port}\nmotd=Madrid · localhost\nwhite-list=false\nspawn-protection=0\nview-distance=8\nmax-players=20\nautosave-interval=400\nsync-chunk-writes=true\n"
    );
    let path = server.join("server.properties");
    if !path.exists() {
        let _ = std::fs::write(path, props);
    }
}

/// Patches the two lines we own in server.properties, leaving the rest untouched.
pub fn patch_server_props(server: &Path, port: u16) {
    let path = server.join("server.properties");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let line = if line.starts_with("server-port=") || line.starts_with("query.port=") {
            let key = line.split('=').next().unwrap_or("server-port");
            format!("{key}={port}")
        } else if line.starts_with("online-mode=") {
            "online-mode=false".to_string()
        } else {
            line.to_string()
        };
        out.push_str(&line);
        out.push('\n');
    }
    let _ = std::fs::write(path, out);
}

/// Copies Madrid mod jars from the client mods dir into the server.
pub fn sync_server_mods(server: &Path, client_mods: &Path) -> u32 {
    let dest = server.join("mods");
    let _ = std::fs::create_dir_all(&dest);
    let mut count = 0u32;
    if let Ok(entries) = std::fs::read_dir(client_mods) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !name.to_lowercase().ends_with(".jar") {
                continue;
            }
            let to = dest.join(name);
            let fresh = match (entry.metadata(), std::fs::metadata(&to)) {
                (Ok(a), Ok(b)) => {
                    let a: std::time::SystemTime = a.modified().unwrap_or(std::time::UNIX_EPOCH);
                    let b: std::time::SystemTime = b.modified().unwrap_or(std::time::UNIX_EPOCH);
                    a != b
                }
                (Ok(_), Err(_)) => true,
                _ => false,
            };
            if fresh {
                let _ = std::fs::copy(&path, &to);
            }
            count += 1;
        }
    }
    // Mods switched off in the client are switched off on the server too.
    if let Ok(entries) = std::fs::read_dir(&dest) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.to_lowercase().ends_with(".jar") && client_mods.join(format!("{name}.disabled")).exists() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    count
}


async fn install_libraries<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    version: &VersionJson,
    id: &str,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<()> {
    let natives_dir = game.join("versions").join(id).join("natives");
    std::fs::create_dir_all(&natives_dir)?;

    // Collect every missing or corrupt library file first, then fetch in parallel.
    let mut jobs: Vec<(Vec<String>, PathBuf, String)> = Vec::new();
    let mut natives: Vec<(PathBuf, Option<Extract>)> = Vec::new();
    let mut seen_dest = std::collections::HashSet::new();
    for lib in version.libraries.iter().filter(|l| rules_allow(&l.rules)) {
        let artifact = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref());
        // Skip jars generated locally by the Forge/NeoForge installer (`downloads.artifact.url == ""`),
        // unless `downloads` itself is absent (Fabric/Quilt/legacy Forge Maven artifacts).
        let installer_local = artifact.map(|a| a.url.is_empty()).unwrap_or(false)
            && lib.url.as_deref().map(str::is_empty).unwrap_or(true);
        if !installer_local {
            let rel = artifact
                .and_then(|a| a.path.clone())
                .or_else(|| maven_path(&lib.name));
            if let Some(path) = rel {
                let dest = game.join("libraries").join(&path);
                if seen_dest.insert(dest.clone()) && !is_valid_zip_file(&dest) {
                    let _ = std::fs::remove_file(&dest);
                    let mut urls = Vec::new();
                    if let Some(u) = artifact.map(|a| a.url.trim()).filter(|u| !u.is_empty()) {
                        urls.push(u.to_string());
                    } else if let Some(base) = lib.url.as_ref().map(|b| b.trim()).filter(|b| !b.is_empty()) {
                        urls.push(format!("{}/{}", base.trim_end_matches('/'), path));
                    } else if lib.downloads.is_some() {
                        urls.push(format!("{LIBRARIES}/{path}"));
                    } else {
                        // Legacy/loader Maven coords without explicit URL: try Mojang, Forge, Maven Central.
                        urls.push(format!("{LIBRARIES}/{path}"));
                        urls.push(format!("https://maven.minecraftforge.net/{path}"));
                        urls.push(format!("https://repo1.maven.org/maven2/{path}"));
                    }
                    jobs.push((urls, dest, lib.name.clone()));
                }
            }
        }
        if let Some(template) = lib.natives.as_ref().and_then(|n| n.get(crate::platform::MOJANG_OS)) {
            let key = template.replace("${arch}", "64");
            let art = lib
                .downloads
                .as_ref()
                .and_then(|d| d.classifiers.as_ref())
                .and_then(|c| c.get(&key))
                .cloned();
            let path = art
                .as_ref()
                .and_then(|a| a.path.clone())
                .or_else(|| maven_path(&format!("{}:{key}", lib.name)))
                .unwrap_or_default();
            if !path.is_empty() {
                let dest = game.join("libraries").join(&path);
                if seen_dest.insert(dest.clone()) && !is_valid_zip_file(&dest) {
                    let _ = std::fs::remove_file(&dest);
                    let url = art
                        .map(|a| a.url)
                        .filter(|u| !u.is_empty())
                        .unwrap_or_else(|| format!("{LIBRARIES}/{path}"));
                    jobs.push((vec![url], dest.clone(), format!("{}:{key}", lib.name)));
                }
                natives.push((dest, lib.extract.clone()));
            }
        }
    }

    let total = jobs.len() as u64;
    if total > 0 {
        on(InstallEvent::Stage(format!("Библиотеки · {total}")));
        let sem = Arc::new(Semaphore::new(32));
        let mut set = tokio::task::JoinSet::new();
        for (urls, dest, label) in jobs {
            if cancel.load(Ordering::Relaxed) {
                set.abort_all();
                bail!("Отменено");
            }
            let client = client.clone();
            let permit = sem.clone().acquire_owned().await?;
            set.spawn(async move {
                let _permit = permit;
                let mut last_err = None;
                for url in urls {
                    match download_file(&client, &url, &dest, None).await {
                        Ok(()) => return Ok(()),
                        Err(e) => last_err = Some(e),
                    }
                }
                Err(format!(
                    "{label}: {}",
                    last_err.map(|e| e.to_string()).unwrap_or_else(|| "ошибка загрузки".into())
                ))
            });
        }
        let mut done = 0u64;
        let mut failed: Vec<String> = Vec::new();
        while let Some(res) = set.join_next().await {
            done += 1;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => failed.push(e),
                Err(_) => failed.push("поток загрузки прервался".into()),
            }
            on(InstallEvent::Progress {
                done,
                total,
                label: format!("Библиотеки · {done}/{total}"),
            });
        }
        if !failed.is_empty() {
            let shown: Vec<&str> = failed.iter().take(3).map(|s| s.as_str()).collect();
            bail!(
                "Не скачались библиотеки ({}): {}",
                failed.len(),
                shown.join("; ")
            );
        }
    }
    for (jar, extract) in natives {
        if jar.exists() {
            extract_natives(&jar, &natives_dir, extract.as_ref())
                .with_context(|| format!("Не удалось распаковать нативы {}", jar.display()))?;
        }
    }
    Ok(())
}

fn asset_index_path(game: &Path, index: &AssetIndexRef) -> PathBuf {
    game.join("assets/indexes").join(format!("{}.json", index.id))
}

/// Existing installations stay playable offline. A fresh index is only
/// published when all of its objects have been saved successfully.
pub fn assets_ready(game: &Path, version: &VersionJson) -> bool {
    version.asset_index.as_ref().is_none_or(|index| {
        !index.id.is_empty() && !index.id.contains(['/', '\\', ':'])
            && read_asset_index(&asset_index_path(game, index), index).is_ok()
    })
}

fn read_asset_index(path: &Path, index: &AssetIndexRef) -> Result<AssetIndex> {
    let bytes = std::fs::read(path)?;
    if index.size.is_some_and(|n| n != 0 && n != bytes.len() as u64)
        || index.sha1.as_deref().is_some_and(|sha| {
            !sha.is_empty() && !sha.eq_ignore_ascii_case(&format!("{:x}", sha1::Sha1::digest(&bytes)))
        })
    {
        bail!("Индекс ресурсов скачался не полностью");
    }
    let parsed: AssetIndex = serde_json::from_slice(&bytes).context("Индекс ресурсов не читается")?;
    for (name, object) in &parsed.objects {
        if object.hash.len() != 40 || !object.hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            bail!("Повреждён идентификатор ресурса {name}");
        }
        if (parsed.virtual_ || parsed.map_to_resources)
            && (name.contains(':') || Path::new(name).components().any(|c| !matches!(c, std::path::Component::Normal(_))))
        {
            bail!("Неверное имя ресурса {name}");
        }
    }
    Ok(parsed)
}

async fn install_assets<F: FnMut(InstallEvent) + Send>(
    client: &reqwest::Client,
    game: &Path,
    version: &VersionJson,
    cancel: &std::sync::atomic::AtomicBool,
    on: &mut F,
) -> Result<()> {
    let Some(index_ref) = &version.asset_index else {
        return Ok(());
    };
    if index_ref.id.is_empty() || index_ref.id.contains(['/', '\\', ':']) {
        bail!("Некорректное имя индекса ресурсов");
    }
    let index_path = asset_index_path(game, index_ref);
    let pending = index_path.with_extension("json.pending");
    let (index, publish) = match read_asset_index(&index_path, index_ref) {
        Ok(index) => (index, false),
        Err(_) => {
            if index_path.is_file() {
                std::fs::remove_file(&index_path)?;
            }
            let index = match read_asset_index(&pending, index_ref) {
                Ok(index) => index,
                Err(_) => {
                    on(InstallEvent::Stage("Индекс ресурсов".into()));
                    download_file_progress(client, &index_ref.url, &pending, Some(cancel), &mut |_, _| {}).await?;
                    read_asset_index(&pending, index_ref)?
                }
            };
            (index, true)
        }
    };
    let objects_dir = game.join("assets").join("objects");
    // Several names can share one hash (one file on disk).
    let unique = unique_objects(&index);
    let total = unique.len() as u64;
    on(InstallEvent::Stage(format!("Ресурсы · {total}")));

    // Thousands of tiny files: latency, not bandwidth, is the limit —
    // many requests in flight on pooled connections hide it.
    // 128 in flight measured best (277 → 323 files/s vs 64; 192 adds nothing).
    let mut set = tokio::task::JoinSet::new();
    let plan = asset_plan(&unique, &objects_dir);
    // The bar moves by bytes, not by files: music is a few big files
    // among thousands of tiny ones, and a file counter raced ahead and
    // then crawled.
    let bytes_total: u64 = unique.iter().map(|o| o.size.max(1)).sum();
    let mut bytes_done = bytes_total - plan.iter().map(|p| p.size.max(1)).sum::<u64>();
    let mut done = total - plan.len() as u64;
    let mut last_report = std::time::Instant::now();
    let mut report = |done: u64, bytes_done: u64, on: &mut F| {
        if last_report.elapsed() >= std::time::Duration::from_millis(150) {
            last_report = std::time::Instant::now();
            on(InstallEvent::Progress {
                done: bytes_done,
                total: bytes_total,
                label: format!("Ресурсы · {done}/{total}"),
            });
        }
    };
    // Stop scheduling on a permanent failure, but let in-flight downloads
    // finish so that the next attempt can reuse them.
    let mut remaining = plan.into_iter();
    let mut failure = None;
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("Отменено");
        }
        while failure.is_none() && set.len() < 128 {
            let Some(job) = remaining.next() else { break };
            let client = client.clone();
            set.spawn(async move { download_asset(&client, job).await });
        }
        let result = tokio::select! {
            done = set.join_next() => match done {
                Some(result) => result,
                None => break,
            },
            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => continue,
        };
        match result.context("Загрузка ресурса прервалась").and_then(|r| r) {
            Ok(size) => {
                done += 1;
                bytes_done += size;
                report(done, bytes_done, on);
            }
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    if let Some(error) = failure {
        return Err(error).context("Не удалось скачать ресурсы Minecraft");
    }

    if index.virtual_ || index.map_to_resources {
        let target = if index.map_to_resources {
            game.join("resources")
        } else {
            game.join("assets").join("virtual").join(&index_ref.id)
        };
        for (name, object) in &index.objects {
            let src = objects_dir.join(&object.hash[..2]).join(&object.hash);
            let dst = target.join(name);
            if std::fs::metadata(&dst).is_ok_and(|m| m.is_file() && m.len() == object.size) {
                continue;
            }
            if let Some(parent) = dst.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(src, dst).with_context(|| format!("Не удалось сохранить ресурс {name}"))?;
        }
    }
    if publish {
        std::fs::rename(pending, index_path)?;
    }
    on(InstallEvent::Progress {
        done: bytes_total,
        total: bytes_total,
        label: "Ресурсы готовы".into(),
    });
    Ok(())
}

/// One asset to fetch.
struct AssetJob {
    url: String,
    dest: PathBuf,
    size: u64,
}

async fn download_asset(client: &reqwest::Client, job: AssetJob) -> Result<u64> {
    // asset_plan already rejected this file. The generic cache in
    // download_file would accept any non-empty object without an extension.
    download_checked(client, &job.url, &job.dest, None, &mut |_, _| {}, |tmp| {
        let mut hasher = sha1::Sha1::new();
        let size = std::io::copy(&mut File::open(tmp)?, &mut hasher)?;
        let sha = format!("{:x}", hasher.finalize());
        if (job.size != 0 && size != job.size) || job.dest.file_name() != Some(sha.as_ref()) {
            bail!("Скачан повреждённый ресурс Minecraft");
        }
        Ok(())
    }).await?;
    Ok(job.size.max(1))
}

/// Index objects without duplicate hashes.
fn unique_objects(index: &AssetIndex) -> Vec<AssetObject> {
    let mut seen = std::collections::HashSet::new();
    index
        .objects
        .values()
        .filter(|o| o.hash.len() >= 2 && seen.insert(o.hash.clone()))
        .cloned()
        .collect()
}

/// Missing assets, biggest first. Big files (music, ~1–10 MB) start while
/// thousands of small ones still keep the link busy; the queue ends on
/// tiny files with all slots in flight. Random order used to leave a few
/// big files for the end, where they crawled on two or three connections.
fn asset_plan(objects: &[AssetObject], objects_dir: &Path) -> Vec<AssetJob> {
    let mut plan: Vec<AssetJob> = objects
        .iter()
        .filter_map(|o| {
            let sub = &o.hash[..2];
            let dest = objects_dir.join(sub).join(&o.hash);
            let ok = std::fs::metadata(&dest)
                .map(|m| m.is_file() && (o.size == 0 || m.len() == o.size))
                .unwrap_or(false);
            if ok {
                return None;
            }
            Some(AssetJob {
                url: format!("{RESOURCES}/{sub}/{}", o.hash),
                dest,
                size: o.size,
            })
        })
        .collect();
    plan.sort_by(|a, b| b.size.cmp(&a.size));
    plan
}

pub async fn download_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<()> {
    let want_zip = expects_zip_magic(dest);
    if let Ok(meta) = std::fs::metadata(dest) {
        if meta.len() > 0 && (!want_zip || is_valid_zip_file(dest)) {
            return Ok(());
        }
    }
    download_file_progress(client, url, dest, cancel, &mut |_, _| {}).await
}

/// `name.jar` → `name.jar.part`: unique per target, never shared by two files.
pub fn part_path(dest: &Path) -> PathBuf {
    crate::net::part_path(dest)
}

/// Like [`download_file`], reporting `(done, total)` bytes while it runs —
/// used for the big single files (client jar, pack archive, Java).
pub async fn download_file_progress(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<()> {
    download_checked(client, url, dest, cancel, progress, |_| Ok(())).await
}

pub(crate) async fn download_checked(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: &mut (dyn FnMut(u64, u64) + Send),
    check: impl Fn(&Path) -> Result<()> + Send + Sync,
) -> Result<()> {
    let want_zip = expects_zip_magic(dest);
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        let result = crate::net::fetch_checked(client, url, dest, cancel, progress, |tmp| {
            if want_zip && !is_valid_zip_archive(tmp) {
                bail!("Скачан повреждённый архив (не ZIP/JAR)");
            }
            check(tmp)
        }).await;
        match result {
            Ok(()) => return Ok(()),
            Err(e) => {
                let fatal = e.to_string().contains("Отменено")
                    || e
                        .downcast_ref::<reqwest::Error>()
                        .and_then(|re| re.status())
                        .map(|s| s.is_client_error())
                        .unwrap_or(false);
                if fatal || attempt >= 3 {
                    return Err(e);
                }
                tokio::time::sleep(std::time::Duration::from_millis(500 * attempt as u64)).await;
            }
        }
    }
}

pub fn extract_natives(jar: &Path, dest: &Path, extract: Option<&Extract>) -> Result<()> {
    let file = File::open(jar)?;
    let mut zip = zip::ZipArchive::new(file)?;
    std::fs::create_dir_all(dest)?;
    let excludes = extract.map(|e| e.exclude.clone()).unwrap_or_default();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name().to_string();
        if name.starts_with("META-INF/") {
            continue;
        }
        if excludes.iter().any(|e| name.starts_with(e)) {
            continue;
        }
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        std::fs::write(&out, buf)?;
    }
    Ok(())
}

pub fn java_major_for(version: &VersionJson) -> u32 {
    version
        .java_version
        .as_ref()
        .map(|j| j.major_version)
        .filter(|m| *m > 0)
        .unwrap_or_else(|| crate::java::required_for(&version.id))
}

/// Java major needed by an installed build, read from its version JSON.
pub fn required_java(cfg: &Config, id: &str) -> u32 {
    let path = cfg
        .game_dir()
        .join("versions")
        .join(id)
        .join(format!("{id}.json"));
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(version) = serde_json::from_str::<VersionJson>(&text) {
            if let Some(java) = version.java_version {
                if java.major_version > 0 {
                    return java.major_version;
                }
            }
        }
    }
    let mc = installed_versions(cfg)
        .iter()
        .find(|v| v.id == id)
        .map(|v| v.mc.clone())
        .unwrap_or_else(|| id.to_string());
    crate::java::required_for(&mc)
}

#[cfg(test)]
mod live_tests {
    use super::*;

    fn temp_game(name: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("sad-{name}-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        dir
    }

    fn obj(hash: &str, size: u64) -> AssetObject {
        AssetObject { hash: hash.into(), size }
    }

    #[test]
    fn asset_plan_dedups_and_starts_with_big_files() {
        let mut index = AssetIndex::default();
        index.objects.insert("a".into(), obj("aa11", 10));
        index.objects.insert("b".into(), obj("bb22", 5_000_000));
        index.objects.insert("c".into(), obj("aa11", 10)); // same file twice
        index.objects.insert("d".into(), obj("cc33", 300));
        index.objects.insert("e".into(), obj("x", 1)); // broken hash
        let unique = unique_objects(&index);
        assert_eq!(unique.len(), 3);
        let dir = std::env::temp_dir().join(format!("sad-plan-{}", std::process::id()));
        let plan = asset_plan(&unique, &dir);
        let sizes: Vec<u64> = plan.iter().map(|j| j.size).collect();
        assert_eq!(sizes, vec![5_000_000, 300, 10]);
        assert!(plan[0].url.ends_with("/bb/bb22"));
    }

    #[tokio::test]
    async fn assets_do_not_report_success_for_a_short_cached_file_offline() {
        let game = temp_game("ресурсы офлайн");
        ensure_layout(&game);
        let sha = "a9993e364706816aba3e25717850c26c9cd0d89d"; // abc
        let file = game.join("assets/objects/a9").join(sha);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, b"a").unwrap();
        let index = game.join("assets/indexes/test.json");
        let text = format!(r#"{{"objects":{{"test":{{"hash":"{sha}","size":3}}}}}}"#);
        std::fs::write(&index, &text).unwrap();
        let version = VersionJson {
            asset_index: Some(AssetIndexRef { id: "test".into(), ..Default::default() }),
            ..Default::default()
        };
        // Never contact the real CDN, even if an asset needs repair.
        let client = reqwest::Client::builder()
            .proxy(reqwest::Proxy::all("http://127.0.0.1:0").unwrap())
            .build().unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut ready = false;
        let mut on = |e| {
            if matches!(e, InstallEvent::Progress { label, .. } if label == "Ресурсы готовы") {
                ready = true;
            }
        };
        let result = install_assets(&client, &game, &version, &cancel, &mut on).await;
        assert!(result.is_err(), "Слишком короткий файл приняли за целый");
        assert!(!ready);
        assert!(assets_ready(&game, &version), "Старый индекс доступен офлайн");
        std::fs::write(&file, b"abc").unwrap();
        install_assets(&client, &game, &version, &cancel, &mut |_| {}).await.unwrap();
        assert_eq!(std::fs::read_to_string(index).unwrap(), text);
        std::fs::remove_dir_all(game).unwrap();
    }

    #[tokio::test]
    async fn assets_recover_corrupt_index_and_only_publish_it_after_download() {
        use std::io::Write;
        let game = temp_game("index");
        ensure_layout(&game);
        let index = game.join("assets/indexes/test.json");
        std::fs::write(&index, b"<html>403</html>").unwrap();
        let sha = "a9993e364706816aba3e25717850c26c9cd0d89d";
        let text = format!(r#"{{"objects":{{"test":{{"hash":"{sha}","size":3}}}}}}"#);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let version = VersionJson {
            asset_index: Some(AssetIndexRef {
                id: "test".into(),
                url: format!("http://{}/index", listener.local_addr().unwrap()),
                size: Some(text.len() as u64),
                ..Default::default()
            }),
            ..Default::default()
        };
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            assert!(stream.read(&mut [0u8; 2048]).unwrap() > 0);
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len()).unwrap();
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        // The object cannot be saved because its parent is a file.
        let bucket = game.join("assets/objects/a9");
        std::fs::write(&bucket, b"busy").unwrap();
        let result = install_assets(&client, &game, &version, &cancel, &mut |_| {}).await;
        assert!(result.is_err());
        assert!(!index.exists(), "Нерабочий индекс остался в игре");
        assert!(!assets_ready(&game, &version));
        server.join().unwrap();
        std::fs::remove_file(&bucket).unwrap();
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(bucket.join(sha), b"abc").unwrap();
        // The index server is gone. Resume from the saved copy.
        install_assets(&client, &game, &version, &cancel, &mut |_| {}).await.unwrap();
        assert!(index.is_file());
        assert!(assets_ready(&game, &version));
        std::fs::remove_dir_all(game).unwrap();
    }

    /// Downloads a real Mojang index and samples of different sizes, then
    /// verifies that the repaired files are skipped on the next attempt.
    #[test]
    #[ignore]
    fn live_assets_integrity() {
        let game = temp_game("ресурсы Minecraft");
        ensure_layout(&game);
        crate::net::rt().block_on(async {
            let client = crate::net::client();
            let manifest = client.get(MANIFEST_URL).send().await.unwrap()
                .error_for_status().unwrap().json::<Manifest>().await.unwrap();
            let release = manifest.versions.iter().find(|v| v.id == "1.20.1").unwrap();
            let version = client.get(&release.url).send().await.unwrap()
                .error_for_status().unwrap().json::<VersionJson>().await.unwrap();
            let index_ref = version.asset_index.as_ref().unwrap();
            let path = asset_index_path(&game, index_ref);
            download_file(&client, &index_ref.url, &path, None).await.unwrap();
            let index = read_asset_index(&path, index_ref).unwrap();
            let mut objects = unique_objects(&index);
            objects.sort_by_key(|o| o.size);
            let n = objects.len();
            let sample = [objects[n/4].clone(), objects[n/2].clone(), objects[n-1].clone()];
            let dir = game.join("assets/objects");
            let mut plan = asset_plan(&sample, &dir);
            assert_eq!(plan.len(), 3);
            let broken = &plan[0].dest;
            std::fs::create_dir_all(broken.parent().unwrap()).unwrap();
            std::fs::write(broken, b"<html>403</html>").unwrap();
            for job in plan.drain(..) {
                let expected = job.size;
                let bytes = download_asset(&client, job).await.unwrap();
                assert_eq!(bytes, expected);
                println!("Minecraft 1.20.1: {bytes} байт, SHA-1 совпадает");
            }
            assert!(asset_plan(&sample, &dir).is_empty());
        });
        std::fs::remove_dir_all(game).unwrap();
    }

    #[test]
    fn short_stage_names_the_loader() {
        assert_eq!(short_stage("Установщик Forge 1.20.1-47.4.28"), "Forge");
        assert_eq!(short_stage("Установщик NeoForge 21.1.1"), "NeoForge");
        assert_eq!(short_stage("Java 21 — скачиваю сам"), "Java");
        assert_eq!(short_stage("Forge 47.4.28 уже установлен"), "");
    }

    #[test]
    fn funnel_keeps_one_progress_line_while_assets_run() {
        let mut seen: Vec<String> = Vec::new();
        let mut on = |ev: InstallEvent| match ev {
            InstallEvent::Stage(s) => seen.push(format!("S:{s}")),
            InstallEvent::Progress { label, .. } => seen.push(format!("P:{label}")),
            _ => {}
        };
        let mut f = Funnel { on: &mut on, assets_live: true, side: String::new(), side_stage: None };
        f.from_loader(InstallEvent::Stage("Установщик Forge 1.20.1-47.4.28".into()));
        f.from_loader(InstallEvent::Stage("Установщик загрузчика работает (до пары минут)…".into()));
        f.from_loader(InstallEvent::Progress { done: 1, total: 2, label: "Библиотеки загрузчика · 1/2".into() });
        f.from_assets(InstallEvent::Progress { done: 1, total: 9, label: "Ресурсы · 1/9".into() });
        f.assets_done();
        f.from_loader(InstallEvent::Stage("после".into()));
        assert_eq!(
            seen,
            vec![
                "P:Ресурсы · 1/9 + Forge".to_string(),
                "S:Установщик загрузчика работает (до пары минут)…".to_string(),
                "S:после".to_string(),
            ]
        );
    }

    /// Fresh install into an empty folder with a timestamp per stage —
    /// shows where the time goes. `MADRID_GAME=<dir>` reuses and keeps the folder,
    /// `MADRID_LOADER=forge|fabric|vanilla`, `MADRID_MC=1.20.1`.
    /// `cargo test --release live_install_timing -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn live_install_timing() {
        let keep = std::env::var_os("MADRID_GAME").filter(|p| !p.is_empty());
        let dir = keep.as_ref().map(PathBuf::from).unwrap_or_else(|| temp_game("install"));
        let cfg = Config { game_dir: dir.display().to_string(), ..Default::default() };
        let mc = std::env::var("MADRID_MC").unwrap_or_else(|_| "1.20.1".into());
        let loader = match std::env::var("MADRID_LOADER").as_deref() {
            Ok("fabric") => Loader::Fabric,
            Ok("vanilla") => Loader::Vanilla,
            Ok("neoforge") => Loader::NeoForge,
            _ => Loader::Forge,
        };
        let spec = Spec::new(&mc, loader, "");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let t0 = std::time::Instant::now();
        let start_bytes = crate::net::bytes_total();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sampler = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut prev = crate::net::bytes_total();
                let mut out = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    let now = crate::net::bytes_total();
                    out.push(format!("{:.1}", (now - prev) as f64 / 5.0 / 1048576.0));
                    prev = now;
                }
                out
            })
        };
        let mut last_stage = (String::new(), 0.0f64, start_bytes);
        let mut lines: Vec<String> = Vec::new();
        let res = crate::net::rt().block_on(async {
            let client = crate::net::client();
            let mut on = |ev: InstallEvent| {
                if let InstallEvent::Stage(s) = ev {
                    let now = t0.elapsed().as_secs_f64();
                    let bytes = crate::net::bytes_total();
                    if !last_stage.0.is_empty() {
                        let mb = (bytes - last_stage.2) as f64 / 1048576.0;
                        lines.push(format!(
                            "{:>7.2}s  {:<50} {:>6.2}s  {:>6.1} МБ",
                            last_stage.1,
                            last_stage.0,
                            now - last_stage.1,
                            mb
                        ));
                    }
                    last_stage = (s, now, bytes);
                }
            };
            let r = install(&client, &cfg, &spec, &cancel, &mut on).await;
            let now = t0.elapsed().as_secs_f64();
            let mb = (crate::net::bytes_total() - last_stage.2) as f64 / 1048576.0;
            lines.push(format!(
                "{:>7.2}s  {:<50} {:>6.2}s  {:>6.1} МБ",
                last_stage.1,
                last_stage.0,
                now - last_stage.1,
                mb
            ));
            r
        });
        stop.store(true, Ordering::Relaxed);
        println!("МБ/с по 5 с: {}", sampler.join().unwrap_or_default().join(" "));
        for l in &lines {
            println!("{l}");
        }
        let total_mb = (crate::net::bytes_total() - start_bytes) as f64 / 1048576.0;
        println!("ИТОГО {:.2}s, {:.1} МБ, {:?}", t0.elapsed().as_secs_f64(), total_mb, res.as_ref().map(|s| s.as_str()));
        if keep.is_none() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        res.expect("install");
    }

    #[test]
    fn html_or_empty_jar_is_rejected_by_zip_check() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("sad-zipchk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let html_jar = dir.join("html.jar");
        std::fs::write(&html_jar, b"<html><body>403 Forbidden</body></html>").unwrap();
        let empty_jar = dir.join("empty.jar");
        std::fs::write(&empty_jar, b"").unwrap();
        let trunc_zip = dir.join("trunc.zip");
        std::fs::write(&trunc_zip, b"PK\x03\x04broken").unwrap();
        let good_jar = dir.join("good.jar");
        {
            let f = std::fs::File::create(&good_jar).unwrap();
            let mut z = zip::ZipWriter::new(f);
            z.start_file("META-INF/MANIFEST.MF", zip::write::SimpleFileOptions::default()).unwrap();
            z.write_all(b"Manifest-Version: 1.0\r\n").unwrap();
            z.finish().unwrap();
        }

        assert!(!is_valid_zip_file(&html_jar));
        assert!(!is_valid_zip_file(&empty_jar));
        assert!(!is_valid_zip_archive(&html_jar));
        assert!(!is_valid_zip_archive(&trunc_zip));
        assert!(is_valid_zip_file(&good_jar));
        assert!(is_valid_zip_archive(&good_jar));
        let mut bytes = std::fs::read(&good_jar).unwrap();
        bytes.truncate(bytes.len() - 12);
        std::fs::write(&trunc_zip, bytes).unwrap();
        assert!(!is_valid_zip_file(&trunc_zip));
        assert!(!is_valid_zip_archive(&trunc_zip));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn maven_path_and_coord_key_handle_classifier_and_extension() {
        assert_eq!(
            super::maven_path("net.minecraftforge:forge:1.20.1-47.4.28:universal").as_deref(),
            Some("net/minecraftforge/forge/1.20.1-47.4.28/forge-1.20.1-47.4.28-universal.jar")
        );
        assert_eq!(
            super::maven_path("org.lwjgl:lwjgl:3.3.1:natives-windows@jar").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.1/lwjgl-3.3.1-natives-windows.jar")
        );
        assert_eq!(
            super::maven_path("net.fabricmc:intermediary:1.20.1@zip").as_deref(),
            Some("net/fabricmc/intermediary/1.20.1/intermediary-1.20.1.zip")
        );
        assert_eq!(
            super::maven_coord_key("org.ow2.asm:asm:9.6"),
            super::maven_coord_key("org.ow2.asm:asm:9.7@jar")
        );
        assert_ne!(
            super::maven_coord_key("org.ow2.asm:asm:9.7"),
            super::maven_coord_key("org.ow2.asm:asm:9.7:sources")
        );
    }
}
