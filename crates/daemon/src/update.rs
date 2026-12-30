//! Signed, per-user Core releases. The application bundle is never modified.
use crate::{control, ipc};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, VerifyingKey};
use helmr_client::updates::{Component, CoreStatus, Mode};
use helmr_protocol::VERSION;
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout};

const KEY: Option<&str> = option_env!("HELMR_UPDATE_PUBLIC_KEY");
const BUILD: &str = env!("CARGO_PKG_VERSION");
const LIMIT: u64 = 128 * 1024 * 1024;
const PERIOD: Duration = Duration::from_secs(24 * 3600);

fn enabled() -> bool {
    KEY.is_some_and(|k| !k.is_empty())
        && env::var_os("HELMR_CORE").is_none()
        && !cfg!(target_env = "musl")
}

fn platform() -> String {
    format!("{}-{}", env::consts::OS, env::consts::ARCH)
}

#[derive(Deserialize)]
struct Envelope {
    feed: String,
    signature: String,
}

#[derive(Deserialize)]
struct Archive {
    size: u64,
    sha256: String,
}

#[derive(Deserialize)]
struct Release {
    version: String,
    protocol: u32,
    size: u64,
    sha256: String,
    xz: Option<Archive>,
}

impl Release {
    fn verify(bytes: &[u8], public: &str, target: &str) -> Result<Self> {
        let envelope: Envelope = serde_json::from_slice(bytes)?;
        let key = STANDARD.decode(public)?;
        let key = VerifyingKey::from_bytes(key.as_slice().try_into()?)?;
        let signature = Signature::from_slice(&STANDARD.decode(envelope.signature)?)?;
        let message = format!("helmr-core-v1\n{target}\n{}", envelope.feed);
        key.verify_strict(message.as_bytes(), &signature)
            .context("Core 更新签名无效")?;
        let release: Release = serde_json::from_str(&envelope.feed)?;
        let v = Version::parse(&release.version)?;
        let valid_hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        ensure!(
            v.pre.is_empty()
                && v.build.is_empty()
                && (1..=LIMIT).contains(&release.size)
                && valid_hash(&release.sha256)
                && release.xz.as_ref().is_none_or(|a| {
                    (1..release.size).contains(&a.size) && valid_hash(&a.sha256)
                }),
            "Core 更新清单无效"
        );
        Ok(release)
    }

    fn path(&self, dir: &Path) -> PathBuf {
        dir.join(format!(
            "core-{}-{}{}",
            platform(),
            self.version,
            env::consts::EXE_SUFFIX
        ))
    }

    fn validate(&self, path: &Path) -> Result<()> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file() && meta.len() == self.size,
            "Core 文件大小不符"
        );
        ensure!(digest(path)? == self.sha256, "Core 文件校验失败");
        Ok(())
    }

    fn download(&self, file: &mut NamedTempFile) -> Result<()> {
        let base = "https://github.com/num-scope/helmr-core/releases";
        let path = format!(
            "download/v{}/helmr-core-{}{}",
            self.version,
            platform(),
            env::consts::EXE_SUFFIX
        );
        #[cfg(not(target_env = "musl"))]
        if let Some(archive) = &self.xz {
            use std::io::Read;

            // Authenticate the compressed bytes before decoding. The executable
            // is checked separately in stage(), just like a raw download.
            let mut bytes = Vec::new();
            fetch(base, &format!("{path}.xz"), archive.size, &mut bytes)?;
            ensure!(
                bytes.len() as u64 == archive.size
                    && format!("{:x}", Sha256::digest(&bytes)) == archive.sha256,
                "Core 压缩包校验失败"
            );
            let decoder = lzma_rust2::XzReader::new_mem_limit(&bytes[..], false, 16 * 1024);
            io::copy(&mut decoder.take(self.size + 1), file)?;
            return Ok(());
        }
        fetch(base, &path, self.size, file)
    }
}

fn read_feed(path: &Path) -> Result<(Vec<u8>, Release)> {
    ensure!(fs::metadata(path)?.len() <= 16384, "Core 更新清单过大");
    let bytes = fs::read(path)?;
    let release = Release::verify(&bytes, KEY.context("缺少更新公钥")?, &platform())?;
    Ok((bytes, release))
}

pub fn selected(home: &Path) -> Option<PathBuf> {
    let dir = directory(home);
    active(&dir).map(|(_, release)| release.path(&dir))
}

fn digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

pub fn independent(home: &Path, exe: &Path) -> bool {
    enabled()
        && directory(home)
            .canonicalize()
            .is_ok_and(|dir| exe.parent() == Some(&dir))
}

/// Launch both long-lived processes outside the replaceable desktop bundle.
/// This local copy never participates in signed update selection or retention.
pub fn launcher(home: &Path) -> Result<Option<PathBuf>> {
    if !enabled() {
        return Ok(None);
    }
    let exe = env::current_exe()?.canonicalize()?;
    helmr_core::private_dir(home)?;
    let dir = directory(home);
    helmr_core::private_dir(&dir)?;
    if independent(home, &exe) {
        return Ok(None);
    }
    if let Some(next) = selected(home) {
        return Ok(Some(next));
    }
    let target = dir.join(format!("bundled-{BUILD}{}", env::consts::EXE_SUFFIX));
    let expected = digest(&exe)?;
    if !fs::symlink_metadata(&target).is_ok_and(|m| m.is_file())
        || !digest(&target).is_ok_and(|hash| hash == expected)
    {
        let mut file = NamedTempFile::new_in(&dir)?;
        io::copy(&mut fs::File::open(&exe)?, &mut file)?;
        file.as_file().sync_all()?;
        ensure!(
            digest(file.path())? == expected,
            "Core copy verification failed"
        );
        publish_binary(file, &target)?;
    }
    Ok(Some(target))
}

// Only the exclusive holder can retire old local copies. The signed releases
// have their own lifecycle, including rollback and retention.
pub fn prune_bundled(home: &Path) {
    let Ok(entries) = fs::read_dir(directory(home)) else {
        return;
    };
    for entry in entries.flatten() {
        if let Some(version) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix("bundled-"))
            .and_then(|name| name.strip_suffix(env::consts::EXE_SUFFIX))
            && version != BUILD
            && Version::parse(version).is_ok()
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn active(dir: &Path) -> Option<(Vec<u8>, Release)> {
    if !enabled() {
        return None;
    }
    let (bytes, release) = read_feed(&dir.join("active.json")).ok()?;
    if release.protocol != VERSION || release.version == BUILD {
        return None;
    }
    // Never revive an older cached release just because the desktop changed.
    // Only the exact signed selection retained at installation may precede the bundle.
    if Version::parse(&release.version).ok()? < Version::parse(BUILD).ok()?
        && read_feed(&dir.join("retained.json")).ok()?.0 != bytes
    {
        return None;
    }
    release.validate(&release.path(dir)).ok()?;
    Some((bytes, release))
}

fn directory(home: &Path) -> PathBuf {
    home.join(format!("core-updates-{}-v{VERSION}", platform()))
}

fn save(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = NamedTempFile::new_in(path.parent().unwrap())?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(not(target_env = "musl"))]
fn fetch(base: &str, path: &str, limit: u64, out: &mut impl Write) -> Result<()> {
    let base = option_env!("HELMR_CORE_UPDATE_URL")
        .unwrap_or(base)
        .trim_end_matches('/');
    ensure!(
        base.starts_with("https://")
            || (cfg!(debug_assertions) && base.starts_with("http://127.0.0.1:")),
        "无效的 Core 更新地址"
    );
    let mut response = ureq::get(format!("{base}/{path}"))
        .config()
        .timeout_global(Some(Duration::from_secs(if limit > 16384 {
            180
        } else {
            20
        })))
        .build()
        .call()
        .context("无法获取 Core 更新")?;
    let mut reader = response.body_mut().with_config().limit(limit).reader();
    io::copy(&mut reader, out)?;
    Ok(())
}

#[cfg(target_env = "musl")]
fn fetch(_: &str, _: &str, _: u64, _: &mut impl Write) -> Result<()> {
    anyhow::bail!("SSH 后台由桌面端单独部署")
}

fn publish_binary(file: NamedTempFile, target: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    file.persist(target)?;
    Ok(())
}

fn stage(dir: &Path, release: &Release) -> Result<()> {
    let target = release.path(dir);
    if release.validate(&target).is_err() {
        let mut file = NamedTempFile::new_in(dir)?;
        if release.version == BUILD && release.validate(&env::current_exe()?).is_ok() {
            io::copy(&mut fs::File::open(env::current_exe()?)?, &mut file)?;
        } else {
            release.download(&mut file)?;
        }
        file.as_file().sync_all()?;
        release.validate(file.path())?;
        publish_binary(file, &target)?;
    }
    // Test the actual executable before asking a running engine to exit.
    let mut cmd = std::process::Command::new(&target);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let result = cmd.arg("--release-info").output()?;
    ensure!(
        result.status.success()
            && serde_json::from_slice::<serde_json::Value>(&result.stdout)?
                == serde_json::json!({"version": release.version, "protocol": VERSION, "platform": platform()}),
        "Core 版本或平台不符"
    );
    Ok(())
}

pub fn info() -> serde_json::Value {
    serde_json::json!({"version":BUILD, "protocol":VERSION, "platform":platform()})
}

async fn running(home: &Path) -> Result<Option<serde_json::Value>> {
    let socket = match helmr_client::connect_local(home).await {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(None);
        }
        result => result?,
    };
    let token = fs::read_to_string(home.join("core.token"))?;
    Ok(Some(
        timeout(
            Duration::from_secs(5),
            ipc::control(socket, token, "status"),
        )
        .await??,
    ))
}

fn installed(dir: &Path) -> Result<(Version, Option<Vec<u8>>)> {
    match active(dir) {
        Some((bytes, release)) => Ok((Version::parse(&release.version)?, Some(bytes))),
        None => Ok((Version::parse(BUILD)?, None)),
    }
}

async fn status(home: &Path) -> Result<CoreStatus> {
    let dir = directory(home);
    let current = running(home).await?;
    let field = |name: &str| current.as_ref()?[name].as_str().map(str::to_owned);
    let (installed, _) = installed(&dir)?;
    let cache = dir.join("latest.json");
    let latest = read_feed(&cache)
        .ok()
        .map(|(_, release)| release)
        .filter(|r| r.protocol == VERSION);
    let checked_at = latest.as_ref().and_then(|_| {
        fs::metadata(&cache)
            .ok()?
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_secs())
    });
    let available = latest.filter(|r| Version::parse(&r.version).is_ok_and(|v| v > installed));
    Ok(CoreStatus {
        bundled: BUILD.into(),
        installed: installed.to_string(),
        running: field("version"),
        holder: field("holder_version"),
        protocol: VERSION,
        available: available.map(|r| r.version),
        checked_at,
        enabled: enabled(),
    })
}

fn fetch_release(channel: &str) -> Result<(Vec<u8>, Release)> {
    let mut bytes = Vec::new();
    fetch(
        option_env!("HELMR_UPDATE_URL").unwrap_or("https://helmr.wu-clan.cc/updates"),
        &format!("core/{channel}/core-{}.json", platform()),
        16384,
        &mut bytes,
    )?;
    let release = Release::verify(&bytes, KEY.context("缺少更新公钥")?, &platform())?;
    ensure!(
        release.protocol == VERSION,
        "新版 Core 需要协议 {}，请先更新桌面端或 CLI",
        release.protocol
    );
    Ok((bytes, release))
}

pub async fn run(home: &Path, action: &str) -> Result<CoreStatus> {
    if action == "--status" {
        return status(home).await;
    }
    ensure!(enabled(), "此构建或自定义后台未启用 Core 更新");
    let automatic = action == "--auto";
    let policy = || Component::Core.mode(home);
    if automatic && policy() == Mode::Off {
        return status(home).await;
    }

    helmr_core::private_dir(home)?;
    let dir = directory(home);
    helmr_core::private_dir(&dir)?;
    let lock = helmr_protocol::private_file()
        .create(true)
        .truncate(false)
        .open(dir.join("update.lock"))?;
    lock.try_lock().context("已有 Core 更新正在进行")?;
    let (installed, previous) = installed(&dir)?;
    if action == "--preserve" {
        if let Some(bytes) = &previous {
            save(&dir.join("retained.json"), bytes)?;
            return status(home).await;
        }
        // Retain only the signed version already in use, never the latest offer.
        let cached = ["active.json", "latest.json"]
            .into_iter()
            .filter_map(|name| read_feed(&dir.join(name)).ok())
            .find(|(_, r)| r.version == BUILD && r.protocol == VERSION);
        let (bytes, release) = match cached {
            Some(pair) => pair,
            None => fetch_release(&format!("v{BUILD}"))?,
        };
        ensure!(release.version == BUILD, "无法保留当前 Core 版本");
        stage(&dir, &release)?;
        save(&dir.join("active.json"), &bytes)?;
        save(&dir.join("retained.json"), &bytes)?;
        return status(home).await;
    }
    let (bytes, release) = fetch_release("latest")?;
    save(&dir.join("latest.json"), &bytes)?;
    if action == "--check" || (automatic && policy() != Mode::Auto) {
        return status(home).await;
    }
    let latest = Version::parse(&release.version)?;
    if latest > installed {
        stage(&dir, &release)?;
    }
    if automatic && policy() != Mode::Auto {
        return status(home).await;
    }

    let current = running(home).await?;
    let target = std::cmp::max(&latest, &installed);
    let needs_restart = if let Some(ref old) = current {
        let version = old["version"]
            .as_str()
            .context("请先在空闲时重启旧版后台")?;
        ensure!(old["protocol"] == VERSION, "运行中的 Core 协议不兼容");
        &Version::parse(version)? < target
    } else {
        false
    };
    let active = dir.join("active.json");
    if latest > installed {
        save(&active, &bytes)?;
    }
    if needs_restart {
        let result = control(home, "restart").await.and_then(|ready| {
            ensure!(ready["version"] == target.to_string(), "新版引擎未能接管");
            Ok(())
        });
        if let Err(err) = result {
            if latest > installed {
                if let Some(bytes) = previous {
                    save(&active, &bytes)?;
                } else {
                    fs::remove_file(&active)?;
                }
            }
            return Err(err.context("Core 切换失败，已恢复原版本选择"));
        }
    }
    if latest > installed {
        // Keep the previous build and any older supervisor still holding agents.
        let holder = current.as_ref().and_then(|s| s["holder_version"].as_str());
        let prefix = format!("core-{}-", platform());
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(v) = name
                    .to_str()
                    .and_then(|n| n.strip_prefix(&prefix))
                    .and_then(|n| n.strip_suffix(env::consts::EXE_SUFFIX))
                    && Some(v) != holder
                    && Version::parse(v).is_ok_and(|v| v < installed)
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
    status(home).await
}

pub fn schedule(home: &Path) {
    if !enabled() {
        return;
    }
    let home = home.to_owned();
    tokio::spawn(async move {
        // Give the engine time to start before checking for a replacement.
        let mut checks = interval_at(Instant::now() + Duration::from_secs(15), PERIOD);
        checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            checks.tick().await;
            if Component::Core.mode(&home) != Mode::Off
                && let Ok(exe) = env::current_exe()
            {
                // Keep network and hashing off the holder's provider relay.
                let mut cmd = tokio::process::Command::new(exe);
                #[cfg(windows)]
                cmd.creation_flags(0x08000000);
                let _ = cmd.args(["update", "--auto"]).output().await;
            }
        }
    });
}

// SSH payloads belong to the desktop bundle and keep its version even after a local update.
pub fn inherit_bundle(command: &mut std::process::Command) -> Result<()> {
    if env::var_os("HELMR_BUNDLED_CORE").is_none() {
        command
            .env("HELMR_BUNDLED_CORE", env::current_exe()?)
            .env("HELMR_BUNDLED_VERSION", BUILD);
    }
    Ok(())
}
