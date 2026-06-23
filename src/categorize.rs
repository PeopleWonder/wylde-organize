//! Deterministic file categorisation — the cheap-first half of "understand"
//! (§3.1). Extension -> destination folder for the organization proposal, plus
//! the temp-file recogniser. LLM classification ([`crate::inference`]) is only
//! spent on the files this can't confidently bucket.

use std::path::Path;

/// The destination folder a known extension groups into. `None` => the
/// categoriser can't place it (an LLM pass may, or it's left alone).
pub fn category_for(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let cat = match ext.as_str() {
        // Documents
        "pdf" | "doc" | "docx" | "txt" | "md" | "rtf" | "odt" | "tex" | "epub" | "pages" => {
            "Documents"
        }
        // Spreadsheets
        "csv" | "tsv" | "xls" | "xlsx" | "ods" | "numbers" => "Spreadsheets",
        // Presentations
        "ppt" | "pptx" | "odp" | "key" => "Presentations",
        // Images
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "tiff" | "tif" | "svg" | "ico"
        | "heic" | "raw" | "cr2" | "nef" => "Images",
        // Audio
        "mp3" | "wav" | "flac" | "m4a" | "aac" | "ogg" | "wma" | "aiff" => "Audio",
        // Video
        "mp4" | "mov" | "avi" | "mkv" | "webm" | "wmv" | "flv" | "m4v" | "mpg" | "mpeg" => {
            "Video"
        }
        // Archives
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "zst" => "Archives",
        // Installers / packages
        "exe" | "msi" | "dmg" | "pkg" | "deb" | "rpm" | "appimage" | "apk" => "Installers",
        // Code / scripts
        "rs" | "py" | "js" | "ts" | "jsx" | "tsx" | "go" | "java" | "c" | "cpp" | "h" | "hpp"
        | "sh" | "ps1" | "rb" | "php" | "swift" | "kt" => "Code",
        // Data / config
        "json" | "xml" | "yaml" | "yml" | "toml" | "ini" => "Data",
        _ => return None,
    };
    Some(cat)
}

/// Every category folder name the organizer may create — surfaced in
/// capabilities and used by an LLM pass to constrain its answers to a known set.
pub const ALL_CATEGORIES: &[&str] = &[
    "Documents",
    "Spreadsheets",
    "Presentations",
    "Images",
    "Audio",
    "Video",
    "Archives",
    "Installers",
    "Code",
    "Data",
];

/// Whether a filename looks like a temp / scratch / autosave artifact a user
/// almost never wants to keep. Conservative — these are well-known patterns,
/// not a heuristic guess.
pub fn is_temp_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    // Office / editor lock & autosave prefixes.
    if lower.starts_with("~$") || lower.starts_with(".~lock.") {
        return true;
    }
    // Well-known junk filenames.
    if matches!(lower.as_str(), "thumbs.db" | "desktop.ini" | "ehthumbs.db") {
        return true;
    }
    // Temp / partial-download / backup suffixes.
    const TEMP_SUFFIXES: &[&str] = &[
        ".tmp",
        ".temp",
        ".bak",
        ".old",
        ".crdownload",
        ".part",
        ".partial",
        ".swp",
        ".swo",
        ".download",
    ];
    TEMP_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn categorises_common_types() {
        assert_eq!(category_for(Path::new("a.pdf")), Some("Documents"));
        assert_eq!(category_for(Path::new("photo.JPG")), Some("Images"));
        assert_eq!(category_for(Path::new("song.mp3")), Some("Audio"));
        assert_eq!(category_for(Path::new("clip.mkv")), Some("Video"));
        assert_eq!(category_for(Path::new("data.csv")), Some("Spreadsheets"));
        assert_eq!(category_for(Path::new("pkg.zip")), Some("Archives"));
        assert_eq!(category_for(Path::new("setup.exe")), Some("Installers"));
    }

    #[test]
    fn unknown_extension_is_uncategorised() {
        assert_eq!(category_for(Path::new("mystery.xyz")), None);
        assert_eq!(category_for(Path::new("noext")), None);
    }

    #[test]
    fn recognises_temp_files() {
        assert!(is_temp_file(Path::new("~$report.docx")));
        assert!(is_temp_file(Path::new("draft.tmp")));
        assert!(is_temp_file(Path::new("backup.BAK")));
        assert!(is_temp_file(Path::new("Thumbs.db")));
        assert!(is_temp_file(Path::new("movie.mp4.part")));
        assert!(!is_temp_file(Path::new("real-document.pdf")));
    }
}
