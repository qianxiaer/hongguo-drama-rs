use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tokio::io::AsyncWriteExt;

use crate::util::{command_no_window, format_error_chain};

/// GitHub 默认更新仓库 `<owner>/<repo>`。
pub const DEFAULT_GITHUB_REPO: &str = "qianxiaer/hongguo-drama-rs";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub supported: bool,
    pub reason: String,
    pub status: String, // idle | checking | available | downloading | downloaded | installing | error
    pub percent: f64,
    pub downloaded: bool,
    pub version: String,
    pub notes: String,
    pub asset_name: String,
    pub asset_url: String,
    pub sha256_url: String,
    pub downloaded_path: String,
    pub error: String,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            supported: true,
            reason: String::new(),
            status: "idle".into(),
            percent: 0.0,
            downloaded: false,
            version: String::new(),
            notes: String::new(),
            asset_name: String::new(),
            asset_url: String::new(),
            sha256_url: String::new(),
            downloaded_path: String::new(),
            error: String::new(),
        }
    }
}

#[derive(Clone)]
pub struct AppUpdater {
    pub state: Arc<Mutex<UpdateState>>,
    pub client: Arc<Mutex<Client>>,
    pub cancel_flag: Arc<std::sync::atomic::AtomicBool>,
    pub app_data_dir: PathBuf,
}

impl AppUpdater {
    pub fn new(client: Client, app_data_dir: PathBuf) -> Self {
        Self {
            state: Arc::new(Mutex::new(UpdateState::default())),
            client: Arc::new(Mutex::new(client)),
            cancel_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            app_data_dir,
        }
    }

    pub fn set_client(&self, client: Client) {
        *self.client.lock() = client;
    }

    pub fn get_state(&self) -> Value {
        serde_json::to_value(&*self.state.lock()).unwrap_or_else(|_| json!({}))
    }

    fn emit_state(&self, app: &AppHandle) {
        let _ = app.emit("app-update-state", self.get_state());
    }

    fn is_portable_exe() -> bool {
        let Ok(cur) = std::env::current_exe() else {
            return true;
        };
        let Some(dir) = cur.parent() else {
            return true;
        };
        // NSIS 安装版目录通常包含 uninstaller（uninstall.exe）；无卸载器视为便携单文件
        !dir.join("uninstall.exe").is_file()
    }

    pub async fn check_for_updates(&self, app: &AppHandle, current_version: &str) -> Value {
        {
            let mut st = self.state.lock();
            st.status = "checking".into();
            st.error.clear();
        }
        self.emit_state(app);

        let repo = std::env::var("HONGGUO_UPDATE_REPO").unwrap_or_else(|_| DEFAULT_GITHUB_REPO.to_string());
        let api_url = format!("https://api.github.com/repos/{}/releases/latest", repo);
        let client = self.client.lock().clone();

        let resp = match client
            .get(&api_url)
            .header("User-Agent", "hongguo-drama-rs-updater")
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let msg = format!("检查更新网络异常: {}", format_error_chain(&e));
                let mut st = self.state.lock();
                st.status = "error".into();
                st.error = msg.clone();
                drop(st);
                self.emit_state(app);
                return json!({ "enabled": true, "error": msg });
            }
        };

        if !resp.status().is_success() {
            let msg = format!("暂无可用更新或仓库未发布 Release (HTTP {})", resp.status());
            let mut st = self.state.lock();
            st.status = "idle".into();
            st.error = String::new();
            drop(st);
            self.emit_state(app);
            return json!({ "enabled": true, "release": Value::Null, "note": msg });
        }

        let Ok(rel) = resp.json::<Value>().await else {
            let mut st = self.state.lock();
            st.status = "error".into();
            st.error = "解析 Release 信息失败".into();
            drop(st);
            self.emit_state(app);
            return json!({ "enabled": true, "error": "解析 Release 信息失败" });
        };

        let tag = rel.get("tag_name").and_then(|v| v.as_str()).unwrap_or("").trim_start_matches('v').to_string();
        let notes = rel.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let portable = Self::is_portable_exe();
        let want_suffix = if portable { "portable.exe" } else { "setup.exe" };

        let assets = rel.get("assets").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let target_asset = assets.iter().find(|a| {
            a.get("name")
                .and_then(|n| n.as_str())
                .map(|n| n.ends_with(want_suffix))
                .unwrap_or(false)
        });
        let sha_asset = assets.iter().find(|a| {
            a.get("name").and_then(|n| n.as_str()) == Some("SHA256SUMS.txt")
        });

        let has_newer = is_newer_version(&tag, current_version);
        if has_newer {
            if let Some(asset) = target_asset {
                let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let url = asset.get("browser_download_url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let sha_url = sha_asset.and_then(|a| a.get("browser_download_url")).and_then(|v| v.as_str()).unwrap_or("").to_string();
                let mut st = self.state.lock();
                st.status = "available".into();
                st.version = tag.clone();
                st.notes = notes.clone();
                st.asset_name = name;
                st.asset_url = url;
                st.sha256_url = sha_url;
                st.downloaded = false;
                st.downloaded_path.clear();
                drop(st);
                self.emit_state(app);
                return json!({
                    "enabled": true,
                    "release": { "version": tag, "notes": notes }
                });
            }
        }

        let mut st = self.state.lock();
        st.status = "idle".into();
        st.version.clear();
        drop(st);
        self.emit_state(app);
        json!({ "enabled": true, "release": Value::Null })
    }

    pub async fn download_update(&self, app: &AppHandle) -> Value {
        self.cancel_flag.store(false, std::sync::atomic::Ordering::Relaxed);
        let (url, asset_name, sha_url, already_path) = {
            let st = self.state.lock();
            (
                st.asset_url.clone(),
                st.asset_name.clone(),
                st.sha256_url.clone(),
                st.downloaded_path.clone(),
            )
        };
        if !already_path.is_empty() && Path::new(&already_path).is_file() {
            return json!({ "success": true, "state": self.get_state() });
        }
        if url.is_empty() {
            return json!({ "success": false, "error": "没有可下载的更新包" });
        }
        {
            let mut st = self.state.lock();
            st.status = "downloading".into();
            st.percent = 0.0;
            st.error.clear();
        }
        self.emit_state(app);

        let update_dir = self.app_data_dir.join("updates");
        let _ = fs::create_dir_all(&update_dir);
        let target_path = update_dir.join(&asset_name);
        let tmp_path = update_dir.join(format!("{}.tmp", asset_name));

        let client = self.client.lock().clone();
        let expected_sha = if !sha_url.is_empty() {
            let r = match client.get(&sha_url).send().await {
                Ok(resp) if resp.status().is_success() => resp,
                Ok(resp) => {
                    let msg = format!("校验文件 SHA256SUMS.txt 下载失败: HTTP {}", resp.status());
                    self.set_error(app, &msg, false);
                    return json!({ "success": false, "error": msg, "state": self.get_state() });
                }
                Err(e) => {
                    let msg = format!("校验文件 SHA256SUMS.txt 获取异常: {}", format_error_chain(&e));
                    self.set_error(app, &msg, false);
                    return json!({ "success": false, "error": msg, "state": self.get_state() });
                }
            };
            let txt = r.text().await.unwrap_or_default();
            let Some(hash) = parse_sha256_line(&txt, &asset_name) else {
                let msg = "SHA256SUMS.txt 中未找到目标安装包校验摘要，已拒绝安装";
                self.set_error(app, msg, false);
                return json!({ "success": false, "error": msg, "state": self.get_state() });
            };
            Some(hash)
        } else {
            None
        };

        let resp = match client.get(&url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                let msg = format!("下载更新失败: HTTP {}", r.status());
                self.set_error(app, &msg, false);
                return json!({ "success": false, "error": msg, "state": self.get_state() });
            }
            Err(e) => {
                let msg = format!("下载更新失败: {}", format_error_chain(&e));
                self.set_error(app, &msg, false);
                return json!({ "success": false, "error": msg, "state": self.get_state() });
            }
        };

        let total = resp.content_length().unwrap_or(0);
        let Ok(mut file) = tokio::fs::File::create(&tmp_path).await else {
            self.set_error(app, "无法创建更新临时文件", false);
            return json!({ "success": false, "error": "无法创建更新临时文件" });
        };

        let mut hasher = Sha256::new();
        let mut downloaded = 0u64;
        let mut stream = resp.bytes_stream();
        let mut last_emit = std::time::Instant::now();
        while let Some(chunk_res) = stream.next().await {
            if self.cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                let mut st = self.state.lock();
                st.status = "available".into();
                st.percent = 0.0;
                drop(st);
                self.emit_state(app);
                return json!({ "success": true, "state": self.get_state() });
            }
            let Ok(chunk) = chunk_res else {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                self.set_error(app, "更新包下载流中断", false);
                return json!({ "success": false, "error": "更新包下载流中断", "state": self.get_state() });
            };
            hasher.update(&chunk);
            if file.write_all(&chunk).await.is_err() {
                drop(file);
                let _ = fs::remove_file(&tmp_path);
                self.set_error(app, "写入更新包失败", false);
                return json!({ "success": false, "error": "写入更新包失败", "state": self.get_state() });
            }
            downloaded += chunk.len() as u64;
            if total > 0 && last_emit.elapsed().as_millis() >= 150 {
                let mut st = self.state.lock();
                st.percent = ((downloaded as f64 / total as f64) * 100.0).min(99.9);
                drop(st);
                self.emit_state(app);
                last_emit = std::time::Instant::now();
            }
        }
        let _ = file.flush().await;
        drop(file);

        let actual_sha = hex::encode(hasher.finalize());
        if let Some(exp) = expected_sha {
            if !actual_sha.eq_ignore_ascii_case(&exp) {
                let _ = fs::remove_file(&tmp_path);
                self.set_error(app, "更新包 SHA256 校验未通过", false);
                return json!({ "success": false, "error": "更新包 SHA256 校验未通过", "state": self.get_state() });
            }
        }
        if !verify_windows_pe_header(&tmp_path) {
            let _ = fs::remove_file(&tmp_path);
            self.set_error(app, "更新包不是有效的 Windows 可执行文件", false);
            return json!({ "success": false, "error": "更新包不是有效的 Windows 可执行文件", "state": self.get_state() });
        }

        let _ = fs::remove_file(&target_path);
        if fs::rename(&tmp_path, &target_path).is_err() {
            self.set_error(app, "保存更新包失败", false);
            return json!({ "success": false, "error": "保存更新包失败", "state": self.get_state() });
        }

        {
            let mut st = self.state.lock();
            st.status = "downloaded".into();
            st.percent = 100.0;
            st.downloaded = true;
            st.downloaded_path = target_path.to_string_lossy().into_owned();
        }
        self.emit_state(app);
        json!({ "success": true, "state": self.get_state() })
    }

    pub fn cancel_update(&self, app: &AppHandle) -> Value {
        self.cancel_flag.store(true, std::sync::atomic::Ordering::Relaxed);
        self.emit_state(app);
        json!({ "success": true, "state": self.get_state() })
    }

    pub fn install_and_restart(&self, app: &AppHandle) -> Value {
        if self.cancel_flag.load(std::sync::atomic::Ordering::Relaxed) {
            return json!({ "success": false, "error": "更新已取消，请重新触发" });
        }
        let pkg_path = {
            let st = self.state.lock();
            PathBuf::from(&st.downloaded_path)
        };
        if !pkg_path.is_file() {
            self.set_error(app, "更新包不存在，请重新下载", false);
            return json!({ "success": false, "error": "更新包不存在，请重新下载" });
        }

        {
            let mut st = self.state.lock();
            st.status = "installing".into();
            st.error.clear();
        }
        self.emit_state(app);

        if Self::is_portable_exe() {
            let Ok(cur_exe) = std::env::current_exe() else {
                self.set_error(app, "无法定位当前程序路径", true);
                return json!({ "success": false, "error": "无法定位当前程序路径", "state": self.get_state() });
            };
            let old_exe = cur_exe.with_extension("exe.old");
            let _ = fs::remove_file(&old_exe);
            if let Err(e) = fs::rename(&cur_exe, &old_exe) {
                self.set_error(app, &format!("重命名运行中程序失败: {}", e), true);
                return json!({ "success": false, "error": format!("重命名运行中程序失败: {}", e), "state": self.get_state() });
            }
            if let Err(e) = fs::copy(&pkg_path, &cur_exe) {
                let _ = fs::rename(&old_exe, &cur_exe);
                self.set_error(app, &format!("写入新版程序失败，已自动回滚: {}", e), true);
                return json!({ "success": false, "error": format!("写入新版程序失败，已自动回滚: {}", e), "state": self.get_state() });
            }

            let pid = std::process::id().to_string();
            if let Err(e) = command_no_window(&cur_exe).args(["--wait-pid", &pid]).spawn() {
                let _ = fs::remove_file(&cur_exe);
                let _ = fs::rename(&old_exe, &cur_exe);
                self.set_error(app, &format!("拉起新版程序失败，已自动回滚: {}", e), true);
                return json!({ "success": false, "error": format!("拉起新版程序失败: {}", e), "state": self.get_state() });
            }
            app.exit(0);
            json!({ "success": true })
        } else {
            // 安装版启动 NSIS 安装器
            if let Err(e) = command_no_window(&pkg_path).args(["/S"]).spawn() {
                self.set_error(app, &format!("启动安装程序失败: {}", e), true);
                return json!({ "success": false, "error": format!("启动安装程序失败: {}", e), "state": self.get_state() });
            }
            app.exit(0);
            json!({ "success": true })
        }
    }

    fn set_error(&self, app: &AppHandle, msg: &str, downloaded: bool) {
        let mut st = self.state.lock();
        st.status = "error".into();
        st.error = msg.to_string();
        st.downloaded = downloaded;
        drop(st);
        self.emit_state(app);
    }
}

fn parse_sha256_line(txt: &str, asset_name: &str) -> Option<String> {
    for line in txt.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1].trim_start_matches('*') == asset_name {
            return Some(parts[0].to_string());
        }
    }
    None
}

fn verify_windows_pe_header(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    bytes.len() > 64 && &bytes[0..2] == b"MZ"
}

fn is_newer_version(remote: &str, local: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim_start_matches('v')
            .split('.')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect()
    };
    let r = parse(remote);
    let l = parse(local);
    for i in 0..r.len().max(l.len()) {
        let rv = *r.get(i).unwrap_or(&0);
        let lv = *l.get(i).unwrap_or(&0);
        if rv > lv {
            return true;
        }
        if rv < lv {
            return false;
        }
    }
    false
}

/// 主线程单实例前同步等待旧进程退出（用于便携版更新重启防单实例锁误杀）。
pub fn wait_for_parent_pid_if_requested() {
    let args: Vec<String> = std::env::args().collect();
    let Some(pos) = args.iter().position(|a| a == "--wait-pid") else {
        return;
    };
    let Some(pid_str) = args.get(pos + 1) else {
        return;
    };
    let Ok(target_pid) = pid_str.parse::<u32>() else {
        return;
    };
    if target_pid == 0 || target_pid == std::process::id() {
        return;
    }

    #[cfg(target_os = "windows")]
    unsafe {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, target_pid);
        if !handle.is_null() {
            let _ = WaitForSingleObject(handle, 15_000) == WAIT_OBJECT_0;
            CloseHandle(handle);
        }
    }
}

/// 后台异步清理便携版更新残留（*.old / *.tmp）。
pub fn spawn_cleanup_old_artifacts(app_data_dir: PathBuf) {
    std::thread::spawn(move || {
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                if let Ok(entries) = fs::read_dir(dir) {
                    for ent in entries.flatten() {
                        let name = ent.file_name().to_string_lossy().to_string();
                        if name.ends_with(".old") || name.ends_with(".tmp") {
                            let _ = fs::remove_file(ent.path());
                        }
                    }
                }
            }
        }
        let upd = app_data_dir.join("updates");
        if let Ok(entries) = fs::read_dir(upd) {
            for ent in entries.flatten() {
                if ent.file_name().to_string_lossy().ends_with(".tmp") {
                    let _ = fs::remove_file(ent.path());
                }
            }
        }
    });
}
