//! The pictures that ship with the desktop, in the crate's resources. `WallpaperSource::Theme`
//! shows one of them where it ships; each is also copied into the person's pictures folder,
//! where the settings list it beside the person's own.
use std::path::{Path, PathBuf};

const DARK: &str = "prism_glass.jpg";
const LIGHT: &str = "dawn_horizon.jpg";
pub const SHIPPED: [&str; 3] = [DARK, "alpine_dusk.jpg", LIGHT];

/// Their folder, as `crate_resource_abs_path` names it.
pub const RESOURCES: &str = "makepad_app_wm/resources/wallpapers";

/// Where the desktop finds pictures; a build without a file system has neither folder.
#[derive(Clone, Debug, Default)]
pub struct Pictures {
    /// The person's.
    pub folder: Option<PathBuf>,
    pub shipped: Option<PathBuf>,
}

impl Pictures {
    /// The desktop's own picture for a dark or a light look.
    pub fn own(&self, dark: bool) -> Option<PathBuf> {
        let name = if dark { DARK } else { LIGHT };
        [&self.shipped, &self.folder].into_iter().flatten().map(|dir| dir.join(name)).find(|path| path.is_file())
    }

    /// The shipped pictures the person's folder lacks, where they ship.
    pub fn missing(&self) -> Vec<PathBuf> {
        let Some(shipped) = &self.shipped else { return Vec::new() };
        SHIPPED
            .iter()
            .filter(|name| !self.folder.as_ref().is_some_and(|folder| folder.join(name).exists()))
            .map(|name| shipped.join(name))
            .filter(|path| path.is_file())
            .collect()
    }

    /// Every picture there is to choose from, by name.
    pub fn all(&self) -> Vec<PathBuf> {
        let mut all = self.folder.as_deref().map(list).unwrap_or_default();
        all.extend(self.missing());
        all.sort_by(|a, b| a.file_name().cmp(&b.file_name()));
        all
    }

    /// Copies the missing pictures into the person's folder; a file that is there is left alone.
    pub fn seed(&self) -> std::io::Result<()> {
        let Some(folder) = &self.folder else { return Ok(()) };
        for from in self.missing() {
            let Some(name) = from.file_name() else { continue };
            std::fs::create_dir_all(folder)?;
            crate::ai_wallpaper::write_atomic(&folder.join(name), &std::fs::read(&from)?)?;
        }
        Ok(())
    }
}

/// The pictures directly in `dir`, in no order.
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                ["jpg", "jpeg", "png", "webp", "bmp", "gif"].iter().any(|known| e.eq_ignore_ascii_case(known))
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_widgets::image_cache::ImageBuffer;

    fn resources() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("resources/wallpapers")
    }

    #[test]
    fn the_shipped_pictures_decode() {
        for name in SHIPPED {
            let bytes = std::fs::read(resources().join(name)).unwrap();
            let picture = ImageBuffer::from_jpg(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((picture.width, picture.height, picture.data.len()), (1344, 756, 1344 * 756), "{name}");
            assert!(picture.data.iter().any(|pixel| *pixel != picture.data[0]), "{name} is one flat colour");
        }
    }

    #[test]
    fn seeding_fills_the_folder_once_and_leaves_the_persons_files() {
        let root = std::env::temp_dir().join(format!("makepad-wm-pictures-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pictures = Pictures { folder: Some(root.join("Wallpapers")), shipped: Some(resources()) };
        let folder = root.join("Wallpapers");
        // before the copy, and where it fails, they are chosen from where they ship
        assert_eq!((pictures.missing().len(), pictures.all().len()), (3, 3));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(DARK), b"the person's edit").unwrap();
        std::fs::write(folder.join("notes.txt"), b"not a picture").unwrap();
        std::fs::write(folder.join("Sea.PNG"), b"the person's own").unwrap();

        pictures.seed().unwrap();
        pictures.seed().unwrap();
        assert!(pictures.missing().is_empty());
        assert_eq!(std::fs::read(folder.join(DARK)).unwrap(), b"the person's edit");
        assert_eq!(std::fs::read(folder.join(LIGHT)).unwrap(), std::fs::read(resources().join(LIGHT)).unwrap());
        let names: Vec<_> = pictures.all().iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["Sea.PNG", "alpine_dusk.jpg", "dawn_horizon.jpg", "prism_glass.jpg"]);

        // the desktop's own is the shipped file, then the copy, then none
        assert_eq!(pictures.own(true), Some(resources().join(DARK)));
        let moved = Pictures { shipped: Some(root.join("gone")), ..pictures };
        assert_eq!(moved.own(false), Some(folder.join(LIGHT)));
        assert_eq!(Pictures::default().own(true), None);
        std::fs::remove_dir_all(&root).unwrap();
    }
}
