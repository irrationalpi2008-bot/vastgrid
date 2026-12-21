//! Persisted settings: a plain `key=value` text file (no serde) in the platform config dir.
use std::path::{Path, PathBuf};

/// Recent files remembered.
pub const MAX_RECENT: usize = 10;

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    fn as_str(self) -> &'static str {
        match self {
            ThemeChoice::System => "system",
            ThemeChoice::Light => "light",
            ThemeChoice::Dark => "dark",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "system" => Some(ThemeChoice::System),
            "light" => Some(ThemeChoice::Light),
            "dark" => Some(ThemeChoice::Dark),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Settings {
    pub theme: ThemeChoice,
    /// Outer window position and inner size in points: x, y, w, h.
    pub window: Option<[f32; 4]>,
    pub maximized: bool,
    /// Most recent first.
    pub recent: Vec<PathBuf>,
    pub show_stats: bool,
}

impl Settings {
    /// Parses the settings file; unknown keys and malformed lines are ignored.
    pub fn parse(text: &str) -> Self {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            match k.trim() {
                "theme" => s.theme = ThemeChoice::parse(v.trim()).unwrap_or_default(),
                "window" => {
                    let nums: Vec<f32> = v
                        .split(',')
                        .filter_map(|n| n.trim().parse().ok())
                        .filter(|n: &f32| n.is_finite())
                        .collect();
                    if let [x, y, w, h] = nums[..] {
                        if w >= 200.0 && h >= 150.0 {
                            s.window = Some([x, y, w, h]);
                        }
                    }
                }
                "maximized" => s.maximized = v.trim() == "true",
                "show_stats" => s.show_stats = v.trim() == "true",
                "recent" if !v.is_empty() && s.recent.len() < MAX_RECENT => {
                    s.recent.push(PathBuf::from(v))
                }
                _ => {}
            }
        }
        s
    }

    /// Serialises in the format [`Settings::parse`] reads.
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "# vastgrid settings\ntheme={}\nmaximized={}\nshow_stats={}\n",
            self.theme.as_str(),
            self.maximized,
            self.show_stats
        );
        if let Some([x, y, w, h]) = self.window {
            out.push_str(&format!("window={x},{y},{w},{h}\n"));
        }
        for p in &self.recent {
            if let Some(s) = p.to_str() {
                if !s.contains('\n') {
                    out.push_str(&format!("recent={s}\n"));
                }
            }
        }
        out
    }

    /// Moves `path` to the front of the recent list.
    pub fn add_recent(&mut self, path: &Path) {
        self.recent.retain(|p| p != path);
        self.recent.insert(0, path.to_path_buf());
        self.recent.truncate(MAX_RECENT);
    }

    /// Default location: `<config dir>/vastgrid/settings.txt`.
    pub fn default_path() -> Option<PathBuf> {
        directories::ProjectDirs::from("org", "vastgrid", "vastgrid")
            .map(|d| d.config_dir().join("settings.txt"))
    }

    /// Loads from `path` (defaults when missing or unreadable).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .map(|t| Settings::parse(&t))
            .unwrap_or_default()
    }

    /// Writes atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, self.to_text())?;
        std::fs::rename(tmp, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let mut s = Settings {
            theme: ThemeChoice::Dark,
            window: Some([10.0, 20.0, 1280.0, 800.0]),
            maximized: true,
            recent: vec!["/a/b=c.csv".into()],
            show_stats: true,
        };
        s.add_recent(Path::new("/x.csv"));
        s.add_recent(Path::new("/a/b=c.csv"));
        assert_eq!(s.recent[0], PathBuf::from("/a/b=c.csv"));
        assert_eq!(Settings::parse(&s.to_text()), s);
        for i in 0..20 {
            s.add_recent(Path::new(&format!("/f{i}")));
        }
        assert_eq!(s.recent.len(), MAX_RECENT);
    }

    #[test]
    fn tolerant_parse() {
        let s = Settings::parse("garbage\ntheme=purple\nwindow=1,2,3\nwindow=0,0,10,10\nrecent=\n");
        assert_eq!(s, Settings::default());
        let dir = std::env::temp_dir().join(format!("vg-settings-{}", std::process::id()));
        let path = dir.join("settings.txt");
        let s = Settings {
            theme: ThemeChoice::Light,
            ..Settings::default()
        };
        s.save(&path).unwrap();
        assert_eq!(Settings::load(&path), s);
        assert_eq!(Settings::load(&dir.join("missing")), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
