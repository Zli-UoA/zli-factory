use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

#[derive(Debug, thiserror::Error)]
pub enum SafeReadError {
    #[error("cannot open file")]
    Open(#[source] std::io::Error),
    #[error("path is not a regular file")]
    NotRegular,
    #[error("file is too large")]
    TooLarge,
    #[error("failed to read file")]
    Read(#[source] std::io::Error),
}

/// symlink を追わず、通常ファイルだけをサイズ上限つきで読む。
pub fn read_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>, SafeReadError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);

    let file = options.open(path).map_err(SafeReadError::Open)?;
    let metadata = file.metadata().map_err(SafeReadError::Read)?;
    if !metadata.file_type().is_file() {
        return Err(SafeReadError::NotRegular);
    }
    if metadata.len() > max_bytes as u64 {
        return Err(SafeReadError::TooLarge);
    }
    let mut data = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut data)
        .map_err(SafeReadError::Read)?;
    if data.len() > max_bytes {
        return Err(SafeReadError::TooLarge);
    }
    Ok(data)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(text, "{byte:02x}");
    }
    text
}

pub fn write_new_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file: File = options.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn read_regular_file_rejects_symlink_non_regular_and_oversize() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("outside.txt");
        fs::write(&target, b"do not read").unwrap();

        let link = dir.path().join("result.json");
        symlink(&target, &link).unwrap();
        assert!(matches!(
            read_regular_file(&link, 1024),
            Err(SafeReadError::Open(_))
        ));

        let regular = dir.path().join("ok.json");
        fs::write(&regular, b"{}").unwrap();
        assert_eq!(read_regular_file(&regular, 1024).unwrap(), b"{}");
        assert!(matches!(
            read_regular_file(&regular, 1),
            Err(SafeReadError::TooLarge)
        ));

        let sub = dir.path().join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(matches!(
            read_regular_file(&sub, 1024),
            Err(SafeReadError::NotRegular)
        ));
    }

    #[test]
    fn hashes_and_private_file_mode() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("private.txt");
        write_new_private_file(&path, b"secret").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"secret");
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        assert!(write_new_private_file(&path, b"again").is_err());
    }

    #[test]
    fn safe_read_error_messages_do_not_include_paths_or_contents() {
        let err = SafeReadError::Read(std::io::Error::other("hidden value"));
        let message = err.to_string();
        assert!(!message.contains("hidden value"));
    }
}
