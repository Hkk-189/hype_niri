use std::os::unix::process::CommandExt;
use std::{
    fs::File,
    io::{self, IsTerminal, Read, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
pub mod config;
pub mod core;
mod flow;
mod nvidia;
pub mod packages;
pub mod system;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
pub fn error(message: impl Into<String>) -> Box<dyn std::error::Error> {
    io::Error::other(message.into()).into()
}

fn terminal_color(is_terminal: bool) -> bool {
    is_terminal
        && std::env::var_os("NO_COLOR").is_none()
        && std::env::var_os("TERM").as_deref() != Some("dumb".as_ref())
}
#[derive(Debug, Default, Clone)]
pub struct CommandOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}
impl CommandOutput {
    pub fn success(&self) -> bool {
        self.code == 0
    }
}
pub trait Runner {
    fn output(&self, program: &str, args: &[&str]) -> Result<CommandOutput>;
    fn run(&self, program: &str, args: &[&str]) -> Result<()>;
    fn confirm(&self, prompt: &str) -> Result<bool>;
    fn confirm_explicit(&self, prompt: &str) -> Result<bool> {
        let answer = self.input(&format!("{prompt} [y/N] "))?;
        Ok(matches!(
            answer.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    }
    fn input(&self, prompt: &str) -> Result<String>;
    fn input_or_default(&self, prompt: &str, _default: &str) -> Result<String> {
        self.input(prompt)
    }
    fn available(&self, program: &str) -> bool;
    fn unattended(&self) -> bool {
        false
    }
    fn message(&self, message: std::fmt::Arguments<'_>, warning: bool) {
        if warning {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    }
    fn run_logged(&self, program: &str, args: &[&str], _log: &Path) -> Result<()> {
        self.run(program, args)
    }
    /// While active, interrupts and a lost terminal must not stop commands,
    /// so a half-installed driver can still be verified or undone.
    fn shield(&self, _active: bool) -> Result<()> {
        Ok(())
    }
}

static SHIELDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_shielded(active: bool) {
    SHIELDED.store(active, std::sync::atomic::Ordering::Relaxed);
}

pub fn shielded() -> bool {
    SHIELDED.load(std::sync::atomic::Ordering::Relaxed)
}

/// A shielded command cannot read the terminal, so sudo and yay must not ask.
pub fn no_prompt<'a>(program: &str, args: &[&'a str]) -> Vec<&'a str> {
    let mut args = args.to_vec();
    match program {
        "sudo" if args.first() != Some(&"-n") => args.insert(0, "-n"),
        "yay" if !args.contains(&"--sudoflags") => {
            let at = 1.min(args.len());
            args.splice(at..at, ["--sudoflags", "-n"]);
        }
        _ => {}
    }
    args
}

/// Starts commands outside the terminal's foreground process group while
/// shielded, so Ctrl+C cannot kill a DKMS build and leave pacman waiting.
pub fn spawn_command(program: &str, args: &[&str]) -> Command {
    let mut command = Command::new(program);
    if shielded() {
        command
            .args(no_prompt(program, args))
            .process_group(0)
            .stdin(Stdio::null());
    } else {
        command.args(args).stdin(Stdio::inherit());
    }
    command
}

/// Renews the sudo login every minute until dropped.
pub struct KeepAlive {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl KeepAlive {
    pub fn start() -> Self {
        use std::sync::atomic::Ordering;
        const POLL: std::time::Duration = std::time::Duration::from_millis(100);
        const SUDO_REFRESH: std::time::Duration = std::time::Duration::from_secs(60);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut waited = std::time::Duration::ZERO;
            while !flag.load(Ordering::Relaxed) {
                std::thread::sleep(POLL);
                waited += POLL;
                if waited >= SUDO_REFRESH {
                    waited = std::time::Duration::ZERO;
                    let _ = Command::new("sudo")
                        .args(["-n", "-v"])
                        .process_group(0)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                }
            }
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }
}

impl Drop for KeepAlive {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

static PLAIN_KEEP_ALIVE: std::sync::Mutex<Option<KeepAlive>> = std::sync::Mutex::new(None);
pub struct ProcessRunner;
impl ProcessRunner {
    fn read_input(prompt: &str, default: Option<&str>) -> Result<String> {
        if terminal_color(io::stderr().is_terminal()) {
            eprint!("  \x1b[1;33m>\x1b[0m {prompt}");
        } else {
            eprint!("  > {prompt}");
        }
        if let Some(answer) = default {
            eprint!("({answer} in {}s) ", core::CONFIRM_TIMEOUT.as_secs());
        }
        io::stderr().flush()?;
        if let Some(answer) = default {
            let mut input = libc::pollfd {
                fd: libc::STDIN_FILENO,
                events: libc::POLLIN,
                revents: 0,
            };
            let ready =
                unsafe { libc::poll(&mut input, 1, core::CONFIRM_TIMEOUT.as_millis() as i32) };
            if ready < 0 {
                return Err(io::Error::last_os_error().into());
            }
            if ready == 0 {
                // Discard unfinished input so it cannot answer the next prompt.
                if unsafe { libc::tcflush(input.fd, libc::TCIFLUSH) } != 0 {
                    return Err(io::Error::last_os_error().into());
                }
                eprintln!("{answer}");
                return Ok(answer.to_owned());
            }
        }
        let mut terminal = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        let mut answer = [0; 4096];
        let count = terminal.read(&mut answer)?;
        if count == 0 {
            return Err(error("Terminal input ended; installation stopped"));
        }
        Ok(String::from_utf8_lossy(&answer[..count]).trim().to_owned())
    }
}

impl Runner for ProcessRunner {
    fn run_logged(&self, program: &str, args: &[&str], log: &Path) -> Result<()> {
        use std::{
            fs::OpenOptions,
            io::Read,
            sync::{Arc, Mutex},
        };
        let file = Arc::new(Mutex::new(
            OpenOptions::new().create(true).append(true).open(log)?,
        ));
        let mut child = spawn_command(program, args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| error("Missing command stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| error("Missing command stderr"))?;
        fn stream(
            mut input: impl Read,
            mut terminal: impl Write,
            log: Arc<Mutex<std::fs::File>>,
        ) -> io::Result<()> {
            let mut buffer = [0u8; 4096];
            loop {
                let count = input.read(&mut buffer)?;
                if count == 0 {
                    return Ok(());
                }
                terminal.write_all(&buffer[..count])?;
                terminal.flush()?;
                log.lock()
                    .map_err(|_| io::Error::other("Log lock failed"))?
                    .write_all(&buffer[..count])?;
            }
        }
        let log_out = file.clone();
        let out = std::thread::spawn(move || stream(stdout, io::stdout(), log_out));
        let err = std::thread::spawn(move || stream(stderr, io::stderr(), file));
        let status = child.wait()?;
        for thread in [out, err] {
            thread
                .join()
                .map_err(|_| error("Command log reader failed"))??;
        }
        if status.success() {
            Ok(())
        } else {
            Err(error(format!("{program} failed ({status})")))
        }
    }
    fn output(&self, program: &str, args: &[&str]) -> Result<CommandOutput> {
        let output = spawn_command(program, args).stdin(Stdio::null()).output()?;
        Ok(CommandOutput {
            code: output.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
    fn run(&self, program: &str, args: &[&str]) -> Result<()> {
        let status = spawn_command(program, args).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(error(format!("{program} failed ({status})")))
        }
    }
    fn confirm(&self, prompt: &str) -> Result<bool> {
        loop {
            let answer = self.input_or_default(&format!("{prompt} [Y/n] "), "Yes")?;
            match answer.trim().to_ascii_lowercase().as_str() {
                "" | "y" | "yes" => return Ok(true),
                "n" | "no" => return Ok(false),
                _ => eprintln!("Please answer y or n."),
            }
        }
    }
    fn input(&self, prompt: &str) -> Result<String> {
        Self::read_input(prompt, None)
    }
    fn input_or_default(&self, prompt: &str, default: &str) -> Result<String> {
        Self::read_input(prompt, Some(default))
    }
    fn available(&self, program: &str) -> bool {
        available(program)
    }
    fn shield(&self, active: bool) -> Result<()> {
        let mut keep_alive = PLAIN_KEEP_ALIVE.lock().unwrap_or_else(|p| p.into_inner());
        if active {
            // Ask for the password now: a shielded sudo cannot prompt.
            self.run("sudo", &["-v"])?;
            *keep_alive = Some(KeepAlive::start());
        } else {
            keep_alive.take();
        }
        set_shielded(active);
        Ok(())
    }
}
pub fn available(program: &str) -> bool {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: PathBuf| {
        p.is_file()
            && p.metadata()
                .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
    };
    if program.contains('/') {
        return executable(PathBuf::from(program));
    }
    std::env::var_os("PATH")
        .is_some_and(|paths| std::env::split_paths(&paths).any(|p| executable(p.join(program))))
}
/// What happened to the NVIDIA driver, repeated in the final summary.
pub struct NvidiaNotice {
    pub message: String,
    pub reboot_unsafe: bool,
}
pub struct Installer {
    pub source: PathBuf,
    pub home: PathBuf,
    pub root: PathBuf,
    pub backup: Option<PathBuf>,
    pub runner: Box<dyn Runner>,
    /// None means package groups have not been selected yet.
    pub optional_groups: Option<Vec<String>>,
    pub build_dir: Option<tempfile::TempDir>,
    pub nvidia: Option<NvidiaNotice>,
}
impl Installer {
    pub(crate) fn note(&self, message: std::fmt::Arguments<'_>) {
        self.runner.message(message, false);
    }
    pub(crate) fn warn(&self, message: std::fmt::Arguments<'_>) {
        self.runner.message(message, true);
    }
    pub fn selected(&self, group: &str) -> bool {
        self.optional_groups
            .as_ref()
            .is_some_and(|groups| groups.iter().any(|name| name == group))
    }
    pub fn user(&self, relative: &str) -> PathBuf {
        self.home.join(relative)
    }
    pub fn system(&self, absolute: &str) -> PathBuf {
        self.root.join(absolute.trim_start_matches('/'))
    }
    pub fn confirm(&self, prompt: &str) -> Result<bool> {
        self.runner.confirm(prompt)
    }
    pub fn confirm_explicit(&self, prompt: &str) -> Result<bool> {
        self.runner.confirm_explicit(prompt)
    }
    pub fn command(&self, program: &str, args: &[&str]) -> Result<()> {
        self.runner.run(program, args)
    }
    pub fn output(&self, program: &str, args: &[&str]) -> Result<CommandOutput> {
        self.runner.output(program, args)
    }
    pub fn write_system(&self, absolute: &str, contents: &[u8], mode: u32) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let destination = self.system(absolute);
        if self.root != Path::new("/") || unsafe { libc::geteuid() } == 0 {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut staged = tempfile::NamedTempFile::new_in(
                destination
                    .parent()
                    .ok_or_else(|| error("No destination parent"))?,
            )?;
            staged.write_all(contents)?;
            staged
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(mode))?;
            staged.persist(&destination).map_err(|e| e.error)?;
            return Ok(());
        }
        let mut staged = tempfile::NamedTempFile::new()?;
        staged.write_all(contents)?;
        self.command(
            "sudo",
            &[
                "install",
                "-Dm",
                &format!("{mode:o}"),
                staged
                    .path()
                    .to_str()
                    .ok_or_else(|| error("Invalid staging path"))?,
                destination
                    .to_str()
                    .ok_or_else(|| error("Invalid destination"))?,
            ],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shielded_commands_leave_the_terminal_process_group() {
        let group = |runner: &ProcessRunner| {
            let reply = runner
                .output("sh", &["-c", "cut -d' ' -f5 /proc/$$/stat"])
                .unwrap();
            reply.stdout.trim().parse::<i32>().unwrap()
        };
        let own = unsafe { libc::getpgrp() };
        assert_eq!(group(&ProcessRunner), own);
        set_shielded(true);
        let shielded = group(&ProcessRunner);
        set_shielded(false);
        assert_ne!(shielded, own, "Ctrl+C would still reach the command");
        assert_eq!(group(&ProcessRunner), own);
    }
    #[test]
    fn shielded_sudo_and_yay_never_prompt() {
        assert_eq!(
            no_prompt("sudo", &["pacman", "-Rns", "x"]),
            ["-n", "pacman", "-Rns", "x"]
        );
        assert_eq!(no_prompt("sudo", &["-n", "-v"]), ["-n", "-v"]);
        assert_eq!(
            no_prompt("yay", &["-S", "--aur", "x"]),
            ["-S", "--sudoflags", "-n", "--aur", "x"]
        );
        assert_eq!(no_prompt("dkms", &["status"]), ["status"]);
    }
    #[test]
    fn failed_command_does_not_look_successful() {
        assert!(
            !CommandOutput {
                code: 1,
                ..Default::default()
            }
            .success()
        );
    }
    #[test]
    fn explicit_confirm_accepts_only_yes() {
        struct Answer(&'static str);
        impl Runner for Answer {
            fn output(&self, _: &str, _: &[&str]) -> Result<CommandOutput> {
                unreachable!()
            }
            fn run(&self, _: &str, _: &[&str]) -> Result<()> {
                unreachable!()
            }
            fn confirm(&self, _: &str) -> Result<bool> {
                Ok(true)
            }
            fn input(&self, _: &str) -> Result<String> {
                Ok(self.0.into())
            }
            fn available(&self, _: &str) -> bool {
                false
            }
        }
        for (answer, accepted) in [(" YES ", true), ("y", true), ("", false), ("n", false)] {
            assert_eq!(Answer(answer).confirm_explicit("Go?").unwrap(), accepted);
        }
    }
}
