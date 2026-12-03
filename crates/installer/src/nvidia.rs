use crate::{Installer, Result};
use std::{fs, io::ErrorKind};

/// First PCI device ID of Turing, the oldest generation the open modules support.
const OPEN_MIN: u16 = 0x1E00;
/// First PCI device ID of Maxwell, the oldest generation the 580 driver supports.
const LEGACY_MIN: u16 = 0x1340;
const SECURE_BOOT: &str =
    "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";

#[derive(Debug, Clone, Copy, PartialEq)]
enum Driver {
    Open,
    Legacy580,
    Nouveau,
}

fn driver_for(device: u16) -> Driver {
    match device {
        OPEN_MIN.. => Driver::Open,
        LEGACY_MIN.. => Driver::Legacy580,
        _ => Driver::Nouveau,
    }
}

#[derive(Debug, PartialEq)]
struct Kernel {
    release: String,
    headers: String,
}

#[derive(Debug, PartialEq)]
enum Decision {
    NoGpu,
    /// The reason is shown to the user.
    Skip(String),
    Install {
        driver: Driver,
        kernels: Vec<Kernel>,
    },
}

fn skip(reason: impl Into<String>) -> Result<Decision> {
    Ok(Decision::Skip(reason.into()))
}

fn package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"@._+-".contains(&byte))
}

impl Installer {
    /// PCI device IDs of NVIDIA display controllers. Their audio and USB
    /// functions use other classes and unrelated ID ranges.
    fn nvidia_gpus(&self) -> Result<Vec<u16>> {
        let devices = match fs::read_dir(self.system("/sys/bus/pci/devices")) {
            Ok(devices) => devices,
            Err(cause) if cause.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(cause) => return Err(cause.into()),
        };
        let mut found = Vec::new();
        for entry in devices {
            let path = entry?.path();
            let read = |name: &str| fs::read_to_string(path.join(name)).unwrap_or_default();
            if read("vendor").trim() == "0x10de" && read("class").starts_with("0x03") {
                let id = read("device");
                found.push(u16::from_str_radix(id.trim().trim_start_matches("0x"), 16)?);
            }
        }
        Ok(found)
    }

    /// Decides what to do without changing the system.
    fn nvidia_decision(&self) -> Result<Decision> {
        let mut drivers = self.nvidia_gpus()?.into_iter().map(driver_for);
        let Some(driver) = drivers.next() else {
            return Ok(Decision::NoGpu);
        };
        if drivers.any(|other| other != driver) {
            return skip("These NVIDIA GPUs need different drivers, so none was installed.");
        }
        if driver == Driver::Nouveau {
            return skip(
                "This GPU is too old for an NVIDIA driver that works with Niri. Keeping the open-source nouveau driver.",
            );
        }
        let installed = "An NVIDIA driver is already installed. Leaving it unchanged.";
        if self.system("/usr/bin/nvidia-uninstall").exists() {
            return skip(installed);
        }
        match self.output("pacman", &["-T", "NVIDIA-MODULE"])?.code {
            0 => return skip(installed),
            127 => {}
            _ => return skip("Could not check for an installed NVIDIA driver."),
        }
        match fs::read(self.system(SECURE_BOOT)) {
            Ok(value) if value.get(4) != Some(&1) => {}
            Err(cause) if cause.kind() == ErrorKind::NotFound => {}
            _ => {
                return skip(
                    "Secure Boot is on or could not be checked. An unsigned NVIDIA driver would not load, so none was installed.",
                );
            }
        }
        let mut kernels = Vec::new();
        for entry in fs::read_dir(self.system("/usr/lib/modules"))? {
            let entry = entry?;
            // Directories without pkgbase are leftovers, not installed kernels.
            let pkgbase = match fs::read_to_string(entry.path().join("pkgbase")) {
                Ok(pkgbase) => pkgbase,
                Err(cause) if cause.kind() == ErrorKind::NotFound => continue,
                Err(cause) => return Err(cause.into()),
            };
            let pkgbase = pkgbase.trim();
            if !package_name(pkgbase) {
                return skip(format!("Unrecognised kernel package name: {pkgbase}"));
            }
            let headers = format!("{pkgbase}-headers");
            if !self.output("pacman", &["-T", &headers])?.success()
                && !self.output("pacman", &["-Si", &headers])?.success()
            {
                return skip(format!(
                    "Kernel headers {headers} are not available, so the NVIDIA driver cannot be built."
                ));
            }
            kernels.push(Kernel {
                release: entry.file_name().to_string_lossy().into_owned(),
                headers,
            });
        }
        if kernels.is_empty() {
            return skip("Could not identify an installed kernel.");
        }
        kernels.sort_by(|a, b| a.release.cmp(&b.release));
        Ok(Decision::Install { driver, kernels })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CommandOutput, Runner};
    use std::{
        cell::RefCell,
        collections::{HashMap, VecDeque},
        rc::Rc,
    };

    #[derive(Default)]
    struct State {
        calls: Vec<String>,
        replies: HashMap<String, VecDeque<(i32, String)>>,
    }
    struct Fake(Rc<RefCell<State>>);
    impl Runner for Fake {
        fn output(&self, program: &str, args: &[&str]) -> Result<CommandOutput> {
            let call = format!("{program} {}", args.join(" "));
            let mut state = self.0.borrow_mut();
            state.calls.push(call.clone());
            let (code, stdout) = state
                .replies
                .get_mut(&call)
                .and_then(VecDeque::pop_front)
                .unwrap_or_else(|| {
                    let missing = call == "pacman -T NVIDIA-MODULE";
                    (if missing { 127 } else { 0 }, String::new())
                });
            Ok(CommandOutput {
                code,
                stdout,
                stderr: String::new(),
            })
        }
        fn run(&self, program: &str, args: &[&str]) -> Result<()> {
            if self.output(program, args)?.success() {
                Ok(())
            } else {
                Err(crate::error(format!("{program} failed")))
            }
        }
        fn confirm(&self, _: &str) -> Result<bool> {
            panic!("NVIDIA setup must not prompt")
        }
        fn input(&self, _: &str) -> Result<String> {
            panic!("NVIDIA setup must not prompt")
        }
        fn available(&self, _: &str) -> bool {
            true
        }
        fn message(&self, _: std::fmt::Arguments<'_>, _: bool) {}
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        installer: Installer,
        state: Rc<RefCell<State>>,
    }
    impl Fixture {
        fn empty() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let state = Rc::new(RefCell::new(State::default()));
            let installer = Installer {
                source: dir.path().join("source"),
                home: dir.path().join("home"),
                root: dir.path().join("system"),
                backup: None,
                build_dir: None,
                optional_groups: Some(Vec::new()),
                runner: Box::new(Fake(state.clone())),
            };
            Self {
                _dir: dir,
                installer,
                state,
            }
        }
        /// An RTX 4060 with one stock kernel.
        fn card(device: &str) -> Self {
            let fixture = Self::empty();
            fixture.gpu("01:00.0", "0x10de", "0x030000", device);
            fixture.kernel("7.0-arch", "linux");
            fixture
        }
        fn file(&self, path: &str, contents: &[u8]) {
            let path = self.installer.system(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, contents).unwrap();
        }
        fn gpu(&self, slot: &str, vendor: &str, class: &str, device: &str) {
            for (name, value) in [("vendor", vendor), ("class", class), ("device", device)] {
                self.file(
                    &format!("/sys/bus/pci/devices/{slot}/{name}"),
                    format!("{value}\n").as_bytes(),
                );
            }
        }
        fn kernel(&self, release: &str, pkgbase: &str) {
            self.file(
                &format!("/usr/lib/modules/{release}/pkgbase"),
                format!("{pkgbase}\n").as_bytes(),
            );
        }
        fn reply(&self, call: &str, code: i32, stdout: &str) {
            self.state
                .borrow_mut()
                .replies
                .entry(call.into())
                .or_default()
                .push_back((code, stdout.into()));
        }
        fn mutated(&self) -> bool {
            self.state
                .borrow()
                .calls
                .iter()
                .any(|call| call.starts_with("sudo") || call.starts_with("yay"))
        }
        fn decision(&self) -> Decision {
            self.installer.nvidia_decision().unwrap()
        }
        fn installs(&self, expected: Driver) {
            match self.decision() {
                Decision::Install { driver, .. } => assert_eq!(driver, expected),
                other => panic!("expected install, got {other:?}"),
            }
        }
        fn skips(&self, reason: &str) {
            match self.decision() {
                Decision::Skip(message) => {
                    assert!(message.contains(reason), "{message}")
                }
                other => panic!("expected skip, got {other:?}"),
            }
            assert!(!self.mutated());
        }
    }

    const SECURE_BOOT: &str =
        "/sys/firmware/efi/efivars/SecureBoot-8be4df61-93ca-11d2-aa0d-00e098032b8c";

    #[test]
    fn id_boundaries_pick_the_driver() {
        for (id, driver) in [
            (0x128b, Driver::Nouveau),
            (0x133f, Driver::Nouveau),
            (0x1340, Driver::Legacy580),
            (0x1380, Driver::Legacy580),
            (0x1b80, Driver::Legacy580),
            (0x1d81, Driver::Legacy580),
            (0x1dff, Driver::Legacy580),
            (0x1e00, Driver::Open),
            (0x1f82, Driver::Open),
            (0x28e0, Driver::Open),
        ] {
            assert_eq!(driver_for(id), driver, "{id:#06x}");
        }
    }
    #[test]
    fn no_nvidia_gpu() {
        let f = Fixture::empty();
        f.gpu("65:00.0", "0x1002", "0x030000", "0x1900");
        assert_eq!(f.decision(), Decision::NoGpu);
    }
    #[test]
    fn missing_sysfs_is_no_gpu() {
        assert_eq!(Fixture::empty().decision(), Decision::NoGpu);
    }
    #[test]
    fn audio_function_ignored() {
        let f = Fixture::card("0x28e0");
        f.gpu("01:00.1", "0x10de", "0x040300", "0x1000");
        f.installs(Driver::Open);
    }
    #[test]
    fn three_d_controller_counts() {
        let f = Fixture::empty();
        f.gpu("01:00.0", "0x10de", "0x030200", "0x28e0");
        f.kernel("7.0-arch", "linux");
        f.installs(Driver::Open);
    }
    #[test]
    fn identical_class_cards_install() {
        let f = Fixture::card("0x28e0");
        f.gpu("02:00.0", "0x10de", "0x030000", "0x1f82");
        f.installs(Driver::Open);
    }
    #[test]
    fn mixed_generations_skip() {
        let f = Fixture::card("0x28e0");
        f.gpu("02:00.0", "0x10de", "0x030000", "0x1b80");
        f.skips("different drivers");
    }
    #[test]
    fn kepler_keeps_nouveau() {
        Fixture::card("0x128b").skips("nouveau");
    }
    #[test]
    fn module_provider_skips() {
        let f = Fixture::card("0x28e0");
        f.reply("pacman -T NVIDIA-MODULE", 0, "");
        f.skips("already installed");
    }
    #[test]
    fn unknown_module_query_skips() {
        let f = Fixture::card("0x28e0");
        f.reply("pacman -T NVIDIA-MODULE", 1, "");
        f.skips("Could not check");
    }
    #[test]
    fn run_file_driver_skips() {
        let f = Fixture::card("0x28e0");
        f.file("/usr/bin/nvidia-uninstall", b"");
        f.skips("already installed");
    }
    #[test]
    fn secure_boot_skips() {
        let f = Fixture::card("0x28e0");
        f.file(SECURE_BOOT, &[6, 0, 0, 0, 1]);
        f.skips("Secure Boot");
    }
    #[test]
    fn secure_boot_off_installs() {
        let f = Fixture::card("0x28e0");
        f.file(SECURE_BOOT, &[6, 0, 0, 0, 0]);
        f.installs(Driver::Open);
    }
    #[test]
    fn missing_headers_skip() {
        let f = Fixture::card("0x28e0");
        f.kernel("7.0-custom", "linux-custom");
        f.reply("pacman -T linux-custom-headers", 127, "");
        f.reply("pacman -Si linux-custom-headers", 1, "");
        f.skips("linux-custom-headers");
    }
    #[test]
    fn no_known_kernel_skips() {
        let f = Fixture::empty();
        f.gpu("01:00.0", "0x10de", "0x030000", "0x28e0");
        f.file("/usr/lib/modules/6.0-stale/modules.dep", b"");
        f.skips("kernel");
    }
    #[test]
    fn all_kernels_listed() {
        let f = Fixture::card("0x28e0");
        f.kernel("7.0-hardened", "linux-hardened");
        f.file("/usr/lib/modules/6.0-stale/modules.dep", b"");
        let Decision::Install { kernels, .. } = f.decision() else {
            panic!("expected install");
        };
        let found: Vec<_> = kernels
            .iter()
            .map(|k| (k.release.as_str(), k.headers.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("7.0-arch", "linux-headers"),
                ("7.0-hardened", "linux-hardened-headers")
            ]
        );
    }
}
