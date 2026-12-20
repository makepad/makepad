//! Install a single trial beside Raspberry Pi OS without redistributing its DTB.

use crate::config::{boot_config, DTB};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;

/// Complete a fresh kit containing the kernel and store packs. The Pi
/// supplies its own stock device tree and local settings at deploy time.
pub fn stage(dir: &Path) -> Result<(), String> {
    let deploy = include_str!("deploy-tryboot.sh").replace("@DTB@", DTB);
    let trial = boot_config(false, true);
    for (name, contents) in [
        ("tryboot.txt", trial.as_str()),
        ("deploy-tryboot.sh", deploy.as_str()),
        ("read-crash-ring.py", include_str!("read-crash-ring.py")),
    ] {
        let path = dir.join(name);
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if name.ends_with(".sh") { 0o700 } else { 0o600 });
        }
        options.open(&path).and_then(|mut file| file.write_all(contents.as_bytes()))
            .map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn kit_adds_trial_deployer_and_reader_and_keeps_the_owners_files() {
        let dir = crate::scratch_dir("pi5-kit").unwrap();
        let original = [("makepados.img", "image"), ("git.pack", "source"), ("apps.pack", "apps"),
            ("config.txt", "[all]\ndtparam=i2c_arm=on\n")];
        for (name, contents) in original {
            fs::write(dir.join(name), contents).unwrap();
        }
        stage(&dir).unwrap();
        assert_eq!(fs::read_dir(&dir).unwrap().count(), original.len() + 3);
        assert!(!dir.join(DTB).exists());
        assert_eq!(fs::read_to_string(dir.join("tryboot.txt")).unwrap(), boot_config(false, true));
        let path = dir.join("deploy-tryboot.sh");
        let script = fs::read_to_string(&path).unwrap();
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains(DTB) && !script.contains("@DTB@"));
        assert!(script.contains("sudo reboot \"0 tryboot\""));
        assert!(script.contains("sudo dd if=/dev/mem") && script.contains("count=16 | python3 ./read-crash-ring.py"));
        assert!(fs::read_to_string(dir.join("read-crash-ring.py")).unwrap().contains("MPCRING1"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_ne!(fs::metadata(path).unwrap().permissions().mode() & 0o100, 0);
        }
        fs::write(dir.join("tryboot.txt"), "existing trial").unwrap();
        assert!(stage(&dir).is_err());
        assert_eq!(fs::read_to_string(dir.join("tryboot.txt")).unwrap(), "existing trial");
        for (name, contents) in original {
            assert_eq!(fs::read_to_string(dir.join(name)).unwrap(), contents);
        }
        fs::remove_dir_all(dir).unwrap();
    }
}
