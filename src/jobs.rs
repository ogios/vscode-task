use std::{
    env,
    fs::File,
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread,
};

use anyhow::{Context, Result};
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, FdFlag, fcntl},
    pty::{Winsize, openpty},
    sys::{
        signal::{Signal, killpg},
        termios::{SpecialCharacterIndices::VEOF, tcgetattr},
        wait::{Id, WaitPidFlag, waitid},
    },
    unistd::Pid,
};
use ratatui::{
    crossterm::terminal,
    style::{Color, Modifier, Style},
};
use vte::{Params, Parser, Perform};

use crate::config::Workspace;

pub enum JobEvent {
    Output(Vec<OutputSpan>),
    Finished(io::Result<ExitStatus>),
}

pub struct OutputSpan {
    pub text: String,
    pub style: Style,
}

pub struct Job {
    group: Arc<Mutex<Option<Pid>>>,
    pub stopping: bool,
}

impl Job {
    /// 同一次运行的任务及其依赖使用同一进程组和伪终端。
    pub fn start(
        workspace: &Workspace,
        label: &str,
        mut send: impl FnMut(JobEvent) -> bool + Send + 'static,
    ) -> Result<Self> {
        let (columns, rows) = terminal::size()?;
        let tty = openpty(
            &Winsize {
                ws_row: rows,
                ws_col: columns,
                ws_xpixel: 0,
                ws_ypixel: 0,
            },
            None,
        )
        .context("无法创建任务终端")?;
        fcntl(&tty.master, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        fcntl(&tty.slave, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        let settings = tcgetattr(&tty.slave)?;
        let mut reader = File::from(tty.master);
        // TUI 独占键盘，等待读取标准输入的任务先收到终端 EOF。
        reader.write_all(&[settings.control_chars[VEOF as usize]])?;
        let runner = env::current_exe().context("无法找到当前程序")?;
        let mut child = Command::new(runner)
            .arg("-C")
            .arg(&workspace.root)
            .arg("--file")
            .arg(&workspace.file)
            .arg("run")
            .arg("--")
            .arg(label)
            .process_group(0)
            .stdin(tty.slave.try_clone()?)
            .stdout(tty.slave.try_clone()?)
            .stderr(tty.slave)
            .spawn()
            .with_context(|| format!("无法启动 {label:?}"))?;
        let pid = Pid::from_raw(child.id() as i32);
        let group = Arc::new(Mutex::new(Some(pid)));
        let job = Self {
            group: Arc::clone(&group),
            stopping: false,
        };

        thread::spawn(move || {
            let mut parser = Parser::new();
            let mut text = OutputText::default();
            let mut chunk = [0; 8192];

            let read_result = loop {
                match reader.read(&mut chunk) {
                    Ok(0) => break Ok(()),
                    Ok(size) => {
                        parser.advance(&mut text, &chunk[..size]);
                        if !text.spans.is_empty()
                            && !send(JobEvent::Output(std::mem::take(&mut text.spans)))
                        {
                            break Ok(());
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    // Linux 在伪终端的从端全部关闭后返回 EIO。
                    Err(error) if error.raw_os_error() == Some(nix::libc::EIO) => break Ok(()),
                    Err(error) => {
                        let _ = signal_group(&group, Signal::SIGKILL);
                        break Err(error);
                    }
                }
            };
            drop(reader);
            let result = reap(&mut child, pid, &group);
            send(JobEvent::Finished(read_result.and(result)));
        });
        Ok(job)
    }

    /// 首次发送与终端 Ctrl-C 相同的信号。重复请求强制终止。
    pub fn stop(&mut self) -> Result<bool> {
        let signal = if self.stopping {
            Signal::SIGKILL
        } else {
            Signal::SIGINT
        };
        let sent = signal_group(&self.group, signal)?;
        self.stopping |= sent;
        Ok(sent)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        let _ = signal_group(&self.group, Signal::SIGKILL);
    }
}

fn signal_group(group: &Mutex<Option<Pid>>, signal: Signal) -> Result<bool> {
    let group = group.lock().unwrap();
    let Some(pid) = *group else { return Ok(false) };
    match killpg(pid, signal) {
        Ok(()) => Ok(true),
        Err(Errno::ESRCH) => Ok(false),
        Err(error) => Err(error).context("无法向任务进程组发送信号"),
    }
}

fn reap(child: &mut Child, pid: Pid, group: &Mutex<Option<Pid>>) -> io::Result<ExitStatus> {
    // 先等待退出，再持锁回收 PID，避免停止操作误用已回收的进程组号。
    loop {
        match waitid(Id::Pid(pid), WaitPidFlag::WEXITED | WaitPidFlag::WNOWAIT) {
            Ok(_) => break,
            Err(Errno::EINTR) => (),
            Err(error) => {
                let mut group = group.lock().unwrap();
                *group = None;
                return Err(error.into());
            }
        }
    }
    let mut group = group.lock().unwrap();
    let result = child.wait();
    *group = None;
    result
}

#[derive(Default)]
struct OutputText {
    spans: Vec<OutputSpan>,
    style: Style,
}

impl OutputText {
    fn push(&mut self, ch: char) {
        if let Some(last) = self.spans.last_mut()
            && last.style == self.style
        {
            last.text.push(ch);
            return;
        }
        self.spans.push(OutputSpan {
            text: ch.to_string(),
            style: self.style,
        });
    }
}

impl Perform for OutputText {
    fn print(&mut self, ch: char) {
        self.push(ch);
    }

    fn execute(&mut self, byte: u8) {
        if matches!(byte, b'\n' | b'\r' | b'\t') {
            self.push(char::from(byte));
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore || action != 'm' || !intermediates.is_empty() {
            return;
        }
        let palette = [
            Color::Black,
            Color::Red,
            Color::Green,
            Color::Yellow,
            Color::Blue,
            Color::Magenta,
            Color::Cyan,
            Color::Gray,
            Color::DarkGray,
            Color::LightRed,
            Color::LightGreen,
            Color::LightYellow,
            Color::LightBlue,
            Color::LightMagenta,
            Color::LightCyan,
            Color::White,
        ];
        let mut params = params.iter();
        while let Some(param) = params.next() {
            let code = param[0];
            match code {
                0 => self.style = Style::default(),
                1 => self.style = self.style.add_modifier(Modifier::BOLD),
                2 => self.style = self.style.add_modifier(Modifier::DIM),
                3 => self.style = self.style.add_modifier(Modifier::ITALIC),
                4 => self.style = self.style.add_modifier(Modifier::UNDERLINED),
                7 => self.style = self.style.add_modifier(Modifier::REVERSED),
                9 => self.style = self.style.add_modifier(Modifier::CROSSED_OUT),
                22 => self.style = self.style.remove_modifier(Modifier::BOLD | Modifier::DIM),
                23 => self.style = self.style.remove_modifier(Modifier::ITALIC),
                24 => self.style = self.style.remove_modifier(Modifier::UNDERLINED),
                27 => self.style = self.style.remove_modifier(Modifier::REVERSED),
                29 => self.style = self.style.remove_modifier(Modifier::CROSSED_OUT),
                30..=37 => self.style.fg = Some(palette[(code - 30) as usize]),
                40..=47 => self.style.bg = Some(palette[(code - 40) as usize]),
                90..=97 => self.style.fg = Some(palette[(code - 82) as usize]),
                100..=107 => self.style.bg = Some(palette[(code - 92) as usize]),
                39 => self.style.fg = None,
                49 => self.style.bg = None,
                38 | 48 => {
                    let color = match param {
                        [_, 2, _, r, g, b] => extended_color([2, *r, *g, *b].into_iter()),
                        [_, values @ ..] if !values.is_empty() => {
                            extended_color(values.iter().copied())
                        }
                        _ => extended_color(params.by_ref().map(|param| param[0])),
                    };
                    if let Some(color) = color {
                        if code == 38 {
                            self.style.fg = Some(color)
                        } else {
                            self.style.bg = Some(color)
                        }
                    }
                }
                _ => (),
            }
        }
    }
}

fn extended_color(mut values: impl Iterator<Item = u16>) -> Option<Color> {
    let byte = |value| u8::try_from(value).ok();
    match values.next()? {
        5 => Some(Color::Indexed(byte(values.next()?)?)),
        2 => {
            let first = values.next()?;
            let second = values.next()?;
            let third = values.next()?;
            let (r, g, b) = (byte(first)?, byte(second)?, byte(third)?);
            Some(Color::Rgb(r, g, b))
        }
        _ => None,
    }
}

/// 优先写入桌面剪贴板，终端会话可使用 OSC 52。
pub fn copy_text(text: &str, terminal: &mut impl Write) -> io::Result<()> {
    if env::var_os("WAYLAND_DISPLAY").is_some()
        && copy_with("wl-copy", &["--type", "text/plain;charset=utf-8"], text)
    {
        return Ok(());
    }
    if env::var_os("DISPLAY").is_some()
        && copy_with("xclip", &["-in", "-selection", "clipboard"], text)
    {
        return Ok(());
    }

    use base64::{Engine, engine::general_purpose::STANDARD};
    write!(terminal, "\x1b]52;c;{}\x07", STANDARD.encode(text))?;
    terminal.flush()
}

fn copy_with(program: &str, args: &[&str], text: &str) -> bool {
    let Ok(mut child) = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let written = child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .is_ok();
    child.wait().is_ok_and(|status| status.success()) && written
}
