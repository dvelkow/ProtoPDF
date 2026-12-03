//! Preferences kept between runs: the theme and the recently opened files.
//! (The side panels are not remembered: every file opens with the sidebar
//! shown and the document panel hidden.) Stored as plain `key=value` lines in
//! `%APPDATA%\ProtoPDF\settings.txt` on Windows and
//! `~/.config/ProtoPDF/settings.txt` on Linux.

use std::path::{Path, PathBuf};

const MAX_RECENT: usize = 8;

pub struct Settings {
    pub light: bool,
    pub recent: Vec<PathBuf>,
    /// Windows: thumbprint of the certificate last signed with, chosen again next time.
    pub sign_cert: String,
    /// Width of the left sidebar in points.
    pub sidebar_w: f32,
    /// False = large single-column previews (default), True = compact multi-column grid.
    pub thumb_compact: bool,
    /// Card width in full-window page overview mode.
    pub overview_w: f32,
    /// Whether the Recent section in the sidebar is expanded when a document is open.
    pub recent_open: bool,
    /// False when the theme was forced from the command line: nothing is written then.
    pub persist: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            light: false,
            recent: Vec::new(),
            sign_cert: String::new(),
            sidebar_w: 284.0,
            thumb_compact: false,
            overview_w: 260.0,
            recent_open: true,
            persist: true,
        }
    }
}

fn file() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    Some(base?.join("ProtoPDF").join("settings.txt"))
}

impl Settings {
    pub fn load() -> Self {
        let mut s = Settings::default();
        let Some(text) = file().and_then(|f| std::fs::read_to_string(f).ok()) else { return s };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            match key.trim() {
                "light" => s.light = value.trim() == "1",
                "sign_cert" => s.sign_cert = value.trim().to_string(),
                "sidebar_w" => {
                    if let Ok(w) = value.trim().parse::<f32>() {
                        s.sidebar_w = w.clamp(220.0, 540.0);
                    }
                }
                "thumb_compact" => s.thumb_compact = value.trim() == "1",
                "overview_w" => {
                    if let Ok(w) = value.trim().parse::<f32>() {
                        s.overview_w = w.clamp(160.0, 460.0);
                    }
                }
                "recent_open" => s.recent_open = value.trim() != "0",
                "recent" if !value.is_empty() && s.recent.len() < MAX_RECENT => s.recent.push(PathBuf::from(value)),
                _ => {}
            }
        }
        s
    }

    pub fn save(&self) {
        if !self.persist {
            return;
        }
        let Some(path) = file() else { return };
        let mut out = format!(
            "light={}\nsidebar_w={:.0}\nthumb_compact={}\noverview_w={:.0}\nrecent_open={}\n",
            if self.light { "1" } else { "0" },
            self.sidebar_w,
            if self.thumb_compact { "1" } else { "0" },
            self.overview_w,
            if self.recent_open { "1" } else { "0" },
        );
        if !self.sign_cert.is_empty() {
            out.push_str(&format!("sign_cert={}\n", self.sign_cert));
        }
        for r in &self.recent {
            if let Some(s) = r.to_str() {
                out.push_str("recent=");
                out.push_str(s);
                out.push('\n');
            }
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(path, out);
    }

    /// Put a file at the top of the recent list.
    pub fn add_recent(&mut self, path: &Path) {
        let path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        self.recent.retain(|p| p != &path);
        self.recent.insert(0, path);
        self.recent.truncate(MAX_RECENT);
        self.save();
    }
}
