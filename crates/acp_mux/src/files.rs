//! Reads text files on the host for clients that preview files an agent
//! mentions. Clients can read any file the daemon's user can read, but only
//! text: binary files are refused rather than sent.

use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read as _},
    path::{Component, Path, PathBuf},
    time::UNIX_EPOCH,
};

/// Most bytes of a file that one read returns. Longer files are cut off and
/// marked as truncated.
pub const MAX_READ_BYTES: u64 = 2 * 1024 * 1024;

/// Why a file was not read, with the `kind` clients use to explain it.
#[derive(Debug, PartialEq, Eq)]
pub enum ReadError {
    InvalidPath,
    NotFound,
    PermissionDenied,
    IsDirectory,
    NotRegularFile,
    Binary,
    Other(String),
}

impl ReadError {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidPath => "invalidPath",
            Self::NotFound => "notFound",
            Self::PermissionDenied => "permissionDenied",
            Self::IsDirectory => "isDirectory",
            Self::NotRegularFile => "notRegularFile",
            Self::Binary => "binary",
            Self::Other(_) => "other",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::InvalidPath => "The path is not valid".into(),
            Self::NotFound => "The file does not exist".into(),
            Self::PermissionDenied => "The file cannot be read".into(),
            Self::IsDirectory => "The path is a directory".into(),
            Self::NotRegularFile => "The path is not a regular file".into(),
            Self::Binary => "The file is not UTF-8 text".into(),
            Self::Other(message) => message.clone(),
        }
    }

    fn from_io(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::IsADirectory => Self::IsDirectory,
            _ => Self::Other(error.to_string()),
        }
    }
}

/// Resolves `path` as a client wrote it: `~/` is the daemon user's home and a
/// relative path is relative to the session's working directory. `.` and `..`
/// are removed without touching the file system.
pub fn resolve(cwd: &str, path: &str, home: &Path) -> Result<PathBuf, ReadError> {
    if path.is_empty() || path.contains('\0') {
        return Err(ReadError::InvalidPath);
    }
    let joined = if let Some(rest) = path.strip_prefix("~/") {
        home.join(rest)
    } else if path.starts_with('/') {
        PathBuf::from(path)
    } else if cwd.starts_with('/') {
        Path::new(cwd).join(path)
    } else {
        return Err(ReadError::InvalidPath);
    };
    let mut resolved = PathBuf::from("/");
    for component in joined.components() {
        match component {
            Component::Normal(part) => resolved.push(part),
            Component::ParentDir => {
                resolved.pop();
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    Ok(resolved)
}

/// Reads up to [`MAX_READ_BYTES`] of a regular file. Opening a FIFO or a
/// device could block or never end, so only regular files are opened.
pub fn read_text(path: &Path) -> Result<Value, ReadError> {
    let metadata = std::fs::metadata(path).map_err(ReadError::from_io)?;
    if metadata.is_dir() {
        return Err(ReadError::IsDirectory);
    }
    if !metadata.is_file() {
        return Err(ReadError::NotRegularFile);
    }
    let file = File::open(path).map_err(ReadError::from_io)?;
    let mut bytes = Vec::new();
    // One byte more than the limit tells whether the file goes on.
    file.take(MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(ReadError::from_io)?;
    let truncated = bytes.len() as u64 > MAX_READ_BYTES;
    bytes.truncate(MAX_READ_BYTES as usize);
    let content = decode(bytes, truncated)?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_millis() as u64);
    Ok(json!({
        "path": path.to_string_lossy(),
        "content": content,
        "size": metadata.len(),
        "truncated": truncated,
        "modified": modified,
    }))
}

/// Text is UTF-8 without NUL bytes. A cut-off file may end inside a
/// character, which is dropped instead of making the file look binary.
fn decode(mut bytes: Vec<u8>, truncated: bool) -> Result<String, ReadError> {
    if bytes.contains(&0) {
        return Err(ReadError::Binary);
    }
    match std::str::from_utf8(&bytes) {
        Ok(_) => {}
        Err(error) if truncated && error.error_len().is_none() => {
            bytes.truncate(error.valid_up_to());
        }
        Err(_) => return Err(ReadError::Binary),
    }
    String::from_utf8(bytes).map_err(|_| ReadError::Binary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn resolves_paths_against_the_session_and_home() {
        let home = Path::new("/home/user");
        assert_eq!(
            resolve("/work/project", "src/main.rs", home),
            Ok(PathBuf::from("/work/project/src/main.rs"))
        );
        assert_eq!(
            resolve("/work/project", "./a/../b.md", home),
            Ok(PathBuf::from("/work/project/b.md"))
        );
        assert_eq!(
            resolve("/work/project", "/etc/hosts", home),
            Ok(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(
            resolve("/work", "../../../etc/hosts", home),
            Ok(PathBuf::from("/etc/hosts"))
        );
        assert_eq!(
            resolve("/work", "~/notes.md", home),
            Ok(PathBuf::from("/home/user/notes.md"))
        );
        assert_eq!(resolve("/work", "", home), Err(ReadError::InvalidPath));
        assert_eq!(resolve("/work", "a\0b", home), Err(ReadError::InvalidPath));
        assert_eq!(resolve("", "a.md", home), Err(ReadError::InvalidPath));
    }

    #[test]
    fn reads_text_and_refuses_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let text = dir.path().join("readme.md");
        std::fs::write(&text, "# 标题\n正文\n").unwrap();
        let result = read_text(&text).unwrap();
        assert_eq!(result["content"], "# 标题\n正文\n");
        assert_eq!(result["size"], 16);
        assert_eq!(result["truncated"], false);
        assert!(result["modified"].is_u64());

        let binary = dir.path().join("lib.so");
        std::fs::write(&binary, b"\x7fELF\0\x01").unwrap();
        assert_eq!(read_text(&binary), Err(ReadError::Binary));
        let latin1 = dir.path().join("latin1.txt");
        std::fs::write(&latin1, b"caf\xe9").unwrap();
        assert_eq!(read_text(&latin1), Err(ReadError::Binary));

        assert_eq!(read_text(dir.path()), Err(ReadError::IsDirectory));
        assert_eq!(
            read_text(&dir.path().join("missing")),
            Err(ReadError::NotFound)
        );
        assert_eq!(
            read_text(&text.join("below-a-file")),
            Err(ReadError::NotFound)
        );
    }

    #[test]
    fn refuses_fifos_without_opening_them() {
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("pipe");
        let path = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_eq!(read_text(&fifo), Err(ReadError::NotRegularFile));
    }

    #[test]
    fn cuts_long_files_at_a_character_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let long = dir.path().join("long.txt");
        // "中" is three bytes, so the limit falls inside a character.
        let text = "中".repeat(MAX_READ_BYTES as usize / 3 + 1);
        std::fs::write(&long, &text).unwrap();
        let result = read_text(&long).unwrap();
        assert_eq!(result["truncated"], true);
        let content = result["content"].as_str().unwrap();
        assert_eq!(content.len(), MAX_READ_BYTES as usize / 3 * 3);
        assert!(content.chars().all(|character| character == '中'));
    }
}
