//! Folder-path helpers shared by the index and the watcher.
//!
//! Paths are stored as the OS writes them (`D:\Work\a.pdf` on Windows, `/home/me/a.pdf`
//! elsewhere) and compared the way the OS does, in the index and in memory (see [`key`]).

/// The platform's path separator.
pub const SEP: char = std::path::MAIN_SEPARATOR;

/// True where `a.pdf` and `A.pdf` in one folder are two files.
pub const CASE_MATTERS: bool = cfg!(target_os = "linux");

/// The form in which two spellings of the same path are equal.
pub fn key(path: &str) -> String {
    if CASE_MATTERS {
        path.to_string()
    } else {
        path.to_lowercase()
    }
}

/// The character that sorts right after [`SEP`] (`]` follows `\`, `0` follows `/`): the upper
/// bound of "every path inside this folder" as an index range.
const AFTER_SEP: char = if cfg!(windows) { ']' } else { '0' };

/// Normalises a folder path for storage. Windows: backslashes, and a drive keeps its trailing
/// `\`. Elsewhere: no trailing `/`, except the root itself.
pub fn normalize_root(path: &str) -> String {
    let p = path.trim();
    if cfg!(windows) {
        let p = p.replace('/', "\\");
        let trimmed = p.trim_end_matches('\\');
        if trimmed.len() == 2 && trimmed.ends_with(':') {
            format!("{trimmed}\\")
        } else {
            trimmed.to_string()
        }
    } else {
        let trimmed = p.trim_end_matches('/');
        if trimmed.is_empty() && p.starts_with('/') {
            "/".to_string()
        } else {
            trimmed.to_string()
        }
    }
}

/// True for a location whose files can be judged by what is on disk right now: it can be read
/// and holds something. An unplugged drive leaves no folder behind on Windows, but often an
/// empty one on Linux, where its documents only look deleted.
pub fn is_online(location: &str) -> bool {
    std::fs::read_dir(location).is_ok_and(|mut entries| entries.next().is_some())
}

/// True when `child` is `parent` itself or lies somewhere below it.
pub fn is_within(child: &str, parent: &str) -> bool {
    let c = key(child);
    let c = c.trim_end_matches(SEP);
    let p = key(parent);
    let p = p.trim_end_matches(SEP);
    c == p || (c.starts_with(p) && c[p.len()..].starts_with(SEP))
}

/// Bounds selecting every path strictly inside `dir`: `dir<SEP>` <= path < `dir<AFTER_SEP>`.
/// Compared with the path column this is an index range scan.
pub fn prefix_bounds(dir: &str) -> (String, String) {
    let dir = dir.trim_end_matches(SEP);
    (format!("{dir}{SEP}"), format!("{dir}{AFTER_SEP}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn windows_paths() {
        assert_eq!(normalize_root("D:"), "D:\\");
        assert_eq!(normalize_root("D:\\"), "D:\\");
        assert_eq!(normalize_root("D:/Work/Clients/"), "D:\\Work\\Clients");
        assert!(is_within("D:\\Work\\Acme", "D:\\"));
        assert!(is_within("d:\\work\\acme", "D:\\Work"));
        assert!(is_within("D:\\Work", "D:\\Work"));
        assert!(!is_within("D:\\Workshop", "D:\\Work"));
        assert!(!is_within("C:\\Work", "D:\\"));
        assert_eq!(
            prefix_bounds("D:\\Work\\"),
            ("D:\\Work\\".to_string(), "D:\\Work]".to_string())
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_paths() {
        assert_eq!(normalize_root("/"), "/");
        assert_eq!(normalize_root("/home/me/"), "/home/me");
        assert_eq!(normalize_root(" /home/me/Docs "), "/home/me/Docs");
        assert!(is_within("/home/me/Docs", "/"));
        assert_eq!(is_within("/home/me/docs", "/home/Me"), !CASE_MATTERS);
        assert!(is_within("/home/me", "/home/me/"));
        assert!(!is_within("/home/meadow", "/home/me"));
        assert!(!is_within("/srv/docs", "/home"));
        assert_eq!(
            prefix_bounds("/home/me"),
            ("/home/me/".to_string(), "/home/me0".to_string())
        );
        assert_eq!(prefix_bounds("/"), ("/".to_string(), "0".to_string()));
    }
}
