use std::fs;
use std::path::{Path, PathBuf};
use serde_json::{json, Value};
use crate::util::{command_no_window, tokio_command_no_window};

#[derive(Clone, Debug)]
pub struct FfmpegPaths {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
}

fn find_exe(name: &str, custom: Option<&str>, app_data_dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { format!("{}.exe", name) } else { name.to_string() };
    if let Some(c) = custom {
        let p = PathBuf::from(c.trim());
        if p.is_file() {
            return Some(p);
        }
        if p.is_dir() && p.join(&exe_name).is_file() {
            return Some(p.join(&exe_name));
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            for cand in [dir.join(&exe_name), dir.join("bin").join(&exe_name), dir.join("resources").join(&exe_name)] {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    let data_bin = app_data_dir.join("bin").join(&exe_name);
    if data_bin.is_file() {
        return Some(data_bin);
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn resolve_ffmpeg(custom_path: Option<&str>, app_data_dir: &Path) -> FfmpegPaths {
    let ffmpeg = find_exe("ffmpeg", custom_path, app_data_dir);
    let ffprobe = find_exe("ffprobe", None, app_data_dir).or_else(|| {
        ffmpeg.as_ref().and_then(|p| {
            let probe = p.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
            if probe.is_file() { Some(probe) } else { None }
        })
    });
    FfmpegPaths { ffmpeg, ffprobe }
}

pub fn get_ffmpeg_status(custom_path: Option<&str>, app_data_dir: &Path) -> Value {
    let paths = resolve_ffmpeg(custom_path, app_data_dir);
    let available = paths.ffmpeg.as_ref().map(|p| {
        command_no_window(p)
            .arg("-version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }).unwrap_or(false);
    json!({
        "available": available,
        "ffmpegPath": paths.ffmpeg.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "ffprobePath": paths.ffprobe.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        "message": if available { "FFmpeg 就绪" } else { "未检测到 ffmpeg.exe，可将 ffmpeg.exe 放到程序同目录或系统 PATH" }
    })
}

pub fn parse_hardware_encoders_output(txt: &str) -> (Vec<Value>, Vec<&'static str>, &'static str) {
    let mut encoders = Vec::new();
    let mut available = Vec::new();
    for (id, label, h264_pat, hevc_pat) in [
        ("nvenc", "NVIDIA NVENC", "h264_nvenc", "hevc_nvenc"),
        ("amf", "AMD AMF", "h264_amf", "hevc_amf"),
        ("qsv", "Intel QSV", "h264_qsv", "hevc_qsv"),
        ("mf", "MediaFoundation", "h264_mf", "hevc_mf"),
    ] {
        let h264 = txt.contains(h264_pat);
        let hevc = txt.contains(hevc_pat);
        if h264 || hevc {
            available.push(id);
        }
        encoders.push(json!({
            "id": id,
            "label": label,
            "h264": h264,
            "hevc": hevc,
        }));
    }
    let rec = available.first().copied().unwrap_or("cpu");
    (encoders, available, rec)
}

pub fn detect_hardware_encoders(custom_path: Option<&str>, app_data_dir: &Path) -> Value {
    let paths = resolve_ffmpeg(custom_path, app_data_dir);
    let Some(ffmpeg) = paths.ffmpeg else {
        return json!({
            "success": false,
            "error": "未检测到 ffmpeg.exe，无法检测硬件编码器",
            "encoders": [],
            "available": [],
            "recommended": "cpu",
        });
    };
    let out = command_no_window(&ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .output();
    match out {
        Ok(o) => {
            let txt = String::from_utf8_lossy(&o.stdout).to_string();
            let (encoders, available, rec) = parse_hardware_encoders_output(&txt);
            json!({
                "success": true,
                "encoders": encoders,
                "available": available,
                "recommended": rec,
            })
        }
        Err(e) => json!({
            "success": false,
            "error": format!("执行 FFmpeg 检测失败: {}", e),
            "encoders": [],
            "available": [],
            "recommended": "cpu",
        }),
    }
}

pub fn format_concat_list(inputs: &[PathBuf]) -> String {
    let mut content = String::new();
    for p in inputs {
        let normalized = p.to_string_lossy().replace('\\', "/");
        let escaped = normalized.replace('\'', "'\\''");
        content.push_str(&format!("file '{}'\n", escaped));
    }
    content
}

pub async fn merge_mp4_files(
    ffmpeg_path: &Path,
    inputs: &[PathBuf],
    output: &Path,
    compatible: bool,
) -> anyhow::Result<()> {
    if inputs.is_empty() {
        anyhow::bail!("没有可合并的分集文件");
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let list_path = output.with_extension("concat.txt");
    let content = format_concat_list(inputs);
    fs::write(&list_path, content)?;

    let mut cmd = tokio_command_no_window(ffmpeg_path);
    cmd.args([
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-protocol_whitelist",
        "file,pipe",
        "-f",
        "concat",
        "-safe",
        "0",
        "-i",
        &list_path.to_string_lossy(),
    ]);
    if compatible {
        cmd.args([
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "21",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
        ]);
    } else {
        cmd.args(["-c", "copy"]);
    }
    cmd.args(["-movflags", "+faststart", &output.to_string_lossy()]);

    let out = cmd.output().await;
    let _ = fs::remove_file(&list_path);
    let output_res = out?;
    if !output_res.status.success() {
        let err_msg = String::from_utf8_lossy(&output_res.stderr).trim().to_string();
        anyhow::bail!("FFmpeg 合并失败: {}", err_msg);
    }
    Ok(())
}

pub async fn transcode_to_h264(
    ffmpeg_path: &Path,
    input: &Path,
    output: &Path,
) -> anyhow::Result<()> {
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }
    let res = tokio_command_no_window(ffmpeg_path)
        .args([
            "-y",
            "-hide_banner",
            "-loglevel",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-i",
            &input.to_string_lossy(),
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "21",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            &output.to_string_lossy(),
        ])
        .output()
        .await?;
    if !res.status.success() {
        anyhow::bail!("转码失败: {}", String::from_utf8_lossy(&res.stderr).trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concat_list_normalizes_windows_separators_and_quotes() {
        let inputs = vec![
            PathBuf::from(r"D:\Downloads\短剧\ep'001.mp4"),
            PathBuf::from(r"C:\Temp\ep002.mp4"),
        ];
        let txt = format_concat_list(&inputs);
        assert_eq!(
            txt,
            "file 'D:/Downloads/短剧/ep'\\''001.mp4'\nfile 'C:/Temp/ep002.mp4'\n"
        );
    }

    #[test]
    fn parse_hardware_encoders_reports_h264_and_hevc() {
        let sample = " V..... h264_nvenc           NVIDIA NVENC H.264 encoder\n V..... hevc_nvenc           NVIDIA NVENC hevc encoder\n V..... h264_qsv             H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (Intel Quick Sync Video acceleration)\n";
        let (encoders, available, rec) = parse_hardware_encoders_output(sample);
        assert_eq!(rec, "nvenc");
        assert_eq!(available, vec!["nvenc", "qsv"]);
        let nv = encoders.iter().find(|e| e["id"] == "nvenc").unwrap();
        assert_eq!(nv["h264"], json!(true));
        assert_eq!(nv["hevc"], json!(true));
        let qsv = encoders.iter().find(|e| e["id"] == "qsv").unwrap();
        assert_eq!(qsv["h264"], json!(true));
        assert_eq!(qsv["hevc"], json!(false));
    }
}
