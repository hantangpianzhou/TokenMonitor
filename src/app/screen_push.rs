//! 图灵智显 3.5" 数显推送：管理一个常驻 TokenScreen.exe（--partial 局部刷新）。
//!
//! 设计要点：
//! - 单文件分发：exe 通过 `include_bytes!` 编进主程序，首次运行时释放到
//!   `%TEMP%` 并复用（大小不符则重写），目标机无需 Python 或第二个文件。
//! - 常驻进程：拉起一次 `TokenScreen.exe --partial`，首次 RESET + 全帧建基准，
//!   之后串口保持常开；数据变化 / 时钟每分钟变化只推脏矩形（几 KB、无 RESET、
//!   无黑屏），并每 10 分钟强制全帧校准一次重建基准，自愈屏幕与基准的失步。
//!   短命进程做不到——进程退出关串口后屏幕复位回待机，下一帧局部
//!   数据会打在空屏上（2026-11-19 实机验证）。
//! - 触发通知：扫描完成写一个空触发文件，常驻进程下一轮询（≤15s）推一帧局部。
//! - 生命周期：开关打开 / 程序启动时拉起；开关关闭 / 程序退出时 kill 释放 COM3。
//!   退出释放是双保险：正常退出走 `stop()`（按镜像名清 PyInstaller 引导进程 +
//!   脚本子进程），被强杀 / 崩溃 / 注销时由 Job Object（KILL_ON_JOB_CLOSE）
//!   随本进程结束终止整个推送进程树。
//! - 无黑框：Windows 下用 `CREATE_NO_WINDOW` 抑制子进程的控制台窗口。
//!
//! 本模块只在 `ui` feature（桌面主程序）下编译；TUI 构建不含它。

use std::io;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use crate::core::model::ScreenOrientation;

/// 内嵌的小屏推送程序（doc/prototype-turing-screen 的 PyInstaller 产物）。
const SCREEN_EXE: &[u8] = include_bytes!("../../assets/TokenScreen.exe");
const EXE_NAME: &str = "TokenScreen.exe";
/// 触发文件名，必须与 Python screen_loop.py 的 DEFAULT_TRIGGER 一致。
const TRIGGER_NAME: &str = "tm-screen-refresh.trigger";
/// 常驻进程轮询间隔：15s 让时钟变化最迟 15s 内上屏（用户要求每分钟即时刷新）。
const POLL_INTERVAL_SECS: u32 = 15;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct ScreenPush {
    child: Option<Child>,
    exe_path: Option<PathBuf>,
    trigger_path: Option<PathBuf>,
    /// The orientation the resident process was last started with. The pusher
    /// takes `--orient` once at spawn time, so a change means a restart; keeping
    /// it here lets a respawn (after an unexpected exit) keep the same one.
    orient: ScreenOrientation,
    /// Whether that process was started with `--flip-180` (picture turned 180°).
    /// Same spawn-time semantics as `orient`.
    flip: bool,
    /// Whether this instance ever got a pusher running. Only then may `stop()`
    /// sweep by image name — a `ScreenPush` that never spawned (unit tests,
    /// the app when the switch is off) must not touch a pusher it does not own
    /// (2026-12-01: the tests' `Drop` killed the session that was live on the
    /// developer's screen).
    started: bool,
}

impl ScreenPush {
    pub fn new() -> Self {
        Self {
            child: None,
            exe_path: None,
            trigger_path: None,
            orient: ScreenOrientation::default(),
            flip: false,
            started: false,
        }
    }

    /// Orientation the resident process is (or would be) running with.
    pub fn orient(&self) -> ScreenOrientation {
        self.orient
    }

    /// 确保 exe 已释放到临时目录；已存在且大小匹配则直接复用。
    fn ensure_exe(&mut self) -> io::Result<PathBuf> {
        if let Some(path) = &self.exe_path {
            let size_ok = std::fs::metadata(path)
                .map(|m| m.len() == SCREEN_EXE.len() as u64)
                .unwrap_or(false);
            if size_ok {
                return Ok(path.clone());
            }
        }
        let dir = std::env::temp_dir().join("tokenmonitor-screen");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(EXE_NAME);
        // 新实例（app 重启、测试）没有缓存路径，但 exe 可能已在磁盘上——且
        // 上一轮的常驻进程可能还在运行它：重写运行中的 exe 会撞共享冲突，
        // ensure_running 就永远起不来。载荷只在长度变化时才算更新，因此
        // 大小匹配就复用磁盘文件，绝不覆盖活进程。
        if let Ok(meta) = std::fs::metadata(&path) {
            if meta.len() == SCREEN_EXE.len() as u64 {
                self.exe_path = Some(path.clone());
                return Ok(path);
            }
        }
        std::fs::write(&path, SCREEN_EXE)?;
        self.exe_path = Some(path.clone());
        Ok(path)
    }

    /// 触发文件路径（惰性缓存），与 Python 侧默认触发文件一致。
    fn trigger_file(&mut self) -> io::Result<PathBuf> {
        if let Some(path) = &self.trigger_path {
            return Ok(path.clone());
        }
        let path = std::env::temp_dir().join(TRIGGER_NAME);
        self.trigger_path = Some(path.clone());
        Ok(path)
    }

    /// 常驻进程是否仍存活；若已退出则清掉失效的 Child 句柄。
    fn alive(&mut self) -> bool {
        let still = match self.child.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        };
        if !still {
            self.child = None;
        }
        still
    }

    /// 结束残留的推送进程（含 PyInstaller 的脚本子进程）。
    ///
    /// TokenScreen.exe 是 PyInstaller 单文件包，运行时是两层进程：引导进程
    /// （`Child` 句柄指向它）先解包，再拉起真正跑脚本的子进程。杀掉引导进程
    /// 不会连带杀子进程——子进程会继续持有 COM3，之后每次新拉起的进程都在
    /// 「重开 10/10 失败: PermissionError(13)」上退出，屏幕一直停在上一帧
    /// （2026-12-01 实机复现：13:52 与 14:31 的两个残留会话卡住其后全部尝试）。
    ///
    /// 本屏只允许一个推送进程（两个进程不可能同时持有串口），因此按镜像名清场
    /// 是安全的；只在 spawn 前或 stop 时调用，调用点都已确认本实例不再需要旧进程。
    fn kill_stale_instances(&self) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = Command::new("taskkill.exe")
                .args(["/F", "/IM", EXE_NAME])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
    }

    /// 确保常驻进程以 `orient` 方向、`flip` 翻转状态在运行。
    /// 返回 `Ok(true)` = 本次新拉起（首次会 RESET + 全帧建基准），
    /// `Ok(false)` = 已在运行（方向/翻转以启动参数定死，改了要 restart）。
    pub fn ensure_running(&mut self, orient: ScreenOrientation, flip: bool) -> io::Result<bool> {
        self.orient = orient;
        self.flip = flip;
        if self.alive() {
            return Ok(false);
        }
        // 先清残留：既不让他们继续占串口，也避免接下来覆盖 exe 时撞上共享冲突。
        self.kill_stale_instances();
        let exe = self.ensure_exe()?;
        // 清掉上一轮残留的触发文件，避免刚启动就连推两帧。
        let trigger = self.trigger_file()?;
        let _ = std::fs::remove_file(&trigger);

        // 日志落盘：stdout/stderr 写 %TEMP%/tokenmonitor-screen/push.log，
        // 屏幕不亮时可查原因。追加且超限截断。
        let log_path = exe.parent().map(|d| d.join("push.log"));
        let log_file = log_path.as_ref().and_then(|p| {
            if let Ok(m) = std::fs::metadata(p) {
                if m.len() > 512 * 1024 {
                    let _ = std::fs::remove_file(p);
                }
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .ok()
        });

        let mut cmd = Command::new(&exe);
        cmd.arg("--partial")
            .arg("--interval")
            .arg(POLL_INTERVAL_SECS.to_string())
            .arg("--orient")
            .arg(orient.key());
        if flip {
            cmd.arg("--flip-180");
        }
        cmd.arg("--trigger").arg(&trigger).stdin(Stdio::null());
        match log_file {
            Some(f) => {
                use std::io::Write as _;
                let mut stamp = f.try_clone();
                if let Ok(ref mut s) = stamp {
                    let _ = writeln!(s, "===== screen session start =====");
                }
                if let Ok(out) = f.try_clone() {
                    cmd.stdout(Stdio::from(out));
                } else {
                    cmd.stdout(Stdio::null());
                }
                if let Ok(err) = f.try_clone() {
                    cmd.stderr(Stdio::from(err));
                } else {
                    cmd.stderr(Stdio::null());
                }
            }
            None => {
                cmd.stdout(Stdio::null());
                cmd.stderr(Stdio::null());
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        self.child = Some(cmd.spawn()?);
        // 把刚拉起的进程放进「随本进程退出而终止」的 Job Object：
        // 正常退出走 stop()，但被任务管理器强杀 / 崩溃 / 系统注销时 Drop
        // 不会跑，旧进程会一直活着占 COM3 并继续刷屏。Job 句柄随进程关闭，
        // 内核会把整个进程树（引导进程 + 脚本子进程）一起干掉。
        #[cfg(windows)]
        if let Some(child) = self.child.as_ref() {
            job_object::track(child);
        }
        self.started = true;
        Ok(true)
    }

    /// Restart the resident process in a new orientation / flip state.
    ///
    /// `--orient` 与 `--flip-180` 都是启动参数，运行中的进程没法被告知转向，
    /// 所以切换 = kill → 以新参数重启。代价是一次 RESET + 全帧（~12 s，画面
    /// 本来也要按新装法整屏重画），换来立即生效，而不是等下次扫描。
    pub fn restart(&mut self, orient: ScreenOrientation, flip: bool) -> io::Result<bool> {
        self.stop(false);
        self.ensure_running(orient, flip)
    }

    /// 扫描完成回调：通知常驻进程推一帧。
    /// 进程若意外退出则先重新拉起（首次全帧自带一帧，无需再写触发文件）。
    pub fn notify(&mut self) -> io::Result<()> {
        if !self.alive() {
            self.ensure_running(self.orient, self.flip)?;
            return Ok(());
        }
        let trigger = self.trigger_file()?;
        // Python 侧只检查文件是否存在，空文件即可触发。
        std::fs::write(&trigger, b"")?;
        Ok(())
    }

    /// 停止常驻进程并清理触发文件，释放 COM3。
    ///
    /// `blank` = 同时熄灭屏幕：LCD 显存只靠 USB 供电维持，杀进程 / 关串口都
    /// 不会清掉最后一帧，屏会一直亮着旧画面（2026-12-01 实机确认）。真正不再
    /// 使用屏幕时（关开关、程序退出）必须补发一次 `SCREEN_OFF`；但切方向/翻转
    /// 这种马上要重启的场景传 `false`，避免无谓的关屏再点亮。
    pub fn stop(&mut self, blank: bool) {
        let owned = self.started;
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        self.child = None;
        self.started = false;
        // 只 kill 自己持有的句柄不够：TokenScreen.exe 是 PyInstaller 单文件包，
        // 运行时是「引导进程 → 脚本子进程」两层（实机：父 36192 → 子 15048），
        // Child 句柄对应的是引导进程，杀掉后脚本子进程仍活着并把 COM3 掊在手里。
        // 于是「关开关 → 开开关」永远拿不到串口、屏幕停在旧画面（2026-12-01
        // 实机复现）。这里按镜像名连子进程一起清掉。
        //
        // 仅限本实例真的拉起过进程时执行：引导进程可能先行退出，`child` 已空，
        // 但子进程仍在跑（这正是要清理的场景）；而从未启动过的实例（测试、开关
        // 未开）必须什么都不做，否则误杀别人的推送进程。
        if owned {
            self.kill_stale_instances();
            if blank {
                self.blank_screen();
            }
        }
        if let Some(path) = &self.trigger_path {
            let _ = std::fs::remove_file(path);
        }
    }

    /// 发一次 SCREEN_OFF 把屏幕熄灭：短命进程，发完命令即退出，不占住 COM3。
    ///
    /// 失败全部静默（退出路径上不能再抛错）；不进 Job Object——它本来就
    /// 几秒自退，而 App 退出时 Drop 正在跑，挂进 Job 会被连带杀掉而发不出命令。
    fn blank_screen(&mut self) {
        let Some(exe) = self.exe_path.clone() else {
            return;
        };
        let mut cmd = Command::new(&exe);
        cmd.arg("--off").stdin(Stdio::null());
        let _ = cmd.stdout(Stdio::null());
        let _ = cmd.stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let _ = cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = cmd.spawn();
    }
}

impl Drop for ScreenPush {
    fn drop(&mut self) {
        self.stop(true);
    }
}

/// Windows Job Object：让推送进程随本进程一起死。
///
/// 正常退出走 `stop()`；但进程被任务管理器结束、崩溃、或系统注销时 `Drop`
/// 不会执行，`TokenScreen.exe` 会一直在后台跑、占着 COM3 继续刷屏。把子进程
/// 放进一个设了 `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` 的 Job Object 后，进程一
/// 结束，内核关闭 Job 句柄，整个进程树（PyInstaller 引导进程 + 脚本子进程）
/// 被一并终止，串口随之释放。
///
/// Job 句柄有意泄露到进程结束：交给内核在退出时关闭，正是我们要的时机。
#[cfg(windows)]
mod job_object {
    use std::os::raw::{c_int, c_void};
    use std::process::Child;
    use std::sync::OnceLock;

    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION::LimitFlags`
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
    /// `JOBOBJECTINFOCLASS::JobObjectExtendedLimitInformation`
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: c_int = 9;
    const PROCESS_TERMINATE: u32 = 0x0001;
    const PROCESS_SET_QUOTA: u32 = 0x0100;

    /// `JOBOBJECT_BASIC_LIMIT_INFORMATION`
    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    /// `IO_COUNTERS`
    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    /// `JOBOBJECT_EXTENDED_LIMIT_INFORMATION`
    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attrs: *const c_void, name: *const u16) -> isize;
        fn SetInformationJobObject(
            job: isize,
            info_class: c_int,
            info: *const c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        fn CloseHandle(handle: isize) -> i32;
    }

    /// The process-lifetime job, created on first use. `None` when the OS refused
    /// to create or configure it — the caller then falls back to `taskkill`.
    fn job() -> Option<isize> {
        static JOB: OnceLock<Option<isize>> = OnceLock::new();
        *JOB.get_or_init(|| unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle == 0 {
                return None;
            }
            let mut info = ExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let len = std::mem::size_of::<ExtendedLimitInformation>() as u32;
            let ok = SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                &info as *const _ as *const c_void,
                len,
            );
            if ok == 0 {
                CloseHandle(handle);
                return None;
            }
            Some(handle)
        })
    }

    /// Put `child` (and anything it spawns afterwards) under the kill-on-close job.
    pub(super) fn track(child: &Child) {
        unsafe {
            let Some(job) = job() else { return };
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, child.id());
            if process == 0 {
                return;
            }
            let _ = AssignProcessToJobObject(job, process);
            CloseHandle(process);
        }
    }

    #[cfg(all(test, target_pointer_width = "64"))]
    mod tests {
        use super::*;

        /// The FFI structs must match the Win32 layout byte for byte: if they do
        /// not, `SetInformationJobObject` rejects the buffer and the exit-kill
        /// degrades to nothing (silently — it would look like the app just
        /// leaves the pusher running).
        #[test]
        fn extended_limit_information_matches_win32_layout() {
            assert_eq!(std::mem::size_of::<BasicLimitInformation>(), 64);
            assert_eq!(std::mem::size_of::<IoCounters>(), 48);
            assert_eq!(std::mem::size_of::<ExtendedLimitInformation>(), 144);
        }

        /// Creating and configuring the job is the whole mechanism; if the OS
        /// refuses it there is no exit-time release and only `taskkill` remains.
        #[test]
        fn kill_on_close_job_configures() {
            assert_ne!(job(), None, "the kill-on-close job should be usable");
        }

        /// End-to-end proof of the mechanism: a live child under a
        /// kill-on-close job dies when the job handle closes — which is exactly
        /// what the kernel does to this job when TokenMonitor's process ends.
        #[test]
        fn closing_the_job_kills_the_child() {
            use std::os::raw::c_void;
            use std::process::{Command, Stdio};
            use std::time::{Duration, Instant};

            let mut child = Command::new("cmd.exe")
                .args(["/c", "ping -n 30 127.0.0.1 > nul"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn a stand-in child");

            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                assert_ne!(job, 0, "create job");
                let mut info = ExtendedLimitInformation::default();
                info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let len = std::mem::size_of::<ExtendedLimitInformation>() as u32;
                assert_ne!(
                    SetInformationJobObject(
                        job,
                        JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                        &info as *const _ as *const c_void,
                        len,
                    ),
                    0,
                    "configure the job"
                );
                let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, child.id());
                assert_ne!(process, 0, "open the child");
                assert_ne!(
                    AssignProcessToJobObject(job, process),
                    0,
                    "assign the child"
                );
                CloseHandle(process);

                assert!(
                    matches!(child.try_wait(), Ok(None)),
                    "the child must still be running before the job closes"
                );
                CloseHandle(job);
            }

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "closing the job must terminate the child"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Single-file distribution hinges on the embedded exe being released to
    /// a usable path with the exact embedded byte count. Pin that invariant.
    #[test]
    fn embedded_exe_releases_with_matching_size() {
        let mut push = ScreenPush::new();
        let path = push.ensure_exe().expect("release embedded exe");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), EXE_NAME);
        let size = std::fs::metadata(&path).expect("stat released exe").len();
        assert_eq!(size, SCREEN_EXE.len() as u64);
        assert!(size > 0, "embedded exe must not be empty");
    }

    /// A second release reuses the same file (idempotent), so repeated scans
    /// never rewrite the 17 MB payload.
    #[test]
    fn repeated_release_reuses_cached_path() {
        let mut push = ScreenPush::new();
        let first = push.ensure_exe().expect("first release");
        let second = push.ensure_exe().expect("second release");
        assert_eq!(first, second);
    }

    /// Trigger file path must match the Python default so notify() is observed.
    #[test]
    fn trigger_file_matches_python_default() {
        let mut push = ScreenPush::new();
        let path = push.trigger_file().expect("trigger path");
        assert_eq!(path.file_name().unwrap().to_string_lossy(), TRIGGER_NAME);
        assert_eq!(path, std::env::temp_dir().join("tm-screen-refresh.trigger"));
    }
}
