//! 更新 helper。
//!
//! 主进程不能覆盖正在运行的 exe，所以「立即安装」会把当前二进制复制到
//! 更新目录，用 `--apply-update <pid> <setup> <restart>` 启动这个副本，
//! 然后主进程退出。helper 等主进程结束后静默运行 NSIS 安装包，最后把
//! 应用重新拉起来。

use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use windows::Win32::{
    Foundation::{CloseHandle, WAIT_OBJECT_0},
    System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
};

use super::{INSTALLER_SILENT_ARG, updates_dir};

const HELPER_FLAG: &str = "--apply-update";
/// `CREATE_NO_WINDOW`：debug 构建也能隐藏 helper / 安装器的控制台窗口。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// 等待主进程退出的上限，避免异常情况下永远卡住。
const WAIT_PARENT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperArgs {
    pub parent_pid: u32,
    pub setup: PathBuf,
    pub restart: PathBuf,
}

/// 解析 helper 参数（不含 argv[0]）。
pub fn parse_helper_args<I>(args: I) -> Result<HelperArgs, String>
where
    I: IntoIterator<Item = OsString>,
{
    let args: Vec<OsString> = args.into_iter().collect();
    if args.len() != 4 || args[0].to_string_lossy() != HELPER_FLAG {
        return Err("更新 helper 参数无效".to_string());
    }

    let parent_pid = args[1]
        .to_string_lossy()
        .parse::<u32>()
        .map_err(|_| "更新 helper 的 PID 无效".to_string())?;

    Ok(HelperArgs {
        parent_pid,
        setup: PathBuf::from(&args[2]),
        restart: PathBuf::from(&args[3]),
    })
}

/// 当前进程是否是更新 helper；是则执行更新并返回退出码。
pub fn run_helper_from_args() -> Option<i32> {
    let mut args: Vec<OsString> = std::env::args_os().collect();
    if args.len() < 2 || args[1].to_string_lossy() != HELPER_FLAG {
        return None;
    }
    args.remove(0);

    let args = match parse_helper_args(args) {
        Ok(args) => args,
        Err(e) => {
            log(&e);
            return Some(2);
        }
    };

    Some(run_helper(args))
}

/// 启动更新 helper：等待当前进程退出后静默安装并重启。
pub fn launch_installer(setup: &Path, restart: &Path) -> Result<(), String> {
    let current_exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let dir = updates_dir()?;
    fs::create_dir_all(&dir).map_err(|e| format!("创建更新目录失败：{e}"))?;

    // 固定名字便于复用；如果旧 helper 还占着文件，就退回带 PID 的副本。
    let preferred = dir.join("AndroidMic-updater.exe");
    let _ = fs::remove_file(&preferred);
    let helper = if fs::copy(&current_exe, &preferred).is_ok() {
        preferred
    } else {
        let fallback = dir.join(format!(
            "AndroidMic-updater-{}.exe",
            std::process::id()
        ));
        fs::copy(&current_exe, &fallback).map_err(|e| format!("复制更新 helper 失败：{e}"))?;
        fallback
    };

    Command::new(&helper)
        .arg(HELPER_FLAG)
        .arg(std::process::id().to_string())
        .arg(setup)
        .arg(restart)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("启动更新 helper 失败：{e}"))?;

    Ok(())
}

fn run_helper(args: HelperArgs) -> i32 {
    cleanup_stale_helpers();
    log(&format!(
        "updater 启动，等待主进程 {} 退出（最多 {} 秒）",
        args.parent_pid,
        WAIT_PARENT_TIMEOUT.as_secs()
    ));

    wait_for_process(args.parent_pid, WAIT_PARENT_TIMEOUT);
    // 进程退出到文件句柄真正释放之间有一个很短的空档。
    std::thread::sleep(Duration::from_millis(500));

    log(&format!("运行安装包：{:?}", args.setup));
    match Command::new(&args.setup)
        .arg(INSTALLER_SILENT_ARG)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
    {
        Ok(status) => log(&format!("安装器退出：{status}")),
        Err(e) => log(&format!("无法运行安装器：{e}")),
    }

    // 安装失败也要把应用拉起来，避免用户既没更新成功也打不开程序。
    if args.restart.exists() {
        match Command::new(&args.restart).spawn() {
            Ok(_) => log("应用已重启"),
            Err(e) => log(&format!("重启应用失败：{e}")),
        }
    } else {
        log(&format!("重启目标不存在：{:?}", args.restart));
    }

    0
}

/// 等待进程退出；进程已经不存在或无法打开时直接返回。
fn wait_for_process(pid: u32, timeout: Duration) -> bool {
    // SAFETY: 只调用 Win32 的进程同步 API，句柄使用后立即关闭。
    let handle = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(handle) => handle,
        Err(e) => {
            log(&format!("无法打开主进程 {pid}（可能已退出）：{e}"));
            return true;
        }
    };

    let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
    let result = unsafe { WaitForSingleObject(handle, millis) };
    unsafe {
        let _ = CloseHandle(handle);
    }

    if result == WAIT_OBJECT_0 {
        true
    } else {
        log("等待主进程超时，仍然尝试安装");
        false
    }
}

/// 清掉之前更新留下的 helper 副本（当前正在运行的这个除外）。
fn cleanup_stale_helpers() {
    let Ok(current) = std::env::current_exe() else {
        return;
    };
    let Some(dir) = current.parent() else {
        return;
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path == current {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with("AndroidMic-updater") && name.ends_with(".exe") {
            let _ = fs::remove_file(path);
        }
    }
}

fn log(message: &str) {
    let Some(path) = updates_dir().ok().map(|dir| dir.join("updater.log")) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(
            file,
            "[{}] {message}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn parses_valid_helper_arguments() {
        let parsed = parse_helper_args(args(&[
            HELPER_FLAG,
            "4242",
            r"C:\updates\setup.exe",
            r"C:\Program Files\AndroidMic\android-mic.exe",
        ]))
        .unwrap();

        assert_eq!(parsed.parent_pid, 4242);
        assert_eq!(parsed.setup, PathBuf::from(r"C:\updates\setup.exe"));
        assert_eq!(
            parsed.restart,
            PathBuf::from(r"C:\Program Files\AndroidMic\android-mic.exe")
        );
    }

    #[test]
    fn rejects_wrong_flag_or_missing_values() {
        assert!(parse_helper_args(args(&["--other", "1", "a", "b"])).is_err());
        assert!(parse_helper_args(args(&[HELPER_FLAG, "1", "a"])).is_err());
        assert!(parse_helper_args(args(&[HELPER_FLAG, "not-a-pid", "a", "b"])).is_err());
    }

    #[test]
    fn silent_installer_argument_is_slash_s() {
        assert_eq!(INSTALLER_SILENT_ARG, "/S");
    }
}
