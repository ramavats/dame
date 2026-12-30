use serde::{Deserialize, Serialize};

/// What sort of file it is, judged by its name alone.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Video,
    Audio,
    Image,
    Document,
    Archive,
    Program,
    #[default]
    Other,
}

impl Kind {
    pub const ALL: [Kind; 7] = [
        Kind::Video,
        Kind::Audio,
        Kind::Image,
        Kind::Document,
        Kind::Archive,
        Kind::Program,
        Kind::Other,
    ];

    /// These names are stored; do not change them.
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Video => "video",
            Kind::Audio => "audio",
            Kind::Image => "image",
            Kind::Document => "document",
            Kind::Archive => "archive",
            Kind::Program => "program",
            Kind::Other => "other",
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.as_str() == s)
    }

    pub fn of(filename: &str) -> Kind {
        let Some((_, extension)) = filename.rsplit_once('.') else {
            return Kind::Other;
        };
        match extension.to_ascii_lowercase().as_str() {
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "mpg" | "mpeg" | "wmv" | "flv" => {
                Kind::Video
            }
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "m4b" | "aac" | "wma" => Kind::Audio,
            "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "heic"
            | "avif" => Kind::Image,
            "pdf" | "epub" | "mobi" | "txt" | "md" | "rtf" | "csv" | "doc" | "docx" | "odt"
            | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp" => Kind::Document,
            "zip" | "7z" | "rar" | "tar" | "gz" | "tgz" | "xz" | "txz" | "bz2" | "zst" => {
                Kind::Archive
            }
            "exe" | "msi" | "msix" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "flatpak"
            | "apk" | "iso" | "img" => Kind::Program,
            _ => Kind::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds() {
        for (name, want) in [
            ("a.MP4", Kind::Video),
            ("src.tar.gz", Kind::Archive),
            ("ubuntu.iso", Kind::Program),
            ("zip", Kind::Other),
            ("notes.", Kind::Other),
            ("data.unknown", Kind::Other),
        ] {
            assert_eq!(Kind::of(name), want, "{name}");
        }
    }
}
