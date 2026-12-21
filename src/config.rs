use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use serde::Deserialize;

use crate::input::Action;

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Direction {
    #[default]
    Rtl,
    Ltr,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) folders: Vec<PathBuf>,
    pub(crate) recurse: bool,
    pub(crate) spread: bool,
    pub(crate) direction: Direction,
    pub(crate) cover: bool,
    pub(crate) preload: usize,
    pub(crate) full_page_jump: usize,
    pub(crate) half_page_jump: usize,
    pub(crate) slideshow_seconds: u64,
    pub(crate) slideshow_always_on_top: bool,
    pub(crate) slideshow_shuffle: bool,
    pub(crate) auto_update: bool,
    pub(crate) thumbnail_size: usize,
    #[serde(rename = "move")]
    pub(crate) move_keys: BTreeMap<char, PathBuf>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            folders: Vec::new(),
            recurse: false,
            spread: false,
            direction: Direction::Rtl,
            cover: true,
            preload: 4,
            full_page_jump: 10,
            half_page_jump: 5,
            slideshow_seconds: 5,
            slideshow_always_on_top: true,
            slideshow_shuffle: false,
            auto_update: true,
            thumbnail_size: 160,
            move_keys: BTreeMap::new(),
        }
    }
}

impl Config {
    pub(crate) fn load(explicit: Option<&Path>) -> Result<Self> {
        if let Some(path) = explicit {
            let path = std::path::absolute(path)?;
            if path.is_dir() {
                return Self::load_dir(&path);
            }
            return Self::read(path.parent().unwrap_or(&path), std::slice::from_ref(&path))
                .with_context(|| format!("loading {}", path.display()));
        }
        let Some(dir) = dirs::config_dir().map(|dir| dir.join("mihari")) else {
            return Ok(Self::default());
        };
        if !dir
            .try_exists()
            .with_context(|| format!("checking {}", dir.display()))?
        {
            return Ok(Self::default());
        }
        Self::load_dir(&dir)
    }

    fn load_dir(dir: &Path) -> Result<Self> {
        let files = teravars::discover_config_files(dir)
            .with_context(|| format!("discovering config files in {}", dir.display()))?;
        Self::read(dir, &files).with_context(|| format!("loading config from {}", dir.display()))
    }

    fn read(dir: &Path, files: &[PathBuf]) -> Result<Self> {
        if files.is_empty() {
            return Ok(Self::default());
        }
        let mut engine = teravars::Engine::default();
        let mut table =
            teravars::load_merged(files, &mut engine, &teravars::system_context())?.config;
        table.remove("vars");
        let mut config: Self = toml::Value::Table(table).try_into()?;
        ensure!(config.preload <= 8, "preload must be between 0 and 8");
        ensure!(
            config.full_page_jump > 0,
            "full_page_jump must be at least 1"
        );
        ensure!(
            config.half_page_jump > 0,
            "half_page_jump must be at least 1"
        );
        ensure!(
            crate::gallery::SIZES.contains(&config.thumbnail_size),
            "thumbnail_size must be one of 96, 128, 160, 224, 320"
        );
        ensure!(
            (1..=86_400).contains(&config.slideshow_seconds),
            "slideshow_seconds must be between 1 and 86400"
        );
        for folder in &mut config.folders {
            ensure!(
                !folder.as_os_str().is_empty(),
                "folders contains an empty path"
            );
            if folder.is_relative() {
                *folder = dir.join(&*folder);
            }
        }
        for (&key, folder) in &mut config.move_keys {
            ensure!(
                key.is_ascii_alphanumeric(),
                "move key {key:?} must be one ASCII letter or digit"
            );
            ensure!(
                Action::for_char(key).is_none(),
                "move key {key:?} is reserved"
            );
            ensure!(
                !folder.as_os_str().is_empty(),
                "move key {key:?} has an empty folder"
            );
            if folder.is_relative() {
                *folder = dir.join(&*folder);
            }
        }
        Ok(config)
    }
}

fn size_path() -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("mihari-state").join("thumbnail-size"))
}

pub(crate) fn saved_size(default: usize) -> usize {
    size_path().map_or(default, |path| read_size(&path, default))
}

fn read_size(path: &Path, default: usize) -> usize {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .filter(|size| crate::gallery::SIZES.contains(size))
        .unwrap_or(default)
}

pub(crate) fn save_size(size: usize) -> std::io::Result<()> {
    let Some(path) = size_path() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "No local settings directory",
        ));
    };
    write_size(&path, size)
}

fn write_size(path: &Path, size: usize) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(file, "{size}")?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_jump_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!((config.full_page_jump, config.half_page_jump), (10, 5));
        std::fs::write(&path, "full_page_jump = 17\nhalf_page_jump = 1\n[move]\nb = 'back'\nd = 'down'\ni = 'in'\n1 = 'one'").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!((config.full_page_jump, config.half_page_jump), (17, 1));
        assert_eq!(config.move_keys.len(), 4);
        for key in ["full_page_jump", "half_page_jump"] {
            for value in ["0", "-1", "1.5", "'2'", "true"] {
                let input = format!("{key} = {value}");
                std::fs::write(&path, &input).unwrap();
                let error = Config::load(Some(&path)).err().expect(&input);
                assert!(format!("{error:#}").contains(key), "{input}: {error:#}");
            }
        }
    }

    #[test]
    fn gallery_navigation_preserves_move_destination_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[move]\nm = 'lower'\nH = 'upper'").unwrap();
        let config = Config::load(Some(&path)).unwrap();
        assert!(config.move_keys.contains_key(&'m'));
        assert!(config.move_keys.contains_key(&'H'));
        std::fs::write(&path, "[move]\nh = 'reserved'").unwrap();
        let error = Config::load(Some(&path)).err().unwrap();
        assert!(format!("{error:#}").contains("move key 'h' is reserved"));
    }

    #[test]
    fn gallery_size_persists_and_invalid_state_falls_back() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("state").join("thumbnail-size");
        assert_eq!(read_size(&path, 128), 128);
        write_size(&path, 224)?;
        assert_eq!(read_size(&path, 128), 224);
        write_size(&path, 96)?;
        assert_eq!(read_size(&path, 128), 96);
        std::fs::write(&path, "broken")?;
        assert_eq!(read_size(&path, 128), 128);
        Ok(())
    }

    #[test]
    fn slideshow_shuffle_defaults_to_false_and_parses_bool() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "")?;
        assert!(!Config::load(Some(&path)).unwrap().slideshow_shuffle);

        std::fs::write(&path, "slideshow_shuffle = true\n[move]\nS = 'sorted'")?;
        let config = Config::load(Some(&path)).unwrap();
        assert!(config.slideshow_shuffle);
        assert_eq!(config.move_keys.get(&'S'), Some(&dir.path().join("sorted")));

        std::fs::write(&path, "slideshow_shuffle = false")?;
        assert!(!Config::load(Some(&path)).unwrap().slideshow_shuffle);

        for invalid in ["'true'", "1"] {
            std::fs::write(&path, format!("slideshow_shuffle = {invalid}"))?;
            let error = Config::load(Some(&path)).err().expect(invalid);
            assert!(
                format!("{error:#}").contains("slideshow_shuffle"),
                "{invalid}: {error:#}"
            );
        }
        Ok(())
    }
}
