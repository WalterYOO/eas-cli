//! 终端交互：隐藏输入密码、恢复回显、处理中断（Unix / Windows 分平台）。
//!
//! Unix 保留 `stty -echo` + self-pipe/poll 实现（SIGINT/SIGTERM → 130/143）。
//! Windows 使用 `SetConsoleMode` 关闭 `ENABLE_ECHO_INPUT`，`SetConsoleCtrlHandler`
//! 在 Ctrl-C/Ctrl-Break 时恢复回显并以 130 退出（Windows 无 SIGTERM）。

use crate::error::{Error, Result};

/// 幂等 RAII 清理器：显式 `restore()` 与 `Drop` 都只会执行 action 一次。
pub struct DropGuard<F: FnOnce()> {
    action: Option<F>,
}

impl<F: FnOnce()> DropGuard<F> {
    pub fn new(action: F) -> Self {
        Self {
            action: Some(action),
        }
    }

    pub fn restore(&mut self) {
        if let Some(action) = self.action.take() {
            action();
        }
    }
}

impl<F: FnOnce()> Drop for DropGuard<F> {
    fn drop(&mut self) {
        self.restore();
    }
}

fn strip_line_ending(line: &str) -> &str {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.strip_suffix('\r').unwrap_or(line)
}

/// 从非回显终端读取一行密码。
///
/// `prompt` 原样输出到 stderr 后等待输入；`not_a_tty_error` 在 stdin 不是终端时返回。
pub fn read_secret_interactive(prompt: &str, not_a_tty_error: &str) -> Result<String> {
    imp::read_secret_interactive(prompt, not_a_tty_error)
}

#[cfg(unix)]
mod imp {
    use super::*;
    use std::io::{BufRead, ErrorKind, IsTerminal, Write};
    use std::os::unix::io::AsRawFd;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicI32, Ordering};

    fn run_stty(arg: &str) -> std::io::Result<std::process::ExitStatus> {
        Command::new("stty")
            .arg(arg)
            .stdin(Stdio::inherit())
            .status()
    }

    /// 关闭终端回显；返回的 guard 在显式 `restore()`、Drop 或 panic unwind 时恢复一次。
    fn disable_terminal_echo() -> Result<DropGuard<impl FnOnce()>> {
        let disable = run_stty("-echo")
            .map_err(|err| Error::Config(format!("failed to disable terminal echo: {err}")))?;
        if !disable.success() {
            return Err(Error::Config(
                "failed to disable terminal echo (stty -echo)".to_string(),
            ));
        }
        Ok(DropGuard::new(|| match run_stty("echo") {
            Ok(status) if status.success() => {}
            _ => eprintln!("eas-cli: warning: failed to restore terminal echo; run `stty echo`"),
        }))
    }

    static PENDING_SIGNAL: AtomicI32 = AtomicI32::new(0);
    static WAKE_PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    /// SIGINT/SIGTERM 处理器：只做 async-signal-safe 的原子写与 `write` 到 self-pipe，
    /// 由主线程恢复终端状态后以 128+signal 退出。
    extern "C" fn handle_termination_signal(signal: libc::c_int) {
        PENDING_SIGNAL.store(signal, Ordering::SeqCst);
        let fd = WAKE_PIPE_WRITE_FD.load(Ordering::SeqCst);
        if fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                libc::write(fd, std::ptr::addr_of!(byte).cast(), 1);
            }
        }
    }

    /// 安装 SIGINT/SIGTERM 处理器与 self-pipe；Drop 时恢复旧处理器并关闭管道。
    struct SignalGuard {
        old_int: libc::sighandler_t,
        old_term: libc::sighandler_t,
        pipe_read: libc::c_int,
        pipe_write: libc::c_int,
    }

    impl SignalGuard {
        fn install() -> Result<Self> {
            let mut fds = [0 as libc::c_int; 2];
            let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
            if rc != 0 {
                return Err(Error::Config(format!(
                    "failed to create signal pipe: {}",
                    std::io::Error::last_os_error()
                )));
            }
            PENDING_SIGNAL.store(0, Ordering::SeqCst);
            WAKE_PIPE_WRITE_FD.store(fds[1], Ordering::SeqCst);
            let handler = handle_termination_signal as *const () as libc::sighandler_t;
            let old_int = unsafe { libc::signal(libc::SIGINT, handler) };
            let old_term = unsafe { libc::signal(libc::SIGTERM, handler) };
            Ok(Self {
                old_int,
                old_term,
                pipe_read: fds[0],
                pipe_write: fds[1],
            })
        }

        fn pipe_read(&self) -> libc::c_int {
            self.pipe_read
        }
    }

    impl Drop for SignalGuard {
        fn drop(&mut self) {
            WAKE_PIPE_WRITE_FD.store(-1, Ordering::SeqCst);
            unsafe {
                libc::signal(libc::SIGINT, self.old_int);
                libc::signal(libc::SIGTERM, self.old_term);
                libc::close(self.pipe_read);
                libc::close(self.pipe_write);
            }
        }
    }

    /// 等待 stdin 可读或 self-pipe 收到信号；返回 `Ok(true)` 表示收到 SIGINT/SIGTERM。
    fn poll_stdin_or_interrupt(pipe_read: libc::c_int, stdin_fd: libc::c_int) -> Result<bool> {
        loop {
            if PENDING_SIGNAL.load(Ordering::SeqCst) != 0 {
                return Ok(true);
            }
            let mut fds = [
                libc::pollfd {
                    fd: stdin_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: pipe_read,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, 200) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                return Err(Error::Config(format!(
                    "failed to wait for terminal input: {err}"
                )));
            }
            if PENDING_SIGNAL.load(Ordering::SeqCst) != 0 || fds[1].revents != 0 {
                return Ok(true);
            }
            if fds[0].revents != 0 {
                return Ok(false);
            }
        }
    }

    /// 信号退出码约定：128 + signal（SIGINT=130，SIGTERM=143）。
    fn signal_exit_code(signal: i32) -> i32 {
        128 + signal
    }

    pub fn read_secret_interactive(prompt: &str, not_a_tty_error: &str) -> Result<String> {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Err(Error::Config(not_a_tty_error.to_string()));
        }

        let signal_guard = SignalGuard::install()?;
        let mut echo_guard = disable_terminal_echo()?;

        eprint!("{prompt}");
        let _ = std::io::stderr().flush();

        let stdin_fd = std::io::stdin().as_raw_fd();
        let mut line = String::new();
        let interrupted_signal = loop {
            if poll_stdin_or_interrupt(signal_guard.pipe_read(), stdin_fd)? {
                break Some(PENDING_SIGNAL.load(Ordering::SeqCst));
            }
            match stdin.lock().read_line(&mut line) {
                Ok(_) => break None, // 读到一行或 EOF
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(err) => {
                    echo_guard.restore();
                    eprintln!();
                    return Err(err.into());
                }
            }
        };

        // 无论正常返回还是被信号中断，都先恢复终端回显再输出换行/退出。
        echo_guard.restore();
        eprintln!();

        match interrupted_signal {
            Some(signal) => {
                PENDING_SIGNAL.store(0, Ordering::SeqCst);
                std::process::exit(signal_exit_code(signal));
            }
            None => Ok(strip_line_ending(&line).to_string()),
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use std::io::{BufRead, IsTerminal, Write};
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows_sys::Win32::Foundation::BOOL;
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetStdHandle, SetConsoleCtrlHandler, SetConsoleMode, CTRL_BREAK_EVENT,
        CTRL_C_EVENT, ENABLE_ECHO_INPUT, STD_INPUT_HANDLE,
    };

    const NO_MODE: u32 = u32::MAX;
    static ORIGINAL_MODE: AtomicU32 = AtomicU32::new(NO_MODE);

    unsafe extern "system" fn handle_ctrl_event(event: u32) -> BOOL {
        let mode = ORIGINAL_MODE.load(Ordering::SeqCst);
        if mode != NO_MODE {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            SetConsoleMode(handle, mode);
        }
        if matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT) {
            std::process::exit(130);
        }
        0
    }

    pub fn read_secret_interactive(prompt: &str, not_a_tty_error: &str) -> Result<String> {
        let stdin = std::io::stdin();
        if !stdin.is_terminal() {
            return Err(Error::Config(not_a_tty_error.to_string()));
        }

        let handle = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        let mut original_mode: u32 = 0;
        if unsafe { GetConsoleMode(handle, &mut original_mode) } == 0 {
            return Err(Error::Config(format!(
                "failed to read console mode: {}",
                std::io::Error::last_os_error()
            )));
        }
        ORIGINAL_MODE.store(original_mode, Ordering::SeqCst);
        // 先安装 Ctrl handler 再关闭回显，避免刚关回显即被中断而无法恢复。
        if unsafe { SetConsoleCtrlHandler(Some(handle_ctrl_event), 1) } == 0 {
            let err = std::io::Error::last_os_error();
            ORIGINAL_MODE.store(NO_MODE, Ordering::SeqCst);
            return Err(Error::Config(format!(
                "failed to install console control handler: {err}"
            )));
        }
        if unsafe { SetConsoleMode(handle, original_mode & !ENABLE_ECHO_INPUT) } == 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                SetConsoleCtrlHandler(Some(handle_ctrl_event), 0);
                SetConsoleMode(handle, original_mode);
            }
            ORIGINAL_MODE.store(NO_MODE, Ordering::SeqCst);
            return Err(Error::Config(format!(
                "failed to disable terminal echo: {err}"
            )));
        }
        let mut echo_guard = DropGuard::new(move || {
            // 先恢复回显，再卸载 handler，最后清除标记；避免清理期间 Ctrl-C
            // 进入 handler 时跳过已恢复的模式或看到半初始化状态。
            if unsafe { SetConsoleMode(handle, original_mode) } == 0 {
                eprintln!("eas-cli: warning: failed to restore terminal echo");
            }
            unsafe {
                SetConsoleCtrlHandler(Some(handle_ctrl_event), 0);
            }
            ORIGINAL_MODE.store(NO_MODE, Ordering::SeqCst);
        });

        eprint!("{prompt}");
        let _ = std::io::stderr().flush();

        let mut line = String::new();
        let result = stdin.lock().read_line(&mut line);
        echo_guard.restore();
        eprintln!();

        match result {
            Ok(_) => Ok(strip_line_ending(&line).to_string()),
            Err(err) => Err(err.into()),
        }
    }
}
