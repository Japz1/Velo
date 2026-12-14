use std::path::{Path, PathBuf};

pub const MEDIA_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "m4v", "avi", "mov", "webm", "flv", "ts", "m2ts", "mts", "wmv", "mpg", "mpeg",
    "3gp", "ogv", "mp3", "flac", "wav", "m4a", "aac", "ogg", "opus", "ac3", "dts", "mka",
];

/// Mengembalikan `true` jika ekstensi path termasuk format media yang didukung.
pub fn is_media_file(p: &Path) -> bool {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|e| MEDIA_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[derive(Default, Debug, Clone)]
pub struct Playlist {
    items: Vec<PathBuf>,
    current: usize,
}

impl Playlist {
    /// Membuat daftar putar baru dari daftar path awal.
    pub fn new(items: Vec<PathBuf>) -> Self {
        Self { items, current: 0 }
    }

    /// Mengembalikan `true` jika daftar putar kosong.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Mengembalikan jumlah item dalam daftar putar.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Mengembalikan irisan seluruh path di daftar putar.
    pub fn items(&self) -> &[PathBuf] {
        &self.items
    }

    /// Mengembalikan indeks item yang sedang dipilih.
    pub fn index(&self) -> usize {
        self.current
    }

    /// Mengembalikan path item yang sedang aktif, jika ada.
    pub fn current(&self) -> Option<&PathBuf> {
        self.items.get(self.current)
    }

    /// Menambahkan file atau isi direktori ke daftar putar dan mengembalikan indeks item pertama yang ditambahkan.
    pub fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let first = self.items.len();
        for p in paths {
            if p.is_dir() {
                let mut entries: Vec<PathBuf> = std::fs::read_dir(&p)
                    .map(|rd| rd.flatten().map(|e| e.path()).filter(|p| is_media_file(p)).collect())
                    .unwrap_or_default();
                entries.sort();
                self.items.extend(entries);
            } else {
                self.items.push(p);
            }
        }
        first
    }

    /// Memilih item pada indeks `idx` jika valid dan mengembalikan path-nya.
    pub fn select(&mut self, idx: usize) -> Option<&PathBuf> {
        if idx < self.items.len() {
            self.current = idx;
        }
        self.current()
    }

    /// Memajukan pilihan ke item berikutnya jika tersedia.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Option<&PathBuf> {
        if self.current + 1 < self.items.len() {
            self.current += 1;
            self.current()
        } else {
            None
        }
    }

    /// Memundurkan pilihan ke item sebelumnya jika tersedia.
    pub fn prev(&mut self) -> Option<&PathBuf> {
        if self.current > 0 {
            self.current -= 1;
            self.current()
        } else {
            None
        }
    }
}

/// Menyimpan hingga 5 path media yang baru dibuka di sebelah `config.toml`.
#[derive(Default, Debug, Clone)]
pub struct RecentFiles {
    pub items: Vec<PathBuf>,
    path: PathBuf,
}

impl RecentFiles {
    /// Memuat daftar file terbaru dari `recent.txt` di sebelah `config_path`.
    pub fn load(config_path: &Path) -> Self {
        let path = config_path.with_file_name("recent.txt");
        let items = std::fs::read_to_string(&path)
            .map(|s| {
                s.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(PathBuf::from)
                    .filter(|p| p.exists())
                    .take(5)
                    .collect()
            })
            .unwrap_or_default();
        Self { items, path }
    }

    /// Menambahkan path ke urutan teratas daftar terbaru lalu menyimpannya ke disk.
    pub fn push(&mut self, p: &Path) {
        self.items.retain(|x| x != p);
        self.items.insert(0, p.to_path_buf());
        self.items.truncate(5);
        if let Some(dir) = self.path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let content: String = self
            .items
            .iter()
            .filter_map(|x| x.to_str())
            .collect::<Vec<_>>()
            .join("\n");
        let _ = std::fs::write(&self.path, content);
    }
}
