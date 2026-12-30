use std::error::Error;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::process::Command;
use std::time::Duration;
use reqwest::Client;
use url::Url;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 构造不弹出控制台黑框的子进程命令（Windows 下强制加 CREATE_NO_WINDOW）。
pub fn command_no_window<S: AsRef<std::ffi::OsStr>>(program: S) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 构造不弹出黑框的 Tokio 异步子进程命令。
pub fn tokio_command_no_window<S: AsRef<std::ffi::OsStr>>(program: S) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// 展开 reqwest / std::error::Error 错误源链，避免丢失底层代理/TLS/连接根因。
pub fn format_error_chain(err: &dyn Error) -> String {
    let mut parts = vec![err.to_string()];
    let mut cur = err.source();
    while let Some(src) = cur {
        let msg = src.to_string();
        if !parts.last().map(|p| p == &msg).unwrap_or(false) {
            parts.push(msg);
        }
        cur = src.source();
    }
    parts.join(" -> ")
}

/// 构建用于外网接口/下载的 HTTP 客户端（启用 system-proxy 与 rustls）。
pub fn build_http_client(
    proxy_enabled: bool,
    proxy_mode: &str,
    proxy_host: &str,
    proxy_port: u16,
    proxy_user: &str,
    proxy_pass: &str,
    timeout_secs: u64,
) -> anyhow::Result<Client> {
    let mut builder = Client::builder()
        .read_timeout(Duration::from_secs(timeout_secs.max(15)))
        .connect_timeout(Duration::from_secs(10))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(5));

    if proxy_enabled {
        match proxy_mode {
            "direct" => {
                builder = builder.no_proxy();
            }
            "custom" => {
                let host = proxy_host.trim();
                if !host.is_empty() && proxy_port > 0 {
                    let scheme = if host.starts_with("http://") || host.starts_with("https://") {
                        host.to_string()
                    } else {
                        format!("http://{}:{}", host, proxy_port)
                    };
                    let mut proxy = reqwest::Proxy::all(&scheme)?;
                    if !proxy_user.trim().is_empty() {
                        proxy = proxy.basic_auth(proxy_user.trim(), proxy_pass);
                    }
                    builder = builder.proxy(proxy);
                }
            }
            _ => {
                // "system": reqwest default with `system-proxy` feature reads Windows registry / env proxy
            }
        }
    } else {
        builder = builder.no_proxy();
    }

    Ok(builder.build()?)
}

/// 本地回环客户端：显式禁用代理，避免命中系统代理导致 127.0.0.1 超时。
pub fn build_loopback_client(timeout_secs: u64) -> anyhow::Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(timeout_secs.max(2)))
        .build()?)
}

fn is_non_public_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64)
}

fn is_non_public_ipv6(ip: Ipv6Addr) -> bool {
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || ((ip.segments()[0] & 0xfe00) == 0xfc00)
        || ((ip.segments()[0] & 0xffc0) == 0xfe80)
        || ip.to_ipv4_mapped().map(is_non_public_ipv4).unwrap_or(false)
}

/// 校验证书化媒体/页面 URL 是否为公开 HTTPS/HTTP 公网地址（防止内网 SSRF）。
pub fn is_public_media_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "https" | "http") {
        return false;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") || lower.ends_with(".internal") {
        return false;
    }
    if let Ok(ip) = host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => !is_non_public_ipv4(v4),
            IpAddr::V6(v6) => !is_non_public_ipv6(v6),
        };
    }
    true
}

pub fn is_safe_https_url(raw: &str) -> bool {
    if !is_public_media_url(raw) {
        return false;
    }
    Url::parse(raw.trim())
        .map(|u| u.scheme() == "https")
        .unwrap_or(false)
}

pub fn sanitize_filename(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.trim().chars() {
        if matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || ch.is_control() {
            out.push('_');
        } else {
            out.push(ch);
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == ' ').to_string();
    if trimmed.is_empty() {
        "未命名短剧".to_string()
    } else {
        trimmed.chars().take(100).collect()
    }
}
