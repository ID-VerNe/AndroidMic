//! Windows 自动更新。
//!
//! 发布侧在 GitHub Release 里附带一份 `latest.json`，客户端只读这一个文件：
//! 版本号、Windows 安装包文件名与 SHA256。客户端不猜资产命名，也不依赖
//! GitHub API（`releases/latest` 本身就排除了 draft / prerelease）。
//!
//! 安装动作放在 [`updater`]：主进程退出后由同一二进制的 helper 运行
//! NSIS 安装包，然后再把应用拉起来。

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
    time::Duration,
};

use chrono::{DateTime, Local};
use directories::ProjectDirs;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::utils::{APP, ORG, QUALIFIER};

#[cfg(target_os = "windows")]
pub mod updater;

/// 发布侧维护的机器可读清单。
pub const MANIFEST_URL: &str =
    "https://github.com/ID-VerNe/AndroidMic/releases/latest/download/latest.json";

/// 安装包下载前缀；文件名由 `latest.json` 提供。
pub const ASSET_BASE_URL: &str =
    "https://github.com/ID-VerNe/AndroidMic/releases/latest/download/";

/// 启动后延迟检查一次，避免和启动/自动连接抢资源。
pub const CHECK_DELAY: Duration = Duration::from_secs(30);

/// 之后每 24 小时检查一次。
pub const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// NSIS 静默安装参数。
pub const INSTALLER_SILENT_ARG: &str = "/S";

const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
const MANIFEST_MAX_BYTES: u64 = 256 * 1024;
/// 安装包下载单独放宽超时，避免慢网下 30 秒总超时。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// 安装包大小上限，防止异常响应把内存吃满。
const INSTALLER_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// `latest.json` 的顶层结构。未知字段忽略，方便发布侧以后加字段。
#[derive(Debug, Clone, Deserialize)]
pub struct LatestManifest {
    pub version: String,
    #[serde(default, rename = "versionCode")]
    pub version_code: Option<u32>,
    #[serde(default, rename = "publishedAt")]
    pub published_at: Option<String>,
    #[serde(default)]
    pub assets: ManifestAssets,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ManifestAssets {
    #[serde(default)]
    pub android: Option<ManifestAsset>,
    #[serde(default)]
    pub windows: Option<ManifestAsset>,
}

/// 一个发布资产：文件名 + SHA256。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ManifestAsset {
    pub name: String,
    pub sha256: String,
}

/// 一次成功检测到的可用更新。
#[derive(Debug, Clone)]
pub struct UpdateCheck {
    pub version: semver::Version,
    pub asset: ManifestAsset,
}

/// 设置页展示的更新阶段。
#[derive(Debug, Clone)]
pub enum UpdatePhase {
    Idle,
    Checking,
    UpToDate,
    Available(UpdateCheck),
    Downloading(UpdateCheck),
    Ready { version: String, setup: PathBuf },
    Failed { message: String },
}

/// 更新功能的运行时状态。
#[derive(Debug, Clone)]
pub struct UpdateState {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub last_checked: Option<DateTime<Local>>,
    /// 定时检查前的状态。静默检查失败时恢复它，避免把“已是最新/可更新”
    /// 冲成错误提示。
    phase_before_check: UpdatePhase,
    /// 当前这次检查是否由定时任务触发。
    silent_check: bool,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            phase: UpdatePhase::Idle,
            current_version: env!("CARGO_PKG_VERSION").to_string(),
            last_checked: None,
            phase_before_check: UpdatePhase::Idle,
            silent_check: false,
        }
    }
}

impl UpdateState {
    /// 检查/下载期间禁用按钮，避免并发任务互相覆盖状态。
    pub fn is_busy(&self) -> bool {
        matches!(
            &self.phase,
            UpdatePhase::Checking | UpdatePhase::Downloading(_)
        )
    }

    /// 是否允许再发起检查。已经下载完成时不允许：否则一次定时检查会把
    /// `Ready` 覆盖掉，用户还得重新下载。
    pub fn can_check(&self) -> bool {
        !self.is_busy() && !matches!(&self.phase, UpdatePhase::Ready { .. })
    }

    /// 记录本次检查的来源并进入 `Checking`。
    pub fn begin_check(&mut self, silent: bool) {
        self.phase_before_check = self.phase.clone();
        self.silent_check = silent;
        self.phase = UpdatePhase::Checking;
    }

    /// 静默检查失败时回到检查前的状态；手动检查失败才展示错误。
    pub fn finish_silent_failure(&mut self) -> bool {
        if self.silent_check {
            self.phase = std::mem::replace(&mut self.phase_before_check, UpdatePhase::Idle);
            true
        } else {
            false
        }
    }
}

/// 解析 `latest.json`。
pub fn parse_manifest(bytes: &[u8]) -> Result<LatestManifest, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("latest.json 解析失败：{e}"))
}

/// 解析版本号，允许 `v` / `V` 前缀。
pub fn parse_version(raw: &str) -> Result<semver::Version, String> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    semver::Version::parse(trimmed).map_err(|e| format!("版本号 {raw:?} 无效：{e}"))
}

/// 远端版本是否严格大于本地版本。
pub fn is_newer(current: &str, remote: &str) -> Result<bool, String> {
    Ok(parse_version(remote)? > parse_version(current)?)
}

/// 校验并归一化 SHA256：必须是 64 位十六进制，统一成小写。
pub fn normalize_sha256(raw: &str) -> Result<String, String> {
    let value = raw.trim().to_ascii_lowercase();
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("SHA256 必须是 64 位十六进制字符串".to_string());
    }
    Ok(value)
}

/// 资产名只能是纯文件名：拒绝路径分隔符、盘符/ADS 冒号和 `..`。
pub fn validate_asset_name(name: &str) -> Result<&str, String> {
    let name = name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.chars().any(char::is_control)
    {
        return Err(format!("安装包文件名无效：{name:?}"));
    }
    if name.len() <= ".exe".len() || !name.to_ascii_lowercase().ends_with(".exe") {
        return Err(format!("安装包必须是 .exe 文件：{name:?}"));
    }
    Ok(name)
}

/// 构造安装包下载地址。文件名按 URL 规则编码。
pub fn asset_url(name: &str) -> Result<reqwest::Url, String> {
    asset_url_with_base(&asset_base_url()?, name)
}

fn asset_base_url() -> Result<reqwest::Url, String> {
    reqwest::Url::parse(ASSET_BASE_URL).map_err(|e| format!("下载地址无效：{e}"))
}

fn asset_url_with_base(base: &reqwest::Url, name: &str) -> Result<reqwest::Url, String> {
    let name = validate_asset_name(name)?;
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| "无法构造下载地址".to_string())?
        .push(name);
    Ok(url)
}

/// 计算字节内容的 SHA256（小写十六进制）。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// 校验一段内容是否匹配 `latest.json` 里的 SHA256。
pub fn verify_sha256(data: &[u8], expected: &str) -> Result<(), String> {
    let expected = normalize_sha256(expected)?;
    let actual = sha256_hex(data);
    if actual == expected {
        Ok(())
    } else {
        Err(format!("SHA256 不匹配：期望 {expected}，实际 {actual}"))
    }
}

/// 更新缓存目录，和现有日志目录同在 `ProjectDirs::cache_dir()` 下。
pub fn updates_dir() -> Result<PathBuf, String> {
    ProjectDirs::from(QUALIFIER, ORG, APP)
        .map(|dirs| dirs.cache_dir().join("updates"))
        .ok_or_else(|| "无法确定更新目录".to_string())
}

fn http_client() -> Result<reqwest::Client, String> {
    static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent(format!("AndroidMic/{}", env!("CARGO_PKG_VERSION")))
                .timeout(HTTP_TIMEOUT)
                .build()
                .map_err(|e| format!("无法创建 HTTP 客户端：{e}"))
        })
        .clone()
}

/// 请求并解析 `latest.json`。
///
/// `Ok(None)` 表示已经是最新版本；`Err` 包含网络错误、清单缺失或格式问题，
/// 调用方按“静默失败、只记日志”处理。
pub async fn check(current: &str) -> Result<Option<UpdateCheck>, String> {
    check_from(MANIFEST_URL, current).await
}

async fn check_from(manifest_url: &str, current: &str) -> Result<Option<UpdateCheck>, String> {
    let client = http_client()?;
    let response = client
        .get(manifest_url)
        .send()
        .await
        .map_err(|e| format!("请求 latest.json 失败：{e}"))?;

    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Err("latest.json 不存在（发布流程尚未生成）".to_string());
    }

    let response = response
        .error_for_status()
        .map_err(|e| format!("下载 latest.json 失败：{e}"))?;
    if response
        .content_length()
        .is_some_and(|len| len > MANIFEST_MAX_BYTES)
    {
        return Err("latest.json 过大，已拒绝".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取 latest.json 失败：{e}"))?;
    if bytes.len() as u64 > MANIFEST_MAX_BYTES {
        return Err("latest.json 过大，已拒绝".to_string());
    }

    let manifest = parse_manifest(&bytes)?;
    let remote = parse_version(&manifest.version)?;
    if !remote.pre.is_empty() {
        return Err(format!(
            "忽略 prerelease 版本 {}，只接受正式版",
            manifest.version
        ));
    }
    if remote <= parse_version(current)? {
        return Ok(None);
    }

    let asset = manifest
        .assets
        .windows
        .ok_or_else(|| "latest.json 未提供 Windows 安装包".to_string())?;
    validate_asset_name(&asset.name)?;
    normalize_sha256(&asset.sha256)?;

    Ok(Some(UpdateCheck {
        version: remote,
        asset,
    }))
}

/// 下载安装包到缓存目录，SHA256 校验通过后才保留。
pub async fn download(asset: &ManifestAsset) -> Result<PathBuf, String> {
    let dir = updates_dir()?;
    download_from_base(&asset_base_url()?, &dir, asset).await
}

async fn download_from_base(
    base: &reqwest::Url,
    dir: &Path,
    asset: &ManifestAsset,
) -> Result<PathBuf, String> {
    let name = validate_asset_name(&asset.name)?.to_string();
    let expected = normalize_sha256(&asset.sha256)?;
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| format!("创建更新目录失败：{e}"))?;

    let part_path = dir.join(format!("{name}.part"));
    let setup_path = dir.join(&name);

    let url = asset_url_with_base(base, &name)?;
    let client = http_client()?;
    let response = client
        .get(url)
        .timeout(DOWNLOAD_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("下载安装包失败：{e}"))?;
    let response = response
        .error_for_status()
        .map_err(|e| format!("下载安装包失败：{e}"))?;
    if response
        .content_length()
        .is_some_and(|len| len > INSTALLER_MAX_BYTES)
    {
        return Err("安装包过大，已拒绝".to_string());
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("读取安装包失败：{e}"))?;
    if bytes.len() as u64 > INSTALLER_MAX_BYTES {
        return Err("安装包过大，已拒绝".to_string());
    }

    // 先校验再落盘：哈希不对的内容不会出现在更新目录里。
    verify_sha256(&bytes, &expected)?;

    if let Err(e) = tokio::fs::write(&part_path, &bytes).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!("写入安装包失败：{e}"));
    }

    // Windows 上 rename 不会覆盖已存在的文件。
    if setup_path.exists() {
        let _ = tokio::fs::remove_file(&setup_path).await;
    }
    if let Err(e) = tokio::fs::rename(&part_path, &setup_path).await {
        let _ = tokio::fs::remove_file(&part_path).await;
        return Err(format!("保存安装包失败：{e}"));
    }

    Ok(setup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const SAMPLE: &str = r#"
    {
      "version": "2.2.14",
      "versionCode": 29,
      "publishedAt": "2026-12-02T02:30:00Z",
      "assets": {
        "android": {"name": "AndroidMic_2.2.14.apk", "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
        "windows": {"name": "android-mic_2.2.14_windows_x64-setup.exe", "sha256": "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"}
      }
    }
    "#;

    #[test]
    fn parses_manifest_with_both_assets() {
        let manifest = parse_manifest(SAMPLE.as_bytes()).unwrap();

        assert_eq!(manifest.version, "2.2.14");
        assert_eq!(manifest.version_code, Some(29));
        let windows = manifest.assets.windows.unwrap();
        assert_eq!(windows.name, "android-mic_2.2.14_windows_x64-setup.exe");
        assert!(manifest.assets.android.is_some());
    }

    #[test]
    fn manifest_without_android_asset_is_still_valid() {
        let raw = r#"{"version":"2.2.14","assets":{"windows":{"name":"setup.exe","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}}"#;
        let manifest = parse_manifest(raw.as_bytes()).unwrap();
        assert!(manifest.assets.android.is_none());
        assert!(manifest.assets.windows.is_some());
    }

    #[test]
    fn manifest_missing_version_is_rejected() {
        let raw = r#"{"assets":{}}"#;
        assert!(parse_manifest(raw.as_bytes()).is_err());
    }

    #[test]
    fn version_comparison_requires_strictly_newer_remote() {
        assert!(is_newer("2.2.13", "2.2.14").unwrap());
        assert!(is_newer("2.2.13", "v2.2.14").unwrap());
        assert!(!is_newer("2.2.13", "2.2.13").unwrap());
        assert!(!is_newer("2.2.13", "2.2.12").unwrap());
        assert!(is_newer("2.2.13", "2.3.0").unwrap());
        assert!(parse_version("not-a-version").is_err());
    }

    #[test]
    fn prerelease_remote_is_rejected_by_check_contract() {
        let remote = parse_version("2.2.14-beta.1").unwrap();
        assert!(!remote.pre.is_empty());
    }

    #[test]
    fn asset_name_must_be_a_bare_exe_name() {
        assert!(validate_asset_name("android-mic_2.2.14_x64-setup.exe").is_ok());
        assert!(validate_asset_name("Setup.EXE").is_ok());

        for bad in [
            "",
            ".",
            "..",
            "../setup.exe",
            "sub/setup.exe",
            "sub\\setup.exe",
            "C:setup.exe",
            "setup.msi",
            ".exe",
        ] {
            assert!(validate_asset_name(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn asset_url_encodes_the_file_name() {
        let url = asset_url("my setup.exe").unwrap();
        assert_eq!(url.host_str(), Some("github.com"));
        assert!(url.as_str().ends_with("/my%20setup.exe"), "{url}");
    }

    #[test]
    fn sha256_is_normalized_and_verified() {
        let digest = sha256_hex(b"abc");
        assert_eq!(
            digest,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(normalize_sha256(&digest.to_uppercase()).unwrap(), digest);
        assert!(verify_sha256(b"abc", &digest).is_ok());
        assert!(verify_sha256(b"abc", &"0".repeat(64)).is_err());
        assert!(normalize_sha256("abc").is_err());
        assert!(normalize_sha256(&"g".repeat(64)).is_err());
    }

    #[test]
    fn update_state_starts_idle_with_compiled_version() {
        let state = UpdateState::default();
        assert!(matches!(state.phase, UpdatePhase::Idle));
        assert_eq!(state.current_version, env!("CARGO_PKG_VERSION"));
        assert!(state.last_checked.is_none());
        assert!(!state.is_busy());
    }

    #[test]
    fn ready_update_blocks_further_checks() {
        let mut state = UpdateState::default();
        state.phase = UpdatePhase::Ready {
            version: "2.2.14".to_string(),
            setup: PathBuf::from("setup.exe"),
        };

        assert!(!state.is_busy());
        assert!(!state.can_check());
    }

    #[test]
    fn silent_failure_restores_the_previous_phase() {
        let mut state = UpdateState::default();
        state.phase = UpdatePhase::UpToDate;
        state.begin_check(true);

        assert!(matches!(state.phase, UpdatePhase::Checking));
        assert!(state.finish_silent_failure());
        assert!(matches!(state.phase, UpdatePhase::UpToDate));
    }

    #[test]
    fn manual_failure_keeps_the_error_for_the_ui() {
        let mut state = UpdateState::default();
        state.begin_check(false);

        assert!(!state.finish_silent_failure());
    }

    #[test]
    fn updates_dir_is_a_child_of_cache_dir() {
        let dir = updates_dir().unwrap();
        assert!(dir.ends_with("updates"));
    }

    /// 起一个只响应一次的本地 HTTP 服务，返回带结尾斜杠的地址。
    async fn serve_once(body: Vec<u8>) -> reqwest::Url {
        serve_once_with_status("200 OK", body).await
    }

    async fn serve_once_with_status(status: &'static str, body: Vec<u8>) -> reqwest::Url {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer).await;
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(header.as_bytes()).await;
            let _ = socket.write_all(&body).await;
        });

        reqwest::Url::parse(&format!("http://{addr}/")).unwrap()
    }

    fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "android_mic_update_test_{}_{}_{n}",
            std::process::id(),
            label
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[tokio::test]
    async fn check_from_local_manifest_reports_a_newer_version() {
        let body = br#"{
            "version": "2.2.14",
            "assets": {
                "windows": {
                    "name": "setup.exe",
                    "sha256": "0000000000000000000000000000000000000000000000000000000000000000"
                }
            }
        }"#
        .to_vec();
        let base = serve_once(body).await;

        let found = check_from(base.join("latest.json").unwrap().as_str(), "2.2.13")
            .await
            .unwrap()
            .expect("应该发现更新");

        assert_eq!(found.version.to_string(), "2.2.14");
        assert_eq!(found.asset.name, "setup.exe");
    }

    #[tokio::test]
    async fn check_from_same_version_returns_none() {
        let body = br#"{"version":"2.2.13","assets":{"windows":{"name":"setup.exe","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}}"#.to_vec();
        let base = serve_once(body).await;

        let found = check_from(base.join("latest.json").unwrap().as_str(), "2.2.13")
            .await
            .unwrap();

        assert!(found.is_none());
    }

    #[tokio::test]
    async fn check_from_missing_manifest_is_an_error() {
        let base = serve_once_with_status("404 Not Found", b"not found".to_vec()).await;

        let error = check_from(base.join("latest.json").unwrap().as_str(), "2.2.13")
            .await
            .unwrap_err();

        assert!(error.contains("latest.json 不存在"), "{error}");
    }

    #[tokio::test]
    async fn check_from_rejects_prerelease_versions() {
        let body = br#"{"version":"2.2.14-beta.1","assets":{"windows":{"name":"setup.exe","sha256":"0000000000000000000000000000000000000000000000000000000000000000"}}}"#.to_vec();
        let base = serve_once(body).await;

        let error = check_from(base.join("latest.json").unwrap().as_str(), "2.2.13")
            .await
            .unwrap_err();

        assert!(error.contains("prerelease"), "{error}");
    }

    #[tokio::test]
    async fn download_from_local_server_verifies_sha256() {
        let payload = b"fake installer bytes".to_vec();
        let asset = ManifestAsset {
            name: "setup.exe".to_string(),
            sha256: sha256_hex(&payload),
        };
        let base = serve_once(payload.clone()).await;
        let dir = temp_dir("download-ok");

        let path = download_from_base(&base, &dir, &asset).await.unwrap();

        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(path.ends_with("setup.exe"));
        assert!(!dir.join("setup.exe.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn download_rejects_hash_mismatch_and_leaves_no_file() {
        let payload = b"tampered installer".to_vec();
        let asset = ManifestAsset {
            name: "setup.exe".to_string(),
            sha256: "0".repeat(64),
        };
        let base = serve_once(payload).await;
        let dir = temp_dir("download-bad-hash");

        let error = download_from_base(&base, &dir, &asset).await.unwrap_err();

        assert!(error.contains("SHA256"), "{error}");
        assert!(!dir.join("setup.exe").exists());
        assert!(!dir.join("setup.exe.part").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
