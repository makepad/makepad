//! Pi 5 EEPROM inputs from docs/hw-specs/rpi5-bcm2712-soc.md, sections 1–2.

/// Stock device tree supplied by the card owner.
pub const DTB: &str = "bcm2712-rpi-5-b.dtb";

/// Select the recovery kernel when `stage1` is set. Without a DTB this is
/// only an EEPROM test. The ARM64 entry requires a usable device tree in x0.
pub fn boot_config(stage1: bool, dtb: bool) -> String {
    let kernel = if stage1 { "stage1.img" } else { "makepados.img" };
    let mut text = format!("[pi5]\narm_64bit=1\nkernel={kernel}\n\
        framebuffer_depth=32\nframebuffer_ignore_alpha=1\nenable_uart=1\nuart_2ndstage=1\n");
    if dtb {
        text.push_str(&format!("os_check=1\ndevice_tree={DTB}\n"));
    } else {
        text.push_str("# Bare test only. MakepadOS needs a stock DTB for normal boot.\nos_check=0\ndevice_tree=\n");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_and_recovery_keep_uart_and_32_bit_scanout() {
        for (stage1, name) in [(false, "makepados.img"), (true, "stage1.img")] {
            let config = boot_config(stage1, true);
            assert_eq!(config.lines().next(), Some("[pi5]"));
            assert_eq!(config.lines().filter_map(|s| s.strip_prefix("kernel=")).collect::<Vec<_>>(), [name]);
            for setting in ["arm_64bit=1", "enable_uart=1", "uart_2ndstage=1", "framebuffer_depth=32",
                "framebuffer_ignore_alpha=1", "os_check=1", "device_tree=bcm2712-rpi-5-b.dtb"]
            {
                assert!(config.lines().any(|s| s == setting), "missing {setting}");
            }
        }
    }

    #[test]
    fn bare_mode_warns_and_does_not_reference_a_device_tree() {
        let config = boot_config(false, false);
        assert!(config.contains("Bare test only"));
        assert!(config.ends_with("os_check=0\ndevice_tree=\n"));
        assert!(!config.contains(".dtb"));
    }
}
